//! Slash-command dispatcher for the REPL.
//!
//! The full TUI command surface is being ported here command-by-command
//! against [`ReplState`]; the retired `commands/` tree coupled every
//! handler to the ratatui `App`. Handlers print directly to stdout and
//! mutate state / send engine ops.

pub mod auto_route;
pub mod btw_cmds;
pub mod config_cmds;
pub mod debug_cmds;
pub mod dir_cmds;
pub mod extension_cmds;
pub mod feedback_cmds;
pub mod fewer_prompts_cmds;
pub mod import_cmds;
pub mod insights_cmds;
pub mod loop_cmds;
pub mod misc_cmds;
pub mod mods_cmds;
pub mod network_store;
pub mod permission_cmds;
pub mod pr_cmds;
pub mod project_doc;
pub mod registry;
pub mod rewind_cmds;
pub mod session_cmds;
pub mod share;
pub mod skills_cmds;
pub mod subtask_cmds;
pub mod usage_scan;
pub mod user_cmd_store;

use codesmith_config::presets::PresetCatalog;
use colored::Colorize;

use self::registry::Command;
use super::state::ReplState;
use crate::app_state::AppMode;
use crate::presets;
use codesmith_agent_runtime::ops::{Op, TurnPosture};

/// Dispatch one `/command args…` line. Returns `true` when the REPL
/// should exit.
pub async fn dispatch(state: &mut ReplState, line: &str) -> bool {
    let mut parts = line.split_whitespace();
    let Some(raw) = parts.next() else {
        return false;
    };
    let command = raw.trim_start_matches('/');
    // Args come from the same iterator that found the command word: slicing
    // `line[raw.len()..]` assumed the command word starts at byte 0 and could
    // land mid-character on an untrimmed line.
    let arg_str = parts.collect::<Vec<_>>().join(" ");

    // User-defined commands override built-ins (mirrors the TUI's layer
    // order: user > extension > mods > static table).
    if let Some(handled) = skills_cmds::try_user_command(state, command, &arg_str).await
        && handled
    {
        return false;
    }

    // Extension/mod commands sit between user commands and the built-in
    // table (the layer order above): dispatched against the live runner,
    // so a mod command activated this session works immediately. A name
    // lookup first keeps a run() failure from falling through to the
    // misleading "unknown command" arm.
    if let Some(runner) = state.extension_runner.clone()
        && runner.bound_command_names().iter().any(|n| n == command)
    {
        use codesmith_agent::extension::CommandOutput;
        match runner.try_dispatch_command(command, &arg_str).await {
            Some(CommandOutput::Message(text)) => {
                println!("{text}");
                return false;
            }
            Some(CommandOutput::SendMessage(text)) => {
                // A failed turn submission is a real failure, not silence.
                if let Err(err) = super::submit(state, text).await {
                    println!("{} sending the command's message failed: {err}", "✗".red());
                }
                return false;
            }
            None => {
                println!("{} command /{command} failed — see the log", "✗".red());
                return false;
            }
        }
    }

    // Built-ins resolve through the registry: every name `/help` prints and
    // Tab completes is dispatchable, and a registered name with no arm below
    // is a compile error because this match is exhaustive over `Command`.
    let Some(info) = Command::resolve(command) else {
        println!(
            "{} unknown command /{command} — {}",
            "✗".red(),
            "/help lists what exists".dimmed()
        );
        return false;
    };
    // The builtin layer's disable seam: config (`[commands] disabled`) or
    // a live mod registration (`disable_command`). Reached only after the
    // user/mod layers above, so disabling targets the builtin row alone.
    if builtin_disabled(state, info) {
        println!(
            "{} /{} is disabled — [commands] disabled in config.toml or a mod's disable_command",
            "✗".red(),
            info.name
        );
        return false;
    }
    match info.command {
        Command::Help => {
            print_help(state);
            false
        }
        Command::Exit => true,
        Command::Clear => {
            print!("\x1b[2J\x1b[H");
            // Line-buffered stdout would otherwise hold the escape sequence
            // until some later println! flushes it.
            use std::io::Write as _;
            let _ = std::io::stdout().flush();
            // The screen transcript is gone; so is its replay source.
            state.tool_log.clear();
            false
        }
        Command::Status => {
            print_status(state);
            false
        }
        Command::Expand => {
            cmd_expand(state, &arg_str);
            false
        }
        Command::Model => {
            cmd_model(state, &arg_str).await;
            false
        }
        // /mode, /plan, /agent, /permission and /yolo move the posture through
        // `ReplState::set_mode` / `set_approval_mode`, which state it to the
        // engine themselves (`sync_engine_posture`).
        Command::Mode => {
            cmd_mode(state, &arg_str);
            false
        }
        // Upstream #1247 kept /plan and /agent as compatibility shorthands
        // for /mode; /plan now also carries the general-agent-style `/plan off` exit so
        // plan is a state you leave, not a ring stop you toggle past.
        Command::Plan => {
            cmd_plan(state, &arg_str);
            false
        }
        Command::Agent => {
            cmd_mode(state, info.name);
            false
        }
        Command::Permission => {
            cmd_permission(state, &arg_str);
            false
        }
        Command::Yolo => {
            state.set_mode(AppMode::Yolo);
            println!("{}", "YOLO mode: shell + trust + auto-approve ON".yellow());
            false
        }
        // The commands below set posture fields without going through the
        // setters, so each re-states the posture itself.
        Command::Preset => {
            cmd_preset(state, &arg_str);
            sync_engine_posture(state);
            false
        }
        Command::Provider => {
            cmd_provider(state, &arg_str);
            false
        }
        Command::Sessions => {
            session_cmds::sessions(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            )
            .await;
            false
        }
        Command::Resume => {
            session_cmds::resume(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            )
            .await;
            false
        }
        Command::Save => {
            session_cmds::save(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            );
            false
        }
        Command::Fork => {
            session_cmds::fork(state).await;
            false
        }
        Command::Branch => {
            session_cmds::branch(state, Some(arg_str.as_str())).await;
            false
        }
        Command::Subtask => {
            subtask_cmds::run(state, &arg_str).await;
            false
        }
        Command::Batch => {
            skills_cmds::batch(state, &arg_str).await;
            false
        }
        Command::FewerPermissionPrompts => {
            fewer_prompts_cmds::run(state, &arg_str).await;
            false
        }
        Command::Stop => {
            misc_cmds::stop(state).await;
            false
        }
        Command::SkillDoctor => {
            // Usage counts come from up to SESSION_LIMIT session files, each
            // read and parsed — the same off-runtime scan `/fewer-prompts`
            // runs. Inline, it parked the runtime for the whole scan.
            let usage = tokio::task::spawn_blocking(skills_cmds::scan_skill_usage)
                .await
                .unwrap_or_default();
            skills_cmds::skill_doctor(state, &usage);
            false
        }
        Command::RunSkillGenerator => {
            skills_cmds::bundled(state, "run-skill-generator", &arg_str).await;
            false
        }
        Command::UpdateConfig => {
            skills_cmds::bundled(state, "update-config", &arg_str).await;
            false
        }
        Command::DeepResearch => {
            if arg_str.trim().is_empty() {
                println!(
                    "{}",
                    "usage: /deep-research <question> — searches, cross-checks the sources, and \
                     writes a cited answer"
                        .dimmed()
                );
            } else {
                skills_cmds::bundled(state, "deep-research", &arg_str).await;
            }
            false
        }
        Command::PluginAuthoring => {
            skills_cmds::bundled(state, "plugin-authoring", &arg_str).await;
            false
        }
        Command::Load => {
            session_cmds::load(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            )
            .await;
            false
        }
        Command::Compact => {
            session_cmds::compact(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            )
            .await;
            false
        }
        Command::Purge => {
            session_cmds::purge(state).await;
            false
        }
        Command::New => {
            session_cmds::new_session(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            )
            .await;
            false
        }
        Command::Export => {
            session_cmds::export(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            );
            false
        }
        Command::Rename => {
            session_cmds::rename(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            );
            false
        }
        Command::Agents => {
            cmd_agents(state);
            false
        }
        Command::Logout => {
            cmd_logout(state);
            false
        }
        Command::Tokens => {
            debug_cmds::tokens(state);
            false
        }
        Command::Cost => {
            debug_cmds::usage(state);
            false
        }
        Command::Tools => {
            debug_cmds::tools(state);
            false
        }
        Command::System => {
            debug_cmds::system_prompt(state);
            false
        }
        Command::Context => {
            debug_cmds::context(state, Some(arg_str.as_str()));
            false
        }
        Command::Cache => {
            debug_cmds::cache(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            );
            false
        }
        Command::Diff => {
            debug_cmds::diff(state).await;
            false
        }
        Command::Edit => {
            debug_cmds::edit(state);
            false
        }
        Command::Undo => {
            debug_cmds::undo(state).await;
            false
        }
        Command::Retry => {
            debug_cmds::retry(state).await;
            false
        }
        Command::Config => {
            config_cmds::config_command(state, &arg_str);
            // `/config approval_mode …` is an approval-posture switch.
            sync_engine_posture(state);
            false
        }
        Command::Settings => {
            config_cmds::show_settings(state);
            false
        }
        Command::Verbose => {
            config_cmds::verbose(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            );
            false
        }
        Command::Trust => {
            config_cmds::trust(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            );
            sync_engine_posture(state);
            false
        }
        Command::Slop => {
            config_cmds::slop(if arg_str.is_empty() {
                None
            } else {
                Some(&arg_str)
            });
            false
        }
        Command::Lsp => {
            config_cmds::lsp(state);
            false
        }
        Command::Theme => {
            crate::interactive::theme_command(state, &arg_str, has_save_flag(&arg_str));
            false
        }
        Command::Statusline => {
            crate::interactive::statusline_command(state, &arg_str);
            false
        }
        Command::Color => {
            crate::interactive::color_command(state, &arg_str, has_save_flag(&arg_str));
            false
        }
        Command::Doctor => {
            crate::interactive::doctor_command(state, &arg_str).await;
            false
        }
        Command::Debug => {
            crate::interactive::debug_command(state, &arg_str);
            false
        }
        Command::Copy => {
            crate::interactive::copy_command(state, &arg_str).await;
            false
        }
        Command::Import => {
            let yes = arg_str
                .split_whitespace()
                .any(|word| word == "--yes" || word == "-y");
            import_cmds::run(state, &arg_str, yes).await;
            false
        }
        Command::Cd => {
            if let Err(err) = dir_cmds::cd(state, &arg_str).await {
                println!("{} /cd failed: {err}", "✗".red());
            }
            false
        }
        Command::AddDir => {
            if let Err(err) = dir_cmds::add_dir(state, &arg_str).await {
                println!("{} /add-dir failed: {err}", "✗".red());
            }
            false
        }
        Command::Permissions => {
            let mut parts = arg_str.split_whitespace();
            match parts.next().unwrap_or("list").to_ascii_lowercase().as_str() {
                "list" | "" | "show" => permission_cmds::list(state),
                "allow" => {
                    permission_cmds::allow(state, parts.collect::<Vec<_>>().join(" ").as_str())
                }
                "deny" => {
                    permission_cmds::deny(state, parts.collect::<Vec<_>>().join(" ").as_str())
                }
                "remove" | "revoke" => {
                    permission_cmds::remove(state, parts.collect::<Vec<_>>().join(" ").as_str())
                }
                other => println!(
                    "{} unknown subcommand {other:?} — usage: /permissions [list|allow <prefix>|deny <command>|remove <prefix>]",
                    "✗".red()
                ),
            }
            false
        }
        Command::Recap => {
            misc_cmds::recap(state).await;
            false
        }
        Command::Insights => {
            insights_cmds::run(&arg_str).await;
            false
        }
        Command::Pr => {
            pr_cmds::run(state, &arg_str).await;
            false
        }
        Command::Loop => {
            loop_cmds::run(state, &arg_str).await;
            false
        }
        Command::OutputStyle => {
            misc_cmds::output_style(state, &arg_str);
            false
        }
        Command::Btw => {
            if let Err(err) = btw_cmds::ask(state, &arg_str).await {
                println!("{} /btw failed: {err}", "✗".red());
            }
            false
        }
        Command::Rewind => {
            rewind(state, &arg_str).await;
            false
        }
        Command::Keybindings => {
            config_cmds::keybindings();
            false
        }
        Command::Effort => {
            config_cmds::effort(state, Some(arg_str.as_str()));
            false
        }
        Command::Autocompact => {
            config_cmds::autocompact(state, Some(arg_str.as_str())).await;
            false
        }
        Command::Sandbox => {
            let (arg, persist) = split_save_flag(&arg_str);
            config_cmds::sandbox(state, arg.as_deref(), persist);
            false
        }
        Command::ReleaseNotes => {
            misc_cmds::release_notes(state, Some(arg_str.as_str()));
            false
        }
        Command::TerminalSetup => {
            misc_cmds::terminal_setup();
            false
        }
        Command::Tasks => {
            misc_cmds::tasks(state).await;
            false
        }
        Command::ReloadSkills => {
            misc_cmds::reload_skills(state).await;
            false
        }
        Command::ReloadPlugins => {
            let force = arg_str
                .split_whitespace()
                .any(|part| part == "--force" || part == "-f");
            misc_cmds::reload_plugins(state, force).await;
            false
        }
        Command::Plugins => {
            misc_cmds::plugins(state).await;
            false
        }
        Command::Init => {
            misc_cmds::init(state).await;
            false
        }
        Command::Hooks => {
            misc_cmds::hooks(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            );
            false
        }
        Command::Mcp => {
            misc_cmds::mcp(state, &arg_str).await;
            false
        }
        Command::Network => {
            misc_cmds::network(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            )
            .await;
            false
        }
        Command::Goal => {
            misc_cmds::goal(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            )
            .await;
            false
        }
        Command::Task => {
            misc_cmds::task(state, &arg_str).await;
            false
        }
        Command::Jobs => {
            misc_cmds::jobs(state);
            false
        }
        Command::Balance => {
            misc_cmds::balance(state);
            false
        }
        Command::Verify | Command::RunApp => {
            let target = arg_str.as_str();
            if matches!(info.command, Command::Verify) {
                skills_cmds::activate(state, "verify-app", target).await;
            } else {
                skills_cmds::run_app(state, target).await;
            }
            false
        }
        Command::ClaimCheck => {
            misc_cmds::verify(if arg_str.is_empty() {
                None
            } else {
                Some(&arg_str)
            })
            .await;
            false
        }
        Command::CodeReview => {
            skills_cmds::code_review(state, &arg_str).await;
            false
        }
        Command::SecurityReview => {
            skills_cmds::security_review(state, &arg_str).await;
            false
        }
        Command::Simplify => {
            skills_cmds::simplify(state, &arg_str).await;
            false
        }
        Command::Links => {
            misc_cmds::links(state);
            false
        }
        Command::Home => {
            misc_cmds::home(state);
            false
        }
        Command::Profile => {
            misc_cmds::profile(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            );
            false
        }
        Command::Workspace => {
            misc_cmds::workspace(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            );
            false
        }
        Command::Translate => {
            misc_cmds::translate(state);
            false
        }
        Command::Anchor => {
            misc_cmds::anchor(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            );
            false
        }
        Command::Note => {
            misc_cmds::note(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            );
            false
        }
        Command::Attach => {
            misc_cmds::attach(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            );
            false
        }
        Command::Feedback => {
            feedback_cmds::feedback(state, &arg_str).await;
            false
        }
        Command::Share => {
            misc_cmds::share(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            )
            .await;
            false
        }
        Command::Skills => {
            skills_cmds::list_skills(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            )
            .await;
            false
        }
        Command::Skill => {
            skills_cmds::run_skill(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            )
            .await;
            false
        }
        Command::Review => {
            skills_cmds::review(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            )
            .await;
            false
        }
        Command::Queue => {
            misc_cmds::queue(state);
            false
        }
        Command::Stash => {
            misc_cmds::stash();
            false
        }
        Command::Cycles => {
            misc_cmds::cycles();
            false
        }
        Command::Relay => {
            misc_cmds::relay();
            false
        }
        Command::Restore => {
            misc_cmds::restore();
            false
        }
        Command::Change => {
            misc_cmds::change();
            false
        }
        Command::Rlm => {
            misc_cmds::rlm();
            false
        }
        Command::Extension => {
            extension_cmds::extension_command(state, &arg_str).await;
            false
        }
        Command::Mods => {
            mods_cmds::mods_command(state, &arg_str).await;
            false
        }
        Command::Models => {
            let json = arg_str.split_whitespace().any(|flag| flag == "--json");
            if let Err(err) =
                crate::main_root::run_models(&state.config, crate::main_root::ModelsArgs { json })
                    .await
            {
                println!("{} {err}", "✗".red());
            }
            false
        }
        Command::Memory => {
            misc_cmds::memory(
                state,
                if arg_str.is_empty() {
                    None
                } else {
                    Some(&arg_str)
                },
            )
            .await;
            false
        }
        Command::Set => {
            println!(
                "{}",
                "the /set command was retired — use /config to edit settings and /settings to inspect values".dimmed()
            );
            false
        }
        Command::Deepseek => {
            println!(
                "{}",
                "the /deepseek command was renamed — use /links (aliases: /dashboard, /api)"
                    .dimmed()
            );
            false
        }
    }
}

/// Resolve the `[commands] disabled` config entries to canonical builtin
/// names, or fail loud naming the entries that match no builtin (a typo'd
/// disable would otherwise silently disable nothing). Aliases resolve to
/// their canonical name; duplicates collapse.
pub fn canonicalize_disabled(entries: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for entry in entries {
        match Command::resolve(entry) {
            Some(info) => {
                let name = info.name.to_string();
                if !out.contains(&name) {
                    out.push(name);
                }
            }
            None => {
                return Err(format!(
                    "[commands] disabled: {entry:?} matches no built-in command \
                     (canonical names and aliases; /help lists them)"
                ));
            }
        }
    }
    Ok(out)
}

/// Whether the builtin row is disabled right now — by config
/// (`[commands] disabled`, canonicalized at REPL start) or by a live mod
/// (`disable_command`; cleared and re-derived on reload/unload). The user
/// and mod layers dispatch before this check, so a same-named user or mod
/// command still works: disabling targets the builtin row alone.
fn builtin_disabled(state: &ReplState, info: &registry::CommandInfo) -> bool {
    state.disabled_commands.iter().any(|name| name == info.name)
        || state
            .extension_runner
            .as_ref()
            .is_some_and(|runner| runner.is_builtin_command_disabled(info.name))
}

/// Whether the session's prompt is protected by the user's configured
/// override — the flag `Op::SyncSession` needs so a later prompt refresh
/// cannot silently swap an explicit override for a default one.
pub(super) fn system_prompt_override_active(state: &ReplState) -> bool {
    state.config.system_prompt_override_text().is_some()
}

/// Whether an argument string asks to persist (`--save` / `-s`).
fn has_save_flag(arg: &str) -> bool {
    arg.split_whitespace()
        .any(|part| part == "--save" || part == "-s")
}

/// Split `--save` / `-s` words out of an argument string.
///
/// Flags are matched as whitespace-delimited words anywhere in the string —
/// the same rule [`has_save_flag`] applies — so a flag-first invocation is
/// recognized and an argument that merely ends in `-s` is not truncated.
fn split_save_flag(arg: &str) -> (Option<String>, bool) {
    let mut persist = false;
    let words: Vec<&str> = arg
        .split_whitespace()
        .filter(|part| match *part {
            "--save" | "-s" => {
                persist = true;
                false
            }
            _ => true,
        })
        .collect();
    let value = words.join(" ");
    (Some(value).filter(|value| !value.is_empty()), persist)
}

/// `/rewind [n|list]` — list or restore this session's file snapshots.
///
/// Files only, by design: the conversation half is `/undo` and `/retry` (see
/// `rewind_cmds` for why the two are not fused).
async fn rewind(state: &mut ReplState, arg: &str) {
    let rows = match rewind_cmds::list(&state.workspace).await {
        Ok(rows) => rows,
        // "This workspace has no snapshots" is a normal state (snapshots
        // disabled, home dir) — grey it out instead of alarming in red.
        Err(err @ rewind_cmds::RewindError::NoSnapshots(_)) => {
            println!("{}", err.to_string().dimmed());
            return;
        }
        Err(err) => {
            println!("{} {err}", "✗".red());
            return;
        }
    };
    if rows.is_empty() {
        println!(
            "{}",
            "no snapshots to rewind to — they are written around file-mutating turns (see [snapshots] in config.toml)"
                .dimmed()
        );
        return;
    }
    let value = arg.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("list") {
        println!("{}", "file snapshots (newest first):".bold());
        for (index, row) in rows.iter().enumerate() {
            println!(
                "  {}. {}  {}  {}",
                index + 1,
                row.short_id().dimmed(),
                row.when(),
                row.label
            );
        }
        println!(
            "{}",
            "  /rewind <n> restores the workspace to that snapshot — files only; /undo drops the last exchange"
                .dimmed()
        );
        return;
    }
    let picked = if let Ok(index) = value.parse::<usize>() {
        index.checked_sub(1).filter(|i| *i < rows.len())
    } else {
        rows.iter()
            .position(|row| row.id.starts_with(value) || row.short_id() == value)
    };
    let Some(index) = picked else {
        println!(
            "{} no snapshot matches {value:?} — /rewind lists them",
            "✗".red()
        );
        return;
    };
    let row = &rows[index];
    println!(
        "restoring the workspace to {} ({})",
        row.short_id(),
        row.label
    );
    match rewind_cmds::restore(&state.workspace, row.id.clone()).await {
        Ok(()) => println!(
            "{}",
            "workspace restored — the conversation was not rewound; /undo drops the last exchange"
                .green()
        ),
        Err(err) => println!("{} {err}", "✗".red()),
    }
}

/// `/help` — every registered command, straight from
/// [`registry::Command::ALL`], grouped by [`registry::Group`].
///
/// Table-driven so it cannot fall behind the dispatcher (it was a
/// hardcoded 20-row subset of the 75 dispatchable names) and so it names
/// exactly what Tab completes.
fn print_help(state: &ReplState) {
    println!(
        "{}",
        "commands (Tab completes these names; Shift+Tab cycles the run mode):".bold()
    );
    let disabled_count = registry::Command::ALL
        .iter()
        .filter(|info| builtin_disabled(state, info))
        .count();
    for group in registry::Group::ALL {
        let rows: Vec<&registry::CommandInfo> = registry::Command::ALL
            .iter()
            .filter(|info| info.group == *group && !builtin_disabled(state, info))
            .collect();
        if rows.is_empty() {
            continue;
        }
        println!();
        println!("{}", format!("{}:", group.label()).bold());
        for info in rows {
            let name = if info.usage.is_empty() {
                format!("/{}", info.name)
            } else {
                format!("/{} {}", info.name, info.usage)
            };
            if name.len() <= 32 {
                println!("  {name:<32} {}", info.help.dimmed());
            } else {
                println!("  {name}");
                println!("    {}", info.help.dimmed());
            }
        }
    }
    if disabled_count > 0 {
        println!();
        println!(
            "{}",
            format!("{disabled_count} command(s) disabled ([commands] disabled in config.toml or a mod's disable_command)")
                .dimmed()
        );
    }
    let user = user_cmd_store::user_command_names(Some(&state.workspace));
    if !user.is_empty() {
        println!();
        println!("{}", "user commands (these shadow built-ins):".bold());
        for name in user {
            println!("  /{name}");
        }
    }
    // Mod commands dispatch through the layer between user commands and
    // the static table; listing them here keeps `/help` naming everything
    // Tab completes.
    if let Some(runner) = &state.extension_runner {
        let mut mods = runner.bound_command_names();
        if !mods.is_empty() {
            mods.sort();
            println!();
            println!("{}", "mod commands (from script mods):".bold());
            for name in mods {
                println!("  /{name}");
            }
        }
    }
}

/// `/expand [n|all]` — reprint the detail hidden by collapsed tool-call
/// lines. Bare: every call from the most recent turn that logged one;
/// `n`: that turn's n-th call; `all`: the whole retained log.
fn cmd_expand(state: &ReplState, arg: &str) {
    let arg = arg.trim();
    if state.tool_log.is_empty() {
        println!("{}", "no tool calls recorded this session".dimmed());
        return;
    }
    let last_turn = state
        .tool_log
        .iter()
        .map(|record| record.turn)
        .max()
        .expect("tool_log is non-empty");
    let records: Vec<crate::tool_summary::ToolCallRecord> = if arg.eq_ignore_ascii_case("all") {
        state.tool_log.clone()
    } else if let Some(index) = arg.parse::<usize>().ok().filter(|n| *n > 0) {
        let turn_records: Vec<_> = state
            .tool_log
            .iter()
            .filter(|record| record.turn == last_turn)
            .collect();
        match turn_records.get(index - 1) {
            Some(record) => vec![(**record).clone()],
            None => {
                println!(
                    "{} no tool call #{index} in the last turn (it logged {})",
                    "✗".red(),
                    turn_records.len()
                );
                return;
            }
        }
    } else if arg.is_empty() {
        state
            .tool_log
            .iter()
            .filter(|record| record.turn == last_turn)
            .cloned()
            .collect()
    } else {
        println!("{}", "usage: /expand [n|all]".dimmed());
        return;
    };
    if records.is_empty() {
        println!("{}", "no tool calls recorded this session".dimmed());
        return;
    }
    println!("{}", "tool-call detail:".bold());
    for record in &records {
        println!(
            "{}",
            crate::tool_summary::tool_detail_block(record, crate::tool_summary::DETAIL_MAX_LINES)
                .dimmed()
        );
    }
}

fn print_status(state: &ReplState) {
    println!("{}", "session status".bold());
    println!("  model:            {}", state.model_display_label());
    println!("  provider:         {}", state.api_provider.as_str());
    println!("  mode:             {}", state.mode.label());
    println!(
        "  preset:           {}",
        state.active_preset.as_deref().unwrap_or("(none)")
    );
    println!(
        "  reasoning:        {}",
        state.reasoning_effort_display_label()
    );
    println!("  running agents:   {}", state.running_agent_count());
    match state.current_session_id.as_deref() {
        Some(id) => println!(
            "  session:          {}",
            codesmith_session::store::truncate_id(id)
        ),
        None => println!("  session:          (unsaved)"),
    }
    println!(
        "  tokens in/out:    {}/{}",
        state.session.total_input_tokens, state.session.total_output_tokens
    );
    println!("  cost (usd):       {:.4}", state.session.session_cost);
    println!("  worked:           {:?}", state.cumulative_turn_duration);
    println!(
        "  memory/kod/lsp:   {}/{}/{}",
        state.use_memory, state.kod_enabled, state.lsp_enabled
    );
    if state.use_memory {
        println!("  memory file:      {}", state.memory_path.display());
    }
    if state.kod_enabled {
        println!("  memory dir:       {}", state.memory_dir.display());
    }
    println!("  mcp servers:      {}", state.mcp_configured_count);
    if state.mcp_configured_count > 0 {
        println!("  mcp config:       {}", state.mcp_config_path.display());
    }
    if let Some(path) = state.config_path.as_ref() {
        println!(
            "  config file:      {} ({})",
            path.display(),
            state.config_profile.as_deref().unwrap_or("default profile")
        );
    }
    if state.yolo {
        println!("  yolo:             {}", "ON".yellow());
    }
}

async fn cmd_model(state: &mut ReplState, arg: &str) {
    if arg.trim().is_empty() {
        println!("model: {}", state.model_display_label());
        if state.auto_model {
            println!(
                "{}",
                "auto routing is ON; the effective model is picked per request".dimmed()
            );
        }
        return;
    }
    let selection = arg.trim().to_string();
    if !state.accepts_custom_model_ids() && selection != "auto" {
        println!(
            "{}",
            format!(
                "note: provider {} may reject unknown model ids",
                state.api_provider.as_str()
            )
            .dimmed()
        );
    }
    state.set_model_selection(selection.clone());
    // Both failure modes surface as warnings: a dropped op or a missing
    // engine would otherwise leave the engine serving the previous model
    // while the command printed success.
    match state.engine() {
        Ok(engine) => {
            if let Err(err) = engine.send(Op::SetModel { model: selection }).await {
                println!(
                    "{}",
                    format!("warning: engine did not accept the model change: {err}").yellow()
                );
            } else {
                // The engine's compaction threshold/window are model-derived;
                // follow the switch instead of keeping the previous model's.
                config_cmds::apply_compaction(state).await;
            }
        }
        Err(err) => println!(
            "{}",
            format!("warning: model applied locally only; engine unavailable: {err}").yellow()
        ),
    }
    // Persist the selection (mirrors the retired /model command): pinned
    // per provider in settings.toml so restarts keep it.
    // The load and the save (which polls the file lock with a sleep) are
    // blocking: the whole update runs on the blocking pool.
    let provider = state.api_provider.as_str().to_string();
    let selection = state.model_selection_for_persistence();
    let persisted = tokio::task::spawn_blocking(move || {
        let mut settings = crate::settings::Settings::load()?;
        settings
            .provider_models
            .get_or_insert_with(Default::default)
            .insert(provider, selection);
        settings.save()
    })
    .await
    .unwrap_or_else(|err| Err(anyhow::anyhow!("settings update task failed: {err}")));
    if let Err(err) = persisted {
        println!(
            "{}",
            format!("warning: could not persist model selection: {err}").yellow()
        );
    }
    println!("model set to {}", state.model_display_label());
}

fn cmd_mode(state: &mut ReplState, arg: &str) {
    let Some(name) = arg.split_whitespace().next() else {
        println!(
            "mode: {} (Shift+Tab cycles; /permission switches the sandbox + approval preset)",
            state.mode.label()
        );
        return;
    };
    let mode = match name.to_ascii_lowercase().as_str() {
        "agent" => AppMode::Agent,
        "yolo" => AppMode::Yolo,
        "plan" => AppMode::Plan,
        "coordinator" => AppMode::Coordinator,
        other => {
            println!(
                "{} unknown mode {other:?} (agent | yolo | plan | coordinator)",
                "✗".red()
            );
            return;
        }
    };
    state.set_mode(mode);
    println!("switched to {} mode", state.mode.label());
}

/// `/plan [off]` — enter the separate plan state, or leave it and restore the
/// permission mode the session came from (the same stash an approved
/// `exit_plan_mode` uses), rather than always landing on `agent`.
fn cmd_plan(state: &mut ReplState, arg: &str) {
    match arg.trim() {
        "" => {
            state.set_mode(AppMode::Plan);
            println!("plan mode on (read-only; /plan off leaves)");
        }
        "off" => {
            if state.mode != AppMode::Plan {
                println!("plan mode is not active");
                return;
            }
            let restore = state.plan_restore_mode.unwrap_or(AppMode::Agent);
            state.set_mode(restore);
            println!("plan mode off; back to {} mode", state.mode.label());
        }
        _ => println!("{} usage: /plan [off]", "✗".red()),
    }
}

/// Re-state the host's posture to the engine after the host moved it, so a
/// turn the engine synthesizes while idle (idle wake, goal round) runs under
/// the switch instead of the last real turn's. `ReplState` is the REPL's
/// source of truth and `submit` states it on every real `Op::SendMessage`;
/// this is the same statement for the turns no user message precedes.
/// Fire-and-forget: the op is queued ahead of any synthesized turn (the op
/// loop claims queued ops before its idle wake) and starts no turn itself.
///
/// `ReplState::set_mode` and `set_approval_mode` call this, so key bindings
/// (`Shift+Tab`, the approval gate's `[o]`) are covered; commands that set
/// posture fields without the setters (`/preset`, `/config`, `/trust`) call
/// it themselves.
///
/// Known limitation: settings outside `TurnPosture` (reasoning effort,
/// `show_thinking`, `is_simple`, translation) reach the engine with the next
/// real turn.
pub(crate) fn sync_engine_posture(state: &ReplState) {
    let Some(engine) = state.engine.as_ref() else {
        return;
    };
    // No runtime, no engine loop to tell: plain unit tests build a
    // `ReplState` and switch modes without one.
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let op = engine_posture_op(state);
    let tx = engine.tx_op.clone();
    runtime.spawn(async move {
        if let Err(err) = tx.send(op).await {
            crate::logging::warn(format!("engine posture sync failed: {err}"));
        }
    });
}

/// The [`Op::ChangeMode`] stating the host's current posture — the fields
/// `submit` puts on every `Op::SendMessage`.
fn engine_posture_op(state: &ReplState) -> Op {
    Op::ChangeMode {
        posture: TurnPosture {
            mode: state.mode,
            allow_shell: state.allow_shell,
            trust_mode: state.trust_mode,
            auto_approve: state.approval_mode == codesmith_agent_runtime::mode::ApprovalMode::Auto,
            approval_mode: state.approval_mode,
            allowed_tools: state.active_allowed_tools.clone(),
            blocked_tools: state.active_blocked_tools.clone().unwrap_or_default(),
        },
    }
}

/// The general-agent permission preset a mode currently represents. `plan` and
/// `coordinator` are derived values outside the selectable table.
fn permission_preset(mode: AppMode) -> &'static str {
    match mode {
        AppMode::Plan => "read-only",
        AppMode::Yolo => "danger-full-access",
        AppMode::Coordinator => "custom",
        AppMode::Agent => "workspace-write",
    }
}

/// `/permission [workspace-write|danger-full-access]` — switch the sandbox +
/// approval bundle without touching plan state. Plan is a separate control;
/// switching the bundle while it is active would silently leave plan, so this
/// asks the user to `/plan off` first. Legacy `agent`/`yolo` spellings keep
/// working.
fn cmd_permission(state: &mut ReplState, arg: &str) {
    let name = arg.trim();
    if name.is_empty() {
        println!(
            "permission: {} (workspace-write | danger-full-access; /plan is separate)",
            permission_preset(state.mode)
        );
        return;
    }
    if state.mode == AppMode::Plan {
        println!(
            "{} plan mode is active; run /plan off before switching permission presets",
            "✗".red()
        );
        return;
    }
    match name.to_ascii_lowercase().as_str() {
        "workspace-write" | "agent" => {
            state.set_mode(AppMode::Agent);
            println!("permission set to workspace-write");
        }
        "danger-full-access" | "yolo" => {
            state.set_mode(AppMode::Yolo);
            println!("permission set to danger-full-access");
        }
        other => println!(
            "{} unknown permission preset {other:?} (workspace-write | danger-full-access)",
            "✗".red()
        ),
    }
}

fn cmd_preset(state: &mut ReplState, arg: &str) {
    let arg = arg.trim();
    // `export` as a whole word. Stripped as a bare prefix, `/preset
    // exporter` read as `/preset export er`, and `/preset exportmy-preset`
    // (a dropped space) overwrote `my-preset.toml` with the session's dials.
    if let Some((word, rest)) = arg.split_once(char::is_whitespace)
        && word == "export"
    {
        export_preset(state, rest.trim());
        return;
    }
    if arg == "off" {
        preset_off(state);
        return;
    }
    if arg.is_empty() || arg == "list" {
        let catalog = PresetCatalog::load(Some(&state.workspace));
        print!(
            "{}",
            presets::describe(&catalog, state.active_preset.as_deref())
        );
        return;
    }
    let name = arg.to_string();
    // `applied` is the name the catalog resolved — a former tier name
    // (`middle`) follows its tier, and the catalog resolves `/preset Simple`
    // like `/preset simple` — so "found" cannot be read off the typed name,
    // and the resolved name is the one persisted. Compared to the typed
    // one, the command reported "not found" and never saved.
    match state.apply_preset_at_startup(&name) {
        Some(applied) => {
            println!("preset: {applied} (live dials applied)");
            // Persist the selection so the next start picks it up (mirrors
            // the retired /preset command, which wrote
            // `settings.active_preset`).
            match crate::settings::Settings::load() {
                Ok(mut settings) => {
                    settings.active_preset = Some(applied);
                    if let Err(err) = settings.save() {
                        println!(
                            "{}",
                            format!("warning: could not persist preset selection: {err}").yellow()
                        );
                    }
                }
                Err(err) => println!(
                    "{}",
                    format!("warning: could not load settings to persist preset: {err}").yellow()
                ),
            }
        }
        None if state.active_preset.is_some() => println!(
            "{}",
            format!(
                "preset {name:?} not found; active preset is {:?} (diy deviations report as diy)",
                state.active_preset.as_deref()
            )
            .yellow()
        ),
        None => println!(
            "{} preset {name:?} not found; no preset is active",
            "✗".red()
        ),
    }
}

/// `/preset export <name>` — snapshot the current dials as a user-layer
/// preset file (`~/.codesmith/presets/<name>.toml`): the active definition
/// as the base, overlaid with the live dials the REPL tracks (mode + tool
/// lists).
fn export_preset(state: &mut ReplState, name: &str) {
    if name.is_empty() {
        println!(
            "{}",
            "usage: /preset export <name> — snapshots the current dials as a shareable preset"
                .dimmed()
        );
        return;
    }
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        println!("{} invalid preset name {name:?}", "✗".red());
        return;
    }
    let catalog = PresetCatalog::load(Some(&state.workspace));
    let base = state
        .active_preset
        .as_deref()
        .and_then(|active| catalog.get_ci(active))
        .map(|loaded| loaded.definition.clone());
    let definition = presets::export_definition(
        base.as_ref(),
        state.mode.as_setting(),
        state.active_allowed_tools.as_deref(),
        state.active_blocked_tools.as_deref(),
        name,
    );
    let Ok(home) = codesmith_config::codesmith_home() else {
        println!("{} cannot resolve the CodeSmith home directory", "✗".red());
        return;
    };
    let dir = home.join("presets");
    if let Err(err) = std::fs::create_dir_all(&dir) {
        println!("{} create {}: {err}", "✗".red(), dir.display());
        return;
    }
    let body = match toml::to_string_pretty(&definition) {
        Ok(body) => body,
        Err(err) => {
            println!("{} serialize preset: {err}", "✗".red());
            return;
        }
    };
    let path = dir.join(format!("{name}.toml"));
    if let Err(err) = std::fs::write(&path, body) {
        println!("{} write {}: {err}", "✗".red(), path.display());
        return;
    }
    println!(
        "exported preset {name} → {} (user layer; /preset {name} applies it)",
        path.display()
    );
}

/// `/preset off` — drop the preset layer, keep the current dials: clears
/// the session's preset state and the persisted selection. The next start
/// uses the default tier (`full`) unless config.toml / `--preset` picks
/// one.
fn preset_off(state: &mut ReplState) {
    state.active_preset = None;
    state.active_allowed_tools = None;
    state.active_blocked_tools = None;
    match crate::settings::Settings::load() {
        Ok(mut settings) => {
            settings.active_preset = None;
            if let Err(err) = settings.save() {
                println!(
                    "{}",
                    format!("warning: could not persist preset selection: {err}").yellow()
                );
            }
        }
        Err(err) => println!(
            "{}",
            format!("warning: could not load settings to clear preset: {err}").yellow()
        ),
    }
    println!(
        "{}",
        "preset layer off — current dials kept; next start uses the default tier (full) unless config.toml picks one".dimmed()
    );
}

fn cmd_provider(state: &mut ReplState, arg: &str) {
    if arg.trim().is_empty() {
        println!("provider: {}", state.api_provider.as_str());
        println!(
            "{}",
            "switching providers takes effect for new sessions; restart after /provider <name> for a full re-config".dimmed()
        );
        return;
    }
    match crate::config::ApiProvider::parse(arg.trim()) {
        Some(provider) => {
            // The live client keeps serving the old provider until restart,
            // so `state.api_provider` stays on the provider actually serving
            // the session (keeping /status and /model's per-provider
            // persistence truthful); the choice is persisted for the next
            // start instead of mutating the live field.
            match crate::settings::Settings::load() {
                Ok(mut settings) => {
                    settings.default_provider = Some(provider.as_str().to_string());
                    if let Err(err) = settings.save() {
                        println!("{} could not persist the provider choice: {err}", "✗".red());
                        return;
                    }
                }
                Err(err) => {
                    println!("{} could not persist the provider choice: {err}", "✗".red());
                    return;
                }
            }
            println!(
                "{}",
                format!(
                    "provider {} saved — restart codesmith to switch the live client (this session still runs on {})",
                    provider.as_str(),
                    state.api_provider.as_str()
                )
                .dimmed()
            );
        }
        None => println!("{} unknown provider {arg:?}", "✗".red()),
    }
}

/// `/agents` — running sub-agents, plus the two configuration surfaces that
/// decide how they run.
///
/// Sub-agents in CodeSmith are spawned per task with a prompt (`agent_open`);
/// there is no `.claude/agents/*.md`-style definition file, so what can be
/// configured is the model each role uses and where its memory lives —
/// Claude Code's `/agents` covers definitions the model writes at spawn time.
fn cmd_agents(state: &ReplState) {
    // The engine's list is the source for *which* agents are running (the
    // same source the 🤖 segment counts); `agent_progress` only decorates
    // them with the child's latest status line, so a child whose completion
    // event never arrived still cannot show up here as running.
    let running: Vec<&crate::tools::subagent::SubAgentResult> = state.running_agents().collect();
    if running.is_empty() {
        println!("no sub-agents running");
    } else {
        println!("{}", "running sub-agents:".bold());
        for agent in running {
            match state.agent_progress.get(&agent.agent_id) {
                Some(progress) => println!("  {}: {progress}", agent.name),
                None => println!("  {}: {:?}", agent.name, agent.status),
            }
        }
    }
    let overrides = state.config.subagent_model_overrides();
    if overrides.is_empty() {
        println!(
            "{}",
            "no per-role model overrides ([subagents] default_model / worker_model in config.toml)"
                .dimmed()
        );
    } else {
        println!("{}", "model overrides:".bold());
        let mut roles: Vec<(&String, &String)> = overrides.iter().collect();
        roles.sort();
        for (role, model) in roles {
            println!("  {role} → {model}");
        }
    }
    // The two roots `agent_memory_candidates` prefers, in its own order.
    let roots = [
        state.workspace.join(".codesmith/agent-memory"),
        state.workspace.join(".claude/agent-memory"),
    ];
    for root in roots {
        if root.is_dir() {
            println!("{}", format!("agent memory: {}", root.display()).dimmed());
        }
    }
}

fn cmd_logout(state: &mut ReplState) {
    // Wipe the stored keys — the config file AND the credential store, for
    // every provider, the same way `codesmith logout` does — from the config
    // file the session was started with, plus the onboarding marker so the
    // next start is a clean first run. The config-only wipe left a key that
    // `login` / `auth set` had saved to the credential store, and the user
    // stayed authenticated after "API key removed". Signing back in is
    // explicit — `codesmith auth set` or `codesmith login` skips the flow.
    let logout = codesmith_config::ConfigStore::load(state.config_path.clone())
        .and_then(|mut store| crate::run_logout_command(&mut store))
        .map(|()| {
            if let Some(marker) = codesmith_agent_runtime::onboarding::default_marker_path()
                && let Err(err) = std::fs::remove_file(&marker)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                println!(
                    "{}",
                    format!("warning: could not remove onboarding marker: {err}").yellow()
                );
            }
            println!(
                "{}",
                "logged out: API key removed; sign back in with `codesmith auth set` or `codesmith login`".green()
            );
        });
    if let Err(err) = logout {
        println!("{} logout failed: {err:#}", "✗".red());
    }
}

#[cfg(test)]
mod tests {
    // The dispatch smoke test holds the process-wide test-env mutex across
    // awaits (same shape as session_cmds' tests).
    #![allow(clippy::await_holding_lock)]

    use super::*;

    /// `[commands] disabled` entries canonicalize (aliases resolve to the
    /// canonical name, duplicates collapse) or fail loud naming the
    /// unknown entry — the config side of the builtin-disable seam.
    #[test]
    fn disabled_entries_canonicalize_or_fail_loud() {
        let entries: Vec<String> = ["cost".into(), "stats".into(), "model".into()].to_vec();
        assert_eq!(
            canonicalize_disabled(&entries).unwrap(),
            ["usage", "model"],
            "cost/stats are aliases of usage; the duplicate collapses"
        );
        let err = canonicalize_disabled(&["nope".to_string()]).unwrap_err();
        assert!(err.contains("nope"), "{err}");
    }

    /// `/logout` removes the key from the credential store as well as from
    /// the config file the session was started with: `login` / `auth set`
    /// save it to both, and the config-only wipe left the user authenticated.
    #[test]
    fn logout_clears_the_credential_store_and_the_session_config() {
        use codesmith_agent_runtime::test_support::EnvVarGuard;
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let _home = EnvVarGuard::set("HOME", tmp.path());
        let _smith_home = EnvVarGuard::set("CODESMITH_HOME", tmp.path().join(".codesmith"));
        let _backend = EnvVarGuard::set("CODESMITH_SECRET_BACKEND", "file");
        let config_path = tmp.path().join("session-config.toml");
        let mut store =
            codesmith_config::ConfigStore::load(Some(config_path.clone())).expect("store");
        store.config.api_key = Some("sk-config".to_string());
        store.save().expect("save");
        let secrets = codesmith_secrets::Secrets::auto_detect();
        secrets
            .set("deepseek", "sk-keyring")
            .expect("seed the store");

        let mut state = ReplState::new(test_options(), &crate::config::Config::default());
        state.config_path = Some(config_path.clone());
        cmd_logout(&mut state);

        assert!(
            secrets.get("deepseek").expect("read").is_none(),
            "the credential-store key survives /logout"
        );
        let store = codesmith_config::ConfigStore::load(Some(config_path)).expect("reload");
        assert!(store.config.api_key.is_none(), "the session's config file");
    }

    /// A minimal `ReplState` for dispatch tests; the effects asserted on are
    /// mode state, so every path points at the temp directory.
    fn test_options() -> crate::app_state::InteractiveOptions {
        crate::app_state::InteractiveOptions {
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
        }
    }

    /// Found in the review: leaving Yolo hardcoded `Suggest`, so a user with
    /// `approval_policy = "auto"` prompted on every gated call after one hop
    /// through `/yolo` — the coordinator branch had been fixed for exactly
    /// this, the Yolo branch not.
    #[test]
    fn leaving_yolo_restores_the_configured_approval_posture() {
        let config = crate::config::Config {
            approval_policy: Some("auto".to_string()),
            ..Default::default()
        };
        let mut state = ReplState::new(test_options(), &config);
        assert_eq!(
            state.approval_mode,
            codesmith_agent_runtime::mode::ApprovalMode::Auto,
            "startup derives the posture from config"
        );
        state.set_mode(AppMode::Yolo);
        state.set_mode(AppMode::Agent);
        assert_eq!(
            state.approval_mode,
            codesmith_agent_runtime::mode::ApprovalMode::Auto,
            "the configured posture returns with the mode"
        );
        // Unset in config: the default posture, as at startup.
        let mut plain = ReplState::new(test_options(), &crate::config::Config::default());
        plain.set_mode(AppMode::Yolo);
        plain.set_mode(AppMode::Agent);
        assert_eq!(
            plain.approval_mode,
            codesmith_agent_runtime::mode::ApprovalMode::default()
        );
    }

    /// The op a posture sync sends is the posture `submit` would put on the
    /// next real turn. A Yolo switch turns shell, trust and auto-approve on
    /// together, and the active tool lists ride along.
    #[test]
    fn engine_posture_op_states_the_host_posture() {
        let mut state = ReplState::new(test_options(), &crate::config::Config::default());
        let Op::ChangeMode { posture } = engine_posture_op(&state) else {
            panic!("the posture op is a ChangeMode");
        };
        assert_eq!(posture.mode, AppMode::Agent);
        assert!(
            !posture.trust_mode && !posture.auto_approve,
            "startup posture is untrusted: {posture:?}"
        );
        assert!(posture.allowed_tools.is_none() && posture.blocked_tools.is_empty());

        state.set_mode(AppMode::Yolo);
        state.active_allowed_tools = Some(vec!["read_file".to_string()]);
        state.active_blocked_tools = Some(vec!["exec_shell".to_string()]);
        let Op::ChangeMode { posture } = engine_posture_op(&state) else {
            panic!("the posture op is a ChangeMode");
        };
        assert_eq!(posture.mode, AppMode::Yolo);
        assert!(posture.allow_shell && posture.trust_mode && posture.auto_approve);
        assert_eq!(
            posture.approval_mode,
            codesmith_agent_runtime::mode::ApprovalMode::Auto
        );
        assert_eq!(
            posture.allowed_tools.as_deref(),
            Some(&["read_file".to_string()][..])
        );
        assert_eq!(posture.blocked_tools, ["exec_shell"]);
    }

    struct PresetScratch {
        _dir: tempfile::TempDir,
        _home: codesmith_agent_runtime::test_support::EnvVarGuard,
        _smith_home: codesmith_agent_runtime::test_support::EnvVarGuard,
        state: ReplState,
    }

    impl PresetScratch {
        /// A scratch home with one exported user preset, `exporter`. The
        /// caller holds the env lock.
        fn with_exported_preset() -> Self {
            use codesmith_agent_runtime::test_support::EnvVarGuard;
            let dir = tempfile::TempDir::new().expect("tempdir");
            let home = EnvVarGuard::set("HOME", dir.path());
            let smith_home = EnvVarGuard::set("CODESMITH_HOME", dir.path().join(".codesmith"));
            let mut state = ReplState::new(test_options(), &crate::config::Config::default());
            export_preset(&mut state, "exporter");
            Self {
                _dir: dir,
                _home: home,
                _smith_home: smith_home,
                state,
            }
        }
    }

    /// Found in the review: `/preset Middle` applies the preset (the
    /// catalog resolves names case-insensitively) but the typed name was
    /// compared to the canonical one case-sensitively — the command
    /// reported "not found" and never persisted the selection.
    #[test]
    fn preset_compares_case_insensitively_and_persists_the_canonical_name() {
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        let mut scratch = PresetScratch::with_exported_preset();

        cmd_preset(&mut scratch.state, "EXPORTER");

        assert_eq!(scratch.state.active_preset.as_deref(), Some("exporter"));
        assert_eq!(
            crate::settings::Settings::load()
                .expect("settings")
                .active_preset
                .as_deref(),
            Some("exporter"),
            "the canonical name is what gets persisted"
        );
    }

    /// `/preset middle` names the factory tier by its former name: the
    /// tier applies under its new name, and that is what gets persisted —
    /// the next launch has nothing left to resolve.
    #[test]
    fn preset_former_name_applies_the_tier_and_persists_its_new_name() {
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        let mut scratch = PresetScratch::with_exported_preset();

        cmd_preset(&mut scratch.state, "middle");

        assert_eq!(scratch.state.active_preset.as_deref(), Some("full"));
        assert_eq!(
            crate::settings::Settings::load()
                .expect("settings")
                .active_preset
                .as_deref(),
            Some("full"),
            "the resolved name is what gets persisted"
        );
    }

    /// Found in the review: `strip_prefix("export")` had no word boundary —
    /// `/preset exporter` exported a preset named `er` instead of applying
    /// `exporter`, and `/preset exportmy-preset` overwrote an existing file.
    #[test]
    fn preset_export_needs_the_keyword_as_a_whole_word() {
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        let mut scratch = PresetScratch::with_exported_preset();
        let home = scratch._dir.path().join(".codesmith");

        cmd_preset(&mut scratch.state, "exporter");

        assert_eq!(
            scratch.state.active_preset.as_deref(),
            Some("exporter"),
            "/preset exporter applies the preset"
        );
        assert!(
            !home.join("presets").join("er.toml").exists(),
            "nothing named `er` was exported"
        );
    }

    /// Dispatch-level integration for the builtin-disable seam: a disabled
    /// builtin refuses to run (the same seam `/help` and completion filter
    /// on) while an enabled one still dispatches. `/yolo` is the probe
    /// because its effect (`set_mode`) is directly observable on
    /// `ReplState`.
    #[tokio::test]
    async fn dispatch_refuses_a_disabled_builtin() {
        let config = crate::config::Config::default();

        let mut state = ReplState::new(test_options(), &config);
        state.disabled_commands = vec!["yolo".to_string()];
        let before = state.mode;
        dispatch(&mut state, "/yolo").await;
        assert_ne!(
            state.mode,
            AppMode::Yolo,
            "the disabled builtin must not run"
        );
        assert_eq!(state.mode, before, "nothing else ran either");

        let mut state = ReplState::new(test_options(), &config);
        dispatch(&mut state, "/yolo").await;
        assert_eq!(
            state.mode,
            AppMode::Yolo,
            "control: the enabled builtin still dispatches"
        );
    }

    /// Plan is a separate state from the permission preset: entering plan
    /// reports the derived read-only preset, `/plan off` restores the mode it
    /// came from, and a permission switch during plan is refused instead of
    /// silently leaving plan.
    #[tokio::test]
    async fn permission_presets_stay_separate_from_plan() {
        let config = crate::config::Config::default();
        let mut state = ReplState::new(test_options(), &config);

        state.set_mode(AppMode::Yolo);
        dispatch(&mut state, "/plan").await;
        assert_eq!(state.mode, AppMode::Plan);
        assert_eq!(permission_preset(state.mode), "read-only");
        assert_eq!(state.plan_restore_mode, Some(AppMode::Yolo));

        dispatch(&mut state, "/permission workspace-write").await;
        assert_eq!(state.mode, AppMode::Plan, "plan is not a permission");

        dispatch(&mut state, "/plan off").await;
        assert_eq!(
            state.mode,
            AppMode::Yolo,
            "leaving plan restores the permission it came from"
        );

        dispatch(&mut state, "/permission workspace-write").await;
        assert_eq!(state.mode, AppMode::Agent);
        assert_eq!(permission_preset(state.mode), "workspace-write");

        dispatch(&mut state, "/permission danger-full-access").await;
        assert_eq!(state.mode, AppMode::Yolo);
        assert_eq!(permission_preset(state.mode), "danger-full-access");
    }

    /// Routing smoke: every command below must resolve through the registry
    /// and reach its handler without a live engine, isolating CODESMITH_HOME
    /// so the handful that persist (settings/trust) never touch the
    /// developer's real state. Handlers print; the assertions cover the
    /// observable state changes (`/exit`'s bool, `/yolo`'s mode, `/translate`).
    /// `/logout` and `/export` are not in the list: the first reaches the real
    /// home (`~/.codesmith/.onboarded` follows `$HOME`, not `CODESMITH_HOME`)
    /// and the second writes into the process CWD — both have their own tests.
    #[tokio::test]
    async fn dispatch_routes_the_read_only_command_surface() {
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        let home = tempfile::tempdir().expect("tempdir");
        let codesmith_home = home.path().join(".codesmith");
        std::fs::create_dir_all(&codesmith_home).expect("mkdir");
        let _home_guard = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_HOME",
            &codesmith_home,
        );
        let _config_guard = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_CONFIG_PATH",
            codesmith_home.join("config.toml"),
        );
        let workspace = tempfile::tempdir().expect("tempdir");
        let mut options = test_options();
        options.workspace = workspace.path().to_path_buf();
        options.skills_dir = workspace.path().join("skills");
        let mut state = ReplState::new(options, &crate::config::Config::default());

        for line in [
            "/help",
            "/status",
            "/clear",
            "/expand",
            "/model",
            "/mode",
            "/plan",
            "/agent",
            "/permission",
            "/preset",
            "/provider",
            "/sessions",
            "/fork",
            "/rename",
            "/agents",
            "/tokens",
            "/usage",
            "/tools",
            "/system",
            "/context",
            "/cache",
            "/diff",
            "/edit",
            "/config",
            "/settings",
            "/verbose",
            "/trust",
            "/effort",
            "/autocompact",
            "/sandbox",
            "/release-notes",
            "/terminal-setup",
            "/tasks",
            "/reload-skills",
            "/skill-doctor",
            "/skills",
            "/skill",
            "/hooks",
            "/network",
            "/jobs",
            "/balance",
            "/verify",
            "/links",
            "/home",
            "/profile",
            "/workspace",
            "/anchor",
            "/note",
            "/attach",
            "/output-style",
            "/queue",
            "/stash",
            "/memory",
            "/loop",
            "/bashes",
            "/cost",
            "/stats",
            "/ctx",
            // Session lifecycle (all under the isolated home above).
            "/save",
            "/new",
            "/load",
            "/purge",
            "/compact",
            // Permission and navigation surfaces.
            "/permissions",
            "/fewer-permission-prompts",
            "/cd",
            "/add-dir",
            "/import",
            // Diagnostics and review helpers.
            "/insights",
            "/copy",
            "/color",
            "/btw",
            "/rewind",
            "/recap",
            "/doctor",
            "/debug",
            "/claim-check",
            "/batch",
            "/security-review",
            "/pr",
            "/run",
            "/deep-research",
            "/plugin-authoring",
            "/update-config",
            "/goal",
            "/hunt",
            "/task",
            "/share",
            "/mods",
            "/extension",
            "/mcp",
            "/definitely-not-a-command",
        ] {
            let should_exit = dispatch(&mut state, line).await;
            assert!(!should_exit, "/{line} must not read as an exit");
        }

        // Observable state effects.
        dispatch(&mut state, "/yolo").await;
        assert_eq!(state.mode, AppMode::Yolo);
        dispatch(&mut state, "/translate").await;
        assert!(state.translation_enabled);

        assert!(dispatch(&mut state, "/exit").await, "/exit exits");
    }
}
