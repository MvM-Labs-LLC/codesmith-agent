//! Line-based interactive REPL frontend — the successor to the ratatui
//! TUI. A Claude Code / Codex style loop: the user types a line, the
//! engine runs a turn, output streams to the terminal, and a status line
//! above the prompt shows the session state (preset tier, context-window
//! occupancy, mode, sub-agent count, model, version).
//!
//! Construction mirrors the retired `tui::run_tui` minus most
//! terminal-mode concerns (no alt screen, no mouse; during a turn stdin
//! goes non-canonical only for the key tap — see `keys.rs`). See `state.rs`
//! for the known-limitations note.
//!
//! A message a turn never picked up does not go out on its own: it waits at
//! the prompt, `Up` takes the newest back for editing, and the next
//! submission sends the rest first (founder decision 2026-11-29, P28-7).
//! The one exception is what an inbox journal restored at startup, which is
//! sent before the first prompt as it always was.
//!
//! Prompt-time keys live in [`bindings`]. A key handler cannot print or
//! reach `ReplState`, so it records what to do in a shared cell and the loop
//! applies it when `readline` returns; the drafted line comes back as the
//! next prompt's initial text, so no action key costs the user their
//! typing. Known limitations of that arrangement, recorded beside the
//! behaviour it owns: each action key re-renders the prompt (the transcript
//! cannot be rewritten), and the restored cursor sits at the end of the
//! draft rather than where it was. The prompt is composed as the status row
//! followed by `❯ `, which is how `Shift+Tab` escapes that limitation — the
//! status row is rustyline's to redraw, so the mode it moves to lands in
//! place instead of costing a line and a re-prompt (`bindings`). Terminals
//! that encode `Shift+Tab` as `CSI 1;2Z` (the kitty keyboard protocol and
//! friends) are not decoded by rustyline 14, so that binding never fires
//! there — Terminal.app, iTerm2, and tmux defaults send `ESC [ Z`.

pub mod bindings;
pub mod commands;
pub mod completion;
pub mod inbox_journal;
pub mod keymap;
pub mod keys;
pub mod path_index;
pub mod plan_view;
pub mod render;
pub mod shell_mode;
pub mod state;
pub mod status;
pub mod statusline;
pub mod theme;
pub mod unattended;

use std::path::PathBuf;

use anyhow::{Context as _, Result};
use colored::Colorize;
// Trait methods only (`is_empty` on the editor's history): the type is named
// through `ReplEditor`.
use rustyline::history::History as _;

use crate::app_state::{InitialInput, InteractiveOptions, ReasoningEffort};
use crate::config::Config;
use crate::core::engine::{EngineHost, spawn_engine};
use crate::hooks::{HookEvent, MessageSubmitOutcome};
use bindings::{Action, Bind, Bindings, KeyHandler, Shared as SharedBindings};
use codesmith_agent_runtime::ops::Op;
use codesmith_agent_runtime::utils::spawn_supervised;
use completion::ReplHelper;
use state::ReplState;

/// Image extensions accepted for `@path` attachments in the composer. The
/// `@`-mention channel stays image-only on purpose: a non-image `@path` is
/// working-set vocabulary (the mention text feeds the path extractor), and
/// any file — text or binary — can be attached explicitly with `/attach`.
const IMAGE_EXTENSIONS: &[&str] = codesmith_agent::models::WIRE_IMAGE_EXTENSIONS;

/// Whether a submitted op is a coordinator-mode turn — the trigger poller's
/// gate (both before polling and again before delivery).
fn is_coordinator_op(op: &Op) -> bool {
    matches!(
        op,
        Op::SendMessage {
            mode: crate::app_state::AppMode::Coordinator,
            ..
        }
    )
}

pub async fn run_repl(
    config: &Config,
    options: InteractiveOptions,
    telemetry_sink: std::sync::Arc<dyn codesmith_agent_runtime::telemetry::TelemetrySink>,
) -> Result<()> {
    let mut state = ReplState::new(options.clone(), config);
    state.telemetry_sink = Some(telemetry_sink);

    // `[commands] disabled` — resolve against the builtin table now and
    // fail loud on an unknown name (a typo'd entry would otherwise
    // silently disable nothing). Mod-sourced disables are read live off
    // the runner, not snapshotted here.
    let disabled_entries = config
        .commands
        .as_ref()
        .and_then(|commands| commands.disabled.clone())
        .unwrap_or_default();
    state.disabled_commands = commands::canonicalize_disabled(&disabled_entries)
        .map_err(|message| anyhow::anyhow!(message))?;

    // Named preset layer (mirrors the retired run_tui startup dial).
    state.apply_preset_at_startup(config.preset.as_deref().unwrap_or("middle"));

    // This session's row in `codesmith dashboard`: the turn pump and every
    // prompt refresh keep it current from here on.
    state.live = crate::dashboard::registry::LiveSession::start(render::live_snapshot(&state));

    // Durable task manager + automation scheduler (same wiring run_tui
    // performed; nothing here is UI-specific).
    let task_manager = crate::task_manager::TaskManager::start(
        crate::task_manager::TaskManagerConfig::from_runtime(
            config,
            state.workspace.clone(),
            Some(state.model.clone()),
            Some(state.max_subagents.clamp(1, 4)),
        ),
        config.clone(),
    )
    .await?;
    let automations = std::sync::Arc::new(tokio::sync::Mutex::new(
        crate::automation_manager::AutomationManager::default_location()?
            .with_max_run_record_bytes(config.automation_max_run_record_bytes()),
    ));
    let automation_cancel = tokio_util::sync::CancellationToken::new();
    let automation_scheduler = crate::automation_manager::spawn_scheduler(
        automations.clone(),
        task_manager.clone(),
        automation_cancel.clone(),
        crate::automation_manager::AutomationSchedulerConfig::default(),
    );

    // Runtime services: shell, tasks, automations, hooks, notifier, index.
    if state.index_service.is_none() {
        // Opening the store is SQLite and filesystem work, and it can wait on
        // another process's write lock (up to the store's busy timeout) — on
        // the blocking pool, with the scheduler already live above. A worker
        // panic degrades to no index, like a failed build.
        let (workspace, config) = (state.workspace.clone(), config.clone());
        state.index_service = match tokio::task::spawn_blocking(move || {
            crate::index::build_index_service(&workspace, &config)
        })
        .await
        {
            // A setting the registry rejects still fails startup loud; a
            // worker panic degrades to no index, like a failed build.
            Ok(built) => built?,
            Err(_) => None,
        };
    }
    state.runtime_services = crate::tools::spec::RuntimeToolServices {
        shell_manager: Some(crate::tools::shell::wrap_shell_manager(
            state.shell_manager.clone(),
        )),
        task_manager: Some(crate::task_manager::wrap_task_manager(task_manager.clone())),
        automations: Some(crate::automation_manager::wrap_automation_manager(
            automations,
        )),
        task_data_dir: Some(task_manager.data_dir()),
        active_task_id: None,
        active_thread_id: None,
        hook_executor: Some(std::sync::Arc::new(state.hooks.clone())),
        handle_store: state.runtime_services.handle_store.clone(),
        rlm_sessions: state.runtime_services.rlm_sessions.clone(),
        task_v2_manager: None,
        task_mailbox: None,
        team_context: None,
        permission_request_registry: None,
        background_task_registry: state.runtime_services.background_task_registry.clone(),
        team_sender: Some(crate::tools::team::team_lead_name().to_string()),
        notifier: Some(crate::notifications::wrap_notifier()),
        index_service: state.index_service.clone(),
    };

    let engine_config = state::build_engine_config(&state, config)?;
    let engine_handle = spawn_engine(
        engine_config,
        config,
        EngineHost {
            runtime_services: state.runtime_services.clone(),
            hooks: Some(std::sync::Arc::new(state.hooks.clone())),
            shell_manager: Some(state.shell_manager.clone()),
            ..Default::default()
        },
    );
    state.extension_runner = engine_handle.extension_runner.clone();
    state.tool_catalog = Some(engine_handle.tool_catalog.clone());
    state.fact_ledger = Some(engine_handle.fact_ledger.clone());
    state.recent_read_files = Some(engine_handle.recent_read_files.clone());
    state.engine = Some(engine_handle.clone());
    state.task_manager = Some(task_manager.clone());

    // Coordinator trigger source (`[coordinator.trigger]`): poll GitHub
    // notifications on an interval, fast-path filter in code, deliver
    // admitted candidates to this session as trigger cards. Only the
    // interactive host runs it — a poller without a live session to
    // deliver into is pointless (see the module's known limitations).
    let trigger_config = config
        .coordinator
        .as_ref()
        .and_then(|coordinator| coordinator.trigger.as_ref());
    if trigger_config
        .map(|trigger| trigger.enabled.unwrap_or(false))
        .unwrap_or(false)
    {
        let settings = trigger_config
            .map(|trigger| trigger.to_trigger_settings())
            .unwrap_or_default();
        let template = state.last_turn_template.clone();
        let trigger_engine = engine_handle.clone();
        let trigger_workspace = state.workspace.clone();
        let trigger_cancel = automation_cancel.clone();
        let deliver_template = state.last_turn_template.clone();
        spawn_supervised(
            "coordinator-trigger-poller",
            std::panic::Location::caller(),
            crate::coordinator::triggers::run_trigger_poller(
                trigger_workspace,
                settings.clone(),
                // Mode gate off the live template: it carries the mode of
                // the most recent submit, and no template yet means no
                // baseline — don't poll (notifications stay unseen and a
                // later poll re-admits them).
                Box::new(move || {
                    deliver_template
                        .lock()
                        .map(|slot| slot.as_ref().is_some_and(is_coordinator_op))
                        .unwrap_or(false)
                }),
                Box::new(move |card| {
                    let Some(mut op) = template.lock().ok().and_then(|slot| slot.as_ref().cloned())
                    else {
                        return;
                    };
                    // The poll awaits a network call after its mode check, so
                    // re-check here: a session that left coordinator mode
                    // meanwhile must not receive the card under another
                    // mode's posture.
                    if !is_coordinator_op(&op) {
                        return;
                    }
                    if let Op::SendMessage { content, .. } = &mut op {
                        *content = card;
                    }
                    let engine = trigger_engine.clone();
                    tokio::spawn(async move {
                        if let Err(err) = engine.send(op).await {
                            tracing::warn!("coordinator trigger delivery failed: {err:#}");
                        }
                    });
                }),
                trigger_cancel,
            ),
        );
        println!(
            "{}",
            format!(
                "◎ coordinator trigger polling on: GitHub notifications every {} min (fast-path reasons: {})",
                settings.interval_minutes,
                settings.reasons.join(", ")
            )
            .dimmed()
        );
    }

    // Passive first-run notice for discovered-but-unactivated mods (the
    // consent gate), mirroring the retired startup path.
    if let Some(engine) = state.engine.as_ref()
        && !engine.mods_pending.is_empty()
    {
        let ids: Vec<String> = engine
            .mods_pending
            .iter()
            .map(|pending| pending.name.clone())
            .collect();
        println!(
            "{}",
            format!(
                "mods discovered but not activated: {} — review with /mods list or the manage_mods tool",
                ids.join(", ")
            )
            .yellow()
        );
    }

    // Round 10 TODO-69 — the unattended event pump: while the main loop is
    // blocked in readline, it reads engine events so an idle-wake turn
    // (background sub-agent completion) does not stall on the event
    // channel's backpressure. Created held (main loop owns the channel);
    // released right before each readline.
    let idle_pump = unattended::IdlePump::start(&state);

    // Session resume.
    if let Some(resume_id) = options.resume_session_id.as_deref() {
        state::resume_session(&mut state, resume_id).await?;
    }

    // Round-7 TODO-48 — harvest orphan inbox journals: queued input from a
    // session that crashed before its first persist is offered into this
    // session's queue; journals whose session file is long gone are dropped.
    let harvested = inbox_journal::harvest_orphans_at_default_location(&mut state).await;
    if harvested > 0 {
        println!(
            "{}",
            format!("⏸ recovered {harvested} undelivered message(s) from a previous session")
                .dimmed()
        );
    }

    // `[sandbox] auto_allow` is the user's standing decision: merge it into
    // the grant set the approval path reads (in memory, so removing a rule
    // leaves no stale grant behind).
    commands::permission_cmds::apply_config_rules(&mut state);

    // The user's keybinding overlay, before the editor is built from it.
    // A missing file is the defaults; anything malformed fails loud here
    // with the file's path (see `keymap`).
    keymap::load_active().map_err(|message| anyhow::anyhow!(message))?;

    // Prompt-time keys record what they want here; the loop applies it once
    // `readline` returns (see `bindings` for why the handler cannot act
    // directly).
    let bindings = Bindings::shared();
    let (mut editor, mut history_path) = build_editor(&state, bindings.clone())?;

    // session_start hooks run before the first prompt (awaited — a hook
    // that loads state or sets up logging has finished by the time the
    // user types).
    if state.hooks.has_hooks_for_event(HookEvent::SessionStart) {
        let executor = state.hooks.clone();
        let context = state.hook_context();
        // Surface the worker's failure (a panicking hook executor is
        // otherwise invisible), unlike the message_submit path which
        // prints both JoinErrors and per-hook failures.
        if let Err(join) =
            tokio::task::spawn_blocking(move || executor.execute(HookEvent::SessionStart, &context))
                .await
        {
            println!("{} session_start hook worker failed: {join}", "✗".red());
        }
    }

    print_banner(&state);

    // Top-level prompt mode (`codesmith -p …` / `codesmith pr <N>`):
    // submit the initial text once, then keep the session open (#2370).
    let mut pending_submit: Option<String> = match options.initial_input.as_ref() {
        Some(InitialInput::Submit(text)) if !text.trim().is_empty() => Some(text.clone()),
        _ => None,
    };

    let mut consecutive_interrupts = 0u32;
    // The prompt text a key press or the external editor handed back.
    let mut prefill: Option<String> = None;
    // The edit mode the prompt was built with, so a `/config editor_mode`
    // change can be applied by rebuilding it.
    let mut editor_mode = state.settings.composer_vim_mode.clone();
    // What the queue holds right now was recovered from an inbox journal at
    // startup — nothing else has run yet. It keeps its old delivery (the
    // first block of the loop); see `head_is_recovered`.
    let mut recovered = state.queued_messages.clone();
    loop {
        if let Some(text) = pending_submit.take() {
            idle_pump.hold().await;
            // A message a `message_submit` hook blocked starts no turn.
            let dispatched = match submit_with_images(&mut state, text, Vec::new()).await {
                Ok(dispatched) => dispatched,
                Err(err) => {
                    println!("{} {err}", "✗".red());
                    break;
                }
            };
            if !dispatched {
                continue;
            }
            match pump_to_idle(&mut state, &idle_pump).await {
                Ok(render::PumpExit::UserQuit | render::PumpExit::EngineGone) => break,
                Ok(render::PumpExit::TurnDone) => continue,
                Err(err) => {
                    println!("{} {err}", "✗".red());
                    break;
                }
            }
        }

        // An approved plan continues straight into implementation: the
        // approved `exit_plan_mode` ended its turn with the session back in a
        // writable mode, and this kickoff is the message that handoff used to
        // wait for the user to type.
        if state.plan_implementation_pending {
            state.plan_implementation_pending = false;
            println!(
                "{}",
                "▶ plan approved — continuing into implementation".dimmed()
            );
            idle_pump.hold().await;
            let dispatched = match submit_with_images(
                &mut state,
                PLAN_IMPLEMENTATION_KICKOFF.to_string(),
                Vec::new(),
            )
            .await
            {
                Ok(dispatched) => dispatched,
                Err(err) => {
                    println!("{} {err}", "✗".red());
                    break;
                }
            };
            if !dispatched {
                continue;
            }
            match pump_to_idle(&mut state, &idle_pump).await {
                Ok(render::PumpExit::UserQuit | render::PumpExit::EngineGone) => break,
                Ok(render::PumpExit::TurnDone) => continue,
                Err(err) => {
                    println!("{} {err}", "✗".red());
                    break;
                }
            }
        }

        // Messages recovered from an inbox journal at startup — a resumed
        // session's undelivered queue, or orphans of a session that crashed
        // before its first persist — still go out on their own, as they
        // always have (the known boundary in `inbox_journal`). A message a
        // turn of this process left behind does not: it waits at the prompt
        // for the user (`Up` takes the newest back, the next submission
        // sends the rest first — `send_leftovers_first`).
        if head_is_recovered(&recovered, &state.queued_messages) {
            let text = state.queued_messages.remove(0);
            recovered.remove(0);
            println!(
                "{}",
                "▶ sending a message recovered from the inbox journal".dimmed()
            );
            idle_pump.hold().await;
            // A message a `message_submit` hook blocked starts no turn.
            let dispatched = match submit_with_images(&mut state, text, Vec::new()).await {
                Ok(dispatched) => dispatched,
                Err(err) => {
                    println!("{} {err}", "✗".red());
                    break;
                }
            };
            if !dispatched {
                continue;
            }
            match pump_to_idle(&mut state, &idle_pump).await {
                Ok(render::PumpExit::UserQuit | render::PumpExit::EngineGone) => break,
                Ok(render::PumpExit::TurnDone) => continue,
                Err(err) => {
                    println!("{} {err}", "✗".red());
                    break;
                }
            }
        }

        if state.show_tasks {
            print_task_list(&state).await;
        }
        refresh_statusline(&mut state).await;
        // At the prompt the state can move without a turn (`/model`,
        // `/resume`): republish what changed since the last pump event.
        render::publish_live(&state);
        // `/config editor_mode` changes the keymap rustyline was built with
        // and the editor has no runtime setter, so the prompt is rebuilt
        // here. History is re-read from its file, which every submitted line
        // has already updated.
        if state.settings.composer_vim_mode != editor_mode {
            let _ = save_history(&mut editor, history_path.as_deref());
            match build_editor(&state, bindings.clone()) {
                Ok((rebuilt, rebuilt_history)) => {
                    editor = rebuilt;
                    history_path = rebuilt_history;
                    // Commit the mode only on success: assigning it before
                    // the rebuild made the guard false forever, so a failed
                    // rebuild was never retried and the stale keymap stayed
                    // while the settings claimed the new mode.
                    editor_mode = state.settings.composer_vim_mode.clone();
                    println!("{}", format!("— editor mode: {editor_mode}").dimmed());
                }
                Err(err) => println!(
                    "{}",
                    format!("warning: could not rebuild the prompt: {err}").yellow()
                ),
            }
        }
        // The status row is the prompt's first row, not a printed line: a
        // printed line can never be rewritten, and handing the row to
        // rustyline is what lets `Shift+Tab` relabel it in place (rustyline
        // redraws its prompt on every key). It is padded to the widest label
        // the ring can show, so the relabel keeps the row count — and the
        // layout — rustyline computed from this string.
        let status_row = status::status_line(&state);
        let ring = state.coordinator_in_ring();
        let prompt_row = {
            let mut cell = Bindings::lock(&bindings);
            cell.set_prompt_row(
                &status_row,
                state.mode,
                ring,
                &state.settings.status_icons.mode,
            );
            cell.padded_prompt_row()
        };
        // The hint reports these without holding `ReplState`.
        Bindings::lock(&bindings).set_display(
            state.tool_detail,
            state.show_tasks,
            state.queued_messages.len(),
        );
        // Whatever was typed mid-turn comes back as this prompt's text.
        if let Some(draft) = state.turn_end_draft.take() {
            prefill = Some(draft);
        }
        // Text a command prepared for the prompt (`/pr` fetches into a draft).
        // It wins over the mid-turn draft: the command ran later.
        if let Some(prepared) = state.next_input.take() {
            prefill = Some(prepared);
        }
        let prompt = format!("{prompt_row}\n{}", prompt_str(&state));
        // Hand the event channel to the unattended pump for the duration
        // of the blocking readline (round 10 TODO-69).
        idle_pump.release();
        let read = match prefill.take() {
            Some(text) => editor.readline_with_initial(&prompt, ("", text.as_str())),
            None => editor.readline(&prompt),
        };
        // A `Shift+Tab` at the prompt only advanced the shared cell's mirror
        // (a key handler cannot reach `ReplState`); the mode lands here. Still
        // before the message below is sent — that is the turn it has to cover.
        if let Some(mode) = Bindings::lock(&bindings).take_prompt_mode() {
            state.set_mode(mode);
        }
        // Drained before `read` is matched, so a Ctrl+C or Ctrl+D cannot
        // strand a key the user already pressed.
        let actions = Bindings::lock(&bindings).drain();
        let had_actions = !actions.is_empty();
        let mut next_prompt: Option<String> = None;
        for action in actions {
            if action == Action::TakeBackQueue {
                // The newest leftover, one per press. It leaves the queue
                // only because it comes back as the prompt's text; the rest
                // stay queued for the next press or the next submission.
                match state.queued_messages.pop() {
                    Some(text) => {
                        let still_queued = state.queued_messages.len();
                        let mut note = "↑ took back the newest queued message".to_string();
                        if still_queued > 0 {
                            note.push_str(&format!(" ({still_queued} still queued)"));
                        }
                        println!("{}", note.dimmed());
                        next_prompt = Some(text);
                    }
                    None => println!("{}", "— nothing queued".dimmed()),
                }
                continue;
            }
            if action == Action::EditInEditor {
                let draft = Bindings::lock(&bindings).snapshot().to_string();
                // A missing editor binary is a printed notice, not a lost
                // draft — put the original text back (the function's own
                // doc promise, previously defeated by `?` aborting the
                // whole session).
                let edited = match open_in_editor(&draft).await {
                    Ok(text) => text,
                    Err(err) => {
                        println!("{} editor failed, draft restored: {err}", "✗".red());
                        draft
                    }
                };
                // Compose, never overwrite: a TakeBackQueue earlier in this
                // drained batch already moved a queued message into
                // `next_prompt` — replacing it destroyed a message that was
                // removed from the queue and never restored.
                next_prompt = Some(match next_prompt {
                    Some(queued) if !queued.is_empty() => format!("{queued}\n{edited}"),
                    _ => edited,
                });
                continue;
            }
            // The copy pair needs the editor's mirrors, which `apply_action`
            // cannot reach — the same reason EditInEditor is handled here.
            if action == Action::CopyPrompt || action == Action::CopyLine {
                let text = {
                    let cell = Bindings::lock(&bindings);
                    if action == Action::CopyPrompt {
                        cell.snapshot().to_string()
                    } else {
                        cell.line_at_cursor().to_string()
                    }
                };
                copy_draft_text(text).await;
                continue;
            }
            if let Err(err) = apply_action(&mut state, action).await {
                println!("{} {err}", "✗".red());
                break;
            }
        }
        if let Some(text) = next_prompt {
            prefill = (!text.is_empty()).then_some(text);
            continue;
        }
        let line = match read {
            Ok(line) => line,
            Err(rustyline::error::ReadlineError::Interrupted) if had_actions => {
                // An action key ended the prompt on purpose: the draft it
                // interrupted comes back untouched.
                let draft = Bindings::lock(&bindings).snapshot().to_string();
                prefill = (!draft.is_empty()).then_some(draft);
                continue;
            }
            Err(rustyline::error::ReadlineError::Interrupted) => {
                // Ctrl+C clears the prompt; the draft is kept so `Up` can
                // recall it (Claude Code's behaviour) and a second press
                // ends the session.
                let draft = Bindings::lock(&bindings).snapshot().to_string();
                Bindings::lock(&bindings).keep_draft(draft);
                consecutive_interrupts += 1;
                if consecutive_interrupts >= 2 {
                    break;
                }
                println!(
                    "{}",
                    "^C (press Ctrl+C again to quit · Up recalls the draft)".dimmed()
                );
                continue;
            }
            Err(rustyline::error::ReadlineError::Eof) => break,
            Err(err) => {
                // A broken stdin ends the loop like Eof — the shutdown tail
                // still runs instead of propagating out of run_repl.
                println!("{} input error: {err}", "✗".red());
                break;
            }
        };
        consecutive_interrupts = 0;
        // A `\` at the end of a line continued the prompt; it is a marker,
        // not content.
        let line = completion::strip_line_continuations(&line);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let _ = editor.add_history_entry(trimmed);
        let _ = save_history(&mut editor, history_path.as_deref());

        if trimmed.starts_with('/') {
            if commands::dispatch(&mut state, trimmed).await {
                break;
            }
            continue;
        }

        // `!command` runs in the user's shell and joins the conversation
        // (Claude Code's shell mode). Checked before the command dispatch so
        // a shell line never reaches the slash-command table.
        if let Some(command) = shell_mode::command_from_line(trimmed) {
            idle_pump.hold().await;
            // The command's output joins the conversation as a message, so
            // anything left over goes ahead of it, as for a typed line.
            if state.settings.respond_to_shell_commands
                && send_leftovers_first(&mut state, &idle_pump).await == LeftoverFlush::Ended
            {
                break;
            }
            let dispatched = match run_shell_mode(&mut state, command).await {
                Ok(dispatched) => dispatched,
                Err(err) => {
                    println!("{} {err}", "✗".red());
                    break;
                }
            };
            // No turn was started: pumping would wait for a completion that
            // cannot come, and only Ctrl+C twice would leave the prompt.
            if !dispatched {
                continue;
            }
            match pump_to_idle(&mut state, &idle_pump).await {
                Ok(render::PumpExit::UserQuit | render::PumpExit::EngineGone) => break,
                Ok(render::PumpExit::TurnDone) => {}
                Err(err) => {
                    println!("{} {err}", "✗".red());
                    break;
                }
            }
            continue;
        }

        // `# text` quick-appends to memory — no turn fires. `##` and `#!`
        // fall through to normal submission (Markdown headings, shebangs).
        if let Some(entry) = commands::misc_cmds::quick_memory_entry(trimmed) {
            append_memory_entry(&state, entry).await;
            continue;
        }

        let (content, at_images) = extract_attachments(trimmed, &state.workspace);
        let mut images: Vec<crate::media::PendingAttachment> = at_images
            .into_iter()
            .map(|path| crate::media::PendingAttachment {
                path: PathBuf::from(path),
                source: codesmith_session::store::ContextReferenceSource::AtMention,
            })
            .collect();
        images.extend(state.pending_attachments.drain(..).map(|path| {
            crate::media::PendingAttachment {
                path,
                source: codesmith_session::store::ContextReferenceSource::Attachment,
            }
        }));
        idle_pump.hold().await;
        // Messages left over from the last turn go out ahead of this one, in
        // the order they were typed — the auto-send the loop used to do at
        // every turn end, deferred to the moment the user submits again.
        if send_leftovers_first(&mut state, &idle_pump).await == LeftoverFlush::Ended {
            break;
        }
        let dispatched = match submit_with_images(&mut state, content, images).await {
            Ok(dispatched) => dispatched,
            Err(err) => {
                println!("{} {err}", "✗".red());
                break;
            }
        };
        // A message a `message_submit` hook blocked starts no turn.
        if !dispatched {
            continue;
        }
        match pump_to_idle(&mut state, &idle_pump).await {
            Ok(render::PumpExit::UserQuit | render::PumpExit::EngineGone) => break,
            Ok(render::PumpExit::TurnDone) => {}
            Err(err) => {
                println!("{} {err}", "✗".red());
                break;
            }
        }
    }

    // Graceful shutdown: tell the engine to stop before dropping the
    // handle.
    if let Some(engine) = state.engine.as_ref() {
        let _ = engine.send(Op::Shutdown).await;
    }
    // Take the dashboard row down now rather than letting its heartbeat
    // expire: the runtime goes away with the process.
    if let Some(live) = state.live.take() {
        live.close().await;
    }
    // The automation scheduler only exits on its token — cancel it (and
    // give it a moment to leave) so it cannot keep waking every 15s and
    // ticking automations against managers that are shutting down. Harmless
    // in the CLI today only because the process exits right after; any
    // embedding or test that keeps the runtime alive would leak it.
    automation_cancel.cancel();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), automation_scheduler).await;
    let _ = save_history(&mut editor, history_path.as_deref());

    // session_end hooks run before the process exits (awaited so a hook
    // that flushes state finishes first). In-loop errors are converted to
    // a printed notice + `break`, so every exit path reaches this tail.
    if state.hooks.has_hooks_for_event(HookEvent::SessionEnd) {
        let executor = state.hooks.clone();
        let context = state.hook_context();
        // Same observability as SessionStart: a hook that flushes state on
        // the way out must not fail silently.
        if let Err(join) =
            tokio::task::spawn_blocking(move || executor.execute(HookEvent::SessionEnd, &context))
                .await
        {
            println!("{} session_end hook worker failed: {join}", "✗".red());
        }
    }

    println!("{}", "bye.".dimmed());
    Ok(())
}

/// Pump turns until the engine is actually idle (round 10 TODO-69).
///
/// `pump_turn` exits at the first `TurnComplete` it observes. That may be a
/// synthesized idle-wake turn's, with this loop's own turn (its op queued
/// behind) already running — so after each exit, the engine's in-flight
/// flag decides whether to keep pumping. The flag is cleared before
/// `TurnComplete` is sent, so a false reading here is definitive.
async fn pump_to_idle(
    state: &mut ReplState,
    idle_pump: &unattended::IdlePump,
) -> anyhow::Result<render::PumpExit> {
    // Idempotent: callers already hold before submit; this covers the
    // pump itself against a future path that forgets.
    idle_pump.hold().await;
    loop {
        match render::pump_turn(state).await? {
            render::PumpExit::TurnDone => {
                let in_flight = state
                    .engine
                    .as_ref()
                    .is_some_and(|engine| engine.turn_in_flight());
                if !in_flight {
                    return Ok(render::PumpExit::TurnDone);
                }
            }
            other => return Ok(other),
        }
    }
}

/// Whether the message at the head of the queue is one recovered from an
/// inbox journal at startup. [`run_repl`] snapshots the queue before its
/// loop and drops the head of the snapshot as each recovered message is
/// sent, so the two heads agree exactly as long as a recovered message is
/// next. Anything queued later sits behind them and never matches —
/// including a leftover typed during a first turn that steered the
/// recovered ones away, which a plain count would have sent in their place.
fn head_is_recovered(recovered: &[String], queued: &[String]) -> bool {
    recovered
        .first()
        .is_some_and(|head| queued.first() == Some(head))
}

/// How [`send_leftovers_first`] ended.
#[derive(Debug, PartialEq, Eq)]
enum LeftoverFlush {
    /// Every leftover that was waiting went out (or was steered into an
    /// earlier one's turn); the caller's own line may follow.
    Done,
    /// The session is over: the user quit during a leftover's turn, the
    /// engine is gone, or a send failed.
    Ended,
}

/// Send the messages left over from the last turn — the ones queued at the
/// moment the user submits — ahead of the line being submitted, oldest
/// first, each as a turn of its own. This is the auto-send the loop used to
/// perform at every turn end, deferred to the next submission so the user
/// can take a message back first (`Up` on an empty prompt).
///
/// Each turn is pumped to its end before the next message is submitted, the
/// way the loop's own block does it: back-to-back ops leave a gap between
/// two turns in which the engine reads as idle. A leftover that a previous
/// leftover's turn already steered in is not sent twice, and whatever is
/// typed while these turns run belongs after the line the user already
/// wrote. Nothing is lost on the way out: a send that fails puts its message
/// back on the queue, and the ones never reached were never taken off it.
async fn send_leftovers_first(
    state: &mut ReplState,
    idle_pump: &unattended::IdlePump,
) -> LeftoverFlush {
    let leftovers = state.queued_messages.clone();
    for text in leftovers {
        let Some(index) = state
            .queued_messages
            .iter()
            .position(|queued| *queued == text)
        else {
            continue;
        };
        state.queued_messages.remove(index);
        idle_pump.hold().await;
        println!(
            "{}",
            "▶ sending a message left over from the last turn".dimmed()
        );
        // A message a `message_submit` hook blocked starts no turn (the
        // hook gate already said so).
        match submit_with_images(state, text.clone(), Vec::new()).await {
            Ok(true) => {}
            Ok(false) => continue,
            Err(err) => {
                println!("{} {err}", "✗".red());
                state.queued_messages.insert(index, text);
                return LeftoverFlush::Ended;
            }
        }
        match pump_to_idle(state, idle_pump).await {
            Ok(render::PumpExit::TurnDone) => {}
            Ok(render::PumpExit::UserQuit | render::PumpExit::EngineGone) => {
                return LeftoverFlush::Ended;
            }
            Err(err) => {
                println!("{} {err}", "✗".red());
                return LeftoverFlush::Ended;
            }
        }
    }
    LeftoverFlush::Done
}

/// The prompt marker. The accent comes from the theme (and `/color`), so the
/// prompt is the one place a line REPL can show a theme at all.
/// `/doctor [json]` — the same setup checks the CLI runs, inside the REPL.
///
/// Reuses `main_root::run_doctor` rather than reimplementing the checks: the
/// doctor's whole value is that there is one of it.
pub(crate) async fn doctor_command(state: &ReplState, arg: &str) {
    if arg.trim().eq_ignore_ascii_case("json") {
        if let Err(err) = crate::main_root::run_doctor_json(
            &state.config,
            &state.workspace,
            state.config_path.as_deref(),
        ) {
            println!("{} doctor --json failed: {err}", "✗".red());
        }
        return;
    }
    crate::main_root::run_doctor(
        &state.config,
        &state.workspace,
        state.config_path.as_deref(),
    )
    .await;
}

/// `/debug [on|off|status]` — verbose diagnostics for this session.
///
/// The flag is the one `logging::set_verbose` already exposed (the retired
/// TUI's verbose toggle); the session transcript is the log a `/debug`
/// investigation reads, so its path is printed with the status.
pub(crate) fn debug_command(state: &ReplState, arg: &str) {
    match arg.trim().to_ascii_lowercase().as_str() {
        "on" => {
            crate::logging::set_verbose(true);
            println!("{}", "verbose diagnostics on (this session)".green());
        }
        "off" => {
            crate::logging::set_verbose(false);
            println!("{}", "verbose diagnostics off".dimmed());
        }
        "" | "status" => {}
        other => {
            println!(
                "{} unknown argument {other:?} — usage: /debug [on|off|status]",
                "✗".red()
            );
            return;
        }
    }
    println!(
        "verbose: {}",
        if crate::logging::is_verbose() {
            "on"
        } else {
            "off"
        }
    );
    match state.current_session_id.as_deref() {
        Some(id) => println!("session log: {id} — /export writes the transcript to a file"),
        None => println!("session log: not started yet"),
    }
    println!(
        "{}",
        "level logging comes from --debug / CODESMITH_LOG, which are startup flags; /doctor checks the setup this session is running with"
            .dimmed()
    );
}

/// The assistant replies that carry text, oldest first, each with its index
/// in `messages`. `/copy N` and `/feedback N` both count from the end of this
/// list: 1 is the most recent reply.
pub(crate) fn assistant_replies(messages: &[crate::models::Message]) -> Vec<(usize, String)> {
    messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message.role == "assistant")
        .filter_map(|(index, message)| {
            let text: String = message
                .content
                .iter()
                .filter_map(|block| match block {
                    crate::models::ContentBlock::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            (!text.trim().is_empty()).then_some((index, text))
        })
        .collect()
}

/// `/copy [N]` — put the Nth-from-last assistant reply on the clipboard.
///
/// Claude Code shows a block picker when the reply has code blocks; the
/// clipboard here takes the whole reply (the picker needs a fullscreen
/// renderer). `w`-to-file, one of its options, has no equivalent — `/export`
/// writes the transcript instead.
pub(crate) async fn copy_command(state: &ReplState, arg: &str) {
    let index: usize = match arg.trim() {
        "" => 1,
        other => match other.parse() {
            Ok(n) if n > 0 => n,
            _ => {
                println!("{} usage: /copy [N]", "✗".red());
                return;
            }
        },
    };
    let replies = assistant_replies(state.api_messages.as_slice());
    let Some((_, text)) = replies.iter().rev().nth(index - 1) else {
        println!(
            "{} no reply #{index} in this session ({} assistant repl(ies) so far)",
            "✗".red(),
            replies.len()
        );
        return;
    };
    // The clipboard helper is a child process the caller waits on: off
    // the runtime, like `copy_draft_text`.
    let payload = text.to_string();
    match tokio::task::spawn_blocking(move || crate::clipboard::copy_text(&payload)).await {
        Ok(Ok(())) => println!(
            "{}",
            format!("copied answer #{index} ({} chars)", text.chars().count()).dimmed()
        ),
        Ok(Err(err)) => println!("{} {err}", "✗".red()),
        Err(err) => println!("{} clipboard worker failed: {err}", "✗".red()),
    }
}

/// `/theme [name|list]` — the accent the prompt and status dot use.
pub(crate) fn theme_command(state: &mut ReplState, arg: &str, persist: bool) {
    let value = arg.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("list") {
        println!("theme: {}", state.settings.theme);
        println!("  {}", theme::THEME_NAMES.join(" · "));
        println!(
            "{}",
            "a theme picks the prompt accent; status segments keep their semantic colors".dimmed()
        );
        return;
    }
    if !theme::THEME_NAMES.contains(&value.to_ascii_lowercase().as_str()) {
        println!(
            "{} unknown theme {value:?} — one of: {}",
            "✗".red(),
            theme::THEME_NAMES.join("|")
        );
        return;
    }
    state.settings.theme = value.to_ascii_lowercase();
    if persist {
        commands::config_cmds::persist_setting_string("theme", value);
    }
    println!(
        "theme = {value}{}",
        if persist { "" } else { " (this session)" }
    );
}

/// `/color [name|default]` — the prompt bar's color alone.
pub(crate) fn color_command(state: &mut ReplState, arg: &str, persist: bool) {
    let value = arg.trim();
    if value.is_empty() {
        println!(
            "prompt color: {}",
            state.settings.prompt_color.as_deref().unwrap_or("(theme)")
        );
        println!("  {}", theme::COLOR_NAMES.join(" · "));
        return;
    }
    if value.eq_ignore_ascii_case("default") {
        state.settings.prompt_color = None;
        if persist {
            commands::config_cmds::persist_setting("prompt_color", None);
        }
        println!("prompt color reset to the theme's accent");
        return;
    }
    if theme::parse_color(value).is_none() {
        println!(
            "{} unknown color {value:?} — one of: {}",
            "✗".red(),
            theme::COLOR_NAMES.join("|")
        );
        return;
    }
    state.settings.prompt_color = Some(value.to_ascii_lowercase());
    if persist {
        commands::config_cmds::persist_setting("prompt_color", Some(value));
    }
    println!(
        "prompt color = {value}{}",
        if persist { "" } else { " (this session)" }
    );
}

/// `/statusline [command|off]` — a shell command whose output joins the
/// status line.
pub(crate) fn statusline_command(state: &mut ReplState, arg: &str) {
    let value = arg.trim();
    if value.is_empty() {
        match state.settings.statusline_command.as_deref() {
            Some(command) => println!("statusline command: {command}"),
            None => println!(
                "{}",
                "no statusline command — /statusline <command> appends its stdout to the status line"
                    .dimmed()
            ),
        }
        return;
    }
    if value.eq_ignore_ascii_case("off") {
        state.settings.statusline_command = None;
        state.statusline_text = None;
        commands::config_cmds::persist_setting("statusline_command", None);
        println!("statusline command cleared");
        return;
    }
    state.settings.statusline_command = Some(value.to_string());
    commands::config_cmds::persist_setting("statusline_command", Some(value));
    println!("statusline command set — its stdout appears on the next status line");
}

/// Refresh the statusline segment when its command is due.
///
/// Runs under `spawn_blocking` with a hard deadline enforced inside
/// [`statusline::run`](crate::interactive::statusline::run) (the child is
/// killed on expiry): a status command that hangs must not hang the prompt
/// or leak the process, and the cached text is what the renderer prints in
/// the meantime.
async fn refresh_statusline(state: &mut ReplState) {
    let Some(command) = state.settings.statusline_command.clone() else {
        state.statusline_text = None;
        return;
    };
    if !crate::interactive::statusline::is_due() {
        return;
    }
    let output = tokio::task::spawn_blocking(move || {
        crate::interactive::statusline::run(&command, STATUSLINE_TIMEOUT)
    })
    .await;
    match output {
        Ok(Ok(text)) => {
            state.statusline_text = Some(text);
        }
        Ok(Err(err)) => {
            state.statusline_text = Some(format!("✗ {err}"));
        }
        Err(join) => {
            state.statusline_text = Some(format!("✗ statusline task failed: {join}"));
        }
    }
}

/// How long a statusline command may run before its output is abandoned.
const STATUSLINE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);

/// The message list `/btw` sends: the session's conversation, then the
/// question as the last user message.
///
/// `api_messages` is the REPL's copy of what the session has exchanged, so
/// the side question sees exactly what the model saw — and because the
/// result is never appended back, the next real turn is unchanged.
pub(crate) fn btw_request_messages(
    state: &ReplState,
    question: &str,
) -> Vec<crate::models::Message> {
    let mut messages = (*state.api_messages).clone();
    messages.push(crate::models::Message {
        role: "user".to_string(),
        content: vec![crate::models::ContentBlock::Text {
            text: format!(
                "Side question (answer from this conversation alone; do not use or request tools; \
                 this exchange will not be part of the conversation): {question}"
            ),
            cache_control: None,
        }],
    });
    messages
}

/// Run one `!command` line: print it, hand it to the model as a user
/// message, and let the turn answer.
///
/// The command runs unsandboxed because the user typed it (the approval
/// surface gates what the model runs); `respond_to_shell_commands = false`
/// makes the run report itself without starting a turn.
/// `Ok(false)` when no turn was started (the command failed, or
/// `respond_to_shell_commands = false`): the caller must not then pump.
async fn run_shell_mode(state: &mut ReplState, command: &str) -> Result<bool> {
    println!("{}", format!("$ {command}").dimmed());
    let (status, output) =
        match super::interactive::shell_mode::run(command, &state.workspace).await {
            Ok(result) => result,
            Err(err) => {
                println!("{} {err}", "✗".red());
                return Ok(false);
            }
        };
    if !output.is_empty() {
        print!("{output}");
        if !output.ends_with('\n') {
            println!();
        }
    }
    println!("{}", format!("— {status}").dimmed());
    if !state.settings.respond_to_shell_commands {
        println!(
            "{}",
            "respond_to_shell_commands = false: the output is in the transcript but no turn was started"
                .dimmed()
        );
        return Ok(false);
    }
    submit_with_images(
        state,
        super::interactive::shell_mode::transcript_message(command, &status, &output),
        Vec::new(),
    )
    .await
}

fn prompt_str(state: &ReplState) -> String {
    // `/theme` validates before storing, but the settings file reaches
    // `accent()` directly; a typo there would otherwise be
    // indistinguishable from `theme = "terminal"`.
    static WARNED_UNKNOWN_THEME: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if !theme::is_known_theme(&state.settings.theme) && WARNED_UNKNOWN_THEME.set(()).is_ok() {
        tracing::warn!(
            "unknown theme {:?} in settings — using the default accent; one of: {}",
            state.settings.theme,
            theme::THEME_NAMES.join("|")
        );
    }
    let accent = theme::accent(
        &state.settings.theme,
        state.settings.prompt_color.as_deref(),
    );
    "❯ ".color(accent.prompt).to_string()
}

/// Carry out one key press. Everything a handler could not do itself lands
/// here: printing, engine traffic, and the settings a switch persists.
async fn apply_action(state: &mut ReplState, action: Action) -> Result<()> {
    match action {
        Action::ToggleDetail => {
            state.tool_detail = !state.tool_detail;
            let label = keymap::active().first_label(keymap::ActionId::ToolsExpand);
            if state.tool_detail {
                println!(
                    "{}",
                    format!("— tool detail expanded ({label} to collapse)").dimmed()
                );
                render::replay_turn_tool_detail(state);
            } else {
                println!(
                    "{}",
                    format!("— tool detail collapsed ({label} to expand)").dimmed()
                );
            }
        }
        Action::ToggleTaskList => {
            state.show_tasks = !state.show_tasks;
            if state.show_tasks {
                print_task_list(state).await;
            } else {
                let label = keymap::active().first_label(keymap::ActionId::TasksToggle);
                println!("{}", format!("— task list hidden ({label})").dimmed());
            }
        }
        Action::Stashed => println!(
            "{}",
            "— draft stashed (Ctrl+S on an empty prompt brings it back)".dimmed()
        ),
        Action::StashHint => println!("{}", "— nothing stashed yet".dimmed()),
        Action::DraftCleared => println!("{}", "— draft cleared (Up recalls it)".dimmed()),
        Action::ExitHint => println!("{}", "— press Ctrl+D again within 800 ms to quit".dimmed()),
        Action::StopAllHint => println!(
            "{}",
            "— press Ctrl+X Ctrl+K again within 3 seconds to stop all background work".dimmed()
        ),
        Action::StopBackground => match state.engine.as_ref() {
            Some(engine) => {
                let _ = engine.send(Op::CancelAllBackgroundTasks).await;
            }
            None => println!("{}", "— no engine attached".dimmed()),
        },
        Action::CycleModel => cycle_model(state).await,
        Action::ToggleThinking => toggle_thinking(state),
        Action::CycleThinking => cycle_thinking_level(state),
        Action::Retry => {
            // Same path as `/retry`: drop the last exchange, re-send it.
            commands::debug_cmds::retry(state).await;
        }
        Action::PasteImage => paste_clipboard_image(state).await,
        Action::Help => {
            println!("{}", "keyboard shortcuts:".bold());
            println!("{}", bindings::help_panel().dimmed());
        }
        // Handled by the caller, which has the prompt to restore.
        Action::EditInEditor | Action::TakeBackQueue => {}
        // Handled by the caller, which owns the editor's mirrors.
        Action::CopyPrompt | Action::CopyLine => {}
    }
    Ok(())
}

/// `Alt+P`: switch between the session's model and the configured default.
///
/// Claude Code opens a model picker here. The line REPL has no picker, and
/// the provider's model list is only knowable by asking the endpoint (which
/// `/models` does) — so this toggles between the two ids the session already
/// knows and points at `/model` when there is nothing to toggle to.
async fn cycle_model(state: &mut ReplState) {
    let current = state.model_selection_for_persistence();
    let default = state
        .config
        .default_text_model
        .clone()
        .filter(|name| !name.trim().is_empty());
    // To the configured default, and back to the selection the cycle left.
    // Nothing remembered it, so the second press only found "one id".
    let configured = match default {
        Some(default) if default != current => {
            state.model_before_cycle = Some(state.model.clone());
            Some(default)
        }
        _ => state
            .model_before_cycle
            .clone()
            .filter(|previous| *previous != current),
    };
    match configured {
        Some(next) => {
            state.set_model_selection(next.clone());
            let applied = match state.engine() {
                Ok(engine) => engine
                    .send(Op::SetModel {
                        model: next.clone(),
                    })
                    .await
                    .is_ok(),
                Err(_) => false,
            };
            if applied {
                // Compaction is model-derived; keep the engine's trigger and
                // window on the new selection rather than the previous one.
                crate::interactive::commands::config_cmds::apply_compaction(state).await;
            }
            let label = keymap::active().first_label(keymap::ActionId::ModelCycle);
            println!(
                "{}",
                format!("model → {next} ({label} toggles · /model picks any id)").dimmed()
            );
        }
        None => println!(
            "{}",
            format!(
                "model {} — only one id configured; /model <id> switches",
                state.model_display_label()
            )
            .dimmed()
        ),
    }
}

/// `Alt+T`: extended thinking on or off. `Off` and `High` are the two
/// behaviourally distinct stops the effort ring is built around; the finer
/// tiers stay on `/effort` and `/config reasoning_effort`.
fn toggle_thinking(state: &mut ReplState) {
    let next = if state.reasoning_effort == ReasoningEffort::Off {
        ReasoningEffort::High
    } else {
        ReasoningEffort::Off
    };
    state.reasoning_effort = next;
    state.update_model_compaction_budget();
    let label = keymap::active().first_label(keymap::ActionId::ThinkingToggle);
    println!(
        "{}",
        format!(
            "extended thinking {} ({label}; the cycle key walks the ring)",
            next.short_label()
        )
        .dimmed()
    );
}

/// `Alt+Shift+T`: walk the whole reasoning-effort ring — the toggle's two
/// stops plus `max`, the session-only tier (`ReasoningEffort::cycle_next`).
fn cycle_thinking_level(state: &mut ReplState) {
    let next = state.reasoning_effort.cycle_next();
    state.reasoning_effort = next;
    state.update_model_compaction_budget();
    let label = keymap::active().first_label(keymap::ActionId::ThinkingCycle);
    println!(
        "{}",
        format!("thinking level {} ({label})", next.short_label()).dimmed()
    );
}

/// The copy pair's shared body: clipboard tools are external processes, so
/// the write runs under `spawn_blocking`.
async fn copy_draft_text(text: String) {
    if text.trim().is_empty() {
        println!("{}", "— nothing to copy".dimmed());
        return;
    }
    let chars = text.chars().count();
    match tokio::task::spawn_blocking(move || crate::clipboard::copy_text(&text)).await {
        Ok(Ok(())) => println!("{}", format!("— copied {chars} char(s)").dimmed()),
        Ok(Err(err)) => println!("{} {err}", "✗".red()),
        Err(err) => println!("{} clipboard worker failed: {err}", "✗".red()),
    }
}

/// `Ctrl+V`: pull an image off the clipboard, land it in the stable
/// pasted-images directory, and queue it exactly as `/attach` would. The
/// clipboard tool and the file write are blocking, so they run under
/// `spawn_blocking`; the metadata precheck is inline, as in `/attach`.
async fn paste_clipboard_image(state: &mut ReplState) {
    let workspace = state.workspace.clone();
    let pasted = tokio::task::spawn_blocking(move || -> Result<std::path::PathBuf, String> {
        let png = crate::clipboard::read_image_png()?;
        let dir = crate::media::clipboard_images_dir(&workspace);
        std::fs::create_dir_all(&dir).map_err(|err| format!("create {}: {err}", dir.display()))?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or(0);
        let path = dir.join(format!("paste-{stamp}.png"));
        std::fs::write(&path, &png).map_err(|err| format!("write {}: {err}", path.display()))?;
        Ok(path)
    })
    .await;
    let path = match pasted {
        Ok(Ok(path)) => path,
        Ok(Err(err)) => {
            println!("{} {err}", "✗".red());
            return;
        }
        Err(err) => {
            println!("{} clipboard worker failed: {err}", "✗".red());
            return;
        }
    };
    use codesmith_agent_runtime::attachments::{AttachmentStore, MAX_ATTACHMENTS_PER_MESSAGE};
    use codesmith_session::store::ContextReferenceSource;
    let next_message = state.api_messages.len();
    // The same per-message cap `/attach` applies: the paste skipped it and
    // queued a ninth image, reporting "9/8 queued".
    match AttachmentStore::check_message_count(state.pending_attachments.len() + 1)
        .and_then(|()| AttachmentStore::precheck(&path))
    {
        Ok((_, bytes)) => {
            state.pending_attachments.push(path.clone());
            println!(
                "{}",
                format!(
                    "pasted image attached: {} ({bytes} bytes; {}/{} queued)",
                    path.display(),
                    state.pending_attachments.len(),
                    MAX_ATTACHMENTS_PER_MESSAGE
                )
                .dimmed()
            );
        }
        Err(err) => {
            println!("{} pasted image refused: {err}", "✗".red());
            state
                .context_references
                .push(crate::media::rejected_reference(
                    &path,
                    ContextReferenceSource::Attachment,
                    next_message,
                    &err.to_string(),
                ));
        }
    }
}

/// The `Ctrl+T` panel: the model's own checklist, which otherwise only
/// surfaces as collapsed tool lines.
async fn print_task_list(state: &ReplState) {
    let snapshot = state.todos.lock().await.snapshot();
    if snapshot.items.is_empty() {
        println!(
            "{}",
            "— no tasks yet; the model fills this with its checklist tools".dimmed()
        );
        return;
    }
    println!(
        "{}",
        format!(
            "tasks · {} item(s) · {}% done — Ctrl+T hides",
            snapshot.items.len(),
            snapshot.completion_pct
        )
        .bold()
    );
    for item in &snapshot.items {
        let marker = match item.status {
            codesmith_agent_runtime::tool_state::todo::TodoStatus::Completed => "✓".green(),
            codesmith_agent_runtime::tool_state::todo::TodoStatus::InProgress => "▸".cyan(),
            codesmith_agent_runtime::tool_state::todo::TodoStatus::Pending => "·".dimmed(),
        };
        println!("  {marker} {}", item.content);
    }
}

/// `Ctrl+G` / `Ctrl+X Ctrl+E`: hand the draft to `$VISUAL`/`$EDITOR`.
///
/// The editor runs with the terminal restored: rustyline is between prompts
/// here, so nothing is holding raw mode. A missing editor binary is a
/// printed notice, not a lost draft — the caller puts the original text
/// back.
async fn open_in_editor(draft: &str) -> Result<String> {
    // The editor round-trip is minutes of blocking time (plus fs IO
    // around it) — it must not sit on the async runtime worker.
    let draft = draft.to_string();
    tokio::task::spawn_blocking(move || open_in_editor_blocking(&draft))
        .await
        .context("editor task failed")?
}

fn open_in_editor_blocking(draft: &str) -> Result<String> {
    use std::io::Write as _;

    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| {
            if cfg!(windows) {
                "notepad".to_string()
            } else {
                "vi".to_string()
            }
        });
    let mut file = tempfile::Builder::new()
        .prefix("codesmith-prompt-")
        .suffix(".md")
        .tempfile()
        .context("creating the editor buffer")?;
    file.write_all(draft.as_bytes())
        .context("writing the editor buffer")?;
    file.flush().context("flushing the editor buffer")?;
    let path = file.path().to_path_buf();

    // $VISUAL/$EDITOR commonly carries arguments ("code --wait", "vim -f");
    // `Command::new` with the whole string tries to exec a binary
    // literally named "code --wait" and fails to spawn.
    let mut editor_words = editor.split_whitespace();
    let program = editor_words.next().unwrap_or("vi");
    let status = std::process::Command::new(program)
        .args(editor_words)
        .arg(&path)
        .status()
        .with_context(|| format!("running {editor}"))
        .map_err(|err| anyhow::anyhow!("{err} (set $VISUAL or $EDITOR)"))?;
    if !status.success() {
        println!(
            "{}",
            format!("— {editor} exited with {status}; draft unchanged").yellow()
        );
        return Ok(draft.to_string());
    }
    let edited = std::fs::read_to_string(&path).context("reading the editor buffer back")?;
    println!("{}", format!("— returned from {editor}").dimmed());
    Ok(edited)
}

fn print_banner(state: &ReplState) {
    println!(
        "{} {} — {} · {} mode · preset {}",
        "CodeSmith".bold(),
        env!("CODESMITH_BUILD_VERSION").dimmed(),
        state.model_display_label(),
        state.mode.label(),
        state.active_preset.as_deref().unwrap_or("(none)"),
    );
    println!(
        "{}",
        format!(
            "workspace {} · /help lists commands (Tab completes, Shift+Tab cycles the mode) · ? shows the keyboard shortcuts · Ctrl+C cancels a turn",
            state.workspace.display()
        )
        .dimmed()
    );
}

/// The REPL's editor: rustyline with the slash-command helper attached.
/// rustyline runs completion only when a helper is present, which is why
/// typing `/` and pressing Tab used to do nothing at all.
type ReplEditor = rustyline::Editor<ReplHelper, rustyline::history::DefaultHistory>;

/// Every prompt-time binding, as `(key sequence, action)`. The decision
/// table itself lives in [`bindings::decide`]; the key map is generated
/// from [`keymap::active`] (the compiled-in defaults overlaid with the
/// user's `keybindings.toml`), plus the fixed keys that are deliberately
/// not rebindable.
///
/// Registering `Shift+Tab` also takes BackTab away from rustyline's default
/// `Cmd::CompleteBackward`: custom bindings are looked up before the default
/// keymap, so completion loses only its reverse candidate walk (`Tab` still
/// completes forward and lists the candidates).
fn key_bindings() -> Vec<(rustyline::Event, Bind)> {
    use rustyline::{Event, KeyCode, KeyEvent, Modifiers};

    fn one(code: KeyCode, modifiers: Modifiers) -> Event {
        Event::KeySeq(vec![KeyEvent(code, modifiers)])
    }

    // The keymap's prompt registrations, longest sequence first so a
    // two-key chord wins its one-key prefix; turn-only actions have no
    // prompt `Bind` and generate no row here.
    let mut table = keymap::active()
        .prompt_events()
        .iter()
        .filter_map(|(event, action)| Bind::from_action(*action).map(|bind| (event.clone(), bind)))
        .collect::<Vec<_>>();
    // Fixed keys: multi-press behaviours and typing guards that the remap
    // table deliberately does not own.
    table.extend([
        (one(KeyCode::Esc, Modifiers::NONE), Bind::Esc),
        (one(KeyCode::Char('d'), Modifiers::CTRL), Bind::CtrlD),
        (one(KeyCode::Char('?'), Modifiers::NONE), Bind::Question),
    ]);
    table
}

fn build_editor(
    state: &ReplState,
    bindings: SharedBindings,
) -> Result<(ReplEditor, Option<std::path::PathBuf>)> {
    // List mode, not in-place cycling: one Tab completes to the longest
    // common prefix, a second Tab prints every match in columns. The prompt
    // limit is raised past the registry size (77 names today) so a growing
    // command set never turns Tab into a "display all N?" question.
    let mut builder = rustyline::Config::builder()
        .completion_type(rustyline::CompletionType::List)
        .completion_prompt_limit(200)
        // `editor_mode = "vim"` in settings.toml (or `/config editor_mode`)
        // selects rustyline's vi keymap — motions, operators, text objects.
        .edit_mode(
            if state.settings.composer_vim_mode.eq_ignore_ascii_case("vim") {
                rustyline::EditMode::Vi
            } else {
                rustyline::EditMode::Emacs
            },
        )
        // The setting existed (documented as the input-history cap) but was
        // never read: rustyline's default of 100 silently won. Zero would
        // disable history outright, so the floor is one entry.
        .bracketed_paste(state.settings.bracketed_paste);
    if let Ok(with_history) = builder
        .clone()
        .max_history_size(state.settings.max_input_history.max(1))
    {
        builder = with_history;
    }
    let config = builder.build();
    let mut editor = ReplEditor::with_config(config)?;
    for (key, bind) in key_bindings() {
        let _ = editor.bind_sequence(
            key,
            rustyline::EventHandler::Conditional(Box::new(KeyHandler::new(bind, bindings.clone()))),
        );
    }
    // `@path` completion walks the workspace at most once per
    // `path_index::TTL`, bounded by the two mention settings (which were
    // written but never read until this wiring).
    let paths = path_index::PathIndex::new(
        state.workspace.clone(),
        state.settings.mention_walk_depth,
        state.settings.mention_menu_limit,
    );
    editor.set_helper(Some(ReplHelper::new(
        commands::user_cmd_store::user_command_names(Some(&state.workspace)),
        state.disabled_commands.clone(),
        state.extension_runner.clone(),
        paths,
        bindings,
        Some(state.todos.clone()),
    )));
    let history = history_path(&state.workspace);
    if let Some(history) = history.as_ref() {
        if let Some(parent) = history.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        load_history_with_fallback(&mut editor, history, &state.workspace);
    }
    Ok((editor, history))
}

/// Read `workspace`'s input history: the file at its current location first
/// and, while that yields no entry, every older layout, newest first.
///
/// Storage location moved once (founder decision 2026-11-29, P33-7). The
/// per-workspace file used to be `$HOME/history/<key>`: it ignored
/// `$CODESMITH_HOME`, and an unrelated `~/history` a user happened to keep
/// was loaded as prompt history. It now lives under
/// [`codesmith_config::codesmith_home`] — `~/.codesmith/history/<key>` — and
/// every write goes there. The old files are **read, never moved or
/// deleted**: the first save after a new line is submitted writes the whole
/// history, the recovered entries included, into the new location, so a
/// copy step would only add a second thing to fail. rustyline skips a save
/// with no new entry, so until a line is typed nothing is written and the
/// next start reads the old file again — it stays the recoverable copy the
/// whole time. Known limitations: a history that an older build keeps
/// growing in the old location is read only while the new file has no
/// entry, and is never merged into one that does.
fn load_history_with_fallback(
    editor: &mut ReplEditor,
    history: &std::path::Path,
    workspace: &std::path::Path,
) {
    let _ = editor.load_history(history);
    if !editor.history().is_empty() {
        return;
    }
    for older in legacy_history_paths(workspace) {
        if editor.load_history(&older).is_ok() {
            break;
        }
    }
}

/// Per-workspace history file. Claude Code keeps input history per working
/// directory; a single shared file mixed unrelated projects' prompts into
/// every session's Up-arrow recall. Rooted at `codesmith_home()`, so
/// `$CODESMITH_HOME` moves it like every other piece of CodeSmith state.
fn history_path(workspace: &std::path::Path) -> Option<std::path::PathBuf> {
    let home = codesmith_config::codesmith_home().ok()?;
    Some(
        home.join("history")
            .join(format!("{:016x}", workspace_key(workspace))),
    )
}

/// Stable-by-construction key for [`history_path`]: FNV-1a over the path
/// bytes. std reserves the right to change `DefaultHasher`'s algorithm
/// between releases, which would silently orphan every workspace's history
/// file; FNV-1a cannot drift with the toolchain.
fn workspace_key(workspace: &std::path::Path) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut key = FNV_OFFSET_BASIS;
    for byte in workspace.to_string_lossy().as_bytes() {
        key ^= u64::from(*byte);
        key = key.wrapping_mul(FNV_PRIME);
    }
    key
}

/// Every older layout, newest first, all of them read-only and all under
/// `$HOME/history/` (see [`load_history_with_fallback`]): the per-workspace
/// file at its pre-move location, then the pre-FNV key, then the single
/// shared file from before per-workspace history.
fn legacy_history_paths(workspace: &std::path::Path) -> Vec<std::path::PathBuf> {
    [
        pre_move_history_path(workspace),
        stale_hash_history_path(workspace),
        legacy_history_path(),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// `$HOME/history/<key>` — where builds before the move wrote the
/// per-workspace file, `$CODESMITH_HOME` notwithstanding.
fn pre_move_history_path(workspace: &std::path::Path) -> Option<std::path::PathBuf> {
    let home = crate::config::effective_home_dir()?;
    Some(
        home.join("history")
            .join(format!("{:016x}", workspace_key(workspace))),
    )
}

/// The pre-FNV key (std `DefaultHasher`), kept only to read a history file
/// written by an older build once, so recall survives the key change.
fn stale_hash_history_path(workspace: &std::path::Path) -> Option<std::path::PathBuf> {
    let home = crate::config::effective_home_dir()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&workspace.to_string_lossy().as_ref(), &mut hasher);
    let key = std::hash::Hasher::finish(&hasher);
    Some(home.join("history").join(format!("{key:016x}")))
}

/// The pre-per-project history file, read once when a workspace has none.
fn legacy_history_path() -> Option<std::path::PathBuf> {
    crate::config::effective_home_dir().map(|home| home.join("history"))
}

fn save_history(editor: &mut ReplEditor, history: Option<&std::path::Path>) -> Result<()> {
    if let Some(history) = history {
        editor
            .save_history(history)
            .context("failed to save REPL history")?;
    }
    Ok(())
}

/// Split `@path` image attachments out of the input line. Non-image
/// tokens and non-existent paths stay in the message text — a non-image
/// `@path` mention is working-set vocabulary, not an attachment; any file
/// type attaches explicitly via `/attach`. Relative paths
/// resolve against the session workspace (the REPL can be started with a
/// workspace other than the process CWD); the resolved path is what gets
/// attached.
fn extract_attachments(input: &str, workspace: &std::path::Path) -> (String, Vec<String>) {
    let mut image_paths = Vec::new();
    // The text is kept verbatim: line breaks, indentation and runs of spaces
    // are the user's (a pasted function, a diff, a shell continuation), and
    // only the attached `@image` tokens are removed. Rebuilding the message
    // from whitespace-split words flattened every multi-line prompt to one
    // line before the model saw it.
    let mut text = String::with_capacity(input.len());
    for token in input.split_inclusive(char::is_whitespace) {
        let word = token.trim_end();
        if let Some(path) = word.strip_prefix('@') {
            let resolved = if std::path::Path::new(path).is_absolute() {
                std::path::PathBuf::from(path)
            } else {
                workspace.join(path)
            };
            let matches_image = path
                .rsplit('.')
                .next()
                .map(|ext| IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
                .unwrap_or(false);
            if matches_image && resolved.is_file() {
                image_paths.push(resolved.display().to_string());
                continue;
            }
        }
        text.push_str(token);
    }
    (text, image_paths)
}

/// Append one `#`-prefixed line to the session's memory file (KoD
/// entrypoint or flat memory file) and confirm — the input is consumed,
/// no turn starts.
async fn append_memory_entry(state: &ReplState, entry: &str) {
    let path = commands::misc_cmds::memory_file(state);
    let target = path.clone();
    let entry = entry.to_string();
    let result = tokio::task::spawn_blocking(move || {
        codesmith_agent_runtime::memory::append_entry(&target, &entry)
    })
    .await;
    match result {
        Ok(Ok(())) => println!("{}", format!("✎ remembered → {}", path.display()).dimmed()),
        Ok(Err(err)) => println!("{} {err}", "✗".red()),
        Err(err) => println!("{} memory worker failed: {err}", "✗".red()),
    }
}

/// The message the REPL submits itself when an approved plan hands off into
/// implementation — through the normal `submit` path, so it lands in the
/// session record like any typed line (model-visible means logged) and the
/// new turn is dispatched with the restored, writable toolset.
const PLAN_IMPLEMENTATION_KICKOFF: &str = "Plan approved by the user — implement it now.";

/// Submit a plain user message (auto-model routing resolved per request).
/// `Ok(false)` when nothing was sent — a `message_submit` hook blocked the
/// message — so a caller that already changed local state can undo that.
pub(crate) async fn submit(state: &mut ReplState, content: String) -> Result<bool> {
    submit_with_images(state, content, Vec::new()).await
}

/// `Ok(false)` when nothing was sent (a `message_submit` hook blocked the
/// message): the caller must not then pump for a turn.
async fn submit_with_images(
    state: &mut ReplState,
    mut content: String,
    images: Vec<crate::media::PendingAttachment>,
) -> Result<bool> {
    // message_submit hooks transform or block the submitted text before it
    // reaches routing, session history, or the model — the transformed text
    // is what the model sees. Runs on `spawn_blocking`: the executor spawns
    // hook processes and waits on them (up to their timeout).
    if state.hooks.has_hooks_for_event(HookEvent::MessageSubmit) {
        let executor = state.hooks.clone();
        let context = state.hook_context();
        let original = content.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            executor.execute_message_submit_transform(&context, &original)
        })
        .await;
        match outcome {
            Ok(MessageSubmitOutcome::Blocked { reason }) => {
                println!("{} submission blocked: {reason}", "✗".red());
                return Ok(false);
            }
            Ok(outcome) => {
                if let MessageSubmitOutcome::Replaced { text, .. } = &outcome {
                    content = text.clone();
                }
                if let Some(warning) = outcome.warning() {
                    println!("{}", warning.dimmed());
                }
            }
            Err(join_err) => {
                println!(
                    "{} message_submit hook worker failed ({join_err}); submitting original text",
                    "✗".red()
                );
            }
        }
    }

    let engine = state.engine()?.clone();

    // TODO-50: admit this message's attachments into the content-addressed
    // store (after the hook gate, so a blocked submission records nothing).
    // The engine receives store paths for wire images; text and binary
    // attachments fold into the outgoing message content (inline text, or a
    // durable path reference) so they ride — and are logged with — the user
    // message. The session record gets one reference per attachment,
    // admitted or refused, under the index this message will take.
    let intake = crate::media::ingest_for_message(images, state.api_messages.len()).await;
    for line in &intake.rejections {
        println!("{} {line}", "✗".red());
    }
    let image_paths = intake.accepted;
    if !intake.content_appendix.is_empty() {
        content.push_str("\n\n");
        content.push_str(&intake.content_appendix);
    }

    // Auto-model routing per request (mirror of the retired dispatch path
    // / `resolve_cli_auto_route` in exec).
    let (effective_model, effective_reasoning_effort) = if state.auto_model {
        let selection = crate::interactive::commands::auto_route::resolve_auto_route(
            &state.config,
            &content,
            "",
            "auto",
            "auto",
        )
        .await;
        state.last_effective_model = Some(selection.model.clone());
        if let Some(effort) = selection.reasoning_effort {
            state.last_effective_reasoning_effort = Some(effort);
        }
        (
            selection.model,
            selection
                .reasoning_effort
                .map(|effort| effort.as_setting().to_string()),
        )
    } else {
        (
            state.model.clone(),
            Some(state.reasoning_effort.as_setting().to_string()),
        )
    };

    // Record references only after the send lands: a failed send must leave
    // no orphaned references against an index no message ever took — several
    // command callers swallow this error and the session keeps running, so
    // the next successful message would take the same index and the
    // references would be misattributed to it.
    let op = Op::SendMessage {
        content,
        image_paths,
        mode: state.mode,
        model: effective_model,
        goal_objective: state.hunt.quarry.clone(),
        allowed_tools: state.active_allowed_tools.clone(),
        blocked_tools: state.active_blocked_tools.clone().unwrap_or_default(),
        reasoning_effort: effective_reasoning_effort,
        reasoning_effort_auto: state.auto_model,
        auto_model: state.auto_model,
        allow_shell: state.allow_shell,
        trust_mode: state.trust_mode,
        auto_approve: state.approval_mode == codesmith_agent_runtime::mode::ApprovalMode::Auto,
        translation_enabled: state.translation_enabled,
        show_thinking: state.show_thinking,
        is_simple: state.is_simple,
        approval_mode: state.approval_mode,
    };
    // Live session parameters for injected input (the trigger poller's
    // delivery template): a clone with the content cleared, refreshed on
    // every submit so a mid-session /model or /mode change is picked up.
    {
        let mut template = op.clone();
        // Injected turns (the trigger poller) are text-only: clearing the
        // content AND the attachments keeps a later card from re-sending the
        // last human message's images into an unrelated turn.
        if let Op::SendMessage {
            content,
            image_paths,
            ..
        } = &mut template
        {
            content.clear();
            image_paths.clear();
        }
        *state
            .last_turn_template
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(template);
    }
    let send_result = engine.send(op).await;
    if send_result.is_ok() {
        state.context_references.extend(intake.references);
    }
    send_result
        .context("failed to send message to engine")
        .map(|()| true)
}

/// Whether the REPL's turn pump is parked in its event `select!` — the
/// one window in which it holds a live SIGINT stream and acts on Ctrl+C
/// itself (cancel the turn; a second press quits). The process-wide signal
/// cleanup task consults it: every SIGINT listener is notified at once, so
/// exiting on Ctrl+C while this is set would end the session on the first
/// press.
static TURN_PUMP_HOLDS_SIGINT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// See [`TURN_PUMP_HOLDS_SIGINT`].
pub(crate) fn turn_pump_holds_sigint() -> bool {
    TURN_PUMP_HOLDS_SIGINT.load(std::sync::atomic::Ordering::SeqCst)
}

/// Arms [`turn_pump_holds_sigint`] for as long as it lives. The pump creates
/// one per `select!`, so a cancelled pump, an early `continue` and a
/// returned arm all hand Ctrl+C back on the way out.
pub(crate) struct SigintHandoff;

impl SigintHandoff {
    pub(crate) fn arm() -> Self {
        TURN_PUMP_HOLDS_SIGINT.store(true, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

impl Drop for SigintHandoff {
    fn drop(&mut self) {
        TURN_PUMP_HOLDS_SIGINT.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;

    fn test_repl_state() -> ReplState {
        let options = crate::app_state::InteractiveOptions {
            load_project_presets: false,
            model: "test-model".to_string(),
            workspace: std::env::temp_dir(),
            config_path: None,
            config_profile: None,
            allow_shell: false,
            max_subagents: 2,
            skills_dir: std::env::temp_dir(),
            memory_path: std::env::temp_dir().join("memory.md"),
            mcp_config_path: std::env::temp_dir().join("mcp.json"),
            use_memory: false,
            start_in_agent_mode: true,
            yolo: false,
            resume_session_id: None,
            initial_input: None,
        };
        ReplState::new(options, &crate::config::Config::default())
    }

    /// Found in the review: `Alt+P` is a two-way toggle in its docs, but
    /// nothing remembered the selection the cycle left, so the second press
    /// only found "one id configured".
    #[tokio::test]
    async fn alt_p_returns_to_the_model_the_cycle_left() {
        let mut state = test_repl_state();
        state.config.default_text_model = Some("a".to_string());
        state.set_model_selection("b".to_string());
        cycle_model(&mut state).await;
        assert_eq!(state.model, "a");
        cycle_model(&mut state).await;
        assert_eq!(state.model, "b", "the second press comes back");
    }

    /// Found in the review: `run_repl` pumped for a turn after paths that
    /// started none — every `!cmd` under `respond_to_shell_commands = false`
    /// left the REPL in `Working · 0s` until Ctrl+C twice ended the session.
    #[tokio::test]
    async fn a_shell_command_that_starts_no_turn_says_so() {
        let mut state = test_repl_state();
        state.settings.respond_to_shell_commands = false;
        let dispatched = run_shell_mode(&mut state, "true")
            .await
            .expect("the command runs");
        assert!(!dispatched, "no turn was started, so nothing is pumped");
    }

    /// Found in the review: every multi-line prompt was rebuilt from
    /// whitespace-split words, so line breaks, indentation and runs of spaces
    /// reached the model as single spaces.
    #[test]
    fn extract_attachments_keeps_the_text_verbatim() {
        let workspace = std::env::temp_dir();
        let (text, images) = extract_attachments("a\n  b   c\td", &workspace);
        assert_eq!(text, "a\n  b   c\td");
        assert!(images.is_empty());
        let dir = tempfile::tempdir().expect("tempdir");
        let png = dir.path().join("shot.png");
        std::fs::write(&png, b"\x89PNG\r\n").expect("png");
        let (text, images) = extract_attachments("see this:\n    @shot.png", dir.path());
        assert_eq!(text, "see this:\n    ");
        assert_eq!(images, vec![png.display().to_string()]);
    }

    /// Redirect HOME, CODESMITH_HOME, and CODESMITH_CONFIG_PATH (settings
    /// persistence resolves through it) into a scratch dir, holding the
    /// process-wide env lock for the whole test — `/statusline` persists
    /// unconditionally, so without this the test would rewrite the
    /// developer's real settings file.
    struct ScratchEnv {
        // Declared before the lock so they drop before it: the restores
        // must run while this test still holds the env lock.
        _home_guard: codesmith_agent_runtime::test_support::EnvVarGuard,
        _smith_home_guard: codesmith_agent_runtime::test_support::EnvVarGuard,
        _config_guard: codesmith_agent_runtime::test_support::EnvVarGuard,
        _lock: std::sync::MutexGuard<'static, ()>,
        _home: tempfile::TempDir,
    }

    fn scratch_env() -> ScratchEnv {
        let lock = codesmith_agent_runtime::test_support::lock_test_env();
        let home = tempfile::tempdir().expect("tempdir");
        let codesmith_home = home.path().join(".codesmith");
        std::fs::create_dir_all(&codesmith_home).expect("create codesmith home");
        let home_guard =
            codesmith_agent_runtime::test_support::EnvVarGuard::set("HOME", home.path());
        let smith_home_guard = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_HOME",
            &codesmith_home,
        );
        let config_guard = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_CONFIG_PATH",
            codesmith_home.join("config.toml"),
        );
        ScratchEnv {
            _home: home,
            _lock: lock,
            _home_guard: home_guard,
            _smith_home_guard: smith_home_guard,
            _config_guard: config_guard,
        }
    }

    /// `$CODESMITH_HOME` somewhere other than `$HOME/.codesmith`, so a test
    /// can tell which of the two roots the history code used. Returns the
    /// guard (bind it after the scratch env so it drops first), the new root
    /// and a workspace path.
    fn separate_codesmith_home(
        env: &ScratchEnv,
    ) -> (
        codesmith_agent_runtime::test_support::EnvVarGuard,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let smith = env._home.path().join("smith-state");
        let workspace = env._home.path().join("ws");
        (
            codesmith_agent_runtime::test_support::EnvVarGuard::set("CODESMITH_HOME", &smith),
            smith,
            workspace,
        )
    }

    fn history_lines(editor: &ReplEditor) -> Vec<String> {
        editor.history().iter().cloned().collect()
    }

    /// Found in the review: the history file lived at `$HOME/history/<key>`,
    /// so `$CODESMITH_HOME` was ignored. Writes now land under
    /// `<CODESMITH_HOME>/history/` and never create `~/history`.
    #[test]
    fn history_writes_land_under_codesmith_home_and_never_under_home() {
        let env = scratch_env();
        let (_smith_guard, smith, workspace) = separate_codesmith_home(&env);
        let path = history_path(&workspace).expect("a history path");
        assert_eq!(
            path,
            smith
                .join("history")
                .join(format!("{:016x}", workspace_key(&workspace)))
        );
        std::fs::create_dir_all(path.parent().unwrap()).expect("mkdir");
        let mut editor = ReplEditor::new().expect("editor");
        editor
            .add_history_entry("first prompt")
            .expect("history is attached");
        save_history(&mut editor, history_path(&workspace).as_deref()).expect("save");
        let saved = std::fs::read_to_string(&path).expect("reread");
        assert!(
            saved.contains("first prompt"),
            "the entry landed in the new location: {saved:?}"
        );
        let under_home = std::fs::read_dir(env._home.path())
            .expect("list home")
            .map(|entry| entry.expect("entry").file_name())
            .collect::<Vec<_>>();
        assert!(
            !under_home.iter().any(|name| name == "history"),
            "nothing is written under $HOME: {under_home:?}"
        );
    }

    /// With nothing at the new location, the older `$HOME/history` layouts
    /// are read — all three, newest first — and only read: the first save
    /// lands in the new location and leaves the old file as it was.
    #[test]
    fn history_reads_older_home_layouts_only_while_the_new_location_is_empty() {
        let env = scratch_env();
        let (_smith_guard, _smith, workspace) = separate_codesmith_home(&env);
        let home_history = env._home.path().join("history");
        let current = history_path(&workspace).expect("a history path");
        std::fs::create_dir_all(current.parent().unwrap()).expect("mkdir");
        let older = legacy_history_paths(&workspace);
        assert_eq!(
            older[0],
            home_history.join(format!("{:016x}", workspace_key(&workspace))),
            "the pre-move per-workspace file comes first"
        );
        assert_eq!(
            older[2], home_history,
            "the pre-per-project shared file last"
        );
        assert!(
            older.iter().all(|path| path.starts_with(&home_history)),
            "every older layout is under $HOME/history: {older:?}"
        );
        // Seed oldest first: `$HOME/history` is a file in the oldest layout
        // and a directory in the other two, so one cannot follow the other.
        for path in older.iter().rev() {
            std::fs::create_dir_all(path.parent().unwrap()).expect("mkdir");
            std::fs::write(path, "from an older layout\n").expect("seed");
            let mut editor = ReplEditor::new().expect("editor");
            load_history_with_fallback(&mut editor, &current, &workspace);
            assert_eq!(
                history_lines(&editor),
                ["from an older layout"],
                "read from {}",
                path.display()
            );
            std::fs::remove_file(path).expect("unseed");
            if path.parent() != Some(env._home.path()) {
                std::fs::remove_dir(path.parent().unwrap()).expect("rmdir");
            }
        }

        let pre_move = older[0].clone();
        std::fs::create_dir_all(pre_move.parent().unwrap()).expect("mkdir");
        std::fs::write(&pre_move, "older prompt\n").expect("seed");
        let mut editor = ReplEditor::new().expect("editor");
        load_history_with_fallback(&mut editor, &current, &workspace);
        assert_eq!(history_lines(&editor), ["older prompt"]);
        // Nothing new to save: rustyline skips the write and the old file
        // stays the only copy.
        save_history(&mut editor, Some(&current)).expect("save");
        assert!(!current.exists(), "a save with no new entry writes nothing");
        // The first new line is when the recovered entries reach the new
        // location — the whole history is written, old lines included.
        editor
            .add_history_entry("typed now")
            .expect("history is attached");
        save_history(&mut editor, Some(&current)).expect("save");
        let saved = std::fs::read_to_string(&current).expect("reread");
        assert!(
            saved.contains("older prompt") && saved.contains("typed now"),
            "the whole history lands in the new location: {saved:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&pre_move).expect("reread"),
            "older prompt\n",
            "the old file is neither moved nor deleted"
        );
    }

    /// A history already at the new location is the history: nothing from
    /// `~/history` is merged into it.
    #[test]
    fn history_at_the_new_location_is_not_merged_with_older_files() {
        let env = scratch_env();
        let (_smith_guard, _smith, workspace) = separate_codesmith_home(&env);
        let current = history_path(&workspace).expect("a history path");
        std::fs::create_dir_all(current.parent().unwrap()).expect("mkdir");
        std::fs::write(&current, "current prompt\n").expect("seed");
        let pre_move = legacy_history_paths(&workspace).remove(0);
        std::fs::create_dir_all(pre_move.parent().unwrap()).expect("mkdir");
        std::fs::write(&pre_move, "older prompt\n").expect("seed");
        let mut editor = ReplEditor::new().expect("editor");
        load_history_with_fallback(&mut editor, &current, &workspace);
        assert_eq!(history_lines(&editor), ["current prompt"]);
    }

    // === the queue at the prompt ==========================================

    use codesmith_agent_runtime::events::{Event, TurnOutcomeStatus};

    fn turn_complete() -> Event {
        Event::TurnComplete {
            usage: Default::default(),
            status: TurnOutcomeStatus::Completed,
            error: None,
            tool_catalog: None,
            base_url: None,
            reported_model: None,
            failed_attempts: Vec::new(),
        }
    }

    /// The `SendMessage` contents the mock engine received, in order.
    fn sent_messages(mock: &mut crate::core::engine::MockEngineHandle) -> Vec<String> {
        let mut sent = Vec::new();
        while let Ok(op) = mock.rx_op.try_recv() {
            if let Op::SendMessage { content, .. } = op {
                sent.push(content);
            }
        }
        sent
    }

    /// A REPL state on a mock engine whose event channel already holds the
    /// turns the test is going to pump.
    async fn state_on_mock_engine(
        events: Vec<Event>,
    ) -> (
        ReplState,
        crate::core::engine::MockEngineHandle,
        unattended::IdlePump,
    ) {
        let mock = crate::core::engine::mock_engine_handle();
        let mut state = test_repl_state();
        state.engine = Some(mock.handle.clone());
        for event in events {
            mock.tx_event.send(event).await.expect("event channel");
        }
        let idle_pump = unattended::IdlePump::start(&state);
        (state, mock, idle_pump)
    }

    /// A turn's leftovers no longer go out on their own: only what an inbox
    /// journal restored at startup does. The two are told apart by the
    /// queue's head, so a leftover typed during a turn that steered the
    /// recovered messages away is never sent in their place.
    #[test]
    fn leftovers_wait_at_the_prompt_unless_recovered_from_a_journal() {
        let mut recovered = vec!["recovered one", "recovered two"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let mut queued = recovered.clone();
        queued.push("typed during a turn".to_string());
        // Startup: both recovered messages go out, one per pass of the loop.
        for _ in 0..2 {
            assert!(head_is_recovered(&recovered, &queued));
            assert_eq!(queued.remove(0), recovered.remove(0));
        }
        // Back at the prompt, the leftover waits.
        assert!(!head_is_recovered(&recovered, &queued));
        assert_eq!(queued, ["typed during a turn"]);
        // The recovered ones steered into a first turn: only that turn's own
        // leftover is left, and the snapshot's head does not match it.
        let recovered = vec!["recovered one".to_string()];
        let leftover = ["typed during a turn"].map(str::to_string);
        assert!(!head_is_recovered(&recovered, &leftover));
    }

    /// Submitting a new line sends the leftovers first, oldest first, each
    /// as its own turn, and only then the new line.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn leftovers_go_out_oldest_first_ahead_of_the_new_line() {
        let _env = scratch_env();
        let (mut state, mut mock, idle_pump) =
            state_on_mock_engine(vec![turn_complete(), turn_complete(), turn_complete()]).await;
        state.queued_messages = vec!["first".to_string(), "second".to_string()];

        assert_eq!(
            send_leftovers_first(&mut state, &idle_pump).await,
            LeftoverFlush::Done
        );
        assert!(state.queued_messages.is_empty());
        submit(&mut state, "new line".to_string())
            .await
            .expect("send");
        assert_eq!(sent_messages(&mut mock), ["first", "second", "new line"]);
    }

    /// A leftover that an earlier leftover's turn already steered in is not
    /// sent a second time: the first turn's tool call drains the queue into
    /// it, exactly as it would mid-turn.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_leftover_steered_into_an_earlier_turn_is_not_resent() {
        let _env = scratch_env();
        let (mut state, mut mock, idle_pump) = state_on_mock_engine(vec![
            Event::ToolCallComplete {
                id: "t1".to_string(),
                name: "exec_shell".to_string(),
                result: Ok(codesmith_agent::tools::ToolResult::success("ok")),
            },
            turn_complete(),
            turn_complete(),
        ])
        .await;
        state.queued_messages = vec!["first".to_string(), "second".to_string()];

        assert_eq!(
            send_leftovers_first(&mut state, &idle_pump).await,
            LeftoverFlush::Done
        );
        assert!(state.queued_messages.is_empty());
        submit(&mut state, "new line".to_string())
            .await
            .expect("send");
        assert_eq!(sent_messages(&mut mock), ["first", "new line"]);
        let mut steered = Vec::new();
        while let Ok(steer) = mock.rx_steer.try_recv() {
            steered.push(steer.text);
        }
        assert_eq!(steered, ["second"], "steered into the first turn");
    }

    #[test]
    fn theme_command_validates_and_switches() {
        let _env = scratch_env();
        let mut state = test_repl_state();
        theme_command(&mut state, "", false); // list
        theme_command(&mut state, "list", false);
        state.settings.theme = "terminal".to_string();
        theme_command(&mut state, "bubblegum", false); // unknown
        assert_eq!(
            state.settings.theme, "terminal",
            "an unknown theme is rejected"
        );
        theme_command(&mut state, " dark ", false); // known
        assert_eq!(state.settings.theme, "dark");
    }

    #[test]
    fn statusline_command_sets_clears_and_persists() {
        let _env = scratch_env();
        let mut state = test_repl_state();
        statusline_command(&mut state, ""); // show unset
        statusline_command(&mut state, "echo hi");
        assert_eq!(
            state.settings.statusline_command.as_deref(),
            Some("echo hi")
        );
        assert_eq!(
            crate::settings::Settings::load()
                .unwrap()
                .statusline_command
                .as_deref(),
            Some("echo hi"),
            "the command is persisted"
        );
        // The cached output of the command being turned off.
        state.statusline_text = Some("stale output".to_string());
        statusline_command(&mut state, "OFF");
        assert_eq!(state.settings.statusline_command, None);
        assert_eq!(state.statusline_text, None, "off drops the cached output");
        assert!(
            crate::settings::Settings::load()
                .unwrap()
                .statusline_command
                .is_none(),
            "off is persisted"
        );
    }

    #[test]
    fn btw_request_messages_appends_framed_side_question() {
        let state = test_repl_state();
        let messages = btw_request_messages(&state, "what did we decide?");
        assert_eq!(messages.len(), 1, "empty history + the question");
        let text = match &messages[0].content[0] {
            crate::models::ContentBlock::Text { text, .. } => text.clone(),
            _ => panic!("expected text block"),
        };
        assert!(text.contains("Side question"));
        assert!(text.contains("what did we decide?"));
    }

    #[test]
    fn prompt_str_renders_an_accented_prompt() {
        let state = test_repl_state();
        let prompt = prompt_str(&state);
        assert!(prompt.contains("❯"), "prompt glyph present: {prompt:?}");
    }

    #[test]
    fn toggle_and_cycle_thinking_flip_effort() {
        let _env = scratch_env();
        let mut state = test_repl_state();
        // Pinned, so the ring below does not depend on the settings file.
        state.reasoning_effort = ReasoningEffort::Off;
        toggle_thinking(&mut state);
        assert_eq!(state.reasoning_effort, ReasoningEffort::High);
        toggle_thinking(&mut state);
        assert_eq!(state.reasoning_effort, ReasoningEffort::Off);
        cycle_thinking_level(&mut state);
        assert_eq!(state.reasoning_effort, ReasoningEffort::High);
        cycle_thinking_level(&mut state);
        assert_eq!(state.reasoning_effort, ReasoningEffort::Max);
        cycle_thinking_level(&mut state);
        assert_eq!(
            state.reasoning_effort,
            ReasoningEffort::Off,
            "the cycle key walks the whole ring"
        );
    }
}
