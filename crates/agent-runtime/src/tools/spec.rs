//! Tool specification traits for the CodeSmith agent system.
//!
//! This module defines the core abstractions for tools:
//! - `ToolSpec`: The main trait that all tools must implement
//! - `ToolContext`: Execution context passed to tools
//! - `ToolResult`: Unified result type for tool execution
//! - `ToolCapability`: Capabilities and requirements of tools

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::features::Features;
use crate::host_services::ShellManagerApi;
use crate::host_services::{AutomationManagerHost, LspManagerApi, TaskManagerHost};
use crate::mode::AppMode;
use crate::rlm::session::SessionObjectSnapshot;
use crate::rlm::session::{SharedRlmSessionStore, new_shared_rlm_session_store};
use crate::shell_manager::{new_shared_shell_manager, wrap_shell_manager};
use crate::tools::handle::{SharedHandleStore, new_shared_handle_store};
use codesmith_sandbox::network_policy::NetworkPolicyDecider;
use codesmith_sandbox::runtime::SandboxBackend;
use codesmith_sandbox::runtime::SandboxRuntimeConfig;
#[allow(unused_imports)]
pub use codesmith_tools::{
    ApprovalRequirement, ToolCapability, ToolError, ToolResult, optional_bool, optional_str,
    optional_u64, required_str, required_u64,
};

/// Optional durable runtime services made available to model-visible tools.
///
/// These are intentionally optional so existing unit tests and one-off tool
/// contexts keep working. Tools that need durable task/automation state fail
/// closed with a clear "not available" error when the relevant service is not
/// attached.
#[derive(Clone)]
pub struct RuntimeToolServices {
    pub shell_manager: Option<Arc<dyn ShellManagerApi>>,
    pub task_manager: Option<Arc<dyn TaskManagerHost>>,
    pub automations: Option<Arc<dyn AutomationManagerHost>>,
    pub task_data_dir: Option<PathBuf>,
    pub active_task_id: Option<String>,
    pub active_thread_id: Option<String>,
    /// Hook executor for `shell_env` injection (#456) and any future
    /// tool-side hook events. `None` outside the live engine — test
    /// contexts that don't care about hooks get a no-op. Trait-erased to
    /// `Arc<dyn HookHost>` so `spec.rs` (and, downstream, `tool-impls`)
    /// need not depend on the concrete `HookExecutor`.
    pub hook_executor: Option<std::sync::Arc<dyn crate::hooks::HookHost>>,
    /// Task V2 manager for conversation-scoped task tracking.
    pub task_v2_manager: Option<crate::tool_state::task_v2::SharedTaskV2Manager>,
    /// Per-session backing store for `var_handle` payloads. Cloned tool
    /// contexts share this Arc so handles survive across turns.
    pub handle_store: SharedHandleStore,
    /// Per-session persistent RLM kernels, keyed by caller-chosen context name.
    pub rlm_sessions: SharedRlmSessionStore,
    /// Sub-agent mailbox for task assignment notifications.
    pub task_mailbox: Option<Arc<crate::mailbox::Mailbox>>,
    /// Team context for multi-agent coordination.
    pub team_context: Option<crate::tool_state::team::SharedTeamContext>,
    /// Permission request registry for team permission delegation.
    pub permission_request_registry: Option<crate::team::SharedPermissionRequestRegistry>,
    /// Unified background task registry for model-visible background lifecycle tools.
    /// Trait-erased to `Arc<dyn BgRegistryApi>` so `spec.rs` (and, downstream,
    /// `tool-impls`) need not depend on the concrete `BackgroundTaskRegistry`.
    pub background_task_registry: Option<Arc<dyn crate::host_services::BgRegistryApi>>,
    /// Sender identity used by team messaging tools. Defaults to the team lead
    /// when unset; teammate runtimes set this to their agent name.
    pub team_sender: Option<String>,
    /// Desktop-notification surface for the `notify` tool. `None` outside the
    /// live engine — the tool fails closed with a clear "not available" error
    /// when unset. Trait-erased to `Arc<dyn NotifierHost>` so `spec.rs` (and,
    /// downstream, `tool-impls`) need not depend on the host's
    /// terminal-coupled notification module.
    pub notifier: Option<std::sync::Arc<dyn crate::host_services::NotifierHost>>,
    /// Per-workspace code index backing the `symbol_search` /
    /// `find_references` tools. `None` when the index is disabled
    /// (`[index] enabled = false`), the host did not build one, or the
    /// context is a test that does not need symbol navigation. Index-backed
    /// tools fail closed with a clear "not available" error when unset.
    /// Trait-erased to `Arc<dyn IndexServiceApi>` so the kernel stays
    /// grammar-free (the trait is defined in `codesmith-tools::index_api`;
    /// the implementation crate `codesmith-index` and its tree-sitter
    /// feature are host-side).
    pub index_service: Option<std::sync::Arc<dyn codesmith_tools::index_api::IndexServiceApi>>,
}

impl Default for RuntimeToolServices {
    fn default() -> Self {
        Self {
            shell_manager: None,
            task_manager: None,
            automations: None,
            task_data_dir: None,
            active_task_id: None,
            active_thread_id: None,
            hook_executor: None,
            task_v2_manager: None,
            handle_store: new_shared_handle_store(),
            rlm_sessions: new_shared_rlm_session_store(),
            task_mailbox: None,
            team_context: None,
            permission_request_registry: None,
            background_task_registry: None,
            team_sender: None,
            notifier: None,
            index_service: None,
        }
    }
}

impl std::fmt::Debug for RuntimeToolServices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeToolServices")
            .field("shell_manager", &self.shell_manager.is_some())
            .field("task_manager", &self.task_manager.is_some())
            .field("automations", &self.automations.is_some())
            .field("task_data_dir", &self.task_data_dir)
            .field("active_task_id", &self.active_task_id)
            .field("active_thread_id", &self.active_thread_id)
            .field("hook_executor", &self.hook_executor.is_some())
            .field("task_v2_manager", &self.task_v2_manager.is_some())
            .field("handle_store", &true)
            .field("rlm_sessions", &true)
            .field("task_mailbox", &self.task_mailbox.is_some())
            .field("team_context", &self.team_context.is_some())
            .field(
                "permission_request_registry",
                &self.permission_request_registry.is_some(),
            )
            .field(
                "background_task_registry",
                &self.background_task_registry.is_some(),
            )
            .field("team_sender", &self.team_sender)
            .field("notifier", &self.notifier.is_some())
            .field("index_service", &self.index_service.is_some())
            .finish()
    }
}

/// Sandbox policy for command execution.
#[derive(Debug, Clone, Default)]
pub enum SandboxPolicy {
    /// No sandboxing (dangerous but sometimes needed)
    #[default]
    None,
}

/// Shared live list behind [`ToolContext::trusted_external_paths`].
///
/// A path granted mid-turn (the user approved an out-of-workspace access)
/// must be visible to every clone of the context — the tool about to run,
/// sibling calls in the same batch, running sub-agents — so the list is one
/// shared object rather than a per-context snapshot.
pub type TrustedExternalPaths = Arc<std::sync::RwLock<Vec<PathBuf>>>;

/// Where a long-running tool reports mid-execution progress — the host
/// side of `tool-execution-update`. The engine attaches one per main turn
/// ([`ToolContext::progress`]); tools call it from their own poll loops
/// (shell checkpoints: new output since the previous checkpoint, throttled
/// by the tool). Observe-only and best-effort: a sink never fails the tool,
/// never changes its result, and bounds its own dispatch cost. `id` is the
/// tool's execution handle (the shell task id — a tool does not know its
/// wire tool-call id; handlers correlate by `name` + ordering).
#[async_trait]
pub trait ToolProgressSink: Send + Sync {
    async fn progress(&self, id: &str, name: &str, message: &str);
}

/// Context passed to tools during execution.
#[derive(Clone)]
pub struct ToolContext {
    /// The workspace root directory (canonical git root — never changes mid-session).
    pub workspace: PathBuf,
    /// Effective working directory for path resolution. Normally equal to
    /// `workspace`, but shifts to a worktree path after `enter_worktree`.
    pub cwd: PathBuf,
    /// Session-aware cwd slot (P2-6): interior-mutable override that lets
    /// `exec_shell` persist a child process's final working directory across
    /// calls — the lightweight stand-in for a persistent terminal session
    /// (`cd` survives, env vars don't). `None` for embeds/tests ⇒ the
    /// feature is inert and [`Self::cwd`] alone is consulted. When `Some`,
    /// every clone of this context shares the slot for the turn; the host
    /// reads it back post-turn and folds the change into `Session::cwd`
    /// (the durable store — the slot itself is turn-scoped by design, so a
    /// `cd` cannot outlive the session that performed it).
    pub session_cwd: Option<std::sync::Arc<std::sync::Mutex<Option<PathBuf>>>>,
    /// Shared shell manager for background tasks and streaming IO.
    pub shell_manager: Arc<dyn ShellManagerApi>,
    /// Whether to allow paths outside workspace
    pub trust_mode: bool,
    /// Current sandbox policy
    #[allow(dead_code)]
    pub sandbox_policy: SandboxPolicy,
    /// Path for notes file
    pub notes_path: PathBuf,
    /// MCP configuration path
    #[allow(dead_code)]
    pub mcp_config_path: PathBuf,
    /// Elevated sandbox policy override (used when retrying after sandbox denial).
    /// This overrides the default sandbox behavior for shell commands.
    pub elevated_sandbox_policy: Option<codesmith_sandbox::runtime::SandboxPolicy>,
    /// Optional user-facing hint for shell commands that fail because the
    /// active sandbox policy intentionally denies outbound network access.
    pub shell_network_denied_hint: Option<String>,
    /// The mode this turn runs in.
    ///
    /// The neighbouring mode-derived fields (`elevated_sandbox_policy`,
    /// `shell_network_denied_hint`, `auto_approve`) are consequences of this
    /// one; a tool that must know the mode itself reads this instead of
    /// inferring it from them. Defaults to [`AppMode::Agent`] for embeds and
    /// tests, which is also the truthful value for a host that runs no turns
    /// (the MCP server context). A host that runs turns sets it from the same
    /// value it hands the tool registry, so a context left at the default
    /// cannot claim to be in Plan mode.
    pub mode: AppMode,
    /// Whether tools should auto-approve without safety checks (YOLO mode).
    /// When true, command safety analysis is skipped for shell execution.
    pub auto_approve: bool,
    /// Whether this turn's posture lets a workspace-confined file write run
    /// without a prompt: the host opted in
    /// ([`crate::engine_config::EngineConfig::unprompted_workspace_writes`])
    /// and the approval posture is `Suggest`. Decided per call by
    /// [`Self::is_unprompted_workspace_write`], which also names what keeps
    /// its prompt.
    pub unprompted_workspace_writes: bool,
    /// Root of the active worktree session (`enter_worktree`), `None` in the
    /// main tree. A worktree's files sit under `<workspace>/.codesmith/worktrees/`,
    /// which is agent control plane by name, so the project-content check
    /// reads a path under this root relative to it.
    pub worktree_root: Option<PathBuf>,
    /// Effective feature flag set for the running session.
    pub features: Features,
    /// Pre-write parse gate for file-editing tools (P0-1). When `true`
    /// (default), writes that would break a previously-parsing
    /// `.rs`/`.toml`/`.json` file are rejected before touching disk.
    /// Set from `[edit] parse_gate` in config.toml.
    pub parse_gate: bool,
    /// Namespace for tool state that should be scoped to the current session/thread.
    pub state_namespace: String,
    /// User-trusted external paths the agent may read/write even when they
    /// fall outside `workspace`. Loaded from `~/.codesmith/workspace-trust.json`
    /// at context build (`/trust add <path>` writes that file).
    ///
    /// Interior-mutable and shared across clones — the same sharing
    /// [`Self::session_cwd`] uses. A path the user approves for the call that
    /// hit it is appended live by [`Self::grant_external_path`], so the tool
    /// about to run (and any running sub-agent sharing the list) resolves it
    /// immediately instead of waiting for the next turn's context rebuild.
    /// Distinct from `trust_mode`, which is the all-or-nothing legacy switch
    /// (#29).
    pub trusted_external_paths: TrustedExternalPaths,
    /// Per-domain network policy (#135). When `None`, network tools fall back
    /// to a permissive default that mirrors pre-v0.7.0 behavior so tests and
    /// other contexts that don't construct a real policy keep working.
    pub network_policy: Option<NetworkPolicyDecider>,
    /// Durable runtime services for task, gate, PR-attempt, GitHub evidence,
    /// and automation tools.
    pub runtime: RuntimeToolServices,
    /// Snapshot of the active prompt/session/history exposed as symbolic RLM
    /// objects. Tools only receive compact cards unless explicitly opening a
    /// bounded object through `rlm_open`.
    pub session_objects: Option<SessionObjectSnapshot>,
    /// Cancellation token for the active engine turn. Tools that may wait on
    /// external work should observe this so UI cancel can interrupt them.
    pub cancel_token: Option<CancellationToken>,
    /// Progress sink for long-running tools (`tool-execution-update`):
    /// shell checkpoints report new output here and the host routes it to
    /// the UI (`Event::ToolCallProgress`) and the extension runner. `None`
    /// (sub-agent contexts, embeds, tests) ⇒ no checkpoints. Main-turn-only
    /// by construction — the engine attaches it after the sub-agent
    /// runtime has taken its copy of the context.
    pub progress: Option<Arc<dyn ToolProgressSink>>,
    /// Optional external sandbox backend for shell execution.
    /// When set, exec_shell routes commands through this instead of spawning
    /// a local process.
    pub sandbox_backend: Option<std::sync::Arc<dyn SandboxBackend>>,
    /// Effective local sandbox runtime controls for shell and network tools.
    pub sandbox_runtime: SandboxRuntimeConfig,
    /// Path to the user memory file. `None` when the user-memory feature
    /// (#489) is disabled — tools that read or write the file should
    /// short-circuit on `None` rather than fall back to a workspace-local
    /// default.
    pub memory_path: Option<PathBuf>,
    /// Mod-registered skills (route B), snapshotted from the extension
    /// runner at context build. `load_skill` merges these into the
    /// filesystem catalogue so a listed mod skill is loadable by name.
    /// Empty for sub-agent contexts and embeds (they render no skills
    /// catalogue; see `skills::SkillSource` known limitations).
    pub registered_skills: Vec<crate::skills::Skill>,
    /// Configured skills install directory (`[features] skills_dir`).
    /// `load_skill` appends it to the workspace discovery set so the tool
    /// resolves exactly what the system-prompt catalogue lists (the
    /// catalogue falls back to this directory when the workspace set is
    /// empty — without it the tool answered "not found" for listed skills).
    pub skills_dir: Option<PathBuf>,
    /// Path to the KoD memory directory. `None` when Knowledge On Demand
    /// is disabled — tools that need directory-based memory should
    /// short-circuit on `None`.
    pub memory_dir: Option<PathBuf>,
    /// Resolved directory for the current sub-agent's scoped Agent Memory.
    /// Only agent-memory-specific tools should use this; it must not be
    /// conflated with global KoD memory.
    pub agent_memory_dir: Option<PathBuf>,
    /// Agent type/name owning `agent_memory_dir`.
    pub agent_memory_agent_type: Option<String>,
    /// Scope label (`user`, `project`, or `local`) for `agent_memory_dir`.
    pub agent_memory_scope: Option<String>,
    /// LSP manager for post-edit diagnostics injection (#428). `None` when
    /// LSP is disabled or the context is constructed in a test that does not
    /// need diagnostics. Edit tools append a `<diagnostics>` block to their
    /// result when this is present and the manager is enabled.
    pub lsp_manager: Option<Arc<dyn LspManagerApi>>,

    /// Large-output router (#548). When `Some`, tool results that exceed the
    /// configured token threshold are routed through a V4-Flash synthesis
    /// sub-agent before being returned to the parent context. `None` disables
    /// routing (e.g. in sub-agents and test contexts to avoid recursion).
    pub large_output_router: Option<crate::tools::large_output_router::LargeOutputRouter>,

    /// Resolved `[utility_model]` handle used by the large-output router for
    /// synthesis (and other assist call sites). `None` — unconfigured or
    /// client build failure — makes routing fall back to the truncation
    /// preview.
    pub utility_llm: Option<crate::tools::large_output_router::UtilityLlm>,

    /// Assist handle for tool-internal model calls that must not be inert by
    /// default (currently `fetch_url`'s `prompt` extraction). The host fills
    /// this always: the configured `[utility_model]` when present, otherwise
    /// the session model through the main client. Distinct from
    /// [`Self::utility_llm`], whose absence is a meaningful "no background
    /// model" signal for large-output routing.
    pub assist_llm: Option<crate::tools::large_output_router::UtilityLlm>,

    /// Unified web retrieval service (TODO-49): `search`/`fetch` behind one
    /// seam, provider-selected from `[search]` config by the host. `None`
    /// (embeds, tests that use no web tools) makes the web-facing tools fail
    /// closed with a "no web service attached" error — never a silent
    /// fallback transport.
    pub web_service: Option<Arc<dyn crate::web_service::WebService>>,
}

impl ToolContext {
    /// Create a new `ToolContext` with default settings.
    #[must_use]
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        let workspace = workspace.into();
        let shell_manager = wrap_shell_manager(new_shared_shell_manager(workspace.clone()));
        let notes_path = codesmith_config::resolve_project_state_dir(&workspace, "notes.md");
        let mcp_config_path = codesmith_config::resolve_project_state_dir(&workspace, "mcp.json");
        let cwd = workspace.clone();
        Self {
            workspace,
            cwd,
            session_cwd: None,
            shell_manager,
            trust_mode: false,
            sandbox_policy: SandboxPolicy::None,
            notes_path,
            mcp_config_path,
            elevated_sandbox_policy: None,
            shell_network_denied_hint: None,
            mode: AppMode::Agent,
            auto_approve: false,
            unprompted_workspace_writes: false,
            worktree_root: None,
            features: Features::with_defaults(),
            parse_gate: true,
            state_namespace: "workspace".to_string(),
            trusted_external_paths: TrustedExternalPaths::default(),
            network_policy: None,
            runtime: RuntimeToolServices::default(),
            session_objects: None,
            cancel_token: None,
            progress: None,
            sandbox_backend: None,
            sandbox_runtime: SandboxRuntimeConfig::default(),
            memory_path: None,
            memory_dir: None,
            agent_memory_dir: None,
            agent_memory_agent_type: None,
            agent_memory_scope: None,
            lsp_manager: None,
            large_output_router: None,
            utility_llm: None,
            assist_llm: None,
            web_service: None,
            registered_skills: Vec::new(),
            skills_dir: None,
        }
    }

    /// Create a `ToolContext` with all settings specified.
    ///
    /// Derived from [`Self::new`]: the parameters below override the
    /// `new` defaults, every other field keeps them. `resolve_project_state_dir`
    /// (used for the default notes/mcp paths in `new`) is a pure path join,
    /// so overriding its results here has no side effects.
    #[allow(dead_code)]
    pub fn with_options(
        workspace: impl Into<PathBuf>,
        trust_mode: bool,
        notes_path: impl Into<PathBuf>,
        mcp_config_path: impl Into<PathBuf>,
    ) -> Self {
        let mut ctx = Self::new(workspace);
        ctx.trust_mode = trust_mode;
        ctx.notes_path = notes_path.into();
        ctx.mcp_config_path = mcp_config_path.into();
        ctx
    }

    /// Create a `ToolContext` with auto-approve mode (YOLO).
    pub fn with_auto_approve(
        workspace: impl Into<PathBuf>,
        trust_mode: bool,
        notes_path: impl Into<PathBuf>,
        mcp_config_path: impl Into<PathBuf>,
        auto_approve: bool,
    ) -> Self {
        let mut ctx = Self::with_options(workspace, trust_mode, notes_path, mcp_config_path);
        ctx.auto_approve = auto_approve;
        ctx
    }

    /// Set the mode the turn this context belongs to runs in.
    #[must_use]
    pub fn with_mode(mut self, mode: AppMode) -> Self {
        self.mode = mode;
        self
    }

    /// Attach a per-domain network policy to this context (#135).
    #[must_use]
    pub fn with_network_policy(mut self, policy: NetworkPolicyDecider) -> Self {
        self.network_policy = Some(policy);
        self
    }

    /// Attach the unified web retrieval service (TODO-49). Without it the
    /// web-facing tools fail closed.
    #[must_use]
    pub fn with_web_service(mut self, service: Arc<dyn crate::web_service::WebService>) -> Self {
        self.web_service = Some(service);
        self
    }

    /// Attach mod-registered skills (route B) so `load_skill` resolves
    /// them by name. Takes the converted catalogue form — see
    /// [`crate::skills::skills_from_registrations`].
    #[must_use]
    pub fn with_registered_skills(mut self, skills: Vec<crate::skills::Skill>) -> Self {
        self.registered_skills = skills;
        self
    }

    /// Attach the configured skills install directory so `load_skill`
    /// walks the same set the system-prompt catalogue lists.
    #[must_use]
    pub fn with_skills_dir(mut self, skills_dir: Option<PathBuf>) -> Self {
        self.skills_dir = skills_dir;
        self
    }

    /// Attach durable runtime services to tools.
    #[must_use]
    pub fn with_runtime_services(mut self, runtime: RuntimeToolServices) -> Self {
        self.runtime = runtime;
        self
    }

    /// Attach active prompt/history/session symbolic objects for RLM tools.
    #[must_use]
    pub fn with_session_objects(mut self, snapshot: SessionObjectSnapshot) -> Self {
        self.session_objects = Some(snapshot);
        self
    }

    /// Attach the active engine cancellation token.
    #[must_use]
    pub fn with_cancel_token(mut self, cancel_token: CancellationToken) -> Self {
        self.cancel_token = Some(cancel_token);
        self
    }

    /// Attach the progress sink long-running tools report through
    /// (`tool-execution-update`). `None` keeps checkpoints off.
    #[must_use]
    pub fn with_progress_sink(mut self, sink: Option<Arc<dyn ToolProgressSink>>) -> Self {
        self.progress = sink;
        self
    }

    /// Attach an external sandbox backend for remote shell execution.
    #[must_use]
    #[allow(dead_code)]
    pub fn with_sandbox_backend(mut self, backend: std::sync::Arc<dyn SandboxBackend>) -> Self {
        self.sandbox_backend = Some(backend);
        self
    }

    /// Attach effective sandbox runtime controls.
    #[must_use]
    pub fn with_sandbox_runtime(mut self, runtime: SandboxRuntimeConfig) -> Self {
        self.sandbox_runtime = runtime;
        self
    }

    /// Set the user's trusted external paths (loaded from
    /// `~/.codesmith/workspace-trust.json`). See [`Self::resolve_path`] for
    /// how the list is consulted; the context stores it behind a shared lock
    /// so a mid-turn grant ([`Self::grant_external_path`]) reaches every
    /// clone. Each root is attached as-given plus best-effort canonicalized:
    /// `resolve_path` compares roots against canonicalized (or normalized)
    /// candidates, so a root carrying an unresolved symlink component
    /// (macOS `/tmp`, worktree paths) would never match in its as-given
    /// form; the as-given form is kept so candidates that cannot be
    /// canonicalized (paths not yet created) still match.
    #[must_use]
    pub fn with_trusted_external_paths(mut self, paths: Vec<PathBuf>) -> Self {
        let mut roots: Vec<PathBuf> = Vec::with_capacity(paths.len());
        for path in paths {
            match path.canonicalize() {
                Ok(canonical) => {
                    if !roots.contains(&path) {
                        roots.push(path);
                    }
                    if !roots.contains(&canonical) {
                        roots.push(canonical);
                    }
                }
                Err(_) => {
                    if !roots.contains(&path) {
                        roots.push(path);
                    }
                }
            }
        }
        self.trusted_external_paths = Arc::new(std::sync::RwLock::new(roots));
        self
    }

    /// Snapshot of the trusted external paths (display/report only — path
    /// checking goes through [`Self::is_trusted_external_path`]).
    #[must_use]
    pub fn trusted_external_paths_snapshot(&self) -> Vec<PathBuf> {
        self.trusted_external_paths
            .read()
            .map(|paths| paths.clone())
            .unwrap_or_default()
    }

    /// Record `path` as trusted for the rest of this process, so the call
    /// that triggered an approval proceeds. The durable record is the
    /// caller's: the host persists the path (via
    /// `crate::workspace_trust::add`, the same store `/trust add` writes)
    /// only when the user asked to remember it.
    pub fn grant_external_path(&self, path: PathBuf) {
        let Ok(mut paths) = self.trusted_external_paths.write() else {
            // Poisoned lock: a writer panicked. Drop the grant rather than
            // panic here — the next turn rebuilds the list from disk.
            return;
        };
        if !paths.iter().any(|trusted| trusted == &path) {
            paths.push(path);
        }
    }

    /// Canonical path this input names but may not touch: `Some(path)` when
    /// [`Self::resolve_path`] would refuse it (outside the workspace and
    /// untrusted), `None` otherwise. Single source of "which path is this
    /// refusal about" — the tool hooks and the engine ask both read it here
    /// instead of re-deriving path semantics.
    #[must_use]
    pub fn escaped_path(&self, raw: &str) -> Option<PathBuf> {
        match self.resolve_path(raw) {
            Err(ToolError::PathEscape { path }) => Some(path),
            _ => None,
        }
    }

    /// Whether `raw` names an ordinary project file this turn may write
    /// without a prompt: the posture allows it
    /// ([`Self::unprompted_workspace_writes`]), `resolve_path` accepts the
    /// path and it lands inside the workspace — the active worktree included,
    /// read relative to its own root — and nothing below that root is agent
    /// control plane or `.git`
    /// ([`codesmith_sandbox::runtime::is_agent_control_plane`]).
    ///
    /// Everything else answers `false` and keeps its prompt: a path outside
    /// the workspace or under a trusted external root, a path `resolve_path`
    /// refuses, `AGENTS.md`, `.claude/`, `.git/hooks/*`.
    ///
    /// Known limitation: the containment is resolved here and not re-checked
    /// when the tool writes — the same TOCTOU window [`Self::resolve_path`]
    /// documents for every workspace path.
    #[must_use]
    pub fn is_unprompted_workspace_write(&self, raw: &str) -> bool {
        if !self.unprompted_workspace_writes {
            return false;
        }
        let Ok(resolved) = self.resolve_path(raw) else {
            return false;
        };
        let workspace = normalize_path(
            &self
                .workspace
                .canonicalize()
                .unwrap_or_else(|_| self.workspace.clone()),
        );
        if !resolved.starts_with(&workspace) {
            return false;
        }
        // The worktree is the project root of a worktree session; a path
        // outside it (the main tree's own files) reads relative to the
        // workspace as usual.
        let worktree = self.worktree_root.as_deref().map(|root| {
            normalize_path(&root.canonicalize().unwrap_or_else(|_| root.to_path_buf()))
        });
        let root = worktree
            .as_deref()
            .filter(|root| resolved.starts_with(root))
            .unwrap_or(&workspace);
        resolved.strip_prefix(root).is_ok_and(|relative| {
            !relative.as_os_str().is_empty()
                && !codesmith_sandbox::runtime::is_agent_control_plane(relative)
        })
    }

    /// Attach an LSP manager so that read-only navigation (`lsp_navigate`,
    /// round-4 TODO-45) can issue definition/references/hover requests
    /// through it. Attached unconditionally by the host (a disabled manager
    /// fails closed at runtime).
    #[must_use]
    pub fn with_lsp_manager(mut self, manager: Arc<dyn LspManagerApi>) -> Self {
        self.lsp_manager = Some(manager);
        self
    }

    /// Resolve a path relative to workspace, validating it doesn't escape.
    ///
    /// This handles both existing files (using canonicalize) and non-existent files
    /// (for write operations) by canonicalizing the parent directory and appending
    /// the filename.
    ///
    /// # Known limitation (TOCTOU)
    ///
    /// Containment is verified at resolution time only. A symlink created or
    /// swapped inside the workspace *after* this call — e.g. by a background
    /// shell task the same model spawned earlier — redirects the returned
    /// path outside the workspace, and nothing re-checks it. Tools that open
    /// the returned path for reading or writing should re-verify containment
    /// on the opened handle (canonicalize the path immediately after open)
    /// when they cannot tolerate that window.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// # use crate::tools::spec::ToolContext;
    /// let ctx = ToolContext::new(".");
    /// let path = ctx.resolve_path("README.md")?;
    /// # Ok::<(), crate::tools::spec::ToolError>(())
    /// ```
    pub fn resolve_path(&self, raw: &str) -> Result<PathBuf, ToolError> {
        let candidate = if std::path::Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            self.cwd.join(raw) // resolve relative to effective cwd (worktree-aware)
        };

        // In trust mode, allow any path without validation
        if self.trust_mode {
            // Still try to canonicalize for consistency, but don't require it
            return Ok(candidate.canonicalize().unwrap_or(candidate));
        }

        // Try to canonicalize the workspace
        let workspace_canonical = self
            .workspace
            .canonicalize()
            .unwrap_or_else(|_| self.workspace.clone());

        // For the initial check, also try to canonicalize the candidate if possible
        // This handles symlinks like /var -> /private/var on macOS
        let candidate_canonical = candidate
            .canonicalize()
            .unwrap_or_else(|_| normalize_path(&candidate));
        let workspace_normalized = normalize_path(&workspace_canonical);

        // Check if the candidate is under the workspace (comparing canonical paths)
        if !candidate_canonical.starts_with(&workspace_normalized) {
            // Also try with non-canonical workspace for cases where workspace itself
            // hasn't been canonicalized yet
            let workspace_plain = normalize_path(&self.workspace);
            let candidate_normalized = normalize_path(&candidate);
            if !candidate_normalized.starts_with(&workspace_plain)
                && !self.is_trusted_external_path(&candidate_canonical)
                && !self.is_trusted_external_path(&candidate_normalized)
            {
                return Err(ToolError::PathEscape {
                    path: candidate_canonical,
                });
            }
        }

        // A dangling symlink is "not yet existing" to `exists()` (it follows
        // the link), so the walk below filed it as a fresh name and a later
        // write followed it — to a target this check never saw, possibly
        // outside the workspace. Refuse it; the target can be written itself.
        if !candidate.exists() && std::fs::symlink_metadata(&candidate).is_ok() {
            let target = std::fs::read_link(&candidate).unwrap_or_default();
            return Err(ToolError::invalid_input(format!(
                "'{}' is a dangling symlink to '{}': write the target itself",
                candidate.display(),
                target.display()
            )));
        }

        // For existing paths, use canonicalize directly
        if candidate.exists() {
            let canonical = candidate.canonicalize().map_err(|e| {
                ToolError::execution_failed(format!(
                    "Failed to canonicalize {}: {}",
                    candidate.display(),
                    e
                ))
            })?;

            if !canonical.starts_with(&workspace_canonical)
                && !self.is_trusted_external_path(&canonical)
            {
                return Err(ToolError::PathEscape { path: canonical });
            }

            return Ok(canonical);
        }

        // For non-existent paths (e.g., files to be created), validate via parent
        // Find the deepest existing ancestor and canonicalize it. `candidate`
        // must be lexically normalized (`.`/`..` resolved) BEFORE the walk:
        // `Path::file_name()` returns None for a trailing `..`, so an
        // un-normalized tail silently drops the `..` while keeping the
        // component above it — `new/../safe.txt` (with `new/` missing)
        // rebuilt as `ws/new/safe.txt`, a path the model never named. The
        // final containment check below still validates the rebuilt result.
        let mut existing_ancestor = normalize_path(&candidate);
        let mut suffix_parts: Vec<std::ffi::OsString> = Vec::new();

        while !existing_ancestor.exists() {
            if let Some(file_name) = existing_ancestor.file_name() {
                suffix_parts.push(file_name.to_owned());
            }
            match existing_ancestor.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => {
                    existing_ancestor = parent.to_path_buf();
                }
                _ => {
                    // No existing parent found; fall back to simple check
                    break;
                }
            }
        }

        let canonical_ancestor = if existing_ancestor.exists() {
            existing_ancestor
                .canonicalize()
                .unwrap_or(existing_ancestor)
        } else {
            existing_ancestor
        };

        // Rebuild the full path from canonicalized ancestor
        let mut canonical = canonical_ancestor;
        for part in suffix_parts.into_iter().rev() {
            canonical.push(part);
        }
        let canonical = normalize_path(&canonical);

        // Validate it's under workspace, OR is under a user-trusted external
        // path (`/trust add <path>` from the slash command, persisted in
        // `~/.codesmith/workspace-trust.json`).
        if !canonical.starts_with(&workspace_canonical)
            && !canonical.starts_with(&workspace_normalized)
            && !self.is_trusted_external_path(&canonical)
        {
            return Err(ToolError::PathEscape { path: canonical });
        }

        Ok(canonical)
    }

    /// Whether `path` is under any of the user-trusted external roots. The
    /// caller should pass an already-canonicalized (or normalized) path.
    /// Public so sibling crates can reuse the boundary posture (P2-6 cwd
    /// write-back applies the same rule as the `cwd` param).
    ///
    /// A poisoned lock answers `false`: the check fails closed, so a panic
    /// elsewhere can never turn into an access grant.
    #[must_use]
    pub fn is_trusted_external_path(&self, path: &Path) -> bool {
        self.trusted_external_paths
            .read()
            .map(|paths| paths.iter().any(|trusted| path.starts_with(trusted)))
            .unwrap_or(false)
    }

    /// Set the trust mode.
    #[allow(dead_code)]
    pub fn with_trust_mode(mut self, trust: bool) -> Self {
        self.trust_mode = trust;
        self
    }

    /// Set the effective working directory. Defaults to `workspace`;
    /// `enter_worktree` shifts this to the worktree path so all
    /// relative path resolution lands inside the isolated tree.
    #[must_use]
    pub fn with_cwd(mut self, cwd: PathBuf) -> Self {
        self.cwd = cwd;
        self
    }

    /// Bind the shared session-cwd slot (P2-6). The host wires a fresh
    /// `Arc<Mutex<Option<PathBuf>>>` per turn; `exec_shell` writes a
    /// validated child-process cwd into it, and the host reads it back
    /// post-turn to fold the change into `Session::cwd`.
    #[must_use]
    pub fn with_session_cwd(
        mut self,
        slot: std::sync::Arc<std::sync::Mutex<Option<PathBuf>>>,
    ) -> Self {
        self.session_cwd = Some(slot);
        self
    }

    /// Read the session-cwd override (P2-6), if the slot is bound and set.
    /// `None` ⇒ fall back to [`Self::cwd`].
    #[must_use]
    pub fn session_cwd_override(&self) -> Option<PathBuf> {
        let slot = self.session_cwd.as_ref()?;
        slot.lock().ok()?.clone()
    }

    /// Record a validated child-process cwd into the session slot (P2-6).
    /// No-op when the slot is unbound (embeds/tests) or the lock is poisoned
    /// — a failed update just means the next call keeps the old cwd.
    pub fn record_session_cwd(&self, cwd: PathBuf) {
        if let Some(slot) = &self.session_cwd
            && let Ok(mut guard) = slot.lock()
        {
            *guard = Some(cwd);
        }
    }

    /// Set the sandbox policy.
    #[allow(dead_code)]
    pub fn with_sandbox_policy(mut self, policy: SandboxPolicy) -> Self {
        self.sandbox_policy = policy;
        self
    }

    /// Set feature flags for tool execution.
    pub fn with_features(mut self, features: Features) -> Self {
        self.features = features;
        self
    }

    /// Set the pre-write parse gate switch (P0-1). Defaults to `true`;
    /// `[edit] parse_gate = false` in config.toml turns the gate off.
    #[must_use]
    pub fn with_parse_gate(mut self, parse_gate: bool) -> Self {
        self.parse_gate = parse_gate;
        self
    }

    /// Override the shared shell manager.
    pub fn with_shell_manager(mut self, shell_manager: Arc<dyn ShellManagerApi>) -> Self {
        self.shell_manager = shell_manager;
        self
    }

    /// Set the elevated sandbox policy override.
    ///
    /// This is used when retrying a tool after a sandbox denial, to run
    /// with elevated permissions.
    pub fn with_elevated_sandbox_policy(
        mut self,
        policy: codesmith_sandbox::runtime::SandboxPolicy,
    ) -> Self {
        self.elevated_sandbox_policy = Some(policy);
        self
    }

    /// Set the shell network-denial hint used by network-restricted modes.
    pub fn with_shell_network_denied_hint(mut self, hint: impl Into<String>) -> Self {
        self.shell_network_denied_hint = Some(hint.into());
        self
    }

    /// Set the namespace used for session-scoped tool state.
    pub fn with_state_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.state_namespace = namespace.into();
        self
    }

    /// Attach the large-output router (#548). When set, tool results that
    /// exceed the configured token threshold are synthesised by a V4-Flash
    /// sub-agent before being returned to the parent context. Only the
    /// synthesis is kept — nothing stores the raw output.
    #[must_use]
    pub fn with_large_output_router(
        mut self,
        router: crate::tools::large_output_router::LargeOutputRouter,
    ) -> Self {
        self.large_output_router = Some(router);
        self
    }

    /// Attach the resolved `[utility_model]` handle used by the large-output
    /// router's synthesis call. Without it routing still happens but falls
    /// back to the truncation preview.
    #[must_use]
    pub fn with_utility_llm(
        mut self,
        utility: crate::tools::large_output_router::UtilityLlm,
    ) -> Self {
        self.utility_llm = Some(utility);
        self
    }

    /// Attach the assist handle for tool-internal model calls. The host
    /// supplies the `[utility_model]` when configured, otherwise the session
    /// model — so `fetch_url`'s `prompt` extraction works without extra
    /// configuration.
    #[must_use]
    pub fn with_assist_llm(
        mut self,
        assist: crate::tools::large_output_router::UtilityLlm,
    ) -> Self {
        self.assist_llm = Some(assist);
        self
    }
}

/// Gather LSP diagnostics for `paths` using the manager stored in `context`,
/// and return the rendered `<diagnostics …>` blocks joined by newlines.
///
/// Returns an empty string when:
/// - `context.lsp_manager` is `None`
/// - the manager's `enabled` flag is `false`
/// - none of the files produce diagnostics (e.g. all clean, or language unknown)
///
/// This function is non-blocking by design: every failure mode (missing LSP
/// binary, timeout, unknown language) degrades to an empty string rather than
/// propagating an error to the caller.
pub async fn lsp_diagnostics_for_paths(context: &ToolContext, paths: &[PathBuf]) -> String {
    use crate::lsp_diagnostics::render_blocks;

    let manager = match context.lsp_manager.as_ref() {
        Some(m) if m.config().enabled => m,
        _ => return String::new(),
    };

    let mut blocks = Vec::new();
    for (idx, path) in paths.iter().enumerate() {
        if let Some(block) = manager.diagnostics_for(path, idx as u64).await {
            blocks.push(block);
        }
    }

    render_blocks(&blocks)
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut prefix: Option<std::ffi::OsString> = None;
    let mut is_root = false;
    let mut stack: Vec<std::ffi::OsString> = Vec::new();

    for component in path.components() {
        match component {
            Component::Prefix(prefix_component) => {
                prefix = Some(prefix_component.as_os_str().to_owned());
            }
            Component::RootDir => {
                is_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let parent = Component::ParentDir.as_os_str();
                if let Some(last) = stack.pop() {
                    if last == parent {
                        stack.push(last);
                        stack.push(parent.to_owned());
                    }
                } else if !is_root {
                    stack.push(parent.to_owned());
                }
            }
            Component::Normal(part) => {
                stack.push(part.to_owned());
            }
        }
    }

    let mut normalized = PathBuf::new();
    if let Some(prefix) = prefix {
        normalized.push(prefix);
    }
    if is_root {
        normalized.push(Path::new(std::path::MAIN_SEPARATOR_STR));
    }
    for part in stack {
        normalized.push(part);
    }
    normalized
}

/// The core trait that all tools must implement.
#[async_trait]
pub trait ToolSpec: Send + Sync {
    /// Returns the unique name of this tool (used in API calls).
    fn name(&self) -> &str;

    /// Returns a human-readable description of what this tool does.
    fn description(&self) -> &str;

    /// Returns the JSON Schema for the tool's input parameters.
    fn input_schema(&self) -> Value;

    /// Returns the JSON Schema for the tool's output payload.
    ///
    /// Most tools return plain text today, so the default is intentionally
    /// permissive. Tools with structured output can override this without
    /// changing the execution contract.
    fn output_schema(&self) -> Value {
        serde_json::json!({
            "oneOf": [
                { "type": "string" },
                { "type": "object" },
                { "type": "array" }
            ]
        })
    }

    /// Validate finalized model-provided input before approval or execution.
    ///
    /// JSON Schema is primarily model-facing in the current API surface; this
    /// hook gives tools a centralized semantic validation stage while remaining
    /// backwards compatible for existing tools.
    fn validate_input(&self, _input: &Value, _context: &ToolContext) -> Result<(), ToolError> {
        Ok(())
    }

    /// Returns the capabilities this tool has.
    fn capabilities(&self) -> Vec<ToolCapability>;

    /// Returns the approval requirement for this tool. A tool that declares
    /// [`ToolCapability::RequiresApproval`] and overrides nothing is
    /// `Required`, as the engine's static fallback reads the same
    /// capability: reporting `Auto` here let the MCP adapters run inside a
    /// non-approved sub-agent with no prompt.
    fn approval_requirement(&self) -> ApprovalRequirement {
        let caps = self.capabilities();
        if caps.contains(&ToolCapability::ExecutesCode)
            || caps.contains(&ToolCapability::RequiresApproval)
        {
            ApprovalRequirement::Required
        } else if caps.contains(&ToolCapability::WritesFiles) {
            ApprovalRequirement::Suggest
        } else {
            ApprovalRequirement::Auto
        }
    }

    /// Returns whether this tool is sandboxable.
    #[allow(dead_code)]
    fn is_sandboxable(&self) -> bool {
        self.capabilities().contains(&ToolCapability::Sandboxable)
    }

    /// Returns whether this tool is read-only.
    fn is_read_only(&self) -> bool {
        let caps = self.capabilities();
        caps.contains(&ToolCapability::ReadOnly)
            && !caps.contains(&ToolCapability::WritesFiles)
            && !caps.contains(&ToolCapability::ExecutesCode)
    }

    /// Returns whether this input can perform destructive work.
    fn is_destructive(&self, _input: &Value) -> bool {
        let caps = self.capabilities();
        caps.contains(&ToolCapability::WritesFiles) || caps.contains(&ToolCapability::ExecutesCode)
    }

    /// Returns whether this input requires user interaction while executing.
    fn is_interactive(&self, _input: &Value) -> bool {
        false
    }

    /// Returns the approval requirement for a specific input.
    fn approval_requirement_for_input(
        &self,
        _input: &Value,
        _context: &ToolContext,
    ) -> ApprovalRequirement {
        self.approval_requirement()
    }

    /// Out-of-workspace path this input names and the user has not trusted,
    /// as `resolve_path` would see it (`ToolContext::escaped_path`). Tools
    /// whose input names a path implement it; the registry turns `Some` into
    /// an approval requirement (`Required`) and the engine turns that into a
    /// path-access question instead of a refusal.
    ///
    /// Default `None`: an engine gate that asks about paths must never
    /// invent one for a tool that doesn't target a filesystem path.
    fn escaped_path_for_input(&self, _input: &Value, _context: &ToolContext) -> Option<PathBuf> {
        None
    }

    /// Whether this tool may run concurrently with other calls in one turn.
    ///
    /// Read-only tools do not need to declare it — the classifier treats
    /// `ReadOnly` as the default concurrency posture, which is why most read
    /// tools leave this at `false` and still fan out. The declaration is what
    /// a tool that is **not** read-only needs to be considered at all (the
    /// sub-agent spawn family), and a `WritesFiles` tool additionally has to
    /// name its target paths: two calls naming one file, or a writer naming
    /// none, are serialized. See `engine::dispatch::tool_plan_is_parallel_safe`
    /// for the full rule and `docs/ARCHITECTURE.md` ("Tool Execution") for the
    /// batch semantics.
    fn supports_parallel(&self) -> bool {
        false
    }

    /// Returns whether this tool should be excluded from the model-visible
    /// tool catalog (deferred loading). Tools marked `true` are registered
    /// but not sent to the model until explicitly activated via tool search.
    fn defer_loading(&self) -> bool {
        false
    }

    /// Execute the tool with the given input and context.
    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError>;
}

// === Unit Tests ===

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn test_tool_result_success() {
        let result = ToolResult::success("hello");
        assert!(result.success);
        assert_eq!(result.content, "hello");
        assert!(result.metadata.is_none());
    }

    #[test]
    fn test_tool_result_error() {
        let result = ToolResult::error("something failed");
        assert!(!result.success);
        assert_eq!(result.content, "something failed");
    }

    #[test]
    fn test_tool_result_json() {
        let data = json!({"key": "value"});
        let result = ToolResult::json(&data).unwrap();
        assert!(result.success);
        assert!(result.content.contains("key"));
    }

    #[test]
    fn test_tool_result_with_metadata() {
        let result = ToolResult::success("content").with_metadata(json!({"extra": true}));
        assert!(result.metadata.is_some());
    }

    #[test]
    fn test_tool_context_resolve_path_relative() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        // Create a test file
        let test_file = tmp.path().join("test.txt");
        std::fs::write(&test_file, "test").expect("write");

        let resolved = ctx.resolve_path("test.txt").expect("resolve");
        assert!(resolved.ends_with("test.txt"));
    }

    #[test]
    fn test_tool_context_resolve_path_escape() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        // Try to escape workspace
        let result = ctx.resolve_path("/etc/passwd");
        assert!(result.is_err());
    }

    /// `link -> <outside>/new.sh`, a target that does not exist yet. The
    /// resolver used to return `<ws>/link` as a fresh name, and a write
    /// through it created the file outside the workspace.
    #[cfg(unix)]
    #[test]
    fn test_tool_context_resolve_path_refuses_a_dangling_symlink() {
        let tmp = tempdir().expect("tempdir");
        let outside = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        std::os::unix::fs::symlink(outside.path().join("new.sh"), tmp.path().join("link"))
            .expect("symlink");
        let err = ctx
            .resolve_path("link")
            .expect_err("a dangling symlink must not resolve");
        assert!(format!("{err}").contains("dangling symlink"), "{err}");
    }

    #[test]
    fn test_tool_context_resolve_path_parent_traversal() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        let result = ctx.resolve_path("../escape.txt");
        assert!(result.is_err());
    }

    #[test]
    fn test_tool_context_resolve_path_normalizes_parent() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        let result = ctx
            .resolve_path("new/../safe.txt")
            .expect("`..` must resolve, not error");
        // `..` must be RESOLVED, not silently dropped: the old walk
        // rebuilt this as `<ws>/new/safe.txt` — a path the caller never
        // named — while `is_ok()` masked it.
        let display = result.to_string_lossy();
        assert!(
            display.ends_with("safe.txt") && !display.contains("new"),
            "must normalize to the workspace's safe.txt, got {display}"
        );
    }

    #[test]
    fn test_tool_context_trust_mode() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf()).with_trust_mode(true);

        // In trust mode, absolute paths should work
        let result = ctx.resolve_path("/tmp");
        assert!(result.is_ok());
    }

    /// Issue #29: paths under a user-trusted external directory resolve
    /// successfully even though they fall outside the workspace, while
    /// untrusted external paths still error with `PathEscape`.
    #[test]
    fn test_tool_context_trusted_external_path_allows_escape() {
        let workspace = tempdir().expect("workspace tempdir");
        let trusted_root = tempdir().expect("trusted tempdir");
        let trusted_file = trusted_root.path().join("notes.md");
        std::fs::write(&trusted_file, "shared notes").unwrap();

        let ctx =
            ToolContext::new(workspace.path().to_path_buf()).with_trusted_external_paths(vec![
                trusted_root
                    .path()
                    .canonicalize()
                    .unwrap_or_else(|_| trusted_root.path().to_path_buf()),
            ]);

        let resolved = ctx
            .resolve_path(trusted_file.to_str().unwrap())
            .expect("trusted path should resolve");
        assert!(resolved.ends_with("notes.md"));

        // Path outside workspace AND outside the trust list should still fail.
        let other = tempdir().expect("untrusted tempdir");
        let other_file = other.path().join("secret.md");
        std::fs::write(&other_file, "x").unwrap();
        let err = ctx
            .resolve_path(other_file.to_str().unwrap())
            .expect_err("untrusted path must error");
        assert!(matches!(err, ToolError::PathEscape { .. }));
    }

    /// A trusted root attached as-given (not pre-canonicalized by the
    /// caller) must still match: on platforms with symlinked temp dirs
    /// (macOS `/var` -> `/private/var`) the canonicalized candidate would
    /// otherwise fail `starts_with` against the as-given root forever.
    #[test]
    fn test_tool_context_trusted_external_path_non_canonical_root() {
        let workspace = tempdir().expect("workspace tempdir");
        let trusted_root = tempdir().expect("trusted tempdir");
        let trusted_file = trusted_root.path().join("notes.md");
        std::fs::write(&trusted_file, "shared notes").unwrap();

        let as_given = trusted_root.path().to_path_buf();
        let ctx = ToolContext::new(workspace.path().to_path_buf())
            .with_trusted_external_paths(vec![as_given]);

        let resolved = ctx
            .resolve_path(trusted_file.to_str().unwrap())
            .expect("as-given trusted root must resolve");
        assert!(resolved.ends_with("notes.md"));

        let missing = trusted_root.path().join("new-note.md");
        let resolved = ctx
            .resolve_path(missing.to_str().unwrap())
            .expect("non-existent path under an as-given trusted root must resolve");
        assert!(resolved.ends_with("new-note.md"));
    }

    #[test]
    fn test_required_str() {
        let input = json!({"name": "test", "count": 42});
        assert_eq!(required_str(&input, "name").unwrap(), "test");
        assert!(required_str(&input, "missing").is_err());
        assert!(required_str(&input, "count").is_err()); // not a string
    }

    /// `escaped_path` is the one judgement behind the path-access question:
    /// `Some(canonical)` exactly when `resolve_path` would refuse. It must
    /// name an in-workspace path as fine, a trusted external path as fine,
    /// and an untrusted external path as escaped.
    #[test]
    fn escaped_path_reports_exactly_the_refused_path() {
        let workspace = tempdir().expect("workspace tempdir");
        let trusted_root = tempdir().expect("trusted tempdir");
        let untrusted_root = tempdir().expect("untrusted tempdir");
        let outside = untrusted_root.path().join("other-repo");
        std::fs::create_dir_all(&outside).unwrap();

        let ctx =
            ToolContext::new(workspace.path().to_path_buf()).with_trusted_external_paths(vec![
                trusted_root
                    .path()
                    .canonicalize()
                    .expect("canonical trusted root"),
            ]);

        assert!(
            ctx.escaped_path("README.md").is_none(),
            "a workspace-relative path is not an escape"
        );
        assert!(
            ctx.escaped_path(trusted_root.path().to_str().unwrap())
                .is_none(),
            "a trusted external path is not an escape"
        );
        let escaped = ctx
            .escaped_path(outside.to_str().unwrap())
            .expect("an untrusted external path escapes");
        assert_eq!(escaped, outside.canonicalize().unwrap());
    }

    /// The grant a user approval produces must be visible through a clone of
    /// the context — that sharing is what lets the call that triggered the
    /// question proceed, and what makes the grant reach running sub-agents
    /// (they hold cloned contexts).
    #[test]
    fn grant_external_path_reaches_clones() {
        let workspace = tempdir().expect("workspace tempdir");
        let other = tempdir().expect("external tempdir");
        let file = other.path().join("notes.md");
        std::fs::write(&file, "shared notes").unwrap();

        let ctx = ToolContext::new(workspace.path().to_path_buf());
        let tool_clone = ctx.clone();
        assert!(ctx.escaped_path(file.to_str().unwrap()).is_some());

        ctx.grant_external_path(other.path().canonicalize().unwrap());

        assert!(
            tool_clone.resolve_path(file.to_str().unwrap()).is_ok(),
            "a tool holding a cloned context must see the grant in the same turn"
        );
        assert!(tool_clone.is_trusted_external_path(&file.canonicalize().unwrap()));
    }

    #[test]
    fn test_optional_str() {
        let input = json!({"name": "test"});
        assert_eq!(optional_str(&input, "name"), Some("test"));
        assert_eq!(optional_str(&input, "missing"), None);
    }

    #[test]
    fn test_required_u64() {
        let input = json!({"count": 42});
        assert_eq!(required_u64(&input, "count").unwrap(), 42);
        assert!(required_u64(&input, "missing").is_err());
    }

    #[test]
    fn test_optional_u64() {
        let input = json!({"count": 42});
        assert_eq!(optional_u64(&input, "count", 0).expect("count"), 42);
        assert_eq!(optional_u64(&input, "missing", 100).expect("absent"), 100);
    }

    #[test]
    fn test_optional_bool() {
        let input = json!({"flag": true});
        assert!(optional_bool(&input, "flag", false).expect("flag"));
        assert!(!optional_bool(&input, "missing", false).expect("absent"));
    }

    #[test]
    fn test_tool_error_display() {
        let err = ToolError::missing_field("path");
        assert_eq!(
            format!("{err}"),
            "Failed to validate input: missing required field 'path'"
        );

        let err = ToolError::execution_failed("boom");
        assert_eq!(format!("{err}"), "Failed to execute tool: boom");
    }

    #[test]
    fn test_approval_requirement_default() {
        let level = ApprovalRequirement::default();
        assert_eq!(level, ApprovalRequirement::Auto);
    }

    /// A tool that only declares `RequiresApproval` — the shape of the MCP
    /// adapter — reported `Auto`, so a non-approved sub-agent ran it unasked.
    #[test]
    fn test_approval_requirement_honours_the_capability() {
        struct Probe(Vec<ToolCapability>);

        #[async_trait]
        impl ToolSpec for Probe {
            fn name(&self) -> &str {
                "approval_probe"
            }
            fn description(&self) -> &str {
                "probe"
            }
            fn input_schema(&self) -> Value {
                json!({"type": "object"})
            }
            fn capabilities(&self) -> Vec<ToolCapability> {
                self.0.clone()
            }
            async fn execute(
                &self,
                _input: Value,
                _context: &ToolContext,
            ) -> Result<ToolResult, ToolError> {
                Ok(ToolResult::success("ok"))
            }
        }

        assert_eq!(
            Probe(vec![
                ToolCapability::Network,
                ToolCapability::RequiresApproval
            ])
            .approval_requirement(),
            ApprovalRequirement::Required
        );
        assert_eq!(
            Probe(vec![ToolCapability::ReadOnly]).approval_requirement(),
            ApprovalRequirement::Auto
        );
        assert_eq!(
            Probe(vec![ToolCapability::WritesFiles]).approval_requirement(),
            ApprovalRequirement::Suggest
        );
    }
}
