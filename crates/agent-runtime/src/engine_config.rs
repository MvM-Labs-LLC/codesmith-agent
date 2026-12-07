//! Engine configuration type.
//!
//! [`EngineConfig`] is the portable, terminal-agnostic configuration bundle
//! consumed by the engine. It holds only plain data and shared state types
//! that already live in `codesmith-agent-runtime`; the heavy terminal-coupled
//! runtime services (`RuntimeToolServices`) and `HookExecutor` are
//! deliberately *not* stored here — they are host-injected by the embedding
//! binary (the CLI today, via an `EngineHost`-style struct) so that this type
//! stays free of OS-bridging managers.

use crate::child_journal::ChildSessionJournalFactory;
use codesmith_session::journal::SessionJournal;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::capacity::CapacityControllerConfig;
use crate::compaction::{CompactionConfig, DEFAULT_TEXT_MODEL};
use crate::config_types::{
    AutoRouteContext, DEFAULT_MAX_SUBAGENTS, DEFAULT_SUBAGENT_API_TIMEOUT_SECS, ToolsConfig,
    VisionModelConfig, WorkshopConfig,
};
use crate::host_services::OpenTicketsNote;
use crate::web_service::WebService;

/// Default step budget for the engine's tool loop, consumed by the headless
/// entry points (`run_exec_agent`, `run_team_teammate`) and by embedders
/// starting from [`EngineConfig::default`]. It is NOT a repo-wide budget:
/// the interactive REPL runs uncapped (`max_steps: u32::MAX`),
/// long-running automation threads stay tighter
/// (`AUTOMATION_DEFAULT_MAX_STEPS = 100` in the CLI config), and sub-agents
/// carry their own spawn-budget default in the CLI's subagent tool — hence
/// the specific name. The headless budget deliberately matches this default:
/// an unattended `exec`/team run has no human to cut it short or resume it,
/// so it gets the full engine budget rather than the tighter
/// automation-thread cap.
pub const DEFAULT_ENGINE_MAX_STEPS: u32 = 1024;
/// Default stream idle watchdog budget (P0-1). Long enough that a reasoning
/// model's quiet thinking phase (no text deltas yet, connection healthy)
/// doesn't trip it, short enough that a silently-stalled stream recovers
/// within a couple of minutes via transparent retry.
pub const DEFAULT_STREAM_IDLE_TIMEOUT_SECS: u64 = 120;
/// Default per-retry widening of the stream idle watchdog window (P0-1
/// adaptive retry). A provider silence gap longer than the base window would
/// kill every fixed-window retry in the same silent stretch; widening the
/// window per retry gives each attempt a longer lease. `0` disables the
/// widening (fixed window on every retry).
pub const DEFAULT_STREAM_IDLE_RETRY_INCREMENT_SECS: u64 = 30;
use crate::cycle_manager::CycleConfig;
use crate::features::Features;
use crate::lsp_config::LspConfig;
use crate::prompt_sources::{InstructionSource, PromptAppendSource};
use crate::skills;
use crate::snapshot::DEFAULT_MAX_WORKSPACE_BYTES_FOR_SNAPSHOT;
use crate::subagent::{DEFAULT_MAX_SPAWN_DEPTH, ExternalSubagentProvider};
use crate::telemetry::TelemetrySink;
use crate::tool_state::goal::{SharedGoalState, new_shared_goal_state};
use crate::tool_state::plan::{SharedPlanState, new_shared_plan_state};
use crate::tool_state::plan_mode::{SharedPlanModeState, new_shared_plan_mode_state};
use crate::tool_state::task_v2::SharedTaskV2Manager;
use crate::tool_state::team::SharedTeamContext;
use crate::tool_state::todo::{SharedTodoList, new_shared_todo_list};
use crate::tool_state::worktree::{SharedWorktreeSessionState, new_shared_worktree_session_state};
use codesmith_sandbox::network_policy::NetworkPolicyDecider;
use codesmith_sandbox::runtime::SandboxRuntimeConfig;

/// Configuration for the engine
#[derive(Clone)]
pub struct EngineConfig {
    /// Model identifier to use for responses.
    pub model: String,
    /// Explicit context-window override from the host config (the active
    /// provider's `context_window` key). `None` resolves through
    /// [`crate::config_types::effective_context_window`]'s provider
    /// capability → static table → 128K ladder. The engine resolves the
    /// window once at construction (and again when the model changes) and
    /// every budget/limit reads that value, so the status line and the
    /// engine cannot disagree.
    pub context_window_override: Option<u32>,
    /// Workspace root for tool execution and file operations.
    pub workspace: PathBuf,
    /// Allow shell tool execution when true.
    pub allow_shell: bool,
    /// Enable trust mode (skip approvals) when true.
    pub trust_mode: bool,
    /// Path to the notes file used by the notes tool.
    pub notes_path: PathBuf,
    /// Path to the MCP configuration file.
    pub mcp_config_path: PathBuf,
    /// Directory containing discoverable skills.
    pub skills_dir: PathBuf,
    /// Sources injected as `<instructions source="…">` blocks in the system
    /// prompt (#454). Each entry is either a disk path (read at render time)
    /// or an inline string. Loaded in declared order from the user's
    /// `instructions = [...]` config or constructed by embedders.
    ///
    /// Generalized from `Vec<PathBuf>` so embedders can inject inline content
    /// without staging a disk file. `From<PathBuf>` impl keeps existing callers
    /// working with `.into()` at the call site.
    pub instructions: Vec<InstructionSource>,
    /// Optional full system-prompt override from config/CLI. Replaces the
    /// assembled default prompt; append sections still render after it.
    pub override_system_prompt: Option<String>,
    /// Optional custom system prompt, lower priority than role/runtime override.
    pub custom_system_prompt: Option<String>,
    /// Optional coordinator-specific system prompt override.
    pub coordinator_system_prompt: Option<String>,
    /// Optional agent-specific system prompt override.
    pub agent_system_prompt: Option<String>,
    /// Additional prompt sections appended after the selected prompt base.
    pub append_system_prompts: Vec<PromptAppendSource>,
    /// Dynamic cache breaker appended for debugging provider prefix behavior.
    pub cache_breaker: Option<String>,
    pub project_context_pack_enabled: bool,
    /// When true, the model is instructed to respond in the current locale
    /// and a post-hoc translation layer replaces remaining English output.
    pub translation_enabled: bool,
    /// Whether user-visible transcript rendering shows thinking blocks.
    /// Prompt assembly uses this to avoid localizing hidden reasoning.
    pub show_thinking: bool,
    /// Whether the assistant answers in maximum-compression "simple"
    /// conversation style (the `is_simple` user setting). Prompt assembly
    /// appends a presentation-only style block when true.
    pub is_simple: bool,
    /// Personality overlay applied to the system prompt (the `personality`
    /// config key, `"calm"` or `"playful"`). Voice and tone only — the
    /// engine keeps this on the session context so prompt assembly can
    /// swap the overlay without touching behavior layers.
    pub personality: crate::prompts::Personality,
    /// Maximum number of assistant steps before stopping.
    pub max_steps: u32,
    /// Maximum number of concurrently active subagents.
    pub max_subagents: usize,
    /// Feature flags controlling tool availability.
    pub features: Features,
    /// Pre-write parse gate for file-editing tools (P0-1). Plumbed from
    /// `[edit] parse_gate` in config.toml; defaults to on.
    pub parse_gate: bool,
    /// Auto-compaction settings for long conversations.
    ///
    /// High-level summarization compaction is enabled by default and uses
    /// provider-neutral context-window thresholds. The same config is also used
    /// for the per-tool-result truncation path (`compact_tool_result_for_context`)
    /// and by direct embedders that override compaction behavior.
    pub compaction: CompactionConfig,
    /// Checkpoint-restart cycle settings (issue #124).
    pub cycle: CycleConfig,
    /// Capacity-controller settings.
    pub capacity: CapacityControllerConfig,
    /// Shared Todo list state.
    pub todos: SharedTodoList,
    /// Shared Plan state.
    pub plan_state: SharedPlanState,
    /// Shared plan mode state for model-initiated plan transitions.
    pub plan_mode_state: SharedPlanModeState,
    /// Shared runtime goal state for model-visible goal tools.
    pub goal_state: SharedGoalState,
    /// Idle wake (round 10 TODO-69): when `true` and the op loop is idle (no
    /// turn running), a sub-agent completion parked in the parent-completion
    /// channel synthesizes the next turn, whose pre-request drain delivers
    /// the completion to the model. Hosts that cannot drain the event
    /// channel while idle (exec exits after one turn; embeds) leave this
    /// off — a synthesized turn whose events nobody reads stalls on the
    /// event channel's intentional backpressure. The REPL and the runtime
    /// API threads turn it on.
    pub idle_wake: bool,
    /// Host opt-in for the Agent posture's standing rule on file writes: a
    /// workspace-confined write by `edit_file`, `write_file`, `apply_patch` or
    /// `fim_edit` runs without a prompt while the approval posture is
    /// `Suggest`. Off by default, and only the REPL turns it on — ACP and the
    /// runtime API keep asking so a client that supervises approvals sees
    /// every one (`docs/ACP.md`), and headless runs keep denying gated calls
    /// without `--auto`. What keeps its prompt under the rule is
    /// [`crate::tools::spec::ToolContext::is_unprompted_workspace_write`].
    pub unprompted_workspace_writes: bool,
    /// Host-provided open-ticket digest for coordinator mode's first
    /// request of a turn (the Router's board). `None` outside hosts that
    /// run coordinator sessions with a ticket store (the REPL and runtime
    /// threads; embeds/tests). See `host_services::OpenTicketsNote`.
    pub open_tickets_note: Option<std::sync::Arc<dyn OpenTicketsNote>>,
    /// Shared worktree isolation state for enter_worktree/exit_worktree tools.
    pub worktree_state: SharedWorktreeSessionState,
    /// Maximum sub-agent recursion depth (default 3). See
    /// `SubAgentRuntime::max_spawn_depth`. Override via
    /// `[runtime] max_spawn_depth = N` in `~/.codesmith/config.toml`.
    pub max_spawn_depth: u32,
    /// Per-domain network policy decider (#135). Built once from the config
    /// loaded at engine start and shared across the session; a running
    /// session keeps that snapshot, so `/network allow <host>` — which
    /// rewrites config.toml — applies at the next session start.
    pub network_policy: Option<NetworkPolicyDecider>,
    /// Whether to take side-git workspace snapshots before/after each turn.
    pub snapshots_enabled: bool,
    /// Maximum workspace size (in bytes) before snapshots self-disable on
    /// first init. `0` disables the cap. Resolved from
    /// `[snapshots] max_workspace_gb` × 1 GB at engine construction.
    pub snapshots_max_workspace_bytes: u64,
    /// Post-edit LSP diagnostics injection (#136). When `None`, the engine
    /// constructs a disabled manager so the field is always present.
    pub lsp_config: Option<LspConfig>,
    /// Task V2 manager for conversation-scoped task tracking.
    pub task_v2_manager: Option<SharedTaskV2Manager>,
    /// Per-role/type sub-agent model overrides already resolved from config.
    pub subagent_model_overrides: HashMap<String, String>,
    /// Per-agent-type sub-agent turn-executor overrides
    /// (`[subagents.executors]`), already resolved from config. A child
    /// whose type has an entry builds its turn with that registry id;
    /// otherwise it uses `turn_executor` (the session's selection). Values
    /// are raw ids — unknown ones fail loud at the child's turn assembly,
    /// where dylib-contributed ids first become resolvable.
    pub subagent_executor_overrides: HashMap<String, String>,
    /// Distilled auto-routing context (resolved tier pair, router-model
    /// override, cost-saving switch) from the host config. Sub-agent
    /// runtimes translate tier answers into concrete model IDs from this
    /// instead of carrying the full config.
    pub auto_route: AutoRouteContext,
    /// Whether the user-memory feature is enabled (#489). When `true` the
    /// engine reads `memory_path` on each prompt assembly and prepends a
    /// `<user_memory>` block to the system prompt.
    pub memory_enabled: bool,
    /// Path to the user memory file (#489). Always populated; only
    /// consulted when `memory_enabled` is `true`.
    pub memory_path: PathBuf,
    /// Whether Knowledge On Demand is enabled. When `true`, the engine
    /// uses a directory-based memory system with frontmatter-parsed files
    /// and async prefetch, replacing the legacy single-file `<user_memory>`.
    pub kod_enabled: bool,
    /// Path to the memory directory for KoD. Only consulted when
    /// `kod_enabled` is `true`.
    pub memory_dir: PathBuf,
    /// Paths excluded from the four-tier CLAUDE.md memory merge (Plan 03 /
    /// finding F1). The engine publishes this into the
    /// `CODESMITH_MEMORY_EXCLUDES` env var at construction so all
    /// project-context load sites — including the per-turn prompt reloader
    /// in `prompts.rs` that has no `EngineConfig` in scope — honour it.
    pub memory_excludes: Vec<String>,
    pub vision_config: Option<VisionModelConfig>,
    pub goal_objective: Option<String>,
    /// Tool restriction from custom slash command frontmatter or the
    /// active mode's `tools.include`. `None` means the current turn may
    /// use the normal tool set.
    pub allowed_tools: Option<Vec<String>>,
    /// Tool denylist from the active mode's `tools.exclude`, applied after
    /// `allowed_tools`. Empty means no exclusion.
    pub blocked_tools: Vec<String>,
    /// Session-level tool disable set — the capability manifest
    /// (`~/.codesmith/capabilities.toml [tools] disabled`, unioned with the
    /// deprecated config.toml `[tools].overrides` disabled entries by the
    /// host). Removed from the registry at dispatch, before the per-turn
    /// masks: a disabled tool is neither visible nor executable and a turn
    /// mask cannot resurrect it. Both the main-turn registry and sub-agent
    /// toolsets enforce it (`SubAgentRuntime::with_capability_disabled_tools`
    /// → `SubAgentToolRegistry::new`, re-applied at every spawn depth).
    pub disabled_tools: HashSet<String>,
    /// Resolved BCP-47 locale tag (e.g. `"en"`, `"zh-Hans"`, `"ja"`)
    /// for the `## Environment` block in the system prompt. The
    /// caller resolves this from `Settings` once at engine
    /// construction; the engine never touches disk for it.
    pub locale_tag: String,
    /// When true, force `tool_choice: "required"` and opt compatible function
    /// schemas into DeepSeek beta strict mode.
    pub strict_tool_mode: bool,
    /// Workshop / large-tool-output routing (#548). `None` disables routing.
    pub workshop: Option<WorkshopConfig>,
    /// Unified web retrieval service (TODO-49): `search`/`fetch` for the
    /// web-facing tools, provider-selected from `[search]` config by the
    /// host at engine construction (switching the search provider is
    /// config-only). Held as the seam's trait object so the kernel only
    /// sees the definition (`crate::web_service::WebService`); the
    /// reqwest-backed provider lives in `codesmith-tool-impls`. `None`
    /// (embeds, tests) makes the web tools fail closed.
    pub web_service: Option<Arc<dyn WebService>>,
    /// Whether the session registered the code-index navigation tools
    /// (`symbol_search`, `find_references`). Session-constant by design:
    /// the tool catalog must stay stable across turns for the KV prefix
    /// cache. Resolved by the host from `[index]` config
    /// (`Config::index_tools_enabled()`); the service itself is attached
    /// through `RuntimeToolServices::index_service`, not EngineConfig.
    pub index_enabled: bool,
    /// Idle watchdog window for sub-agent model streams (a child stream
    /// silent this long is retried, then fails the child). Resolved from
    /// `[subagents] api_timeout_secs` (clamped to 1..=1800)
    /// once at engine construction, then threaded onto every
    /// `SubAgentRuntime` the engine builds (#1806, #1808).
    pub subagent_api_timeout: Duration,
    /// Wall-clock bound for one `workflow` tool run. Resolved from
    /// `[workflow] timeout_secs` (default 600, rejected above 1800 at
    /// config load) once at engine construction, then threaded onto every
    /// `SubAgentRuntime` the engine builds so the workflow tool sees the
    /// same limit at every spawn depth.
    pub workflow_timeout: Duration,
    /// Per-run default cap on sub-agents spawned by one `workflow` run.
    /// Resolved from `[workflow] max_agents`; `None` lets the engine use
    /// its built-in default (`DEFAULT_MAX_SUBAGENTS` in the CLI layer).
    pub workflow_max_agents: Option<u32>,
    /// Records workflow-run lifecycle steps for hosts that journal them
    /// (the CLI runtime-thread store — the `WorkflowRunRecorder` seam's
    /// provider side). `None` on engines without a journal (the REPL,
    /// embeds, tests): the run still accumulates its durable record for the
    /// tool item metadata, but nothing streams live.
    pub workflow_recorder: Option<std::sync::Arc<dyn crate::workflow::WorkflowRunRecorder>>,
    /// Idle watchdog for streaming responses (P0-1): the maximum silence
    /// between two consecutive stream events before the stream is declared
    /// silently stalled (connection open, data flow stopped) and aborted into
    /// the transparent-retry / surface-partial path. Resolved from
    /// `stream_idle_timeout_secs` (default 120); `Duration::ZERO` disables
    /// the watchdog. Per-event idle, not a total budget — a steadily
    /// dribbling stream of any length never trips it.
    pub stream_idle_timeout: Duration,
    /// Per-retry widening of the stream idle watchdog window (P0-1 adaptive
    /// retry): each transparent retry's idle deadline grows by this amount
    /// times the retries already spent, so a provider silence gap that
    /// outlasts the base window doesn't kill every retry in the same silent
    /// stretch. Resolved from `stream_idle_retry_increment_secs` (default
    /// 30); `Duration::ZERO` keeps the window fixed. Only meaningful while
    /// `stream_idle_timeout` is non-zero.
    pub stream_idle_retry_increment: Duration,
    /// Result claim verifier (P3-8, step 1 of the continuous-evolution
    /// loop). When `true`, a completed turn whose final assistant message
    /// asserts "tests pass / build succeeds" triggers a re-run of the
    /// verification-class command the model itself executed that turn; the
    /// four-element verdict is appended before the next request and
    /// surfaced as `Event::ResultVerification`. Resolved from
    /// `[verification] result_claims`; defaults to on. The checker is
    /// approved-replay only (see `engine::result_verifier` docs) — turning
    /// it off restores the pre-P3-8 behavior of trusting the claim.
    pub result_claim_verifier: bool,
    /// Whether sub-agents inherit the full parent tool registry (legacy
    /// v0.6.6 behavior). Default `false` (Plan 04 / finding F4
    /// `restrictToSubset`): a child's tool surface is a subset of its parent's
    /// effective tools, so children can never escalate beyond what the parent
    /// exposes. Resolved once at engine construction from
    /// `[subagents] inherit_full_registry` and threaded onto every
    /// `SubAgentRuntime` the engine builds.
    pub subagent_inherit_full_registry: bool,
    /// External sub-agent provider (`[subagents] external_provider`). `None`
    /// (default) runs children in-process. Carried as the seam's trait object
    /// so the engine host — an implementation crate — injects the provider it
    /// owns while the kernel only sees the definition
    /// (`crate::subagent::ExternalSubagentProvider`).
    pub subagent_external_provider: Option<Arc<dyn ExternalSubagentProvider>>,
    /// Durable session journal (round-9 TODO-58). `Some` on hosts whose
    /// session snapshot is keyed by the engine's session id (the REPL, ACP);
    /// the engine then journals every transcript append and rebuild before
    /// each `TurnComplete` and after every op. `None` keeps no journal.
    pub session_journal: Option<Arc<dyn SessionJournal>>,
    /// Durable child-session journal provider. `Some` on hosts that expose
    /// sub-agent conversations (the runtime-thread store behind the desktop
    /// bridge); every in-process spawn then opens a child journal through
    /// this factory. `None` keeps the in-memory transcript handle only.
    pub child_session_journal: Option<Arc<dyn ChildSessionJournalFactory>>,
    /// Session id to start under, for hosts that choose the persisted
    /// session's id before the engine exists (ACP) — the journal and the
    /// `SessionUpdated` events then name the same session the host saves.
    /// `None` mints a fresh id.
    pub session_id: Option<String>,
    /// Native tools that should stay in the model-visible catalog even when
    /// they are outside the small default core surface (#2076).
    pub tools_always_load: HashSet<String>,
    /// Withhold declared-deferred tools from the request and offer them through
    /// `tool_search` instead. Off by default (`[tools].progressive_disclosure`):
    /// an undeclared tool is resident, so the off state is the safe one.
    pub progressive_disclosure: bool,
    /// Selected main-turn executor id — the kernel composition point
    /// (`engine::executor_composition`). Kept as a raw string because the id
    /// space is open: any factory registered on the process-shared
    /// `TurnExecutorRegistry`. Default `builtin` = `HostAgentExecutor`;
    /// an unknown id fails loud at startup (host validation) and at turn
    /// assembly. Resolved from the `turn_executor` config key.
    pub turn_executor: String,
    /// `[rhai_loop]` settings for the script-driven executor (read by the
    /// `rhai` factory; defaults when absent).
    pub rhai_loop: crate::engine::rhai_executor::RhaiLoopSettings,
    /// When true and `/usr/bin/bwrap` is present on Linux, route exec_shell
    /// through bubblewrap instead of relying solely on Landlock (#2184).
    #[allow(dead_code)] // Wired through ShellManager in follow-up PR
    pub prefer_bwrap: bool,
    /// Effective runtime sandbox controls.
    pub sandbox_runtime: SandboxRuntimeConfig,
    /// Tool override and plugin configuration (`[tools]` table in config.toml).
    /// Applied to the per-turn tool registry after built-in tools are registered.
    /// When `None`, no overrides or plugin loading occurs.
    pub tools: Option<ToolsConfig>,
    /// Shared team context for multi-agent coordination.
    /// `None` disables AgentTeams runtime services. `Some(Mutex(None))` means
    /// AgentTeams is available but no team is active yet.
    pub team_context: Option<SharedTeamContext>,
    /// Per-engine file-freshness tracker shared across turns. Read/edit/write
    /// tools registered by the host are wrapped against this handle so
    /// read-before-edit validation (`[features].file_freshness`) sees reads
    /// from earlier turns.
    pub file_freshness_tracker: crate::tools::freshness::FileFreshnessTracker,
    /// Telemetry sink seam handle (P1-2): events channel + byte-capped
    /// session-log channel, independently switchable. Carried on
    /// `EngineConfig` as the [`TelemetrySink`] trait object; providers are
    /// the local jsonl sink (this crate) and the CLI's OTLP/HTTP exporter,
    /// fanned out by the host with [`TelemetryFanout`]. The engine reads it
    /// at event-emission mirror sites (`capacity_flow::emit_telemetry` for
    /// events, the post-executor turn harvest for session-log records).
    /// `None` (the default) disables emission; telemetry is opt-in.
    pub telemetry_sink: Option<std::sync::Arc<dyn TelemetrySink>>,
    // Note: `runtime_services` (RuntimeToolServices) and `hooks`
    // (HookExecutor) are intentionally *not* stored on `EngineConfig` so it
    // stays portable to `codesmith-agent-runtime`. They are host-injected by
    // the embedding binary (CLI `EngineHost`, future `Arc<dyn HostServices>`)
    // — see `host.runtime_services` and `host.hooks` in the engine.
}

/// Manual `Debug`: no search credential can leak — the API key (if any)
/// lives inside the `web_service` trait object, which is not `Debug` — and
/// the remaining fields are summarized via `finish_non_exhaustive` so a
/// future field can never leak through Debug by accident.
impl std::fmt::Debug for EngineConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineConfig")
            .field("model", &self.model)
            .field("workspace", &self.workspace)
            .finish_non_exhaustive()
    }
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            model: DEFAULT_TEXT_MODEL.to_string(),
            context_window_override: None,
            workspace: PathBuf::from("."),
            // Fail-closed library default: shell access must be opted into.
            // Every CLI entry point already sets this explicitly from
            // `Config::allow_shell()` (itself defaulting to false);
            // embedders get the same posture instead of silent shell.
            allow_shell: false,
            trust_mode: false,
            notes_path: PathBuf::from("notes.txt"),
            mcp_config_path: PathBuf::from("mcp.json"),
            skills_dir: skills::default_skills_dir(),
            instructions: Vec::new(),
            override_system_prompt: None,
            custom_system_prompt: None,
            coordinator_system_prompt: None,
            agent_system_prompt: None,
            append_system_prompts: Vec::new(),
            cache_breaker: None,
            project_context_pack_enabled: true,
            translation_enabled: false,
            show_thinking: true,
            is_simple: false,
            personality: crate::prompts::Personality::Calm,
            max_steps: DEFAULT_ENGINE_MAX_STEPS,
            max_subagents: DEFAULT_MAX_SUBAGENTS,
            features: Features::with_defaults(),
            parse_gate: true,
            compaction: CompactionConfig::default(),
            cycle: CycleConfig::default(),
            capacity: CapacityControllerConfig::default(),
            todos: new_shared_todo_list(),
            plan_state: new_shared_plan_state(),
            plan_mode_state: new_shared_plan_mode_state(),
            goal_state: new_shared_goal_state(),
            idle_wake: false,
            unprompted_workspace_writes: false,
            worktree_state: new_shared_worktree_session_state(),
            max_spawn_depth: DEFAULT_MAX_SPAWN_DEPTH,
            network_policy: None,
            snapshots_enabled: true,
            snapshots_max_workspace_bytes: DEFAULT_MAX_WORKSPACE_BYTES_FOR_SNAPSHOT,
            lsp_config: None,
            task_v2_manager: None,
            subagent_model_overrides: HashMap::new(),
            auto_route: AutoRouteContext::default(),
            memory_enabled: false,
            memory_path: PathBuf::from("./memory.md"),
            kod_enabled: false,
            memory_dir: PathBuf::from("./memory"),
            memory_excludes: Vec::new(),
            vision_config: None,
            strict_tool_mode: false,
            goal_objective: None,
            allowed_tools: None,
            blocked_tools: Vec::new(),
            disabled_tools: HashSet::new(),
            locale_tag: "en".to_string(),
            workshop: None,
            web_service: None,
            index_enabled: true,
            subagent_api_timeout: Duration::from_secs(DEFAULT_SUBAGENT_API_TIMEOUT_SECS),
            workflow_timeout: Duration::from_secs(crate::workflow::DEFAULT_WORKFLOW_TIMEOUT_SECS),
            workflow_max_agents: None,
            workflow_recorder: None,
            stream_idle_timeout: Duration::from_secs(DEFAULT_STREAM_IDLE_TIMEOUT_SECS),
            stream_idle_retry_increment: Duration::from_secs(
                DEFAULT_STREAM_IDLE_RETRY_INCREMENT_SECS,
            ),
            result_claim_verifier: true,
            subagent_inherit_full_registry: false,
            subagent_external_provider: None,
            session_journal: None,
            child_session_journal: None,
            session_id: None,
            tools_always_load: HashSet::new(),
            progressive_disclosure: false,
            turn_executor: crate::engine::BUILTIN_TURN_EXECUTOR_ID.to_string(),
            subagent_executor_overrides: HashMap::new(),
            rhai_loop: Default::default(),
            prefer_bwrap: false,
            sandbox_runtime: SandboxRuntimeConfig::default(),
            tools: None,
            team_context: None,
            file_freshness_tracker: crate::tools::freshness::FileFreshnessTracker::new(),
            telemetry_sink: None,
            open_tickets_note: None,
        }
    }
}
