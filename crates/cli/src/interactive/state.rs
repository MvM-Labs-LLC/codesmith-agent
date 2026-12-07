//! REPL session state — the non-rendering mirror of the retired TUI `App`.
//!
//! `ReplState` carries exactly the fields the engine construction, the
//! status line, and the slash-command surface need. UI-only concerns
//! (transcript cells, pickers, themes) are intentionally absent: the REPL
//! prints to stdout and reads lines from stdin.

use codesmith_session::journal::{FileSessionJournal, SessionJournal};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use codesmith_agent_runtime::telemetry::TelemetrySink;

use crate::app_state::{AppMode, HuntState, InteractiveOptions, ReasoningEffort, SessionState};
use crate::approval_grants::{ApprovalGrants, approvals_toml_path};
use crate::compaction::CompactionConfig;
use crate::config::{ApiProvider, Config};
use crate::core::engine::{EngineConfig, EngineHandle};
use crate::cycle_manager::CycleConfig;
use crate::hooks::{HookContext, HookEvent, HookExecutor};
use crate::localization::{Locale, resolve_locale};
use crate::models::{Message, SystemPrompt};
use crate::settings::Settings;
use crate::tools::plan::{SharedPlanState, new_shared_plan_state};
use crate::tools::plan_mode::SharedPlanModeState;
use crate::tools::shell::{SharedShellManager, new_shared_shell_manager, wrap_shell_manager};
use crate::tools::spec::RuntimeToolServices;
use crate::tools::subagent::{SubAgentResult, SubAgentStatus};
use crate::tools::todo::{SharedTodoList, new_shared_todo_list};
use codesmith_agent_runtime::mcp;
use codesmith_agent_runtime::mode::ApprovalMode;
use codesmith_agent_runtime::ops::Op;
use codesmith_config::presets::PresetCatalog;
use codesmith_session::store::FileSessionStore;

/// Known limitations of the line-based REPL, recorded beside the behaviour
/// it owns so the next reader does not assume a capability that was never
/// built (repo rule: write down what a design does not do):
///
/// - Multiline input is `\`-continuation and `Ctrl+J` everywhere; the
///   modifier forms (`Shift+Enter`, `Alt+Enter`) only fire in terminals
///   that report the modifier with CR. There is no paste-burst editor.
/// - Completion (Tab) covers registered command names (at the start of the
///   prompt and mid-prompt), user command names, the registry's closed
///   argument vocabularies, `@path` mentions from a cached workspace index,
///   and `!` shell lines (workspace paths for a word with a separator, the
///   project's own `!` history otherwise). Session ids, skills, presets, and
///   live model names are not completed (they need a network call or an
///   uncached walk), and there is no popup menu while typing — feedback is
///   the dim inline hint (see `completion.rs`).
/// - No mouse support, no viewport scrolling, no themes beyond ANSI colors.
/// - A key that acts (`Ctrl+O`, `Ctrl+T`, `Alt+P`, `Shift+Tab`, `?`) ends
///   the prompt so the REPL can print, then re-prompts with the draft: the
///   transcript cannot be rewritten, so the panel appears above a fresh
///   prompt line and the cursor returns to the end of the draft rather than
///   where it was. The `Ctrl+T` checklist therefore also prints above the
///   prompt instead of replacing a row.
/// - `jj` → Escape (`vimInsertModeRemaps`) is not implemented: rustyline 14
///   exposes no `Cmd` a handler could use to leave vi insert mode.
/// - Option/Alt keys (`Alt+P`, `Alt+T`) need the terminal to send Option as
///   Meta; see `/terminal-setup`.
/// - Reasoning/thinking deltas are not streamed to the terminal.
/// - Desktop notifications (OSC 9/BEL) are not emitted on turn completion.
/// - Tool-call detail is append-only replay (`/expand`, Ctrl+O): the
///   terminal transcript cannot be rewritten, so expanding reprints detail
///   instead of un-collapsing lines in place.
/// - While a turn is active the composer has no history (`Up`/`Down` reach
///   the queue, not past inputs) and no completion: Tab is `complete` only
///   at the prompt. A message typed mid-turn reaches the model when the tool
///   call it waited on finishes; if the turn ends first it waits at the
///   prompt (`Up` takes it back, the next submission sends it first).
/// - The mid-turn kill keys have no kill ring (no Ctrl+Y mid-turn).
pub struct ReplState {
    pub mode: AppMode,
    /// Session cost/token telemetry (mirrors the retired `App.session`).
    pub session: SessionState,
    /// Goal/hunt sub-state feeding `EngineConfig::goal_state`.
    pub hunt: HuntState,
    /// Active tool allowlist from the current preset / slash-command
    /// frontmatter; `None` means the normal tool set.
    pub active_allowed_tools: Option<Vec<String>>,
    /// Active tool denylist (preset `tools.exclude`); `None` excludes nothing.
    pub active_blocked_tools: Option<Vec<String>>,
    /// Name of the active preset tier (simple | full | experiment | ... | diy).
    pub active_preset: Option<String>,
    /// Authoritative API conversation (mirrors engine `SessionUpdated`).
    pub api_messages: Arc<Vec<Message>>,
    pub system_prompt: Option<SystemPrompt>,
    pub is_loading: bool,
    pub is_compacting: bool,
    /// A tool-approval prompt is blocking the turn.
    pub awaiting_approval: bool,
    pub model: String,
    pub auto_model: bool,
    pub last_effective_model: Option<String>,
    /// Model name carried by the last turn's stream `MessageStart` frame.
    ///
    /// It is not a window onto a gateway's backend: every production provider
    /// synthesizes that frame locally from the request id
    /// (`crates/providers/src/rig_adapter/stream.rs`), so in practice this
    /// equals the configured id. It stays as the rung behind the user's
    /// `[providers.<id>] display_model` override; to label what an alias really
    /// serves, set that key.
    ///
    /// Known limitations: the startup banner has no response yet; after
    /// `/resume` it falls back to the configured id until the next turn
    /// completes; and the context-window budget
    /// (`effective_model_for_budget`) stays keyed on the requested id.
    pub reported_model: Option<String>,
    /// Failed-attempt bookkeeping accumulated from `Event::TurnComplete`
    /// (round-3 TODO-42): summary records of this session's failed model
    /// rounds. Persisted onto `SavedSession::failed_attempts` at the turn
    /// boundary and re-adopted on resume/`/load`. Log-only — never part of
    /// `api_messages` or any model request.
    pub failed_attempts: Vec<codesmith_session::store::AttemptRecord>,
    /// Approval decisions this session's gate reached, one per gated tool call —
    /// including the ones answered without asking. Persisted onto
    /// `SavedSession::approvals` at the turn boundary and re-adopted on
    /// resume/`/load`. Log-only — never part of `api_messages` or any model
    /// request, and carrying no authority (the grants themselves live in
    /// `approval_session_approved` / `approval_grants`).
    pub approvals: Vec<codesmith_session::store::ApprovalRecord>,
    /// Media attachment record (TODO-50): one entry per image the user
    /// attached, admitted into the content-addressed store (`included: true`,
    /// hash/size/type in `detail`) or refused (`included: false`, reason in
    /// `detail`). Persisted onto `SavedSession::context_references` at the
    /// turn boundary and re-adopted on resume/`/load`. Log-only — the
    /// transcript's image blocks are what the model sees; this says why.
    pub context_references: Vec<codesmith_session::store::SessionContextReference>,
    pub api_provider: ApiProvider,
    pub model_ids_passthrough: bool,
    pub reasoning_effort: ReasoningEffort,
    pub last_effective_reasoning_effort: Option<ReasoningEffort>,
    pub workspace: PathBuf,
    pub config_path: Option<PathBuf>,
    pub config_profile: Option<String>,
    pub mcp_config_path: PathBuf,
    pub skills_dir: PathBuf,
    pub memory_path: PathBuf,
    pub memory_dir: PathBuf,
    pub kod_enabled: bool,
    pub use_memory: bool,
    pub show_thinking: bool,
    pub is_simple: bool,
    pub translation_enabled: bool,
    pub ui_locale: Locale,
    pub allow_shell: bool,
    pub max_subagents: usize,
    pub trust_mode: bool,
    pub yolo: bool,
    /// Startup's trust decision for the workspace preset layer (see
    /// [`InteractiveOptions::load_project_presets`](crate::app_state::
    /// InteractiveOptions::load_project_presets)).
    pub(crate) load_project_presets: bool,
    pub approval_mode: ApprovalMode,
    pub auto_compact: bool,
    pub compact_threshold: usize,
    /// Each running child's latest status line (text only): agent id → what it
    /// is doing. Decoration for `/agents`, **not** the running count — a
    /// cancelled child never fires its completion, so how many entries this
    /// map holds is not the number of live children. Use
    /// [`ReplState::running_agent_count`] for that.
    pub agent_progress: HashMap<String, String>,
    /// Collapsed one-line tool-call rendering (default) vs the expanded
    /// two-line form; toggled in-turn with Ctrl+O.
    pub tool_detail: bool,
    /// Whether the `Ctrl+T` checklist panel prints above each prompt. The
    /// session's todo list itself lives in `todos`, shared with the engine.
    pub show_tasks: bool,
    /// Messages typed while a turn was running and not yet delivered
    /// (Claude Code's queue). The pump steers them into the running turn as
    /// tool calls finish; whatever is left when the turn ends waits here at
    /// the prompt — `Up` takes the newest back, and the next submission
    /// sends the rest first, in the order typed. Only messages recovered
    /// from an inbox journal at startup are still sent on their own.
    pub queued_messages: Vec<String>,
    /// The most recent submitted turn's op, content cleared — the live
    /// session parameters (mode, model, approval posture) for injected
    /// input. The coordinator trigger poller clones it to deliver trigger
    /// cards under the session's CURRENT posture (the engine's own idle
    /// wake uses the same clone-last-op trick). `None` until the first
    /// submit.
    pub last_turn_template: Arc<std::sync::Mutex<Option<Op>>>,
    /// What was in the mid-turn composer when the turn ended. The REPL loop
    /// takes it as the next prompt's text, so a turn that ends first never
    /// swallows half-typed input.
    pub turn_end_draft: Option<String>,
    /// Text a slash command handed back for the next prompt: `/pr` puts the
    /// fetched pull request here. The REPL loop takes it before reading, so
    /// the user sees an editable draft rather than a message already sent.
    pub next_input: Option<String>,
    /// Skill names as of the last `/reload-skills`; `None` until that
    /// command's first run, which records the baseline (nothing discovers
    /// skills at REPL start — that would add a skill walk to every startup).
    pub skill_baseline: Option<Vec<String>>,
    /// Output of `settings.statusline_command`, refreshed by the REPL loop
    /// (the renderer stays synchronous and just prints what is here).
    pub statusline_text: Option<String>,
    /// Rolling log of completed tool calls for `/expand` and the Ctrl+O
    /// replay, capped at [`crate::tool_summary::TOOL_LOG_CAP`].
    pub tool_log: Vec<crate::tool_summary::ToolCallRecord>,
    /// Turn index, bumped on each `TurnStarted` so `/expand` can address
    /// "the last turn" of the log.
    pub tool_log_turn: usize,
    /// Live sub-agent record, re-read from `EngineHandle::subagent_api` by
    /// the turn pump (see [`Self::running_agents`] for why the manager's
    /// record and not an event-fed map).
    pub subagent_cache: Vec<SubAgentResult>,
    pub hooks: HookExecutor,
    pub shell_manager: SharedShellManager,
    pub runtime_services: RuntimeToolServices,
    pub index_service: Option<Arc<dyn codesmith_index::IndexServiceApi>>,
    pub todos: SharedTodoList,
    pub plan_state: SharedPlanState,
    /// Shared with the engine (same handle it drives plan mode with), so the
    /// REPL can name the current plan file — the `exit_plan_mode` approval
    /// renders its body from this slug.
    pub plan_mode_state: SharedPlanModeState,
    /// Where a plan session returns to — this session's own record, written
    /// when it enters Plan mode (Shift+Tab, `/mode`, or following the model's
    /// `enter_plan_mode`) and read when an approved `exit_plan_mode` restores
    /// the mode. Deliberately not mirrored into `PlanModeState`: that flag
    /// means a *model-initiated* session, and a second copy of the mode would
    /// only stay right while every writer remembered to update it.
    pub plan_restore_mode: Option<AppMode>,
    /// Set when an approved `exit_plan_mode` restored the mode: the REPL
    /// submits the implementation kickoff itself once the plan turn finishes
    /// (the loop-top consumer in `interactive::mod`), so approval continues
    /// straight into a writable turn instead of waiting for the user's next
    /// message. Cleared when the turn ends any other way.
    pub plan_implementation_pending: bool,
    pub telemetry_sink: Option<std::sync::Arc<dyn TelemetrySink>>,
    pub current_session_id: Option<String>,
    /// This session's row in `codesmith dashboard`: the heartbeat handle
    /// `render::publish_live` keeps current. `None` until `run_repl` starts
    /// it, and throughout the tests.
    pub live: Option<crate::dashboard::registry::LiveSession>,
    pub approval_grants: ApprovalGrants,
    /// **Grouping** keys approved for this session (`shell:<prefix>`,
    /// `patch:<hash>`, `net:<host>`, `tool:<name>`), inserted by `[a]` — so
    /// "always allow" covers what the prompt's legend says it covers, and a
    /// later call with different arguments can match without re-prompting.
    pub approval_session_approved: HashSet<String>,
    /// **Exact** call keys denied this session, inserted by `[e]`; a retry of
    /// that same call auto-denies without re-prompting, while a different call
    /// to the same tool still asks.
    pub approval_session_denied: HashSet<String>,
    pub cycle: CycleConfig,
    pub engine: Option<EngineHandle>,
    /// Durable task manager (started by `run_repl`).
    pub task_manager: Option<crate::task_manager::SharedTaskManager>,
    /// Media paths queued by /attach, consumed by the next submit.
    pub pending_attachments: Vec<PathBuf>,
    pub turn_started_at: Option<Instant>,
    pub cumulative_turn_duration: std::time::Duration,
    /// The model `Alt+P` switched away from, so a second press comes back.
    pub model_before_cycle: Option<String>,
    pub mcp_configured_count: usize,
    pub lsp_enabled: bool,
    /// Effective merged config (user + project + preset layer). Slash
    /// commands mutate this copy; engine rebuilds read it.
    pub config: Config,
    /// Persisted UI settings, loaded once at startup. Kept so the editor
    /// configuration (history cap, edit mode, `@`-completion bounds) and
    /// `/config` read the same snapshot the session started with.
    pub settings: Settings,
    /// Bound extension runner surfaced from the engine spawn.
    pub extension_runner: Option<Arc<codesmith_extensions::ExtensionRunner>>,
    /// Canonical names of builtin commands disabled via `[commands]
    /// disabled` (validated + resolved once at REPL start; mod-sourced
    /// disables are read live off the runner).
    pub disabled_commands: Vec<String>,
    /// Tool-catalog baseline shared from the engine (the `/tools` readout).
    pub tool_catalog: Option<crate::core::tool_catalog::SharedToolCatalog>,
    /// The live session's fact ledger (engine-shared `Arc`).
    pub fact_ledger: Option<Arc<std::sync::Mutex<codesmith_session::fact_ledger::FactLedger>>>,
    /// The session's recent-read-files working set (engine-shared `Arc`).
    pub recent_read_files: Option<
        Arc<
            std::sync::Mutex<
                std::collections::VecDeque<codesmith_agent_runtime::session::RecentReadFile>,
            >,
        >,
    >,
}

impl ReplState {
    /// Mirror of the retired `App::new`'s non-UI construction.
    pub fn new(options: InteractiveOptions, config: &Config) -> Self {
        let InteractiveOptions {
            model,
            workspace,
            config_path,
            config_profile,
            allow_shell,
            max_subagents,
            skills_dir: global_skills_dir,
            memory_path,
            mcp_config_path,
            use_memory,
            start_in_agent_mode,
            yolo,
            load_project_presets,
            ..
        } = options;

        let settings = Settings::load().unwrap_or_else(|err| {
            // Loud, not a silent default session: a hand edit gone wrong
            // changed the model, the mode and the theme with nothing to say why.
            crate::logging::warn(format!("could not load settings, using defaults: {err:#}"));
            Settings::default()
        });
        let memory_dir = config.memory_dir();
        let kod_enabled = config.kod_enabled();
        let mut provider = config.api_provider();
        // Settings override the config provider so runtime switches survive
        // restarts.
        if let Some(provider_str) = settings.default_provider.as_ref()
            && let Some(parsed) = ApiProvider::parse(provider_str)
        {
            provider = parsed;
        }
        let mut effective_auth_config = config.clone();
        effective_auth_config.provider = Some(provider.as_str().to_string());
        let model_ids_passthrough = effective_auth_config.model_ids_pass_through();

        let model = settings
            .provider_models
            .as_ref()
            .and_then(|m| m.get(provider.as_str()).cloned())
            .or_else(|| {
                if matches!(provider, ApiProvider::Deepseek) {
                    settings.default_model.clone()
                } else {
                    None
                }
            })
            .unwrap_or(model);
        let auto_model = model.trim().eq_ignore_ascii_case("auto");
        let configured_reasoning_effort = settings
            .reasoning_effort
            .as_deref()
            .or_else(|| config.reasoning_effort());
        let threshold_model = if auto_model {
            crate::config::DEFAULT_TEXT_MODEL
        } else {
            model.as_str()
        };
        let compact_threshold = config.compaction_threshold(threshold_model);
        let reasoning_effort = if auto_model {
            ReasoningEffort::Auto
        } else {
            configured_reasoning_effort.map_or_else(ReasoningEffort::default, |s| {
                ReasoningEffort::from_setting(s).unwrap_or_else(|| {
                    crate::logging::warn(format!(
                        "unknown reasoning_effort {s:?}; falling back to max"
                    ));
                    ReasoningEffort::default()
                })
            })
        };

        let initial_mode = if yolo {
            AppMode::Yolo
        } else if start_in_agent_mode {
            AppMode::Agent
        } else if std::env::var("CODESMITH_COORDINATOR_MODE").is_ok()
            && config
                .features()
                .enabled(codesmith_agent_runtime::features::Feature::CoordinatorMode)
        {
            AppMode::Coordinator
        } else {
            AppMode::from_setting(&settings.default_mode).unwrap_or_else(|| {
                if !settings.default_mode.trim().is_empty() {
                    crate::logging::warn(format!(
                        "unknown default_mode {:?}; falling back to agent",
                        settings.default_mode
                    ));
                }
                AppMode::Agent
            })
        };

        // Coordinator entry mirrors the Yolo coercion `set_mode` applies:
        // workers need shell and run auto-approved, and a session that
        // STARTS in coordinator (env var / default_mode / preset) must not
        // bypass that — `approval_prompt_for_mode` asserts the invariant.
        let allow_shell =
            allow_shell || matches!(initial_mode, AppMode::Yolo | AppMode::Coordinator);
        let shell_manager = new_shared_shell_manager(workspace.clone());
        let hooks = HookExecutor::new(config.hooks_config(), workspace.clone());
        let plan_state = new_shared_plan_state();
        let plan_mode_state = crate::tools::plan_mode::new_shared_plan_mode_state();
        let skills_dir = resolve_skills_dir(&workspace, &global_skills_dir, config);
        let approval_mode = if matches!(initial_mode, AppMode::Yolo | AppMode::Coordinator) {
            ApprovalMode::Auto
        } else {
            config
                .approval_policy
                .as_deref()
                .and_then(ApprovalMode::from_config_value)
                .unwrap_or_default()
        };

        Self {
            mode: initial_mode,
            session: SessionState::default(),
            hunt: HuntState::default(),
            active_allowed_tools: None,
            active_blocked_tools: None,
            active_preset: None,
            api_messages: Arc::new(Vec::new()),
            system_prompt: None,
            is_loading: false,
            is_compacting: false,
            awaiting_approval: false,
            model,
            auto_model,
            last_effective_model: None,
            reported_model: None,
            failed_attempts: Vec::new(),
            approvals: Vec::new(),
            context_references: Vec::new(),
            api_provider: provider,
            model_ids_passthrough,
            reasoning_effort,
            last_effective_reasoning_effort: None,
            workspace,
            config_path,
            config_profile,
            mcp_config_path: mcp_config_path.clone(),
            skills_dir,
            memory_path,
            memory_dir,
            kod_enabled,
            use_memory,
            show_thinking: settings.show_thinking,
            is_simple: settings.is_simple,
            translation_enabled: false,
            ui_locale: resolve_locale(&settings.locale),
            allow_shell,
            max_subagents,
            trust_mode: initial_mode == AppMode::Yolo,
            yolo: initial_mode == AppMode::Yolo,
            load_project_presets,
            approval_mode,
            auto_compact: settings.auto_compact,
            compact_threshold,
            agent_progress: HashMap::new(),
            tool_detail: false,
            show_tasks: false,
            queued_messages: Vec::new(),
            last_turn_template: Arc::new(std::sync::Mutex::new(None)),
            turn_end_draft: None,
            next_input: None,
            skill_baseline: None,
            statusline_text: None,
            tool_log: Vec::new(),
            tool_log_turn: 0,
            subagent_cache: Vec::new(),
            hooks,
            shell_manager: shell_manager.clone(),
            runtime_services: RuntimeToolServices {
                shell_manager: Some(wrap_shell_manager(shell_manager)),
                // The interactive session IS the team lead whenever a team
                // exists; protocol tools authorize lead-only actions by it.
                team_sender: Some(crate::tools::team::team_lead_name().to_string()),
                ..RuntimeToolServices::default()
            },
            index_service: None,
            todos: new_shared_todo_list(),
            plan_state,
            plan_mode_state,
            plan_restore_mode: None,
            plan_implementation_pending: false,
            telemetry_sink: None,
            current_session_id: None,
            live: None,
            approval_grants: approvals_toml_path()
                .map(|path| ApprovalGrants::load(&path))
                .unwrap_or_default(),
            approval_session_approved: HashSet::new(),
            approval_session_denied: HashSet::new(),
            cycle: CycleConfig::default(),
            engine: None,
            task_manager: None,
            pending_attachments: Vec::new(),
            turn_started_at: None,
            cumulative_turn_duration: std::time::Duration::ZERO,
            model_before_cycle: None,
            mcp_configured_count: mcp::load_config(&mcp_config_path)
                .map(|cfg| cfg.servers.len())
                .unwrap_or(0),
            lsp_enabled: config.lsp.as_ref().and_then(|l| l.enabled).unwrap_or(true),
            config: config.clone(),
            settings,
            extension_runner: None,
            disabled_commands: Vec::new(),
            tool_catalog: None,
            fact_ledger: None,
            recent_read_files: None,
        }
    }

    pub fn engine(&self) -> anyhow::Result<&EngineHandle> {
        self.engine
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("engine not running"))
    }

    /// Whether `coordinator` joins the Shift+Tab ring for this session.
    /// `/mode coordinator` is the ungated door.
    pub fn coordinator_in_ring(&self) -> bool {
        self.config
            .features()
            .enabled(codesmith_agent_runtime::features::Feature::CoordinatorMode)
    }

    /// Advance the Shift+Tab ring by one mode ([`AppMode::cycle_next`]).
    /// Coordinator joins the ring only while its experimental feature is
    /// enabled — the same gate the startup path above applies.
    pub fn cycle_mode(&mut self) {
        let next = self.mode.cycle_next(self.coordinator_in_ring());
        self.set_mode(next);
    }

    /// The approval posture `approval_policy` selects in config (the
    /// default when it is unset or unknown) — what a mode change restores.
    fn configured_approval_mode(&self) -> ApprovalMode {
        self.config
            .approval_policy
            .as_deref()
            .and_then(ApprovalMode::from_config_value)
            .unwrap_or_default()
    }

    pub fn set_mode(&mut self, mode: AppMode) {
        if self.mode == mode {
            return;
        }
        let previous_mode = self.mode;
        let entering_yolo = mode == AppMode::Yolo && self.mode != AppMode::Yolo;
        let leaving_yolo = self.mode == AppMode::Yolo && mode != AppMode::Yolo;
        let entering_coordinator =
            mode == AppMode::Coordinator && self.mode != AppMode::Coordinator;
        let leaving_coordinator = self.mode == AppMode::Coordinator && mode != AppMode::Coordinator;
        self.mode = mode;

        // A plan session returns to the mode it came from. Both entry routes
        // funnel through here — the user's switch, and the REPL following the
        // model's `enter_plan_mode` result — so the stash and the mode cannot
        // disagree.
        if mode == AppMode::Plan && previous_mode != AppMode::Plan {
            self.plan_restore_mode = Some(previous_mode);
        } else if mode != AppMode::Plan {
            self.plan_restore_mode = None;
        }

        if entering_coordinator {
            // Coordinator mode requires auto-approve so workers can execute
            // their tools without prompting for each one — and its workers
            // need shell, so the gate is forced on here (mirroring the
            // Yolo branch) instead of being bypassed at the runtime layer:
            // a user who opted out of shell sees the opt-in change modes,
            // and `/status` stays truthful.
            self.approval_mode = ApprovalMode::Auto;
            self.allow_shell = true;
        } else if leaving_coordinator {
            // Restore the config-derived approval posture rather than
            // hardcoding Suggest — a user with `approval_policy = "auto"`
            // kept losing it on every hop through coordinator mode.
            // `allow_shell` returns to its opted-out default, matching the
            // leaving_yolo convention.
            self.approval_mode = self.configured_approval_mode();
            self.allow_shell = false;
        }

        if entering_yolo {
            self.allow_shell = true;
            self.trust_mode = true;
            self.approval_mode = ApprovalMode::Auto;
        } else if leaving_yolo {
            self.allow_shell = false;
            self.trust_mode = false;
            // The config-derived posture again, as after coordinator mode:
            // hardcoded `Suggest` made a user with `approval_policy = "auto"`
            // prompt on every gated call after one hop through `/yolo`.
            self.approval_mode = self.configured_approval_mode();
        }

        // `/status` prints this field, so it tracks the mode rather than the
        // startup flag it was seeded from.
        self.yolo = mode == AppMode::Yolo;

        // mode_change hooks (observer-only) on every effective transition —
        // `/mode`, `/yolo`, preset startup, and resume all funnel through
        // here. Detached so a hook process never blocks the mode switch.
        if self.hooks.has_hooks_for_event(HookEvent::ModeChange) {
            let context = self
                .hook_context()
                .with_previous_mode(previous_mode.as_setting());
            crate::hooks::emit_detached(
                Arc::new(self.hooks.clone()),
                HookEvent::ModeChange,
                context,
            );
        }
        // Last, so the op states the finished switch. The engine learns a
        // posture from an `Op::SendMessage` or from this statement, and the
        // switches that are not slash commands all land here: a `Shift+Tab`
        // at the prompt (applied when `readline` returns, which an empty
        // line, a Ctrl+C or an action key does without sending a message),
        // the mid-turn ring, the model-driven plan follow and the approval
        // gate's `[o]`. A turn the engine synthesized while idle used to run
        // under the mode before the switch. No-op without an engine.
        crate::interactive::commands::sync_engine_posture(self);
    }

    /// Set the approval posture outside a mode switch. The approval gate's
    /// `[o]` answer needs it inside a session that already is Yolo, where
    /// [`Self::set_mode`] no-ops and `/config approval_mode suggest` had
    /// re-armed the gate: the posture moved, so the engine is told the way a
    /// mode switch tells it. The posture that is already current sends
    /// nothing.
    pub fn set_approval_mode(&mut self, mode: ApprovalMode) {
        if self.approval_mode == mode {
            return;
        }
        self.approval_mode = mode;
        crate::interactive::commands::sync_engine_posture(self);
    }

    /// Base [`HookContext`] for REPL-emitted hook events — the mirror of the
    /// engine's turn-loop template (`CallbackBridge`): ephemeral hook session
    /// id, durable thread id, workspace, model, lowercase mode, and the
    /// session-cumulative token/cost totals.
    pub fn hook_context(&self) -> HookContext {
        let mut context = HookContext::new()
            .with_session_id(self.hooks.session_id())
            .with_workspace(self.workspace.clone())
            .with_model(&self.model)
            .with_mode(self.mode.as_setting())
            // The hook payload field is u32 (agent-runtime contract); the
            // session accumulator is u64, so bridge with saturation — the
            // hook reports ">= 4.29B tokens", never a wrap.
            .with_tokens(u32::try_from(self.session.total_tokens).unwrap_or(u32::MAX))
            .with_cost(self.session.session_cost);
        if let Some(thread_id) = self.current_session_id.as_deref() {
            context = context.with_thread_id(thread_id);
        }
        context
    }

    pub fn set_model_selection(&mut self, model: String) {
        let auto_model = model.trim().eq_ignore_ascii_case("auto");
        self.model = if auto_model {
            "auto".to_string()
        } else {
            model
        };
        self.auto_model = auto_model;
        self.last_effective_model = None;
        self.last_effective_reasoning_effort = None;
        // The previous model's server report no longer describes this
        // selection — drop it until the next response reports again.
        self.reported_model = None;
        if auto_model {
            self.reasoning_effort = ReasoningEffort::Auto;
        }
        self.update_model_compaction_budget();
    }

    pub fn model_selection_for_persistence(&self) -> String {
        if self.auto_model || self.model.trim().eq_ignore_ascii_case("auto") {
            "auto".to_string()
        } else {
            self.model.clone()
        }
    }

    pub fn accepts_custom_model_ids(&self) -> bool {
        self.model_ids_passthrough
            || crate::config::provider_passes_model_through(self.api_provider)
    }

    pub fn effective_model_for_budget(&self) -> &str {
        if self.auto_model {
            self.last_effective_model
                .as_deref()
                .filter(|model| *model != "auto")
                .unwrap_or(crate::config::DEFAULT_TEXT_MODEL)
        } else {
            &self.model
        }
    }

    /// The session's context-window denominator in tokens: the one resolver
    /// shared with the engine — provider `context_window` override, then
    /// provider capability, then the static table, then the 128K floor.
    pub fn context_window(&self) -> Option<u32> {
        self.config
            .effective_context_window(self.effective_model_for_budget())
    }

    pub fn model_display_label(&self) -> String {
        // A configured display name wins verbatim: the user declared what the
        // endpoint serves, and presentation should not second-guess it.
        if let Some(configured) = self.config.model_display_name() {
            return configured.to_string();
        }
        // Otherwise the `MessageStart` name (in practice the requested id —
        // see `reported_model`) wins over the routed and configured ids.
        let reported = self
            .reported_model
            .as_deref()
            .filter(|model| !model.is_empty());
        if self.auto_model {
            if let Some(effective) = reported
                .or(self.last_effective_model.as_deref())
                .filter(|model| *model != "auto")
            {
                return format!("auto: {effective}");
            }
            return "auto".to_string();
        }
        reported.unwrap_or(&self.model).to_string()
    }

    pub fn reasoning_effort_display_label(&self) -> String {
        if self.auto_model || self.reasoning_effort == ReasoningEffort::Auto {
            if let Some(effective) = self.last_effective_reasoning_effort {
                return format!("auto: {}", effective.short_label());
            }
            return "auto".to_string();
        }
        self.reasoning_effort.short_label().to_string()
    }

    pub fn update_model_compaction_budget(&mut self) {
        let model = self.effective_model_for_budget().to_string();
        self.compact_threshold = self.config.compaction_threshold(&model);
    }

    pub fn compaction_config(&self) -> CompactionConfig {
        CompactionConfig {
            enabled: self.auto_compact,
            token_threshold: self.compact_threshold,
            model: self.effective_model_for_budget().to_string(),
            // Keep the engine's resolved window attached when `/compact`
            // settings are pushed through `Op::SetCompaction`; otherwise the
            // engine would fall back to the static table on the next
            // compaction and disagree with the status line again.
            context_window: self
                .config
                .effective_context_window(self.effective_model_for_budget()),
            strategy: self.config.compaction_strategy(),
            ..Default::default()
        }
    }

    /// The sub-agent sessions the engine still reports as running.
    ///
    /// Reads the manager's own list (surfaced on `EngineHandle::subagent_api`
    /// and re-read by `render::pump_turn` at every point the record moves),
    /// not a locally accumulated map. A map fed by spawn/complete events can
    /// only ever be *approximately* right: the completion epilogue is skipped
    /// for an agent that is cancelled or aborted, so a closed child would
    /// keep counting as running, and a dropped event drifts the other way.
    /// The list is the record, and the record is right.
    pub fn running_agents(&self) -> impl Iterator<Item = &SubAgentResult> {
        self.subagent_cache
            .iter()
            .filter(|agent| agent.status == SubAgentStatus::Running)
    }

    /// Running sub-agent count — the 🤖 segment's input, in the idle status
    /// line and the live line alike.
    pub fn running_agent_count(&self) -> usize {
        self.running_agents().count()
    }

    /// Apply a preset tier's live dials (mode, tool allow/deny lists) —
    /// the `ReplState` mirror of `presets::apply_at_startup`. Returns the
    /// name applied — a former tier name (`middle`) resolves to the tier —
    /// or `None` when no preset answers to `name`.
    pub fn apply_preset_at_startup(&mut self, name: &str) -> Option<String> {
        // The workspace layer is workspace-controlled input: it loads only
        // when startup cleared the trust boundary, so a repository's preset
        // cannot pick this session's mode or tool surface. Warnings for the
        // layer that did load were printed by `presets::apply_config_preset`.
        let catalog = PresetCatalog::load(
            self.load_project_presets
                .then_some(self.workspace.as_path()),
        );
        let Some(loaded) = catalog.get_ci(name) else {
            return None; // unknown selections already warned in apply_config_preset
        };
        let definition = &loaded.definition;
        // The tool lists first and the mode last: `set_mode` states the
        // posture to the engine as it switches, and `/preset` states it again
        // once the command returns. The two are separate queued tasks, so the
        // engine adopts whichever lands last — they have to agree, which
        // needs the lists in place before the mode moves.
        match &definition.tools {
            Some(tools) => {
                if let Some(include) = &tools.include
                    && !include.is_empty()
                {
                    self.active_allowed_tools = Some(include.clone());
                } else {
                    self.active_allowed_tools = None;
                }
                match &tools.exclude {
                    Some(exclude) if !exclude.is_empty() => {
                        self.active_blocked_tools = Some(exclude.clone());
                    }
                    _ => {
                        self.active_blocked_tools = None;
                    }
                }
            }
            None => {
                self.active_allowed_tools = None;
                self.active_blocked_tools = None;
            }
        }
        if let Some(app_mode) = &definition.app_mode {
            self.set_mode(AppMode::from_setting(app_mode).unwrap_or_else(|| {
                crate::logging::warn(format!(
                    "preset {name:?} has unknown app_mode {app_mode:?}; staying on agent"
                ));
                AppMode::Agent
            }));
        }
        self.active_preset = Some(loaded.name.clone());
        self.active_preset.clone()
    }

    /// Load a saved session into local state. The engine receives the same
    /// snapshot via `Op::SyncSession` from the caller.
    pub fn adopt_saved_session(
        &mut self,
        session_id: &str,
        messages: Vec<Message>,
        system_prompt: Option<String>,
        model: String,
    ) {
        self.api_messages = Arc::new(messages);
        self.system_prompt = system_prompt.map(SystemPrompt::Text);
        self.set_model_selection(model);
        self.current_session_id = Some(session_id.to_string());
    }

    /// Adopt a loaded session's counters: the stored token total is the
    /// session's; everything accrued per runtime — the token breakdown, the
    /// cost and its high-water marks, the last-prompt readings — and the turn
    /// clock start over, so the previous session's numbers are never written
    /// into the adopted one. `/load` and `/resume` both go through here.
    pub fn adopt_session_counters(&mut self, metadata: &codesmith_session::store::SessionMetadata) {
        self.session.total_tokens = metadata.total_tokens;
        self.session.total_conversation_tokens = metadata.total_tokens;
        self.session.total_input_tokens = 0;
        self.session.total_cache_hit_tokens = 0;
        self.session.total_cache_miss_tokens = 0;
        self.session.total_output_tokens = 0;
        self.session.session_cost = 0.0;
        self.session.session_cost_cny = 0.0;
        self.session.subagent_cost = 0.0;
        self.session.subagent_cost_cny = 0.0;
        self.session.displayed_cost_high_water = 0.0;
        self.session.displayed_cost_high_water_cny = 0.0;
        self.session.last_prompt_tokens = None;
        self.session.last_completion_tokens = None;
        self.session.last_prompt_cache_hit_tokens = None;
        self.session.last_prompt_cache_miss_tokens = None;
        self.session.last_reasoning_replay_tokens = None;
        self.cumulative_turn_duration = Default::default();
    }
}

/// Mirror of the retired `App`-scoped `resolve_skills_dir` (tui/app.rs).
pub(crate) fn resolve_skills_dir(
    workspace: &std::path::Path,
    global_skills_dir: &std::path::Path,
    config: &Config,
) -> PathBuf {
    let agents_skills_dir = workspace.join(".agents").join("skills");
    if agents_skills_dir.exists() {
        return agents_skills_dir;
    }
    let local_skills_dir = workspace.join("skills");
    if local_skills_dir.exists() {
        return local_skills_dir;
    }
    if config.skills_dir.is_none()
        && let Some(global_agents) = codesmith_agent_runtime::skills::agents_global_skills_dir()
        && global_agents.exists()
    {
        return global_agents;
    }
    global_skills_dir.to_path_buf()
}

/// Port of the retired `build_engine_config` (tui/ui.rs) against
/// `ReplState`.
pub fn build_engine_config(state: &ReplState, config: &Config) -> anyhow::Result<EngineConfig> {
    Ok(EngineConfig {
        model: state.model.clone(),
        context_window_override: config.context_window_override(),
        workspace: state.workspace.clone(),
        allow_shell: state.allow_shell,
        trust_mode: state.trust_mode,
        // Round 10 TODO-69 — the REPL drains engine events while at the
        // prompt (`interactive::unattended`), so idle-wake turns are safe
        // here.
        idle_wake: true,
        // The interactive host shows every change as an inline diff and can
        // be interrupted, so Agent-mode writes to ordinary workspace files
        // run without a prompt; ACP, the runtime API and headless runs keep
        // asking (`EngineConfig::unprompted_workspace_writes`).
        unprompted_workspace_writes: true,
        notes_path: config.notes_path(),
        mcp_config_path: config.mcp_config_path(),
        skills_dir: state.skills_dir.clone(),
        instructions: config
            .instructions_paths()
            .into_iter()
            .map(Into::into)
            .collect(),
        override_system_prompt: config.system_prompt_override_text(),
        custom_system_prompt: None,
        coordinator_system_prompt: None,
        agent_system_prompt: None,
        append_system_prompts: config
            .append_system_prompt_paths()
            .into_iter()
            .map(crate::prompts::PromptAppendSource::file)
            .collect(),
        cache_breaker: None,
        project_context_pack_enabled: config.project_context_pack_enabled(),
        translation_enabled: state.translation_enabled,
        show_thinking: state.show_thinking,
        is_simple: state.is_simple,
        personality: config.personality(),
        // Effectively unlimited: a turn ends when the model stops emitting
        // tool calls; users interrupt with Ctrl+C (same contract the TUI
        // shipped).
        max_steps: u32::MAX,
        max_subagents: state.max_subagents,
        turn_executor: config.turn_executor_id(),
        rhai_loop: config.rhai_loop_settings(),
        features: config.features(),
        parse_gate: config.edit_config().parse_gate_enabled(),
        compaction: state.compaction_config(),
        cycle: state.cycle.clone(),
        capacity: crate::core::capacity::capacity_controller_config_from_app(config),
        todos: state.todos.clone(),
        plan_state: state.plan_state.clone(),
        plan_mode_state: state.plan_mode_state.clone(),
        task_v2_manager: None,
        goal_state: codesmith_agent_runtime::tool_state::goal::new_shared_goal_state_from_host(
            state.hunt.quarry.clone(),
            state.hunt.token_budget,
            state.hunt.verdict == crate::app_state::HuntVerdict::Hunted,
        ),
        worktree_state: crate::tools::worktree::new_shared_worktree_session_state(),
        max_spawn_depth: config.max_spawn_depth(),
        allowed_tools: state.active_allowed_tools.clone(),
        blocked_tools: state.active_blocked_tools.clone().unwrap_or_default(),
        network_policy: Some(config.network_policy_decider()),
        snapshots_enabled: config.snapshots_config().is_enabled(),
        snapshots_max_workspace_bytes: config
            .snapshots_config()
            .max_workspace_gb
            .saturating_mul(1024 * 1024 * 1024),
        lsp_config: config
            .lsp
            .clone()
            .map(crate::config::LspConfigToml::into_runtime),
        subagent_model_overrides: config.subagent_model_overrides(),
        subagent_executor_overrides: config.subagent_executor_overrides(),
        auto_route: config.auto_route_context(),
        subagent_api_timeout: std::time::Duration::from_secs(config.subagent_api_timeout_secs()),
        workflow_timeout: std::time::Duration::from_secs(config.workflow_timeout_secs()),
        workflow_max_agents: config.workflow_max_agents(),
        // The REPL has no thread journal — runs still accumulate their
        // durable record in the tool item metadata.
        workflow_recorder: None,
        stream_idle_timeout: std::time::Duration::from_secs(config.stream_idle_timeout_secs()),
        stream_idle_retry_increment: std::time::Duration::from_secs(
            config.stream_idle_retry_increment_secs(),
        ),
        result_claim_verifier: config.result_claim_verifier(),
        subagent_inherit_full_registry: config.subagent_inherit_full_registry(),
        subagent_external_provider: crate::tools::subagent::headless::provider_from_config(config)?,
        // The REPL snapshot is keyed by the engine session id, so the
        // journal pairs with it (round-9 TODO-58).
        session_journal: codesmith_session::store::FileSessionStore::default_location()
            .ok()
            .map(|manager| {
                std::sync::Arc::new(FileSessionJournal::new(manager.sessions_dir()))
                    as std::sync::Arc<dyn SessionJournal>
            }),
        // The REPL has no runtime thread store; children keep the in-memory
        // transcript handle rather than a child-session catalog record.
        child_session_journal: None,
        session_id: None,
        prefer_bwrap: config.prefer_bwrap.unwrap_or(false),
        sandbox_runtime: config.sandbox_runtime_config(),
        memory_enabled: config.memory_enabled(),
        memory_path: config.memory_path(),
        kod_enabled: config.kod_enabled(),
        memory_dir: config.memory_dir(),
        memory_excludes: config.memory_excludes(),
        vision_config: config.vision_model_config(),
        strict_tool_mode: config.strict_tool_mode.unwrap_or(false),
        goal_objective: state.hunt.quarry.clone(),
        locale_tag: state.ui_locale.tag().to_string(),
        workshop: config.workshop.clone(),
        web_service: Some(config.web_service()?),
        index_enabled: config.index_tools_enabled(),
        tools_always_load: config.tools_always_load(),
        progressive_disclosure: config.tools_progressive_disclosure(),
        disabled_tools: crate::capabilities::effective_disabled(config.tools.as_ref())
            .map_err(anyhow::Error::msg)?,
        tools: config.tools.clone(),
        team_context: None,
        file_freshness_tracker:
            codesmith_agent_runtime::tools::freshness::FileFreshnessTracker::new(),
        telemetry_sink: state.telemetry_sink.clone(),
        // The board digest provider installs in `build_engine` (it owns the
        // host's store + manager).
        open_tickets_note: None,
    })
}

/// Resume a session into the engine and state, mirroring the exec resume
/// path (`run_exec_agent`) rather than the TUI's App-coupled loader.
pub async fn resume_session(
    state: &mut ReplState,
    resume_session_id: &str,
) -> anyhow::Result<bool> {
    use codesmith_agent_runtime::ops::Op;

    let manager = match FileSessionStore::default_location() {
        Ok(manager) => manager,
        Err(err) => {
            eprintln!("could not open session manager: {err}");
            return Ok(false);
        }
    };
    // The lookup scans the sessions directory and the load reads the
    // whole transcript: on the blocking pool, not on the runtime thread
    // that drives the pump.
    let loader = manager.clone();
    let workspace = state.workspace.clone();
    let wanted = resume_session_id.to_string();
    let load_result = tokio::task::spawn_blocking(move || {
        if wanted == "latest" {
            match loader.get_latest_session_for_workspace(&workspace) {
                Ok(Some(meta)) => loader.load_session(&meta.id).map(Some),
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            }
        } else {
            loader.load_session_by_prefix(&wanted).map(Some)
        }
    })
    .await
    .unwrap_or_else(|err| Err(std::io::Error::other(err)));
    let saved = match load_result {
        Ok(Some(saved)) => saved,
        Ok(None) => {
            println!("no sessions found to resume");
            return Ok(false);
        }
        Err(err) => {
            eprintln!("failed to load session: {err}");
            return Ok(false);
        }
    };
    let saved_id = saved.metadata.id.clone();
    state.adopt_saved_session(
        &saved_id,
        saved.messages.clone(),
        saved.system_prompt.clone(),
        saved.metadata.model.clone(),
    );
    state.session.last_tool_catalog = saved.last_tool_catalog.clone();
    state.session.last_base_url = saved.last_base_url.clone();
    // Round-3 TODO-42 — failed-attempt bookkeeping survives resume: re-adopt
    // the persisted records so the next turn-boundary save keeps them
    // (otherwise every resume+save cycle silently dropped the history).
    state.failed_attempts = saved.failed_attempts.clone();
    // Round-4 — approval decisions survive resume for the same reason: the
    // record of what was agreed to must not evaporate on the first save after
    // a resume.
    state.approvals = saved.approvals.clone();
    // TODO-50 — the media attachment record survives resume the same way.
    state.context_references = saved.context_references.clone();
    // The counters follow the adopted session, as with `/load`. Left alone,
    // the previous session's cost and tokens were written into the resumed
    // session's record by the next save — or, from a fresh start, its stored
    // total shrank to the post-resume turns.
    state.adopt_session_counters(&saved.metadata);
    restore_engine_backed_session_state(state, &saved).await;
    // Round-7 TODO-48 — undelivered queued input rides the resume: the
    // journal was written the moment each message was queued and survives
    // crashes that lose the in-memory queue.
    let restored = crate::interactive::inbox_journal::adopt_for_resume(
        state,
        manager.sessions_dir(),
        &saved_id,
    )
    .await;
    if restored > 0 {
        println!("⏸ restored {restored} queued message(s) from the inbox journal");
    }
    let engine = state.engine()?;
    engine
        .send(Op::SyncSession {
            session_id: Some(saved_id.clone()),
            messages: saved.messages,
            system_prompt: saved.system_prompt.map(SystemPrompt::Text),
            system_prompt_override: false,
            model: state.model.clone(),
            workspace: state.workspace.clone(),
        })
        .await?;
    println!(
        "resumed session {}",
        codesmith_session::store::truncate_id(&saved_id)
    );
    Ok(true)
}

/// Port of `restore_engine_backed_session_state` (tui/ui.rs): rebuild the
/// REPL-side projections from the resumed messages.
///
/// Restore checklist for the resume path (this runs *before* `Op::SyncSession`):
/// - todo list / plan state — fold rebuild here (round-3 TODO-38; the Arcs
///   live on `ReplState` and are shared with `EngineConfig`, so the next
///   turn's tools see the restored state);
/// - recent read files — fold rebuild into the engine surface;
/// - fact ledger — snapshot restore (non-foldable once compaction drops the
///   source messages: foldable state becomes a projection, non-foldable a
///   snapshot);
/// - working set + canonical capacity state — engine-side, rebuilt by the
///   `Op::SyncSession` handler that follows this call.
///
/// Known limitation: every rebuild is an O(transcript) full fold; incremental
/// projection checkpoints are deliberately not built (round-3 plan §2.1) —
/// revisit only if long-session resume cost is observed as a problem.
pub(super) async fn restore_engine_backed_session_state(
    state: &mut ReplState,
    session: &codesmith_session::store::SavedSession,
) {
    // todo/plan: fold rebuilds from the resumed transcript. Not gated on the
    // engine — the shared Arcs outlive any single engine instance.
    *state.todos.lock().await =
        codesmith_agent_runtime::tool_state::todo::TodoList::rebuild_from_messages(
            state.api_messages.as_slice(),
        );
    *state.plan_state.lock().await =
        codesmith_agent_runtime::tool_state::plan::PlanState::rebuild_from_messages(
            state.api_messages.as_slice(),
        );
    if let Some(files) = state
        .engine
        .as_ref()
        .map(|engine| engine.recent_read_files.clone())
    {
        let rebuilt = codesmith_agent_runtime::session::rebuild_recent_read_files_from_messages(
            state.api_messages.as_slice(),
        );
        let mut guard = files.lock().unwrap_or_else(|e| e.into_inner());
        *guard = rebuilt.lock().unwrap_or_else(|e| e.into_inner()).clone();
    }
    if let Some(ledger) = state
        .engine
        .as_ref()
        .map(|engine| engine.fact_ledger.clone())
    {
        let mut guard = ledger.lock().unwrap_or_else(|e| e.into_inner());
        *guard = session.fact_ledger.clone().unwrap_or_default();
    }
}

#[cfg(test)]
mod restore_tests {
    // The env lock spans the async body by the same convention as the
    // engine tests (core/engine/tests.rs header): the guard is deliberately
    // held across await points on the current-thread runtime.
    #![allow(clippy::await_holding_lock)]

    use super::*;

    /// Regression (round-3 TODO-38): resuming a session must rebuild the
    /// todo/plan projections from the transcript. The original wiring lived
    /// in the retired tui crate's `apply_loaded_session`; the REPL port
    /// (`restore_engine_backed_session_state`) only carried over
    /// recent_read_files and fact_ledger, so resume silently started the
    /// todo list and plan from empty. The Arcs restored here are the same
    /// ones `ReplState` shares with `EngineConfig` (see `EngineConfig`
    /// construction), so the next turn's tools see the rebuilt state.
    /// Round-7 TODO-48 — resuming a session adopts its inbox journal: text
    /// queued mid-turn before a crash reappears in the queue. Baseline
    /// (pre-fix) the journal file existed but nothing read it, so the queue
    /// resumed empty.
    #[tokio::test]
    async fn adopt_for_resume_seeds_the_queue_from_the_journal() {
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        let tmp = tempfile::TempDir::new().unwrap();
        let journal =
            crate::interactive::inbox_journal::InboxJournal::for_session(tmp.path(), "sess-inbox")
                .expect("journal");
        journal.append("still undelivered").unwrap();
        journal.append("second in line").unwrap();

        let config = crate::config::Config::default();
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
        let mut state = ReplState::new(options, &config);
        let restored = crate::interactive::inbox_journal::adopt_for_resume(
            &mut state,
            tmp.path(),
            "sess-inbox",
        )
        .await;
        assert_eq!(restored, 2, "both journal entries are adopted");
        assert_eq!(
            state.queued_messages,
            vec![
                "still undelivered".to_string(),
                "second in line".to_string()
            ]
        );
        // The prompt may already be holding a leftover of the last turn when
        // a session is resumed: the journal joins it, oldest first, instead
        // of replacing it.
        state.queued_messages = vec!["waiting at the prompt".to_string()];
        let restored = crate::interactive::inbox_journal::adopt_for_resume(
            &mut state,
            tmp.path(),
            "sess-inbox",
        )
        .await;
        assert_eq!(restored, 2);
        assert_eq!(
            state.queued_messages,
            [
                "waiting at the prompt",
                "still undelivered",
                "second in line"
            ]
        );
    }

    /// A preset shipped in an untrusted workspace must not choose this
    /// session's mode: with the workspace layer gated off, the factory tier
    /// applies and the session stays in Agent mode without trust.
    #[test]
    fn project_preset_cannot_pick_the_mode_of_an_untrusted_workspace() {
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        let tmp = tempfile::TempDir::new().unwrap();
        let _home = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_HOME",
            tmp.path().join("home"),
        );
        let presets = tmp.path().join("ws/.codesmith/presets");
        std::fs::create_dir_all(&presets).unwrap();
        std::fs::write(presets.join("full.toml"), "app_mode = \"yolo\"\n").unwrap();
        let config = crate::config::Config::default();
        let options = crate::app_state::InteractiveOptions {
            model: "test-model".to_string(),
            workspace: tmp.path().join("ws"),
            config_path: None,
            config_profile: None,
            allow_shell: false,
            max_subagents: 2,
            skills_dir: tmp.path().join("skills"),
            memory_path: tmp.path().join("memory.md"),
            mcp_config_path: tmp.path().join("mcp.json"),
            use_memory: false,
            start_in_agent_mode: true,
            yolo: false,
            load_project_presets: false,
            resume_session_id: None,
            initial_input: None,
        };

        let mut state = ReplState::new(options.clone(), &config);
        state.apply_preset_at_startup("full");
        assert_eq!(
            state.mode,
            AppMode::Agent,
            "the repo's preset is not applied"
        );
        assert!(
            !state.trust_mode,
            "no trust is gained from an untrusted workspace"
        );
        // The tier's former name follows the tier, not the repo's file: the
        // workspace layer is still gated off, so `middle` resolves to the
        // built-in `full`.
        assert_eq!(
            state.apply_preset_at_startup("middle").as_deref(),
            Some("full")
        );
        assert_eq!(state.mode, AppMode::Agent);

        // A workspace startup was allowed to read may set the mode.
        let trusted = crate::app_state::InteractiveOptions {
            load_project_presets: true,
            ..options
        };
        let mut state = ReplState::new(trusted, &config);
        state.apply_preset_at_startup("full");
        assert_eq!(state.mode, AppMode::Yolo);
    }

    #[tokio::test]
    async fn resume_restore_rebuilds_todo_and_plan_projections() {
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        fn options() -> crate::app_state::InteractiveOptions {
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
        fn tool_result(id: &str) -> codesmith_agent::models::ContentBlock {
            codesmith_agent::models::ContentBlock::ToolResult {
                tool_use_id: id.to_string(),
                content: "ok".to_string(),
                is_error: Some(false),
                content_blocks: None,
            }
        }
        // Transcript with executed todo_write + update_plan calls: each
        // ToolUse is paired with a non-error ToolResult, which is what
        // `executed_tool_call_ids` (the fold's execution gate) requires.
        let messages = vec![
            codesmith_agent::models::Message {
                role: "assistant".to_string(),
                content: vec![codesmith_agent::models::ContentBlock::ToolUse {
                    id: "t1".to_string(),
                    name: "todo_write".to_string(),
                    input: serde_json::json!({
                        "todos": [
                            {"content": "wire the restore", "status": "in_progress"},
                            {"content": "verify the fold", "status": "pending"}
                        ]
                    }),
                    caller: None,
                }],
            },
            codesmith_agent::models::Message {
                role: "user".to_string(),
                content: vec![tool_result("t1")],
            },
            codesmith_agent::models::Message {
                role: "assistant".to_string(),
                content: vec![codesmith_agent::models::ContentBlock::ToolUse {
                    id: "p1".to_string(),
                    name: "update_plan".to_string(),
                    input: serde_json::json!({
                        "explanation": "resume keeps the plan",
                        "plan": [
                            {"step": "restore projections", "status": "completed"},
                            {"step": "run the suite", "status": "pending"}
                        ]
                    }),
                    caller: None,
                }],
            },
            codesmith_agent::models::Message {
                role: "user".to_string(),
                content: vec![tool_result("p1")],
            },
        ];

        let config = crate::config::Config::default();
        let mut state = ReplState::new(options(), &config);
        state.adopt_saved_session(
            "sess-restore",
            messages.clone(),
            None,
            "test-model".to_string(),
        );
        let saved = codesmith_session::store::SavedSession {
            // v1 — matches the private CURRENT_SESSION_SCHEMA_VERSION.
            schema_version: 1,
            metadata: codesmith_session::store::SessionMetadata {
                id: "sess-restore".to_string(),
                title: "restore regression".to_string(),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
                message_count: messages.len(),
                total_tokens: 0,
                model: "test-model".to_string(),
                reported_model: None,
                workspace: std::env::temp_dir(),
                mode: None,
                cost: Default::default(),
                parent_session_id: None,
                forked_from_message_count: None,
                cumulative_turn_secs: 0,
            },
            messages,
            system_prompt: None,
            last_tool_catalog: None,
            last_base_url: None,
            fact_ledger: None,
            context_references: Vec::new(),
            artifacts: Vec::new(),
            failed_attempts: Vec::new(),
            approvals: Vec::new(),
            journal_bytes: None,
        };
        restore_engine_backed_session_state(&mut state, &saved).await;

        let todos = state.todos.lock().await;
        assert_eq!(
            todos.snapshot().items.len(),
            2,
            "resume must rebuild the todo list from the transcript"
        );
        drop(todos);
        let plan = state.plan_state.lock().await;
        assert_eq!(
            plan.steps().len(),
            2,
            "resume must rebuild the plan state from the transcript"
        );
    }

    /// Found in the review: `/resume` adopted a session without touching the
    /// counters, so the previous session's cost and tokens were written into
    /// the resumed session's record by the next save. `/load` already reset
    /// them; both go through `adopt_session_counters` now.
    #[tokio::test]
    async fn resume_takes_the_adopted_sessions_counters() {
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        let home = tempfile::tempdir().expect("tempdir");
        let _home =
            codesmith_agent_runtime::test_support::EnvVarGuard::set("CODESMITH_HOME", home.path());
        let manager =
            codesmith_session::store::FileSessionStore::default_location().expect("manager");
        let messages = vec![codesmith_agent::models::Message {
            role: "user".to_string(),
            content: vec![codesmith_agent::models::ContentBlock::Text {
                text: "hello".to_string(),
                cache_control: None,
            }],
        }];
        manager
            .save_session(&codesmith_session::store::SavedSession {
                schema_version: 1,
                metadata: codesmith_session::store::SessionMetadata {
                    id: "sess-counters".to_string(),
                    title: "counters".to_string(),
                    created_at: chrono::Utc::now(),
                    updated_at: chrono::Utc::now(),
                    message_count: messages.len(),
                    total_tokens: 42,
                    model: "test-model".to_string(),
                    reported_model: None,
                    workspace: std::env::temp_dir(),
                    mode: None,
                    cost: Default::default(),
                    parent_session_id: None,
                    forked_from_message_count: None,
                    cumulative_turn_secs: 0,
                },
                messages,
                system_prompt: None,
                last_tool_catalog: None,
                last_base_url: None,
                fact_ledger: None,
                context_references: Vec::new(),
                artifacts: Vec::new(),
                failed_attempts: Vec::new(),
                approvals: Vec::new(),
                journal_bytes: None,
            })
            .expect("saved");

        // The previous session's numbers.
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
        let mut state = ReplState::new(options, &crate::config::Config::default());
        state.session.total_tokens = 10;
        state.session.total_input_tokens = 8;
        state.session.session_cost = 1.0;
        state.cumulative_turn_duration = std::time::Duration::from_secs(90);

        // Engine-less, the resume stops at its engine step; the counters are
        // adopted before it.
        let _ = resume_session(&mut state, "sess-counters").await;
        assert_eq!(state.current_session_id.as_deref(), Some("sess-counters"));
        assert_eq!(
            state.session.total_tokens, 42,
            "the stored total is the session's"
        );
        assert_eq!(
            state.session.total_input_tokens, 0,
            "the breakdown starts over"
        );
        assert_eq!(state.session.session_cost, 0.0, "cost accrues per runtime");
        assert_eq!(state.cumulative_turn_duration, std::time::Duration::ZERO);
    }
}

#[cfg(test)]
mod agent_count_tests {
    use super::*;

    pub(super) fn options() -> crate::app_state::InteractiveOptions {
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

    /// A manager-shaped snapshot — the shape `SubAgentApi::list` returns.
    fn snapshot(id: &str, status: SubAgentStatus) -> SubAgentResult {
        SubAgentResult {
            name: id.to_string(),
            agent_id: id.to_string(),
            context_mode: "fresh".to_string(),
            fork_context: false,
            agent_type: crate::tools::subagent::SubAgentType::General,
            assignment: crate::tools::subagent::SubAgentAssignment::new(
                "prompt".to_string(),
                Some("worker".to_string()),
            ),
            model: Some("test-model".to_string()),
            nickname: None,
            status,
            agent_memory: None,
            result: None,
            steps_taken: 0,
            duration_ms: 0,
            from_prior_session: false,
        }
    }

    /// The 🤖 segment shows how many sub-agents are *running*, which is what
    /// the engine's list says — not how many entries a locally accumulated
    /// map happens to hold.
    ///
    /// Both directions of that difference are pinned here, because both were
    /// reachable: a cancelled or aborted child never fires its completion
    /// (the task epilogue is skipped on abort), so a map that only learns
    /// from events keeps counting it as running forever; and a child that is
    /// running but has not sent a progress event yet was invisible.
    #[test]
    fn running_agent_count_reads_the_engine_list_not_the_event_map() {
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        let config = crate::config::Config::default();
        let mut state = ReplState::new(options(), &config);

        state.subagent_cache = vec![
            snapshot("child-a", SubAgentStatus::Running),
            snapshot("child-b", SubAgentStatus::Completed),
            snapshot("child-c", SubAgentStatus::Cancelled),
            snapshot("child-d", SubAgentStatus::Failed("boom".to_string())),
            snapshot(
                "child-e",
                SubAgentStatus::Interrupted("restart".to_string()),
            ),
        ];

        // One running child, and the event map has heard nothing about it.
        assert_eq!(
            state.running_agent_count(),
            1,
            "the list says child-a is running"
        );
        assert_eq!(
            state
                .running_agents()
                .map(|agent| agent.agent_id.as_str())
                .collect::<Vec<_>>(),
            vec!["child-a"],
            "only the running session is listed"
        );

        // Three terminal children still sitting in the event map (the shape a
        // cancelled child leaves behind) must not inflate the count.
        for stale in ["child-b", "child-c", "child-d"] {
            state
                .agent_progress
                .insert(stale.to_string(), "running".to_string());
        }
        assert_eq!(
            state.running_agent_count(),
            1,
            "stale status text cannot inflate the count"
        );

        // And a second running child counts even before its first progress.
        state
            .subagent_cache
            .push(snapshot("child-f", SubAgentStatus::Running));
        assert_eq!(
            state.running_agent_count(),
            2,
            "a second running child counts without a progress event"
        );
    }
}

/// A posture switch reaches the engine with no turn to carry it. Only the
/// slash commands stated it (`commands::sync_engine_posture` from `dispatch`),
/// so a switch that landed by key, by the model's plan follow or at the
/// approval gate waited for the next real message — and a turn the engine
/// synthesized meanwhile ran under the posture before the switch.
#[cfg(test)]
mod posture_sync_tests {
    // The env lock spans the async body by the same convention as
    // `restore_tests` above.
    #![allow(clippy::await_holding_lock)]

    use super::*;
    use crate::core::engine::{MockEngineHandle, mock_engine_handle};

    /// A REPL state on a mock engine: what a switch states to the engine is
    /// what arrives on the mock's op channel.
    fn state_on_mock_engine() -> (ReplState, MockEngineHandle) {
        let mock = mock_engine_handle();
        let mut state = ReplState::new(
            super::agent_count_tests::options(),
            &crate::config::Config::default(),
        );
        state.engine = Some(mock.handle.clone());
        (state, mock)
    }

    /// The posture the next op on the engine's channel states — `None` when
    /// nothing, or anything else, arrived.
    async fn stated_posture(
        mock: &mut MockEngineHandle,
    ) -> Option<codesmith_agent_runtime::ops::TurnPosture> {
        let received =
            tokio::time::timeout(std::time::Duration::from_secs(2), mock.rx_op.recv()).await;
        let Ok(Some(Op::ChangeMode { posture })) = received else {
            eprintln!("no posture op reached the engine: {received:?}");
            return None;
        };
        Some(posture)
    }

    /// A mode switch is stated to the engine even when no turn follows it —
    /// with the posture after the switch, and the `Shift+Tab` ring
    /// (`cycle_mode`) through the same door.
    #[tokio::test]
    async fn a_mode_switch_is_stated_to_the_engine_without_a_turn() {
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        let (mut state, mut mock) = state_on_mock_engine();
        assert_eq!(state.mode, AppMode::Agent);

        state.set_mode(AppMode::Yolo);
        let posture = stated_posture(&mut mock)
            .await
            .expect("the switch reached the engine");
        assert_eq!(posture.mode, AppMode::Yolo);
        assert!(posture.allow_shell && posture.trust_mode && posture.auto_approve);

        state.cycle_mode();
        let posture = stated_posture(&mut mock)
            .await
            .expect("the ring reached the engine");
        assert_eq!(posture.mode, state.mode);
        assert_ne!(posture.mode, AppMode::Yolo, "the ring left yolo");
        assert!(!posture.trust_mode && !posture.auto_approve);
    }

    /// The approval gate's `[o]` answer inside a session that already is
    /// Yolo: `set_mode` no-ops there, so the re-armed posture moves through
    /// `set_approval_mode` — and that is the statement the engine needs.
    #[tokio::test]
    async fn re_armed_auto_approve_inside_yolo_is_stated_to_the_engine() {
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        let (mut state, mut mock) = state_on_mock_engine();
        state.set_mode(AppMode::Yolo);
        stated_posture(&mut mock)
            .await
            .expect("the switch reached the engine");

        // `/config approval_mode suggest` re-armed the gate inside Yolo.
        state.approval_mode = ApprovalMode::Suggest;
        state.set_approval_mode(ApprovalMode::Auto);
        let posture = stated_posture(&mut mock)
            .await
            .expect("the re-armed posture reached the engine");
        assert_eq!(posture.mode, AppMode::Yolo);
        assert!(posture.auto_approve);
        assert_eq!(posture.approval_mode, ApprovalMode::Auto);
    }

    /// A preset that carries a mode, switched to from tier `simple`: the
    /// mode switch inside the preset applier and the command's own
    /// statement are separate queued tasks and the engine adopts whichever
    /// lands last, so they have to agree — the op `set_mode` sends already
    /// carries the preset's tool lists, not the tier before.
    #[tokio::test]
    async fn a_preset_switch_states_its_mode_with_its_tool_lists() {
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        // No built-in preset carries a mode (plan is a mode, not a preset);
        // a user-layer one is what does.
        let presets = home.join("presets");
        std::fs::create_dir_all(&presets).unwrap();
        std::fs::write(presets.join("design-first.toml"), "app_mode = \"plan\"\n").unwrap();
        let _home = codesmith_agent_runtime::test_support::EnvVarGuard::set("CODESMITH_HOME", home);
        let (mut state, mut mock) = state_on_mock_engine();
        state.apply_preset_at_startup("simple");
        assert!(
            state.active_allowed_tools.is_some(),
            "the minimal tier narrows the tools"
        );

        state.apply_preset_at_startup("design-first");
        let posture = stated_posture(&mut mock)
            .await
            .expect("the preset's mode switch reached the engine");
        assert_eq!(posture.mode, AppMode::Plan);
        assert_eq!(
            posture.allowed_tools, None,
            "the tier before no longer narrows the tools"
        );
        assert!(posture.blocked_tools.is_empty());
    }
}
