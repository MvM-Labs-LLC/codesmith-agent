//! Construction bridge for the engine.
//!
//! The `Engine` struct, its `impl` block, and the runtime submodules
//! (turn loop, dispatch, streaming, …) live in `codesmith-agent-runtime`.
//! This module re-exports them via a glob and supplies the terminal-coupled
//! construction layer that stays in `codesmith-cli`:
//!
//! - [`EngineHost`] — concrete host services (`ShellManager`, `LspManager`,
//!   `SubAgentManager`, …) the engine reaches through the `HostServices`
//!   trait.
//! - [`EngineHandle`] — UI-side mailbox for sending ops / approvals and
//!   receiving events.
//! - [`build_engine`] — assembles channels, the LLM client, the system
//!   prompt, and the wired host, then calls `Engine::new_runtime`.
//! - [`EngineConstruct`] — extension trait that restores the
//!   `Engine::new` / `new_with_client` / `new_with_host` constructor API
//!   the CLI (and its tests) call.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::atomic::AtomicBool as StdAtomicBool;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;

use codesmith_agent_runtime::host_services::{BgRegistryApi, HostServices, SubAgentApi};

// Explicit re-export of the engine items the CLI actually depends on. This
// replaces an earlier `pub use ...::engine::*` glob: the lists below are the
// auditable contract of what crosses the AR→CLI boundary. `use super::*` in
// the CLI submodules below — and `use crate::core::engine::*` elsewhere in
// the CLI — see exactly this surface (plus the local items defined further
// down in this file). Grouped by the AR engine submodule each item is
// re-exported from; keep it in sync with `crates/agent-runtime/src/engine/mod.rs`.

// Production surface — referenced by non-test CLI code (this bridge, `handle`,
// `runtime_traits`, `ui`, …). These items MUST stay `pub` in AR's engine
// module (see C7-2).
pub use codesmith_agent_runtime::engine::{
    ApprovalDecision, ApprovalRouter, CancelReason, Engine, EngineConfig, SteerInput,
    TOOL_SEARCH_NAME, UserInputDecision, apply_tool_selection, build_model_tool_catalog,
    goal_objective_for_prompt, progressive_disclosure_active, system_prompt_hash,
    tool_search_control_tool,
};

// Test-only surface — referenced exclusively from `#[cfg(test)]` modules
// (`engine/tests.rs`, `prompts.rs` tests, …). Gated so the production build
// does not flag them as unused imports.
#[cfg(test)]
pub use codesmith_agent_runtime::engine::{
    // context
    COMPACTION_SUMMARY_MARKER,
    // streaming
    FAKE_WRAPPER_NOTICE,
    // The concurrent-batch width the classifier enforces.
    MAX_PARALLEL_BATCH,
    MAX_STREAM_ERRORS_BEFORE_FAIL,
    MAX_TRANSPARENT_STREAM_RETRIES,
    TOOL_CALL_START_MARKERS,
    TURN_MAX_OUTPUT_TOKENS,
    // dispatch
    ToolExecutionBatch,
    ToolExecutionPlan,
    active_tools_for_step,
    caller_allowed_for_tool,
    contains_fake_tool_wrapper,
    context_input_budget,
    context_input_budget_for_provider,
    // top-level engine fn
    default_active_native_tool_names,
    // lsp_hooks
    edited_paths_for_tool,
    effective_max_output_tokens,
    effective_max_output_tokens_for_provider,
    execute_tool_search,
    extract_compaction_summary_prompt,
    filter_tool_call_delta,
    format_tool_error,
    initial_active_tools,
    is_context_length_error_message,
    maybe_activate_requested_deferred_tool,
    maybe_hydrate_requested_deferred_tool,
    plan_tool_execution_batches,
    preflight_requested_deferred_tool,
    should_force_update_plan_first,
    should_parallelize_tool_batch,
    should_stop_after_plan_tool,
    should_transparently_retry_stream,
};

use crate::app_state::AppMode;
use crate::config::{ApiProvider, Config};
use crate::llm_client::LlmClientHandle;
use crate::prompts;
use crate::seam_manager::{SeamConfig, SeamManager};
use crate::tools::plan::SharedPlanState;
use crate::tools::shell::{SharedShellManager, new_shared_shell_manager, wrap_shell_manager};
use crate::tools::spec::RuntimeToolServices;
use crate::tools::subagent::{SharedSubAgentManager, new_shared_subagent_manager};
use crate::tools::todo::SharedTodoList;
use crate::tools::{ToolContext, ToolRegistryBuilder, ToolRegistryPluginExt};
use codesmith_agent::provider::{ProviderConfig, ProviderId, SharedProviderRegistry};
use codesmith_agent_runtime::features::Feature;
use codesmith_agent_runtime::tools::large_output_router::UtilityLlm;
use codesmith_agent_runtime::utils::spawn_supervised;

use super::capacity::CapacityController;
use super::events::Event;
// Re-imported for the test module below, which picks it up via `use super::*`.
#[cfg(test)]
use super::events::TurnOutcomeStatus;
use super::session::Session;
use codesmith_agent_runtime::ops::Op;

// === EngineHandle ===

/// Handle to communicate with the engine.
///
/// The mailbox API (`send_op`, `cancel`, …) lives in `engine/handle.rs`.
#[derive(Clone)]
pub struct EngineHandle {
    /// Send operations to the engine
    pub tx_op: mpsc::Sender<Op>,
    /// Receive events from the engine
    pub rx_event: Arc<RwLock<mpsc::Receiver<Event>>>,
    /// Shared pointer to the cancellation token for the current request.
    pub cancel_token: Arc<StdMutex<CancellationToken>>,
    /// Latched reason for the most recent cancellation. Read by the
    /// approval / user-input handlers to enrich their error strings.
    /// Cleared by the engine when a fresh turn starts.
    pub cancel_reason: Arc<StdMutex<Option<CancelReason>>>,
    /// Send approval decisions to the engine
    pub tx_approval: mpsc::Sender<ApprovalDecision>,
    /// Send user input responses to the engine
    pub tx_user_input: mpsc::Sender<UserInputDecision>,
    /// Send steer input for an in-flight turn.
    pub tx_steer: mpsc::Sender<SteerInput>,
    /// Round 10 TODO-69 — parent-completion sender with its idle-wake poke.
    /// Surfaced so hosts and tests can inject a completion the way
    /// `emit_parent_completion` does; the paired receiver lives in the
    /// engine and is drained by the executor's pre-request seam.
    pub tx_subagent_completion: codesmith_agent_runtime::subagent::SubAgentCompletionSender,
    /// Round 10 TODO-69 — whether a `SendMessage` turn is executing in the
    /// engine. See [`Self::turn_in_flight`].
    pub turn_in_flight: Arc<StdAtomicBool>,
    /// §F1 — bound extension runner, surfaced from `build_extension_runtime`
    /// so `/extension status` / `/extension reload` (in `extension_commands`)
    /// can read + invalidate it without an engine round-trip. `None` when no
    /// extensions were built (embed path / pre-engine). Cloning the `Arc` is
    /// cheap; the runner itself is shared with the per-turn `HostAgentExecutor`.
    pub extension_runner: Option<Arc<codesmith_extensions::ExtensionRunner>>,
    /// §F script mod layer — the engine's captured reload context (the
    /// same `ModReloadCtx` the `manage_mods` tool reads per turn: runner +
    /// workspace + cancel token + `mods_enabled` + the session-mod
    /// registry). Surfaced so the REPL's `/mods reload` / `/extension
    /// reload` share the tool path's gating and session-mod replay.
    /// `None` when the mod layer was disabled at engine build; static
    /// after build.
    pub mod_reload: Option<crate::mod_ops::ModReloadCtx>,
    /// §F script mod layer — mods discovered at engine build that await
    /// first-activation consent (passive REPL notice; `/mods list` is the
    /// durable query). A snapshot: watcher/tool reloads surface their own
    /// reports via logs + `/mods status`.
    pub mods_pending: Vec<crate::mod_ops::PendingModInfo>,
    /// Discipline 5 — the startup composition audit (loaded / failed-with-
    /// original-error / pending / disabled / trust-gated, one entry per
    /// discovered extension). `failed_audit_lines` is the display format.
    pub mods_audit: Vec<StartupAuditEntry>,
    /// Event-sourcing slice 4 — the engine session's fact ledger (std
    /// mutex), surfaced so the host can snapshot it into `SavedSession`
    /// and restore it on session load without an engine rebuild (the
    /// `extension_runner` precedent). Same `Arc` the engine's compaction
    /// feeds.
    pub fact_ledger: Arc<StdMutex<codesmith_session::fact_ledger::FactLedger>>,
    /// Event-sourcing slice 6 — the session's recent-read-files working set
    /// (same `Arc` the executor's record site feeds), surfaced so session
    /// load can rebuild it from the transcript without an engine rebuild.
    pub recent_read_files:
        Arc<StdMutex<std::collections::VecDeque<codesmith_agent_runtime::session::RecentReadFile>>>,
    /// Capability composition point — the main-turn tool-catalog baseline
    /// (the `tools-change` diff source; the `/tools` readout), shared from
    /// `EngineHost` at build time so the REPL reads it without an engine
    /// round-trip.
    pub tool_catalog: crate::core::tool_catalog::SharedToolCatalog,
    /// Live sub-agent record — the same manager the engine host and the
    /// spawn tools share, surfaced so the REPL re-reads the 🤖 count without
    /// an engine round-trip. The engine drains its op channel only *between*
    /// turns, so an op sent mid-turn is answered after the child it was
    /// meant to reveal has already finished.
    pub subagent_api: Arc<dyn SubAgentApi>,
}

// `impl EngineHandle { ... }` lives in `engine/handle.rs`.

// === EngineHost ===

/// Host-injected runtime services the engine needs but whose concrete types
/// (`ShellManager`, `TaskManager`, `AutomationManager`, `HookExecutor`, …)
/// stay terminal-side. Kept out of `EngineConfig` so `EngineConfig` can live
/// in `codesmith-agent-runtime` without dragging ~10k lines of OS-bridging
/// managers across the crate boundary.
///
/// The engine holds this behind an `Arc<dyn HostServices>` trait object;
/// `impl HostServices for EngineHost` lives in `engine/runtime_traits.rs`.
#[derive(Clone)]
pub struct EngineHost {
    /// Durable runtime services exposed to model-visible tools.
    pub runtime_services: RuntimeToolServices,
    /// Hook executor for `pre_compact` (and future compaction-related)
    /// hooks. Shared behind one `Arc` so `HostServices::hooks` clones the
    /// pointer (a refcount bump), not the executor — every caller observes
    /// the host's live executor rather than a diverging snapshot.
    pub hooks: Option<Arc<crate::hooks::HookExecutor>>,
    /// Post-edit LSP diagnostics manager. Defaults to a disabled manager;
    /// `build_engine` replaces it with the config-resolved one.
    pub lsp_manager: std::sync::Arc<crate::lsp::LspManager>,
    /// Flash seam (layered-context) manager, when configured. `None` when the
    /// feature is disabled.
    pub seam_manager: Option<SeamManager>,
    /// Background shell process manager. `Some` when the caller shares its
    /// shell handle (REPL); `None` for headless paths, which get a fresh
    /// manager bound to the configured workspace.
    pub shell_manager: Option<SharedShellManager>,
    /// Pre-erased [`SubAgentApi`] view of `subagent_manager`, built once
    /// (`Default` / `build_engine` — the only site that ever reassigns the
    /// manager) so `HostServices::subagents` is a cheap refcount bump
    /// instead of a fresh `Arc<SubAgentManagerHost>` allocation + vtable
    /// erasure per call.
    pub subagent_api: Arc<dyn SubAgentApi>,
    /// Pre-erased [`BgRegistryApi`] view of the background-task registry,
    /// mirroring `runtime_services.background_task_registry` (after
    /// `build_engine` both point at the same host). Seeded once at
    /// construction — `Default` installs an empty registry so the
    /// `HostServices::bg_registry` accessor cannot panic — the
    /// `subagent_api` pattern: a cheap refcount bump instead of an expect
    /// on a cross-function construction invariant.
    pub bg_registry_api: Arc<dyn BgRegistryApi>,
    /// Sub-agent process manager.
    pub subagent_manager: SharedSubAgentManager,
    /// Session-scoped workshop variable store (#548). `None` when no
    /// `[workshop]` config is present.
    pub workshop_vars: Option<
        std::sync::Arc<
            tokio::sync::Mutex<
                codesmith_agent_runtime::tools::large_output_router::WorkshopVariables,
            >,
        >,
    >,
    /// Resolved `[utility_model]` handle for background assists (workshop
    /// synthesis, auto-route classification, seams). `None` when unconfigured
    /// or when a dedicated client could not be built — assists then use the
    /// main model.
    pub utility_llm: Option<codesmith_agent_runtime::tools::large_output_router::UtilityLlm>,
    /// The main-turn LLM client (recorder/retry wrapped), kept so per-turn
    /// tool contexts can build an assist handle when `[utility_model]` is
    /// unset. `None` for embeds/tests with an injected or failed client.
    pub main_llm: Option<LlmClientHandle>,
    /// External sandbox backend (#516). `None` when no backend is configured.
    pub sandbox_backend: Option<std::sync::Arc<dyn crate::sandbox::backend::SandboxBackend>>,
    /// §F2c — bound extension runner, set by `build_engine` (alongside the
    /// `Engine`/`EngineHandle` field) so `HostServices` (`build_turn_dispatcher`
    /// / `spawn_subagent`) can emit `ProjectTrust` without going through the
    /// `Engine`. `None` for embeds/tests that skip the extension runtime.
    pub extension_runner: Option<std::sync::Arc<codesmith_extensions::ExtensionRunner>>,
    /// §F script mod layer — reload context handed to the model-visible
    /// `manage_mods` tool (runner + workspace + shared cancel token), set by
    /// `build_engine` alongside `extension_runner`. `None` for embeds/tests.
    pub mod_reload: Option<crate::mod_ops::ModReloadCtx>,
    /// Capability composition point — the last main-turn model-visible tool
    /// catalog baseline (names + origins). `build_turn_dispatcher` diffs each
    /// fresh catalog against it to emit `tools-change`; `/tools` renders it.
    /// Shared with `EngineHandle` (the `extension_runner` precedent).
    pub tool_catalog: crate::core::tool_catalog::SharedToolCatalog,
    /// Approval-decision router, set by `build_engine`. Sub-agents spawned
    /// from this host wait on the same channel, so a path-access question a
    /// child hits reaches the same UI the parent turn prompts on. `None` for
    /// hosts built outside `build_engine` (embeds/tests) — their children
    /// then have no approval channel and simply refuse, as before.
    pub approval_router: Option<std::sync::Arc<ApprovalRouter>>,
    /// Engine-scoped policy store for this engine's session and its
    /// runner's flush sink. `None` (the default) keeps the single-engine
    /// contract: the engine's store IS the process default, so scope-less
    /// paths (/memory consolidate, embeds, tests) read the same set the
    /// engine scopes its turns with. A host that builds several engines
    /// hands each one a fresh private store here so one engine's policy
    /// flush cannot clobber another's — the runtime-thread manager (HTTP
    /// API threads, automations) does.
    pub policy_store: Option<codesmith_agent::policy::PolicyStore>,
    /// The engine's API provider, set by `build_engine` so the sub-agent
    /// runtimes this host builds derive `max_tokens` through the same
    /// provider-aware path the main turn uses. `None` for hosts built
    /// outside `build_engine` (embeds/tests) — their children fall back to
    /// the provider-blind heuristic.
    pub api_provider: Option<crate::config::ApiProvider>,
    /// Coordinator mode's ticket store (the Router/Worker board). Always
    /// present; `build_engine` swaps the Default's in-memory handle for the
    /// workspace-persisted one. Non-coordinator sessions never touch it —
    /// the store loads lazily and costs nothing until a ticket exists.
    pub ticket_store: crate::coordinator::SharedTicketStore,
}

// Manual `Debug` (mirroring `RuntimeToolServices`): `subagent_api` /
// `shell_api` are trait objects without `Debug` supertraits, so their
// presence is rendered instead of their pointees.
impl std::fmt::Debug for EngineHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineHost")
            .field("runtime_services", &self.runtime_services)
            .field("hooks", &self.hooks)
            .field("lsp_manager", &self.lsp_manager)
            .field("seam_manager", &self.seam_manager)
            .field("shell_manager", &self.shell_manager)
            .field("subagent_manager", &self.subagent_manager)
            .field("subagent_api", &true)
            .field("bg_registry_api", &true)
            .field("workshop_vars", &self.workshop_vars)
            .field("utility_llm", &self.utility_llm)
            .field("sandbox_backend", &self.sandbox_backend)
            .field("extension_runner", &self.extension_runner)
            .field("mod_reload", &self.mod_reload)
            .field("tool_catalog", &self.tool_catalog)
            .field("approval_router", &self.approval_router)
            .field("policy_store", &self.policy_store)
            .field("api_provider", &self.api_provider)
            .field("ticket_store", &true)
            .finish()
    }
}

impl Default for EngineHost {
    fn default() -> Self {
        let subagent_manager =
            new_shared_subagent_manager(std::path::PathBuf::new(), crate::config::MAX_SUBAGENTS);
        Self {
            runtime_services: RuntimeToolServices::default(),
            hooks: None,
            lsp_manager: std::sync::Arc::new(crate::lsp::LspManager::disabled()),
            seam_manager: None,
            // `shell_manager` stays `None` here: callers that share their
            // shell (REPL) set `Some` explicitly; headless paths leave it
            // `None` so `build_engine` creates a fresh manager bound to the
            // configured workspace.
            shell_manager: None,
            // Pre-erased view of the throwaway manager above; `build_engine`
            // refreshes it when it assigns the real one.
            subagent_api: Arc::new(runtime_traits::SubAgentManagerHost(Arc::clone(
                &subagent_manager,
            ))),
            // Same pattern for the background registry: a host built outside
            // `build_engine` has no background tasks to track, so an empty
            // registry makes poll/cancel well-defined no-ops instead of the
            // accessor panic this replaces.
            bg_registry_api: Arc::new(runtime_traits::BgRegistryHost {
                registry: Arc::new(tokio::sync::Mutex::new(
                    crate::background_task::BackgroundTaskRegistry::new(
                        crate::tools::shell::new_shared_shell_manager(std::path::PathBuf::new()),
                    ),
                )),
                subagent_manager: Arc::clone(&subagent_manager),
            }),
            subagent_manager,
            workshop_vars: None,
            utility_llm: None,
            main_llm: None,
            sandbox_backend: None,
            extension_runner: None,
            mod_reload: None,
            tool_catalog: Default::default(),
            approval_router: None,
            policy_store: None,
            api_provider: None,
            ticket_store: std::sync::Arc::new(std::sync::Mutex::new(
                crate::coordinator::TicketStore::in_memory(),
            )),
        }
    }
}

// === Submodules ===

mod handle;
mod runtime_traits;
pub(crate) mod tool_setup;

pub(crate) use runtime_traits::SubAgentManagerHost;

#[cfg(test)]
mod tests;

// === Plugin tool discovery ===

fn default_plugin_tools_dir() -> PathBuf {
    codesmith_config::codesmith_home()
        .unwrap_or_else(|_| {
            dirs::home_dir().map_or_else(|| PathBuf::from(".codesmith"), |h| h.join(".codesmith"))
        })
        .join("tools")
}

fn plugin_tools_dir(tools_config: Option<&crate::config::ToolsConfig>) -> PathBuf {
    if let Some(tools_config) = tools_config
        && let Some(custom_dir) = tools_config.plugin_dir.as_deref()
    {
        return PathBuf::from(shellexpand::tilde(custom_dir).as_ref());
    }
    default_plugin_tools_dir()
}

/// Discover the plugin tools in `plugin_dir`. Most installations have no
/// plugin directory: that case is a quiet no-op.
fn discover_plugin_tools(
    plugin_dir: &std::path::Path,
) -> Vec<std::sync::Arc<dyn crate::tools::spec::ToolSpec>> {
    if !plugin_dir.exists() {
        tracing::debug!(
            "Plugin directory {} does not exist, skipping",
            plugin_dir.display()
        );
        return Vec::new();
    }
    crate::tools::plugin::load_plugin_tools(plugin_dir)
}

#[cfg(test)]
fn configure_plugin_tools(
    tool_registry: &mut crate::tools::ToolRegistry,
    tools_config: Option<&crate::config::ToolsConfig>,
) -> std::collections::HashSet<String> {
    let plugin_dir = plugin_tools_dir(tools_config);
    let plugins = discover_plugin_tools(&plugin_dir);
    apply_plugin_tools(tool_registry, plugin_dir, plugins, tools_config)
}

/// Register plugin tools from the user's tools directory and apply any
/// config.toml overrides. Returns every name this call wrote to the
/// registry — auto-discovered plugins plus explicit config overrides
/// (which may replace a builtin under the same name; a shadowing
/// auto-discovered script is refused inside `register_plugins`). The written
/// set — not a before/after name diff — is what the caller needs to
/// mirror the registry's later-registration-replaces rule.
///
/// Every turn rescans the plugin directory (a `read_dir` plus a small read
/// per script), so the scan runs on the blocking pool, not the runtime thread.
async fn configure_plugin_tools_off_thread(
    tool_registry: &mut crate::tools::ToolRegistry,
    tools_config: Option<&crate::config::ToolsConfig>,
) -> std::collections::HashSet<String> {
    let plugin_dir = plugin_tools_dir(tools_config);
    let scan_dir = plugin_dir.clone();
    let plugins = tokio::task::spawn_blocking(move || discover_plugin_tools(&scan_dir))
        .await
        .unwrap_or_default();
    apply_plugin_tools(tool_registry, plugin_dir, plugins, tools_config)
}

fn apply_plugin_tools(
    tool_registry: &mut crate::tools::ToolRegistry,
    plugin_dir: std::path::PathBuf,
    plugins: Vec<std::sync::Arc<dyn crate::tools::spec::ToolSpec>>,
    tools_config: Option<&crate::config::ToolsConfig>,
) -> std::collections::HashSet<String> {
    let mut written = tool_registry.register_plugins(plugins);
    if !written.is_empty() {
        tracing::info!(
            "Loaded {} plugin tool(s) from {}",
            written.len(),
            plugin_dir.display()
        );
    }
    if let Some(tools_config) = tools_config
        && let Some(ref overrides) = tools_config.overrides
    {
        written.extend(tool_registry.apply_overrides(overrides, &plugin_dir));
    }
    written.into_iter().collect()
}

// === Construction ===

/// Recovery hint appended to auth errors when the rejected key came from an
/// environment variable and no saved config key is present. Construction-side
/// helper (takes the CLI `Config`); kept here because it names `ApiProvider`
/// variants that are CLI-coupled.
fn env_only_api_key_recovery_hint(api_config: &Config) -> Option<String> {
    if !crate::config::active_provider_uses_env_only_api_key(api_config) {
        return None;
    }

    let provider = api_config.api_provider();
    let env_var = match provider {
        ApiProvider::Deepseek => "DEEPSEEK_API_KEY",
        ApiProvider::NvidiaNim => "NVIDIA_API_KEY/NVIDIA_NIM_API_KEY",
        ApiProvider::Openai => "OPENAI_API_KEY",
        ApiProvider::Atlascloud => "ATLASCLOUD_API_KEY",
        ApiProvider::WanjieArk => "WANJIE_ARK_API_KEY/WANJIE_API_KEY/WANJIE_MAAS_API_KEY",
        ApiProvider::Volcengine => "VOLCENGINE_API_KEY/VOLCENGINE_ARK_API_KEY/ARK_API_KEY",
        ApiProvider::Openrouter => "OPENROUTER_API_KEY",
        ApiProvider::XiaomiMimo => "XIAOMI_MIMO_API_KEY/XIAOMI_API_KEY/MIMO_API_KEY",
        ApiProvider::Novita => "NOVITA_API_KEY",
        ApiProvider::Fireworks => "FIREWORKS_API_KEY",
        ApiProvider::Siliconflow => "SILICONFLOW_API_KEY",
        ApiProvider::Moonshot => "MOONSHOT_API_KEY/KIMI_API_KEY",
        ApiProvider::Sglang => "SGLANG_API_KEY",
        ApiProvider::Vllm => "VLLM_API_KEY",
        ApiProvider::Ollama => "OLLAMA_API_KEY",
        ApiProvider::Anthropic => "ANTHROPIC_API_KEY/CLAUDE_API_KEY",
    };

    Some(format!(
        "The rejected key came from {env_var}; no saved config key is present.\n\
         Run `codesmith auth status` to inspect credential sources, then \
         `codesmith auth set --provider {provider}` to save a valid key in ~/.codesmith/config.toml, \
         or remove the stale export and open a fresh shell.",
        provider = provider.as_str()
    ))
}

// === Provider registry wiring ===

/// Resolve the LLM client for `api_config` through a [`ProviderRegistry`]
/// seeded with the compiled-in rig-backed providers.
///
/// Builds the neutral [`ProviderConfig`] from the CLI `Config`'s six
/// construction fields, then delegates to `registry.build`. The engine never
/// names a concrete client type — that is the pluggability seam this slice
/// opens up.
///
/// Every provider — including the DeepSeek family — resolves to a rig-backed
/// factory from [`codesmith_providers::default_registry`]. Notably this
/// activates the **native Anthropic `/v1/messages` path**: previously every
/// provider — including `provider = "anthropic"` — routed through the
/// OpenAI-shaped hand-written client, which sent Anthropic config to
/// `/chat/completions` with bearer auth (the wrong endpoint). The rig
/// `AnthropicFactory` + `AnthropicShaper` now carries the native messages API
/// with per-block `cache_control` (verified against rig-core's serialization).
///
/// DeepSeek's thinking-mode `reasoning_content` replay (the last holdout for
/// the tui-local client) is handled by the rig adapter's `shape_messages`
/// (strip / `(reasoning omitted)` placeholder injection — #1542 / #1739 /
/// #1694) plus rig's faithful `reasoning_content` serialization for the OpenAI
/// / DeepSeek providers. See ROADMAP §A1 / §D1.
/// Wrap `client` in a [`RecordingClient`](codesmith_agent::llm_client::record_replay::RecordingClient)
/// when `CODESMITH_RECORD_LLM` is set. Misconfiguration fails loud, but as
/// a typed error the caller routes into the existing `llm_client_error`
/// channel — not a panic mid-startup, which lost the diagnostic framing and
/// any cleanup. A non-UTF-8 value is reported too, instead of silently
/// disabling a recording that was explicitly requested.
fn wrap_with_recording(client: LlmClientHandle) -> Result<LlmClientHandle, String> {
    let path = match std::env::var("CODESMITH_RECORD_LLM") {
        Ok(path) => path,
        Err(std::env::VarError::NotPresent) => return Ok(client),
        Err(std::env::VarError::NotUnicode(raw)) => {
            return Err(format!(
                "CODESMITH_RECORD_LLM is set but not valid UTF-8 ({raw:?}); refusing to run unrecorded"
            ));
        }
    };
    if path.is_empty() {
        return Ok(client);
    }
    match codesmith_agent::llm_client::record_replay::RecordingClient::new(client, &path) {
        Ok(recorder) => Ok(Arc::new(recorder) as LlmClientHandle),
        Err(e) => Err(format!(
            "CODESMITH_RECORD_LLM={path}: cannot open recording file: {e}"
        )),
    }
}

/// Give a resolved `[utility_model]` its recorder — the same recording path
/// as the main client — so multi-model sessions record completely. A
/// same-provider handle *is* `main_client`, which `build_engine` already
/// wrapped: it is returned untouched, because a second recorder would append
/// two lines per utility call and desync strict-FIFO replay. An unopenable
/// recording drops the utility (documented fallback to the main model) rather
/// than running it unrecorded.
fn record_utility_llm(
    mut utility: UtilityLlm,
    main_client: Option<&LlmClientHandle>,
) -> Option<UtilityLlm> {
    if main_client.is_some_and(|main| Arc::ptr_eq(&utility.client, main)) {
        return Some(utility);
    }
    match wrap_with_recording(utility.client) {
        Ok(client) => {
            utility.client = client;
            Some(utility)
        }
        Err(err) => {
            tracing::error!("utility model recording disabled: {err}");
            None
        }
    }
}

/// Route A — the process-shared provider registry. Seeded once from the
/// builtin `default_registry`; the extension runner upserts
/// extension-registered factories into it (via `attach_shared_providers`),
/// and `resolve_llm_client` / `resolve_utility_llm` build through it, so
/// extension providers are selectable by id at the next client resolution.
///
/// Known limitation: an already-built client is not hot-swapped — a
/// provider registered mid-session takes effect when the client is next
/// resolved (new session, provider switch, doctor, ACP/MCP handshake).
pub(crate) fn shared_providers() -> &'static SharedProviderRegistry {
    static SHARED: OnceLock<SharedProviderRegistry> = OnceLock::new();
    SHARED.get_or_init(|| {
        SharedProviderRegistry::from_registry(codesmith_providers::default_registry().clone())
    })
}

pub(crate) fn resolve_llm_client(api_config: &Config) -> anyhow::Result<LlmClientHandle> {
    resolve_llm_client_with_secrets(api_config, &codesmith_secrets::Secrets::auto_detect())
}

/// [`resolve_llm_client`] over an explicit credential-store facade.
///
/// The production wrapper auto-detects the store (the same backend
/// `codesmith auth set` and the desktop Models page write); tests inject an
/// in-memory store so key resolution never touches a real keychain. This is
/// the resolution point that makes a store-only key live — config.toml and
/// the environment still win, and prompt-free probes (`doctor`/`status`,
/// `Config::provider_api_key`) never reach the store.
pub(crate) fn resolve_llm_client_with_secrets(
    api_config: &Config,
    secrets: &codesmith_secrets::Secrets,
) -> anyhow::Result<LlmClientHandle> {
    // §D2 — when `custom_provider` is set, route to `ProviderId::Custom(id)`
    // so a host-registered factory (e.g. `mock`, or a user crate's factory)
    // is selected by id. The neutral `ProviderConfig` fields (api_key /
    // base_url / default_model / http_headers) are resolved by the `Config`
    // accessors, which already read from the matching `[[providers.custom]]`
    // entry for the custom path; only the `provider` id differs here.
    let provider = match api_config.custom_provider() {
        Some(id) => ProviderId::Custom(id.to_string()),
        None => ProviderId::from(api_config.api_provider().as_str()),
    };
    let cfg = ProviderConfig {
        provider,
        api_key: api_config.provider_api_key_from_secrets(secrets)?,
        base_url: api_config.provider_base_url(),
        default_model: api_config.default_model(),
        retry: codesmith_agent::llm_client::RetryConfig::from(api_config.retry_policy()),
        http_headers: api_config.http_headers(),
    };
    // Route A — build through the shared registry so extension-registered
    // providers (registered since process start) are selectable by id.
    let client = shared_providers().build(&cfg)?;
    // Non-streaming calls (compaction summaries, sub-agent steps, utility
    // assists) get the configured `[retry]` policy here; streaming stays
    // un-wrapped because the engine's transparent stream retry owns it.
    Ok(retry_wrap(client, cfg.retry))
}

/// Wrap `client` so `create_message` retries per `retry`. Streaming and the
/// capability endpoints are forwarded untouched.
fn retry_wrap(
    client: LlmClientHandle,
    retry: codesmith_agent::llm_client::RetryConfig,
) -> LlmClientHandle {
    Arc::new(codesmith_agent::llm_client::retrying::RetryingClient::new(
        client, retry,
    ))
}

/// The utility provider's own key where the host can read it without a
/// prompt: its configured entry, else its environment variable. A keyring
/// sentinel or an OAuth credential is not a key the host can hand over.
fn utility_provider_own_key(api_config: &Config, provider: ApiProvider) -> Option<String> {
    crate::config::configured_provider_api_key(api_config, provider).or_else(|| {
        codesmith_config::ProviderKind::parse(provider.as_str())
            .and_then(crate::provider_env_value)
            .map(|(_var, value)| value)
    })
}

/// Resolve the optional `[utility_model]` into a ready-to-use handle.
///
/// Three outcomes:
/// - table absent → `None`; every assist falls back to the main model
/// - table present, same provider, no dedicated base_url/api_key → the main
///   client is reused with a per-request model override (the rig adapter
///   honours `MessageRequest.model` over the client default)
/// - table present with a different provider (or dedicated endpoint) → a
///   second client is built through the provider registry
///
/// Building a dedicated client never fails the session: on error the utility
/// model is dropped with a warning and assists use the main model. Custom
/// gateway (`custom_provider`) setups inherit the main client via the
/// same-provider branch — an explicit `provider` cannot name a custom id.
pub(crate) fn resolve_utility_llm(
    api_config: &Config,
    main_client: Option<&LlmClientHandle>,
) -> Option<UtilityLlm> {
    // Raw table (not `utility_model_config()`): the api_key inheritance done
    // by the accessor would turn an unset key into `Some(main_key)` and break
    // the same-provider reuse check below. Inheritance happens explicitly in
    // the dedicated-client branch.
    let utility = api_config.utility_model.clone()?;
    let main_provider = api_config.api_provider();
    let provider = utility.provider.unwrap_or(main_provider);
    let inherits_main =
        provider == main_provider && utility.base_url.is_none() && utility.api_key.is_none();
    if inherits_main {
        let client = main_client?.clone();
        return Some(UtilityLlm {
            client,
            model: utility.model,
        });
    }

    // Key resolution: an explicit utility key wins; otherwise the main key is
    // only valid for the same provider (never leak one vendor's key to
    // another). A cross-provider table without a key is a config error:
    // factories defer auth errors to call time, so building with an empty
    // key "succeeds" and every assist then 401s with no fallback — drop the
    // utility here instead (the documented fallback to the main model).
    let api_key = if let Some(key) = utility.api_key.clone() {
        key
    } else if provider == main_provider {
        // Mirror the main client's resolution (config → env → credential
        // store): a dedicated same-provider endpoint must accept a key that
        // only the store holds, or assists 401 while the main turn works.
        api_config
            .provider_api_key_from_secrets(&codesmith_secrets::Secrets::auto_detect())
            .unwrap_or_default()
    } else if crate::config::has_api_key_for(api_config, provider)
        || crate::config::provider_is_self_hosted(provider)
    {
        // The utility provider's own key as far as the host can read it
        // without a prompt (its config entry, else its environment
        // variable — never the main provider's). An empty key used to go
        // out here on the assumption that the factories resolve it, and
        // only the anthropic one did: deepseek / openai / openai-compat
        // utilities answered every assist with `Bearer `.
        utility_provider_own_key(api_config, provider).unwrap_or_default()
    } else {
        // Known limitation: a cross-provider utility key that exists only in
        // the credential store still lands here — `has_api_key_for` is
        // prompt-free by contract and does not probe the store.
        tracing::warn!(
            "utility model provider '{}' has no api_key (keys are never inherited across \
             providers); assists fall back to the main model",
            provider.as_str()
        );
        return None;
    };
    let cfg = ProviderConfig {
        provider: ProviderId::from(provider.as_str()),
        api_key,
        // Only a same-provider utility may inherit the main base_url: pairing
        // the main endpoint with another vendor's wire protocol would send
        // requests to the wrong service. Cross-provider leaves it empty so
        // the registry/manifest default applies.
        base_url: utility.base_url.clone().unwrap_or_else(|| {
            if provider == main_provider {
                api_config.provider_base_url()
            } else {
                String::new()
            }
        }),
        default_model: utility.model.clone(),
        retry: codesmith_agent::llm_client::RetryConfig::from(api_config.retry_policy()),
        http_headers: api_config.http_headers(),
    };
    match shared_providers().build(&cfg) {
        Ok(client) => Some(UtilityLlm {
            client: retry_wrap(client, cfg.retry),
            model: utility.model,
        }),
        Err(err) => {
            tracing::warn!(
                "utility model client unavailable; assists fall back to the main model: {err:#}"
            );
            None
        }
    }
}

/// Resolve the seam client + model (#159) honouring, in order:
/// 1. an explicit `[context] seam_model` — keeps the main client, the id
///    belongs to the main provider
/// 2. a configured utility model — one that inherits the main endpoint
///    reuses the main client with a per-request model override; any other
///    (cross-provider, or a dedicated same-provider endpoint) uses the
///    utility client
/// 3. the active provider's light tier (cheap-and-fast summarizer), which
///    falls back to the effective main model on pass-through providers —
///    never a hardcoded DeepSeek ID that the provider may not serve
pub(crate) fn resolve_seam_model_and_client(
    api_config: &Config,
    main_client: &LlmClientHandle,
    utility_llm: &Option<UtilityLlm>,
) -> (LlmClientHandle, String) {
    if let Some(explicit) = api_config.context.seam_model.clone() {
        return (main_client.clone(), explicit);
    }
    match utility_llm.as_ref() {
        Some(utility) => {
            // Compared by handle, not provider tag: a dedicated
            // same-provider endpoint is its own client.
            let client = if std::sync::Arc::ptr_eq(&utility.client, main_client) {
                main_client.clone()
            } else {
                utility.client.clone()
            };
            (client, utility.model.clone())
        }
        None => (
            main_client.clone(),
            api_config.resolve_model_tier(crate::config::ModelTier::Light),
        ),
    }
}

// === §F1 Extension runtime wiring ===

/// Discover compiled-in extensions, reconcile with the on-disk
/// [`ExtensionStateStore`](crate::extension_state::ExtensionStateStore)
/// (skip disabled), load + configure each against a stub
/// [`ExtensionApi`](codesmith_extensions::ExtensionApi), then `bind_core`
/// the host context. Returns the bound runner — cloned into each fresh
/// per-turn `HostAgentExecutor` (via `with_extension_runner`) AND surfaced
/// on [`EngineHandle::extension_runner`] for the `/extension` commands.
///
/// Mirrors the spec §6.1 reload sequence (steps 2-5): re-discover →
/// reconcile → re-load → re-configure → bind_core. Slice 1 does NOT
/// re-discover on `/extension reload` (§F2 wires live reload); this fn
/// runs once at engine build.
///
/// The async `Extension::configure` calls are driven on a fresh
/// single-thread runtime spawned on a plain OS thread (see the inline
/// rationale at step 3) rather than `tokio::task::block_in_place`: the
/// latter is only valid inside a multi-thread runtime (the CLI's
/// `#[tokio::main]` is multi-thread so it works in prod, but
/// `#[tokio::test]` defaults to `current_thread` and would panic), and
/// creating + dropping a nested runtime from a runtime worker thread
/// panics on shutdown. The OS-thread approach works in both. §F2 may
/// harden to share the host runtime.
fn build_extension_runtime(
    workspace: &std::path::Path,
    mods_enabled: bool,
    builtin_selected: &[String],
    shared_cancel_token: Arc<StdMutex<tokio_util::sync::CancellationToken>>,
    policy_store: &codesmith_agent::policy::PolicyStore,
) -> (Arc<codesmith_extensions::ExtensionRunner>, PopulateReport) {
    let runner = Arc::new(codesmith_extensions::ExtensionRunner::new());
    // Route A — the runner's provider flush target is the same shared
    // registry `resolve_llm_client` builds through, so extension-registered
    // providers are visible to every resolution path.
    runner.attach_shared_providers(shared_providers().clone());
    // The engine's policy sink, bound before populate so the first
    // generation's flush already lands in this engine's store.
    runner.bind_policy_store(policy_store.clone());
    // An unreadable state store (e.g. EACCES) must not silently fail open:
    // the empty default re-enables every extension the user explicitly
    // disabled. Log it so the silent re-enable is at least attributable.
    let state = crate::extension_state::ExtensionStateStore::load_default().unwrap_or_else(|err| {
        tracing::error!("extension state unreadable ({err:#}); proceeding as all-enabled");
        Default::default()
    });
    let mod_state = crate::mod_state::ModStateStore::load_default().unwrap_or_else(|err| {
        tracing::error!("mod state unreadable ({err:#}); proceeding as all-enabled");
        Default::default()
    });
    let report = populate_extension_runtime(
        &runner,
        workspace,
        &state,
        &mod_state,
        mods_enabled,
        builtin_selected,
        shared_cancel_token,
    );
    (runner, report)
}

/// Result of a populate pass (§F script mod layer Phase B6): how many
/// script mods loaded + which discovered mods await first-activation
/// consent. The REPL surfaces `pending_mods` as a passive notice.
#[derive(Debug, Clone, Default)]
pub struct PopulateReport {
    pub loaded_mods: usize,
    pub pending_mods: Vec<crate::mod_ops::PendingModInfo>,
    /// Discipline 5 — startup composition audit: one entry per discovered
    /// extension/mod with its terminal status. Failures keep the original
    /// error string; `failed_audit_lines` is the shared diagnostic format.
    pub audit: Vec<StartupAuditEntry>,
    /// The in-flight-turn drain a RELOAD performed before clearing (general-agent
    /// structural ownership, `turn_lease`). `None` on startup populate —
    /// a fresh runtime has nothing in flight to drain.
    pub drain: Option<codesmith_agent_runtime::turn_lease::DrainOutcome>,
}

/// One extension-layer startup entry (discipline 5). `populate_extension_runtime`
/// collects one per discovered extension/mod.
///
/// Known limitations: a mod whose `mod.toml` fails discovery gets no entry
/// (it has no loadable identity) — discovery-stage skips stay in the
/// `tracing` warn log; and CodeSmith has no "required" extension concept,
/// so there is no audit-fails-fatal branch — optional extensions stay
/// fail-soft with this structured record instead.
#[derive(Debug, Clone)]
pub struct StartupAuditEntry {
    pub id: String,
    pub source: AuditSource,
    pub status: AuditStatus,
}

impl StartupAuditEntry {
    fn new(id: String, source: AuditSource, status: AuditStatus) -> Self {
        Self { id, source, status }
    }
}

/// Where an audited entry came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditSource {
    CompiledIn,
    Dylib {
        global: bool,
    },
    ScriptMod {
        global: bool,
    },
    /// Embedded builtin Rhai tier (default policies) — always loads, even
    /// with `[mods] enabled = false`.
    Builtin,
}

impl AuditSource {
    fn label(self) -> String {
        let scope = |global: bool| if global { "global" } else { "project" };
        match self {
            Self::CompiledIn => "compiled-in".to_string(),
            Self::Dylib { global } => format!("dylib, {}", scope(global)),
            Self::ScriptMod { global } => format!("script mod, {}", scope(global)),
            Self::Builtin => "builtin mod".to_string(),
        }
    }
}

/// Terminal status of an audited entry. `Failed` preserves the original
/// error string so the structured diagnostic replaces half a
/// troubleshooting doc.
#[derive(Debug, Clone)]
pub enum AuditStatus {
    Loaded,
    Failed {
        error: String,
    },
    /// Discovered but awaits first-activation consent (script mods only).
    PendingConsent,
    /// Disabled via `/extension` state or mods_state.
    Disabled,
    /// Dropped by the project trust gate (project-local source in an
    /// untrusted workspace).
    TrustGated,
}

/// `id [source]: first-line-of-error` for every failed audit entry — the
/// shared diagnostic format for the startup notice (`ui.rs`) and the
/// reload message (`mod_ops::reload_mods`).
pub(crate) fn failed_audit_lines(audit: &[StartupAuditEntry]) -> Vec<String> {
    audit
        .iter()
        .filter_map(|e| match &e.status {
            AuditStatus::Failed { error } => {
                let first: String = error
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(120)
                    .collect();
                Some(format!("{} [{}]: {first}", e.id, e.source.label()))
            }
            _ => None,
        })
        .collect()
}

/// Shared discover → reconcile → load → `bind_core` for both the initial build
/// and live reload. Does NOT clear handlers or bump generation — a fresh runner
/// needs neither, and [`reload_extension_runtime`] does both before calling
/// this.
fn populate_extension_runtime(
    runner: &Arc<codesmith_extensions::ExtensionRunner>,
    workspace: &std::path::Path,
    state: &crate::extension_state::ExtensionStateStore,
    mod_state: &crate::mod_state::ModStateStore,
    mods_enabled: bool,
    builtin_selected: &[String],
    shared_cancel_token: Arc<StdMutex<tokio_util::sync::CancellationToken>>,
) -> PopulateReport {
    // 1. Discover compiled-in extensions (inventory).
    let discovered = codesmith_extensions::discover_static();

    // 2. Reconcile with state: skip disabled (the audit records it —
    //    discipline 5: a disabled extension is visible, not silently gone).
    let mut audit: Vec<StartupAuditEntry> = Vec::new();
    let mut enabled = Vec::new();
    for reg in discovered {
        if state.is_enabled(&reg.metadata.id) {
            enabled.push(reg);
        } else {
            audit.push(StartupAuditEntry::new(
                reg.metadata.id.to_string(),
                AuditSource::CompiledIn,
                AuditStatus::Disabled,
            ));
        }
    }

    // §F5b — discover dylibs (global + project; configured paths → §F5c
    // when settings.extensions lands). Global dir = ~/.codesmith/extensions
    // (effective_home_dir re-exported via crate::config); project dir =
    // <workspace>/.codesmith/extensions. apply_trust_gate drops project-local
    // (!global) sources when the workspace is not trusted (Model A — consume
    // FirstLoad's persisted-trust flip via is_workspace_trusted). Discovery is
    // trust-agnostic; the gate is the host's concern.
    let global_dir = codesmith_config::codesmith_home()
        .ok()
        .map(|home| home.join("extensions"));
    let project_dir = workspace.join(".codesmith").join("extensions");
    let project_trusted = crate::config::is_workspace_trusted(workspace);
    let global_roots: Vec<std::path::PathBuf> = global_dir.into_iter().collect();
    let project_roots = vec![project_dir];
    let discovered_dylib = codesmith_extensions::discover_dylib(&global_roots, &project_roots);
    // Trust gate first (audit records gated entries), then the disabled
    // filter (audit records those too).
    let (gated, surviving): (Vec<_>, Vec<_>) = if !project_trusted {
        discovered_dylib.into_iter().partition(|d| !d.global)
    } else {
        (Vec::new(), discovered_dylib)
    };
    for d in gated {
        audit.push(StartupAuditEntry::new(
            d.id,
            AuditSource::Dylib { global: d.global },
            AuditStatus::TrustGated,
        ));
    }
    let mut enabled_dylib = Vec::new();
    for d in surviving {
        if state.is_enabled(&d.id) {
            enabled_dylib.push(d);
        } else {
            audit.push(StartupAuditEntry::new(
                d.id,
                AuditSource::Dylib { global: d.global },
                AuditStatus::Disabled,
            ));
        }
    }

    // §F script mod layer Phase B6 — discover script mods, gate on trust +
    // activation state. Disabled mods skip; discovered-but-not-activated
    // mods skip AND are collected for the passive pending notice (the
    // first-activation consent gate, plan §五). An activated mod whose
    // entry-file hash no longer matches the recorded activation hash also
    // returns to pending: activation consent is bound to the content the
    // user approved (review round 3 — a git-pulled or auto-edited .rhai
    // must not execute on standing consent). A hash-less legacy activation
    // loads once and backfills its hash — on state re-loaded under
    // `mod_state_lock`, NOT on this (lock-free) snapshot.
    let mut pending_mods: Vec<crate::mod_ops::PendingModInfo> = Vec::new();
    let mut mods_to_load: Vec<codesmith_extensions::DiscoveredMod> = Vec::new();
    if mods_enabled {
        let discovered_mods = crate::mod_ops::discover_workspace_mods(workspace);
        for m in discovered_mods {
            if mod_state.is_disabled(&m.id) {
                audit.push(StartupAuditEntry::new(
                    m.id.clone(),
                    AuditSource::ScriptMod { global: m.global },
                    AuditStatus::Disabled,
                ));
                continue;
            }
            if !mod_state.is_activated(&m.id) {
                audit.push(StartupAuditEntry::new(
                    m.id.clone(),
                    AuditSource::ScriptMod { global: m.global },
                    AuditStatus::PendingConsent,
                ));
                pending_mods.push(crate::mod_ops::PendingModInfo::from_discovered(&m));
                continue;
            }
            let actual_hash = match crate::mod_ops::entry_file_hash(&m.entry_path) {
                Ok(h) => h,
                Err(e) => {
                    audit.push(StartupAuditEntry::new(
                        m.id.clone(),
                        AuditSource::ScriptMod { global: m.global },
                        AuditStatus::Failed { error: e },
                    ));
                    continue;
                }
            };
            match mod_state.activation_hash_state(&m.id, &actual_hash) {
                crate::mod_state::ActivationHashState::Matches => {}
                crate::mod_state::ActivationHashState::NoRecord => {
                    // Review round 5: record on a store re-loaded UNDER the
                    // lock, not on the caller's snapshot. The snapshot was
                    // loaded without the guard (the reload path must not
                    // hold it across populate — this branch acquires it),
                    // and persisting it wholesale would erase any /mods or
                    // manage_mods mutation that landed since that load (a
                    // lost activate returns a mod to pending; a lost
                    // disable silently re-enables it).
                    let _guard = crate::mod_ops::mod_state_lock();
                    match mod_state.reload() {
                        Ok(mut fresh) => {
                            if let Err(e) = fresh.record_activation_hash(&m.id, &actual_hash) {
                                tracing::warn!(
                                    target: "codesmith_mods",
                                    "backfill activation hash for {}: {e}",
                                    m.id
                                );
                            }
                        }
                        Err(e) => tracing::warn!(
                            target: "codesmith_mods",
                            "backfill activation hash for {}: state unreadable ({e})",
                            m.id
                        ),
                    }
                }
                crate::mod_state::ActivationHashState::Changed => {
                    audit.push(StartupAuditEntry::new(
                        m.id.clone(),
                        AuditSource::ScriptMod { global: m.global },
                        AuditStatus::PendingConsent,
                    ));
                    pending_mods.push(crate::mod_ops::PendingModInfo::changed_content(&m));
                    continue;
                }
            }
            mods_to_load.push(m);
        }
    }

    // 3. Load + configure each against the stub api (best-effort; §F2 logs).
    //    The async `Extension::configure` is driven on a fresh single-thread
    //    runtime spawned on a plain OS thread: creating + dropping a tokio
    //    runtime from within another runtime's worker thread panics on
    //    shutdown (tokio blocking/shutdown.rs); and `tokio::task::block_in_place`
    //    is only valid inside a multi-thread runtime (the CLI's
    //    `#[tokio::main]` is multi-thread so it works in prod, but
    //    `#[tokio::test]` defaults to `current_thread` and would panic). The
    //    spawned thread owns the runtime's lifetime cleanly; `std::thread::scope`
    //    blocks until it completes. Skipped entirely when nothing's enabled
    //    (slice 1 pre-T10: no compiled-in extensions → tests stay fast + panic-free).
    let mods_kv_dir = mod_state.kv_dir();
    let loaded_mods_cell = &std::sync::atomic::AtomicUsize::new(0);
    // Discipline 5 — audit entries continue inside the load thread (Loaded /
    // Failed{original error}); pre-thread entries (Disabled / PendingConsent
    // / TrustGated) were pushed above.
    let audit_cell: &StdMutex<Vec<StartupAuditEntry>> = &StdMutex::new(audit);
    // The builtin Rhai tier always loads (default policies — `[mods]
    // enabled` gates user mods only), so the load thread always runs.
    if !enabled.is_empty()
        || !enabled_dylib.is_empty()
        || !mods_to_load.is_empty()
        || !codesmith_extensions::BUILTIN_MODS.is_empty()
    {
        let runner_for_thread = runner.clone();
        std::thread::scope(|s| {
            s.spawn(move || {
                let load_rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("extension load runtime");
                // Builtin tier first — user mods load after it, so their
                // policy registrations win the last-wins resolution.
                // Script origin: these registrations hold retained script
                // ASTs (§F5d unload-safety tier — they may scope into
                // sub-agent registries; dylib contributions may not).
                for (id, result) in codesmith_extensions::load_builtin_mods(
                    runner_for_thread.message_projection_hub(),
                    builtin_selected,
                ) {
                    match result {
                        Ok(m) => match load_rt.block_on(
                            runner_for_thread
                                .load_as(&m, codesmith_extensions::RegistrationOrigin::Script),
                        ) {
                            Ok(()) => {
                                runner_for_thread.retain_mod(Arc::new(m));
                                audit_cell.lock().expect("audit cell poisoned").push(
                                    StartupAuditEntry::new(
                                        id,
                                        AuditSource::Builtin,
                                        AuditStatus::Loaded,
                                    ),
                                );
                            }
                            Err(e) => audit_cell.lock().expect("audit cell poisoned").push(
                                StartupAuditEntry::new(
                                    id,
                                    AuditSource::Builtin,
                                    AuditStatus::Failed {
                                        error: e.to_string(),
                                    },
                                ),
                            ),
                        },
                        Err(e) => audit_cell.lock().expect("audit cell poisoned").push(
                            StartupAuditEntry::new(
                                id,
                                AuditSource::Builtin,
                                AuditStatus::Failed {
                                    error: e.to_string(),
                                },
                            ),
                        ),
                    }
                }
                for reg in enabled {
                    let id = reg.metadata.id.to_string();
                    let ext = (reg.factory)();
                    match load_rt.block_on(runner_for_thread.load(&*ext)) {
                        Ok(()) => audit_cell.lock().expect("audit cell poisoned").push(
                            StartupAuditEntry::new(
                                id,
                                AuditSource::CompiledIn,
                                AuditStatus::Loaded,
                            ),
                        ),
                        Err(e) => audit_cell.lock().expect("audit cell poisoned").push(
                            StartupAuditEntry::new(
                                id,
                                AuditSource::CompiledIn,
                                AuditStatus::Failed {
                                    error: e.to_string(),
                                },
                            ),
                        ),
                    }
                }
                // §F5b — load each discovered dylib on the same load
                // runtime. Best-effort: a failing dylib is warned + skipped
                // (§8.3 isolation) and audited as Failed.
                for d in enabled_dylib {
                    let (id, global) = (d.id.clone(), d.global);
                    match load_rt.block_on(runner_for_thread.load_dylib(&d.dylib_path)) {
                        Ok(()) => audit_cell.lock().expect("audit cell poisoned").push(
                            StartupAuditEntry::new(
                                id,
                                AuditSource::Dylib { global },
                                AuditStatus::Loaded,
                            ),
                        ),
                        Err(e) => {
                            tracing::warn!(
                                target: "codesmith_extensions::loader",
                                "skip dylib {}: {e}",
                                d.dylib_path.display()
                            );
                            audit_cell.lock().expect("audit cell poisoned").push(
                                StartupAuditEntry::new(
                                    id,
                                    AuditSource::Dylib { global },
                                    AuditStatus::Failed {
                                        error: e.to_string(),
                                    },
                                ),
                            );
                        }
                    }
                }
                // §F script mod layer — load each activated script mod on
                // the same load runtime (best-effort isolation, same as
                // dylibs: a failing mod is warned + skipped and audited as
                // Failed).
                for m in mods_to_load {
                    let (id, global) = (m.id.clone(), m.global);
                    match crate::mod_ops::load_rhai_mod(
                        &m,
                        mods_kv_dir.as_deref(),
                        runner_for_thread.message_projection_hub(),
                    ) {
                        Ok(rhai_mod) => {
                            match load_rt.block_on(runner_for_thread.load_as(
                                &rhai_mod,
                                codesmith_extensions::RegistrationOrigin::Script,
                            )) {
                                Ok(()) => {
                                    // Per-mod lifecycle — retain the compiled form
                                    // so a later single-mod unload replays this
                                    // mod without recompiling.
                                    runner_for_thread.retain_mod(Arc::new(rhai_mod));
                                    loaded_mods_cell
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    audit_cell.lock().expect("audit cell poisoned").push(
                                        StartupAuditEntry::new(
                                            id,
                                            AuditSource::ScriptMod { global },
                                            AuditStatus::Loaded,
                                        ),
                                    );
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        target: "codesmith_mods",
                                        "configure mod {}: {e}",
                                        id
                                    );
                                    audit_cell.lock().expect("audit cell poisoned").push(
                                        StartupAuditEntry::new(
                                            id,
                                            AuditSource::ScriptMod { global },
                                            AuditStatus::Failed {
                                                error: e.to_string(),
                                            },
                                        ),
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                target: "codesmith_mods",
                                "skip mod {} ({}): {e}",
                                id,
                                m.dir.display()
                            );
                            audit_cell.lock().expect("audit cell poisoned").push(
                                StartupAuditEntry::new(
                                    id,
                                    AuditSource::ScriptMod { global },
                                    AuditStatus::Failed {
                                        error: e.to_string(),
                                    },
                                ),
                            );
                        }
                    }
                }
            });
        });
    }

    // 4. Build the host context + bind_core. The `idle` flag + the engine's
    //    **shared** `cancel_token` `Arc` are handed to the context so handlers
    //    observe host state + cancel. §F2c Layer 2: the shared `Arc<Mutex<_>>`
    //    form (not a snapshot) so `ctx.signal()` reflects per-turn
    //    `reset_cancel_token` swaps.
    let idle = Arc::new(std::sync::Mutex::new(true));
    let ctx = Arc::new(codesmith_extensions::HostExtensionContext::new(
        workspace.to_path_buf(),
        codesmith_agent::extension::ExtensionMode::Interactive,
        idle,
        shared_cancel_token,
        runner.generation_arc(),
    ));
    runner.bind_core(ctx);
    // Mod-registered builtin disables: the framework stores names opaquely;
    // warn on names the host's builtin table does not know (script-bug
    // posture — warn + no-op, mirroring bad policy knobs, not a load
    // failure).
    for name in runner.disabled_builtin_commands() {
        if crate::interactive::commands::registry::Command::resolve(&name).is_none() {
            tracing::warn!(
                target: "codesmith_mods",
                "mod disabled unknown command {name:?} — no built-in matches; ignored"
            );
        }
    }
    // Discipline 5 — collect the audit, keep a stable order, and leave one
    // structured summary line when anything failed (per-failure warns are
    // already logged above; this is the count + call to action).
    let mut audit = std::mem::take(&mut *audit_cell.lock().expect("audit cell poisoned"));
    audit.sort_by(|a, b| a.id.cmp(&b.id));
    let failed = audit
        .iter()
        .filter(|e| matches!(e.status, AuditStatus::Failed { .. }))
        .count();
    if failed > 0 {
        tracing::warn!(
            target: "codesmith_extensions",
            "startup audit: {failed} extension(s) failed to load — fix and /extension reload"
        );
    }
    PopulateReport {
        loaded_mods: loaded_mods_cell.load(std::sync::atomic::Ordering::Relaxed),
        pending_mods,
        audit,
        drain: None,
    }
}

/// The reason a reload drain writes onto every lease it cancels (the general-agent
/// `disposed` analog) — the stopped sub-agent surfaces it as its progress
/// line.
pub const EXTENSION_RELOAD_DRAIN_REASON: &str = "extension reload";

/// How long a reload waits for its drained sub-agents to settle before
/// proceeding without them (they stay cancelled and stop at their next
/// checkpoint). Generous against a mid-tool call (a 30s tool bound), short
/// enough that `/extension reload` never feels hung.
pub const RELOAD_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// §F2b T7 — live reload: re-discover + re-load + re-bind on the **shared**
/// runner `Arc` (every holder — `App.extension_runner` + the Engine's per-turn
/// `HostAgentExecutor` clone — sees the update, since it's the same `Arc`).
/// First drains the runner's in-flight sub-agent turns (general-agent structural
/// ownership; see below), then clears handlers so `bind_core`'s append-drain
/// doesn't duplicate, + bumps generation so any previously-captured
/// `ExtensionApi`/`ExtensionContext` reads stale (spec §7.3). Called by
/// `/extension reload` (`extension_commands`). `shared_cancel_token` is the
/// engine's shared cancel-token `Arc` — §F2c Layer 2 passes the **live**
/// engine token (not a fresh one) so a handler's `ctx.signal()` reflects the
/// engine's per-turn `reset_cancel_token` (no handler reads it yet; this is
/// forward-looking infra). `drain_timeout` bounds the drain wait (production
/// callers pass [`RELOAD_DRAIN_TIMEOUT`]; tests pass short bounds).
// The opt-in builtin selection adds a param to an already-wide reload
// signature (same allow class as `populate_extension_runtime` callers).
#[allow(clippy::too_many_arguments)]
pub fn reload_extension_runtime(
    runner: &Arc<codesmith_extensions::ExtensionRunner>,
    workspace: &std::path::Path,
    state: &crate::extension_state::ExtensionStateStore,
    mod_state: &crate::mod_state::ModStateStore,
    mods_enabled: bool,
    builtin_selected: &[String],
    shared_cancel_token: Arc<StdMutex<tokio_util::sync::CancellationToken>>,
    drain_timeout: std::time::Duration,
) -> PopulateReport {
    // Structural ownership (general agent), before anything is cleared: cancel the
    // in-flight sub-agent turns assembled under this runner — reason
    // latched, deepest spawn depth first — and wait a bounded time for
    // them to release. Depth 0 (the main turn) is never selected: from
    // the REPL no main turn is in flight, and from the `manage_mods` tool
    // the main turn is the reload's initiator (draining it would be a
    // self-wait). A lease that outlives the bound is reported, not fatal
    // — sub-agents hold no dylib-origin handles (5b), so the two-phase
    // unload below stays safe either way. Blocking: both production
    // callers run this under `spawn_blocking`.
    let drain = codesmith_agent_runtime::turn_lease::shared_turn_leases().drain(
        runner,
        |_, depth| depth >= 1,
        EXTENSION_RELOAD_DRAIN_REASON,
        drain_timeout,
    );
    if !drain.outstanding.is_empty() {
        let stuck: Vec<String> = drain
            .outstanding
            .iter()
            .map(|key| key.agent.clone())
            .collect();
        tracing::warn!(
            target: "codesmith_extensions",
            "{} sub-agent(s) [{}] did not settle within the reload drain bound ({drain_timeout:?}); \
             they stay cancelled and stop at their next checkpoint",
            drain.outstanding.len(),
            stuck.join(", ")
        );
    }
    // Whole-layer reload: drop every bound registration (the runner's clear
    // suite — handlers/tools/tool restrictions/commands/providers/prompt
    // sections/skills/message projections) AND the retained script-mod
    // slots (the repopulate below re-compiles from disk and re-retains).
    // See each clear_* method for the per-contribution concurrency
    // reasoning.
    runner.clear_bound_registrations();
    runner.clear_mod_slots();
    // §F5d T4 — move the live dylib `Library`s into `pending_drop` (UI-thread
    // MOVE: `mem::take` under one lock, the `Library` stays alive). The engine
    // op-loop top then `drop_pending`s them at the first moment the
    // turn-lease dlclose gate reports no in-flight holder assembled under a
    // retired generation (the main turn's lease is released between turns;
    // sub-agents declare no dylib exposure — see agent-runtime
    // `engine/mod.rs` op-loop + `turn_lease`, spec §4a/§4b).
    // `populate_extension_runtime` loads fresh dylibs into `libraries`
    // below. Idempotent + safe concurrent with an in-flight turn.
    runner.drain_libraries_to_pending();
    runner.invalidate();
    let mut report = populate_extension_runtime(
        runner,
        workspace,
        state,
        mod_state,
        mods_enabled,
        builtin_selected,
        shared_cancel_token,
    );
    report.drain = Some(drain);
    report
}

/// Assemble an [`Engine`] from CLI-coupled construction state.
///
/// Creates the op / event / approval / user-input / steer / subagent
/// channels, resolves the LLM client, builds the system prompt, wires the
/// concrete host managers (shell, subagent, seam, LSP, workshop, sandbox,
/// background-task registry), then delegates struct assembly to
/// [`Engine::new_runtime`] in `codesmith-agent-runtime`.
#[allow(clippy::too_many_arguments)]
pub fn build_engine(
    mut config: EngineConfig,
    api_config: &Config,
    injected_client: Option<LlmClientHandle>,
    mut host: EngineHost,
) -> (Engine, EngineHandle) {
    let (tx_op, rx_op) = mpsc::channel(32);
    let (tx_event, rx_event) = mpsc::channel(256);
    let (tx_approval, rx_approval) = mpsc::channel(64);
    // The host keeps an `Arc` handle so sub-agents it spawns wait on the same
    // channel: a child's path-access question is answered by the same UI,
    // through the same router (concurrent waiters, answers routed by id).
    let approval_router = Arc::new(ApprovalRouter::new(rx_approval));
    let (tx_user_input, rx_user_input) = mpsc::channel(32);
    let (tx_steer, rx_steer) = mpsc::channel(64);
    // Round 10 TODO-69 — the parent-completion channel plus its idle-wake
    // side-band signal: a completion landing while the engine is idle (no
    // turn running) pokes the op loop, which synthesizes the next turn so
    // the pre-request drain delivers it. The `Notify` is shared between the
    // sender wrapper and `Engine::new_runtime`.
    let idle_wake = std::sync::Arc::new(tokio::sync::Notify::new());
    let (tx_subagent_completion, rx_subagent_completion) =
        codesmith_agent_runtime::subagent::SubAgentCompletionSender::channel(idle_wake.clone());
    let cancel_token = CancellationToken::new();
    let shared_cancel_token = Arc::new(StdMutex::new(cancel_token.clone()));
    let cancel_reason: Arc<StdMutex<Option<CancelReason>>> = Arc::new(StdMutex::new(None));
    let tool_exec_lock = Arc::new(RwLock::new(()));

    // §F1 — build the extension runtime + bind to the host executor. §F2c
    // Layer 2: hand the engine's **shared** `cancel_token` `Arc` (not a
    // snapshot clone) so `ctx.signal()` reflects per-turn resets.
    // §F script mod layer — the populate report's pending list rides on the
    // handle for the REPL's passive first-run notice.
    let mods_enabled = api_config.mods_enabled();
    // Engine-scoped policy store: the host's private store when it hands
    // one in (a multi-engine host — the runtime-thread manager — keeps each
    // engine's set private so one engine's flush cannot clobber another's),
    // else the process default — the single-engine contract, where the
    // engine's store IS the process default so scope-less paths (/memory
    // consolidate, embeds, tests) read the same set the engine scopes its
    // turns with, exactly the pre-scoping behaviour.
    let policy_store = host
        .policy_store
        .take()
        .unwrap_or_else(codesmith_agent::policy::PolicyStore::process_default);
    let (extension_runner, mods_report) = build_extension_runtime(
        &config.workspace,
        mods_enabled,
        &api_config.builtin_mods_selected(),
        shared_cancel_token.clone(),
        &policy_store,
    );
    // §F2c — surface the runner on `EngineHost` too so `HostServices`
    // (`build_turn_dispatcher` / `spawn_subagent`) can emit `ProjectTrust`
    // without going through the `Engine`.
    host.extension_runner = Some(extension_runner.clone());
    // §F script mod layer — the `manage_mods` tool reload context.
    if mods_enabled {
        host.mod_reload = Some(crate::mod_ops::ModReloadCtx {
            runner: extension_runner.clone(),
            workspace: config.workspace.clone(),
            shared_cancel_token: shared_cancel_token.clone(),
            mods_enabled,
            builtin_selected: api_config.builtin_mods_selected(),
            session_mods: Arc::new(crate::mod_ops::SessionMods::default()),
        });
    }

    // Router/Worker: the coordinator's ticket store — workspace-persisted,
    // lazily loaded, shared by the spawn path, the worker report tool, the
    // board tools, and the turn's board digest seam. The digest provider is
    // installed once the sub-agent manager is final (below): it derives a
    // ticket's stage from that manager's live worker status. Installing it
    // is unconditional: outside coordinator mode the executor never asks
    // (mode-gated at the pre-request seam).
    host.ticket_store = std::sync::Arc::new(std::sync::Mutex::new(
        crate::coordinator::TicketStore::for_workspace(&config.workspace),
    ));

    if config.features.enabled(Feature::AgentTeams) {
        let team_context = config
            .team_context
            .clone()
            .or_else(|| host.runtime_services.team_context.clone())
            .unwrap_or_else(crate::tools::team::new_shared_team_context);
        config.team_context = Some(team_context.clone());
        host.runtime_services.team_context = Some(team_context);
        if host.runtime_services.permission_request_registry.is_none() {
            host.runtime_services.permission_request_registry =
                Some(crate::tools::team::new_shared_permission_registry());
        }
    }

    // Create the LLM client via the provider registry (abstraction/impl seam).
    // `injected_client` (tests) short-circuits; otherwise resolve through a
    // `ProviderRegistry` so the engine no longer names a concrete client type.
    let (llm_client, llm_client_error) = match injected_client {
        Some(client) => (Some(client), None),
        None => match resolve_llm_client(api_config) {
            Ok(client) => (Some(client), None),
            Err(err) => (None, Some(err.to_string())),
        },
    };
    let api_key_env_only_recovery = env_only_api_key_recovery_hint(api_config);
    // Record/replay (dev plan capability 1+2): wrap the resolved client in
    // a JSONL recorder when CODESMITH_RECORD_LLM is set, so main-turn model
    // calls (full request envelope + streamed response) are replayable
    // keyless. A cross-provider `[utility_model]` client is built separately
    // in `resolve_utility_llm` and gets its own recorder below
    // (`record_utility_llm`); a same-provider one is this same handle.
    let (llm_client, llm_client_error) = match llm_client {
        Some(client) => match wrap_with_recording(client) {
            Ok(client) => (Some(client), llm_client_error),
            Err(err) => (None, Some(err)),
        },
        None => (None, llm_client_error),
    };

    let mut session = Session::new(
        config.model.clone(),
        config.workspace.clone(),
        config.allow_shell,
        config.trust_mode,
        config.notes_path.clone(),
        config.mcp_config_path.clone(),
    );
    // The session carries the store chosen above; `Engine::run` enters it
    // as the ambient scope for every turn.
    session.policies = policy_store;
    // Set up stable system prompt with project context (default to agent mode).
    let (user_memory_block, knowledge_prompt_block) = if config.kod_enabled {
        let kod_block = codesmith_agent_runtime::memory::compose_kod_block(&config.memory_dir);
        match kod_block {
            Some(block) => (None, Some(block)),
            None => (
                codesmith_agent_runtime::memory::compose_block(
                    config.memory_enabled,
                    &config.memory_path,
                ),
                None,
            ),
        }
    } else {
        (
            codesmith_agent_runtime::memory::compose_block(
                config.memory_enabled,
                &config.memory_path,
            ),
            None,
        )
    };
    let prompt_goal_objective =
        goal_objective_for_prompt(config.goal_objective.as_deref(), &config.goal_state);
    let runtime_context = prompts::PromptSessionContext {
        user_memory_block: user_memory_block.as_deref(),
        knowledge_prompt_block: knowledge_prompt_block.as_deref(),
        goal_objective: prompt_goal_objective.as_deref(),
        project_context_pack_enabled: config.project_context_pack_enabled,
        locale_tag: &config.locale_tag,
        translation_enabled: config.translation_enabled,
        model_id: &config.model,
        show_thinking: config.show_thinking,
        is_simple: config.is_simple,
        personality: config.personality,
        skills_block:
            codesmith_agent_runtime::skills::render_available_skills_context_with_registered(
                &config.workspace,
                Some(config.skills_dir.as_path()),
                &extension_runner.registered_skills(),
            ),
    }
    .runtime();
    let system_prompt =
        prompts::effective_prompt_bundle_for_mode_with_runtime_context_and_approval(
            AppMode::Agent,
            &config.workspace,
            None,
            Some(&config.skills_dir),
            Some(&config.instructions),
            prompts::PromptRuntimeContext {
                override_system_prompt: config.override_system_prompt.as_deref(),
                custom_system_prompt: config.custom_system_prompt.as_deref(),
                coordinator_system_prompt: config.coordinator_system_prompt.as_deref(),
                agent_system_prompt: config.agent_system_prompt.as_deref(),
                append_system_prompts: &config.append_system_prompts,
                cache_breaker: config.cache_breaker.as_deref(),
                ..runtime_context
            },
            session.approval_mode,
        )
        .render_system_prompt();
    let stable_prompt = Some(system_prompt);
    session.last_system_prompt_hash = Some(system_prompt_hash(stable_prompt.as_ref()));
    session.system_prompt = stable_prompt;

    // Initialize prefix-cache stability monitor (lazy-pin). `Arc`-shared
    // with the per-turn `HostAgentExecutor` (P0-3 wire-in) so fingerprint
    // re-pins persist across turns.
    let _ = session.prefix_stability.get_or_insert_with(|| {
        std::sync::Arc::new(std::sync::Mutex::new(
            codesmith_agent_runtime::prefix_cache::PrefixStabilityManager::new_unpinned(),
        ))
    });

    let subagent_manager =
        new_shared_subagent_manager(config.workspace.clone(), config.max_subagents);
    let shell_manager = host
        .shell_manager
        .clone()
        .unwrap_or_else(|| new_shared_shell_manager(config.workspace.clone()));
    match shell_manager.lock() {
        Ok(mut manager) => {
            manager.set_prefer_bwrap(config.sandbox_runtime.prefer_bwrap || config.prefer_bwrap);
            manager.set_sandbox_runtime(config.sandbox_runtime.clone());
        }
        Err(poisoned) => {
            // A poisoned lock must not silently drop the sandbox
            // configuration — the engine would start with the manager's
            // default (unsandboxed) runtime. Recover the guard and apply it.
            tracing::error!("shell manager lock poisoned; applying sandbox config anyway");
            let mut manager = poisoned.into_inner();
            manager.set_prefer_bwrap(config.sandbox_runtime.prefer_bwrap || config.prefer_bwrap);
            manager.set_sandbox_runtime(config.sandbox_runtime.clone());
        }
    }
    if host.runtime_services.shell_manager.is_none() {
        host.runtime_services.shell_manager = Some(wrap_shell_manager(shell_manager.clone()));
    }
    let capacity_controller = Arc::new(StdMutex::new(CapacityController::new(
        config.capacity.clone(),
    )));

    // Resolve the optional [utility_model] once. Seam defaults below and the
    // workshop synthesis handle both consume it.
    let utility_llm = resolve_utility_llm(api_config, llm_client.as_ref())
        .and_then(|utility| record_utility_llm(utility, llm_client.as_ref()));

    // Create Flash seam manager for layered context (#159). An explicit
    // `[context] seam_model` always wins (and keeps the main client — the id
    // belongs to the main provider); otherwise a configured utility model
    // supplies the seam model, and a cross-provider utility also brings its
    // own client for seam calls.
    let seam_manager = llm_client.as_ref().map(|main_client| {
        let (seam_client, seam_model) =
            resolve_seam_model_and_client(api_config, main_client, &utility_llm);
        let seam_config = SeamConfig {
            enabled: api_config.context.enabled.unwrap_or(false),
            verbatim_window_turns: api_config
                .context
                .verbatim_window_turns
                .unwrap_or(crate::seam_manager::VERBATIM_WINDOW_TURNS),
            l1_threshold: api_config
                .context
                .l1_threshold
                .unwrap_or(crate::seam_manager::DEFAULT_L1_THRESHOLD),
            l2_threshold: api_config
                .context
                .l2_threshold
                .unwrap_or(crate::seam_manager::DEFAULT_L2_THRESHOLD),
            l3_threshold: api_config
                .context
                .l3_threshold
                .unwrap_or(crate::seam_manager::DEFAULT_L3_THRESHOLD),
            cycle_threshold: api_config
                .context
                .cycle_threshold
                .unwrap_or(crate::seam_manager::DEFAULT_CYCLE_THRESHOLD),
            seam_model,
        };
        SeamManager::new(seam_client, seam_config)
    });
    host.seam_manager = seam_manager;

    host.lsp_manager = Arc::new(match config.lsp_config.clone() {
        Some(cfg) => crate::lsp::LspManager::new(cfg, config.workspace.clone()),
        None => crate::lsp::LspManager::disabled(),
    });

    // Workshop variable store (#548).
    let workshop_vars: Option<
        std::sync::Arc<
            tokio::sync::Mutex<
                codesmith_agent_runtime::tools::large_output_router::WorkshopVariables,
            >,
        >,
    > = if config.workshop.is_some() {
        Some(std::sync::Arc::new(tokio::sync::Mutex::new(
            codesmith_agent_runtime::tools::large_output_router::WorkshopVariables::default(),
        )))
    } else {
        None
    };

    // External sandbox backend (#516). Config::validate() rejects a
    // misconfigured backend at load, so an error here means the config was
    // never validated (tests, dynamic re-config). Fail construction loudly:
    // `.ok()` degraded a configured-but-broken backend to `None`, which is
    // indistinguishable from "unconfigured" downstream — tool gating cannot
    // fail closed on a state it cannot see.
    let sandbox_backend: Option<std::sync::Arc<dyn crate::sandbox::backend::SandboxBackend>> =
        crate::sandbox::backend::create_backend(api_config)
            .unwrap_or_else(|e| {
                panic!(
                    "sandbox backend from config is invalid: {e}; refusing to build the engine \
                 with an unconfigured-looking backend — fix sandbox_backend/sandbox_url or \
                 set sandbox_backend = \"none\" (Config::validate rejects this at load)"
                )
            })
            .map(std::sync::Arc::from);
    // Startup probe (daemon reachability, runtime registration, orphan
    // sweep): fail construction loudly — a configured-but-unreachable
    // backend must never degrade to local execution. The probe wraps
    // short-lived control-plane subprocesses that can block for seconds on
    // a wedged daemon, so get it off the async worker when we are on one
    // (tests and non-runtime callers run it inline).
    if let Some(backend) = sandbox_backend.as_ref() {
        let probe = || backend.prepare();
        let probe = match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(probe)
            }
            _ => probe(),
        };
        if let Err(err) = probe {
            panic!(
                "sandbox backend '{}' failed its startup check: {err:#}; refusing to build the \
                 engine — fix the backend (install/start it) or set sandbox_backend = \"none\"",
                backend.id()
            );
        }
    }

    let bg_registry_api: Arc<dyn BgRegistryApi> = Arc::new(runtime_traits::BgRegistryHost {
        registry: Arc::new(tokio::sync::Mutex::new(
            crate::background_task::BackgroundTaskRegistry::new(shell_manager.clone()),
        )),
        subagent_manager: subagent_manager.clone(),
    });
    // The tool context (`RuntimeToolServices`) and the host accessor see the
    // same registry host — one object, two trait-erased views.
    host.runtime_services.background_task_registry = Some(Arc::clone(&bg_registry_api));
    host.bg_registry_api = bg_registry_api;

    host.shell_manager = Some(shell_manager.clone());
    // Route the manager through the configured backend: replaced-world
    // execution for every command the manager runs (task-plane backends
    // join the background-job machinery; one-shot backends fail closed
    // there — the exec tool gives them their synchronous path).
    if let Some(backend) = sandbox_backend.as_ref() {
        match shell_manager.lock() {
            Ok(mut manager) => {
                manager.set_sandbox_backend(Some(std::sync::Arc::clone(backend)));
            }
            Err(poisoned) => {
                tracing::error!("shell manager lock poisoned; wiring sandbox backend anyway");
                poisoned
                    .into_inner()
                    .set_sandbox_backend(Some(std::sync::Arc::clone(backend)));
            }
        }
    }
    host.subagent_manager = subagent_manager;
    // Refresh the pre-erased api view to mirror the manager assigned just
    // above — `build_engine` is the only site that ever reassigns it.
    host.subagent_api = Arc::new(runtime_traits::SubAgentManagerHost(Arc::clone(
        &host.subagent_manager,
    )));
    // After the manager is final: the board digest reads live worker status
    // from it — the host's placeholder manager sees no worker at all.
    config.open_tickets_note = Some(std::sync::Arc::new(crate::coordinator::OpenTicketsBoard {
        store: std::sync::Arc::clone(&host.ticket_store),
        subagent_manager: Arc::clone(&host.subagent_manager),
    }));
    host.workshop_vars = workshop_vars;
    host.utility_llm = utility_llm;
    host.main_llm = llm_client.clone();
    host.sandbox_backend = sandbox_backend;

    let api_provider = api_config.api_provider();
    // Wrap the wired host behind the `HostServices` trait object. The router
    // rides the host so `spawn_subagent` can hand it to children; so does the
    // provider, so the sub-agent runtimes the host builds derive `max_tokens`
    // the same way this engine's main turn does.
    host.approval_router = Some(Arc::clone(&approval_router));
    host.api_provider = Some(api_provider);
    let host_concrete: Arc<EngineHost> = Arc::new(host);
    let host: Arc<dyn HostServices> = host_concrete.clone();

    let engine = Engine::new_runtime(
        config,
        host,
        llm_client,
        llm_client_error,
        api_key_env_only_recovery,
        session,
        api_provider,
        rx_op,
        approval_router,
        rx_user_input,
        rx_steer,
        tx_event,
        tx_subagent_completion.clone(),
        rx_subagent_completion,
        idle_wake,
        cancel_token,
        shared_cancel_token.clone(),
        cancel_reason.clone(),
        tool_exec_lock,
        capacity_controller,
        tx_op.clone(),
        Arc::new(runtime_traits::ReplRuntimeUi),
        Some(extension_runner.clone()),
    );

    // Event-sourcing slice 4 — surface the engine session's fact ledger
    // (the same `Arc` compaction feeds) so the host can snapshot + restore.
    let handle = EngineHandle {
        tx_op,
        rx_event: Arc::new(RwLock::new(rx_event)),
        cancel_token: shared_cancel_token,
        cancel_reason,
        tx_approval,
        tx_user_input,
        tx_steer,
        fact_ledger: engine.session.fact_ledger.clone(),
        recent_read_files: engine.session.recent_read_files.clone(),
        tx_subagent_completion: tx_subagent_completion.clone(),
        turn_in_flight: engine.turn_in_flight_flag(),
        extension_runner: Some(extension_runner),
        mod_reload: host_concrete.mod_reload.clone(),
        mods_pending: mods_report.pending_mods,
        mods_audit: mods_report.audit,
        tool_catalog: host_concrete.tool_catalog.clone(),
        subagent_api: Arc::clone(&host_concrete.subagent_api),
    };

    (engine, handle)
}

// === Constructor extension trait ===

/// Extension trait that restores the `Engine::new` / `new_with_client` /
/// `new_with_host` constructor API on the runtime-crate `Engine`.
///
/// Once `Engine` moved to `codesmith-agent-runtime`, inherent `impl Engine`
/// blocks can no longer live in `codesmith-cli` (orphan rule). The
/// construction logic — which names CLI types (`Config`, `EngineHost`) — stays
/// here as a local trait impl, which the orphan rule permits because the
/// trait is local to this crate.
pub trait EngineConstruct {
    /// Create a new engine with a default [`EngineHost`].
    #[allow(clippy::new_ret_no_self)]
    #[allow(dead_code)]
    fn new(config: EngineConfig, api_config: &Config) -> (Engine, EngineHandle);

    /// Create a new engine with an injected LLM client (for integration tests).
    #[allow(dead_code)]
    fn new_with_client(
        config: EngineConfig,
        api_config: &Config,
        client: LlmClientHandle,
    ) -> (Engine, EngineHandle);

    /// Create a new engine with host-injected runtime services.
    fn new_with_host(
        config: EngineConfig,
        api_config: &Config,
        host: EngineHost,
    ) -> (Engine, EngineHandle);

    /// Build the per-turn [`ToolContext`] for this engine (test helper).
    fn build_tool_context(&self, mode: AppMode, auto_approve: bool) -> ToolContext;

    /// Build the per-turn [`ToolRegistryBuilder`] for this engine (test helper).
    fn build_turn_tool_registry_builder(
        &self,
        mode: AppMode,
        todo_list: SharedTodoList,
        plan_state: SharedPlanState,
    ) -> ToolRegistryBuilder;

    /// Downcast the injected host to the concrete [`EngineHost`] (test helper).
    ///
    /// Replaces the removed `host_concrete: Arc<EngineHost>` field now that
    /// `Engine` lives in `codesmith-agent-runtime` and can no longer name the
    /// concrete CLI host type. Production code reaches the host through
    /// [`HostServices`]; only tests need the concrete view.
    fn host_concrete(&self) -> &EngineHost;
}

impl EngineConstruct for Engine {
    fn new(config: EngineConfig, api_config: &Config) -> (Engine, EngineHandle) {
        build_engine(config, api_config, None, EngineHost::default())
    }

    fn new_with_client(
        config: EngineConfig,
        api_config: &Config,
        client: LlmClientHandle,
    ) -> (Engine, EngineHandle) {
        build_engine(config, api_config, Some(client), EngineHost::default())
    }

    fn new_with_host(
        config: EngineConfig,
        api_config: &Config,
        host: EngineHost,
    ) -> (Engine, EngineHandle) {
        build_engine(config, api_config, None, host)
    }

    fn build_tool_context(&self, mode: AppMode, auto_approve: bool) -> ToolContext {
        let host = self.host_concrete();
        // Test-only path: the trust file is read inline; the engine's own
        // dispatch loads it on the blocking pool.
        let trusted = crate::workspace_trust::WorkspaceTrust::load_for(&self.session.workspace);
        tool_setup::build_tool_context_for(
            host,
            &self.session,
            &self.config,
            mode,
            auto_approve,
            self.cancel_token.clone(),
            &self.runtime_ui,
            trusted.paths().to_vec(),
        )
    }

    fn build_turn_tool_registry_builder(
        &self,
        mode: AppMode,
        todo_list: SharedTodoList,
        plan_state: SharedPlanState,
    ) -> ToolRegistryBuilder {
        tool_setup::build_turn_tool_registry_builder_for(
            &self.session,
            &self.config,
            &self.llm_client,
            mode,
            todo_list,
            plan_state,
            self.host_concrete().mod_reload.clone(),
        )
    }

    fn host_concrete(&self) -> &EngineHost {
        self.host
            .as_any()
            .downcast_ref::<EngineHost>()
            .expect("host_concrete requires a concrete EngineHost")
    }
}

// === Spawn ===

/// Spawn the engine in a background task.
///
/// `host` carries the terminal-side runtime services (`RuntimeToolServices`)
/// and hook executor that `EngineConfig` no longer holds directly.
pub fn spawn_engine(config: EngineConfig, api_config: &Config, host: EngineHost) -> EngineHandle {
    let (engine, handle) = Engine::new_with_host(config, api_config, host);

    spawn_supervised(
        "engine-event-loop",
        std::panic::Location::caller(),
        async move {
            engine.run().await;
        },
    );

    handle
}

/// What one headless engine run varies from another — `codesmith exec`, a
/// team teammate, an ACP session. Everything else about the engine comes
/// from `Config` and `Settings` the same way, so all three build through
/// [`headless_engine_config`] rather than each carrying its own copy of the
/// eighty-field literal (the two copies this replaced had already drifted
/// into a "mirrors `run_exec_agent`" comment). The REPL builds from
/// `ReplState` in `interactive::state::build_engine_config`; its inputs are
/// interactive state, not these.
pub(crate) struct HeadlessEngineOptions {
    /// The routed model: `resolve_cli_auto_route` already applied.
    pub model: String,
    pub workspace: PathBuf,
    /// A headless run that auto-approves also gets the shell.
    pub auto_approve: bool,
    pub trust_mode: bool,
    pub max_subagents: usize,
    pub override_system_prompt: Option<String>,
    pub append_system_prompts: Vec<crate::prompts::PromptAppendSource>,
    pub cache_breaker: Option<String>,
    pub allowed_tools: Option<Vec<String>>,
    pub team_context: Option<codesmith_agent_runtime::tool_state::team::SharedTeamContext>,
}

/// The engine configuration of a headless run. Compaction is on by default
/// so smaller-context providers compact before a hard context-limit
/// rejection; the REPL path lets settings disable it.
pub(crate) fn headless_engine_config(
    config: &Config,
    settings: &crate::settings::Settings,
    options: HeadlessEngineOptions,
) -> anyhow::Result<EngineConfig> {
    use crate::compaction::CompactionConfig;
    use crate::tools::plan::new_shared_plan_state;
    use crate::tools::todo::new_shared_todo_list;

    let HeadlessEngineOptions {
        model,
        workspace,
        auto_approve,
        trust_mode,
        max_subagents,
        override_system_prompt,
        append_system_prompts,
        cache_breaker,
        allowed_tools,
        team_context,
    } = options;

    let compaction = CompactionConfig {
        enabled: true,
        model: model.clone(),
        token_threshold: config.compaction_threshold(&model),
        strategy: config.compaction_strategy(),
        summary_model: config.compaction_summary_model(),
        ..Default::default()
    };
    let network_policy = Some(config.network_policy_decider());
    let lsp_config = config
        .lsp
        .clone()
        .map(crate::config::LspConfigToml::into_runtime);

    Ok(EngineConfig {
        model,
        context_window_override: config.context_window_override(),
        workspace,
        allow_shell: auto_approve || config.allow_shell(),
        trust_mode,
        // Off by default for headless hosts: exec exits after one turn.
        // ACP turns it on per session (its pump pairs a prompt with its own
        // turn, skipping synthesized ones).
        idle_wake: false,
        turn_executor: config.turn_executor_id(),
        rhai_loop: config.rhai_loop_settings(),
        notes_path: config.notes_path(),
        mcp_config_path: config.mcp_config_path(),
        skills_dir: config.skills_dir(),
        instructions: config
            .instructions_paths()
            .into_iter()
            .map(Into::into)
            .collect(),
        override_system_prompt,
        custom_system_prompt: None,
        coordinator_system_prompt: None,
        agent_system_prompt: None,
        append_system_prompts,
        cache_breaker,
        project_context_pack_enabled: config.project_context_pack_enabled(),
        translation_enabled: false,
        show_thinking: settings.show_thinking,
        is_simple: settings.is_simple,
        personality: config.personality(),
        // Headless runs take the full engine budget (1024) by design, not
        // drift — unlike the tighter automation-thread budget
        // (AUTOMATION_DEFAULT_MAX_STEPS); see DEFAULT_ENGINE_MAX_STEPS.
        max_steps: codesmith_agent_runtime::engine_config::DEFAULT_ENGINE_MAX_STEPS,
        max_subagents,
        features: config.features(),
        parse_gate: config.edit_config().parse_gate_enabled(),
        compaction,
        cycle: crate::cycle_manager::CycleConfig::default(),
        capacity: crate::core::capacity::capacity_controller_config_from_app(config),
        todos: new_shared_todo_list(),
        plan_state: new_shared_plan_state(),
        plan_mode_state: crate::tools::plan_mode::new_shared_plan_mode_state(),
        task_v2_manager: None,
        goal_state: codesmith_agent_runtime::tool_state::goal::new_shared_goal_state(),
        worktree_state: crate::tools::worktree::new_shared_worktree_session_state(),
        // A headless child inherits its parent's remaining spawn budget via
        // the environment (see `tools::subagent::headless`); a top-level run
        // gets the configured `[runtime] max_spawn_depth` default.
        max_spawn_depth: crate::tools::subagent::headless::inherited_spawn_budget()?
            .unwrap_or(config.max_spawn_depth()),
        network_policy,
        snapshots_enabled: config.snapshots_config().is_enabled(),
        snapshots_max_workspace_bytes: config
            .snapshots_config()
            .max_workspace_gb
            .saturating_mul(1024 * 1024 * 1024),
        lsp_config,
        subagent_model_overrides: config.subagent_model_overrides(),
        subagent_executor_overrides: config.subagent_executor_overrides(),
        auto_route: config.auto_route_context(),
        subagent_api_timeout: std::time::Duration::from_secs(config.subagent_api_timeout_secs()),
        workflow_timeout: std::time::Duration::from_secs(config.workflow_timeout_secs()),
        workflow_max_agents: config.workflow_max_agents(),
        // The main engine has no thread journal — workflow runs still
        // accumulate their durable record in the tool item metadata.
        workflow_recorder: None,
        stream_idle_timeout: std::time::Duration::from_secs(config.stream_idle_timeout_secs()),
        stream_idle_retry_increment: std::time::Duration::from_secs(
            config.stream_idle_retry_increment_secs(),
        ),
        result_claim_verifier: config.result_claim_verifier(),
        subagent_inherit_full_registry: config.subagent_inherit_full_registry(),
        subagent_external_provider: crate::tools::subagent::headless::provider_from_config(config)?,
        // Headless runs (`exec`) mint their snapshot id apart from the
        // engine session id, so no journal; ACP sets one after this builds.
        session_journal: None,
        // Only the runtime-thread store exposes child conversations; other
        // hosts keep the in-memory child transcript handle.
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
        goal_objective: None,
        allowed_tools,
        blocked_tools: Vec::new(),
        locale_tag: crate::localization::resolve_locale(&settings.locale)
            .tag()
            .to_string(),
        workshop: config.workshop.clone(),
        web_service: Some(config.web_service()?),
        index_enabled: config.index_tools_enabled(),
        tools_always_load: config.tools_always_load(),
        progressive_disclosure: config.tools_progressive_disclosure(),
        disabled_tools: crate::capabilities::effective_disabled(config.tools.as_ref())
            .map_err(anyhow::Error::msg)?,
        tools: config.tools.clone(),
        team_context,
        file_freshness_tracker:
            codesmith_agent_runtime::tools::freshness::FileFreshnessTracker::new(),
        telemetry_sink: None,
        // The board digest provider installs in `build_engine` (it owns the
        // host's store + manager); `None` here is just the literal's
        // completeness.
        open_tickets_note: None,
    })
}

// === Test helpers ===

#[cfg(test)]
pub(crate) struct MockEngineHandle {
    pub handle: EngineHandle,
    pub rx_op: mpsc::Receiver<Op>,
    rx_approval: mpsc::Receiver<ApprovalDecision>,
    pub rx_steer: mpsc::Receiver<SteerInput>,
    pub tx_event: mpsc::Sender<Event>,
    pub cancel_token: CancellationToken,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MockApprovalEvent {
    Approved {
        id: String,
    },
    Denied {
        id: String,
    },
    RetryWithPolicy {
        id: String,
        policy: crate::sandbox::SandboxPolicy,
    },
}

#[cfg(test)]
impl MockEngineHandle {
    pub(crate) async fn recv_approval_event(&mut self) -> Option<MockApprovalEvent> {
        match self.rx_approval.recv().await? {
            ApprovalDecision::Approved { id } => Some(MockApprovalEvent::Approved { id }),
            ApprovalDecision::Denied { id } => Some(MockApprovalEvent::Denied { id }),
            ApprovalDecision::RetryWithPolicy { id, policy } => {
                Some(MockApprovalEvent::RetryWithPolicy { id, policy })
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn mock_engine_handle() -> MockEngineHandle {
    let (tx_op, rx_op) = mpsc::channel(32);
    let (tx_event, rx_event) = mpsc::channel(256);
    let (tx_approval, rx_approval) = mpsc::channel(64);
    let (tx_user_input, _rx_user_input) = mpsc::channel(32);
    let (tx_steer, rx_steer) = mpsc::channel(64);
    let cancel_token = CancellationToken::new();
    let shared_cancel_token = Arc::new(StdMutex::new(cancel_token.clone()));
    let cancel_reason: Arc<StdMutex<Option<CancelReason>>> = Arc::new(StdMutex::new(None));
    let handle = EngineHandle {
        tx_op,
        rx_event: Arc::new(RwLock::new(rx_event)),
        cancel_token: shared_cancel_token,
        cancel_reason,
        tx_approval,
        tx_user_input,
        tx_steer,
        tx_subagent_completion: {
            let (tx, _rx) = codesmith_agent_runtime::subagent::SubAgentCompletionSender::channel(
                Arc::new(tokio::sync::Notify::new()),
            );
            tx
        },
        turn_in_flight: Arc::new(StdAtomicBool::new(false)),
        extension_runner: None,
        mod_reload: None,
        mods_pending: Vec::new(),
        mods_audit: Vec::new(),
        fact_ledger: Arc::new(StdMutex::new(Default::default())),
        recent_read_files: Arc::new(StdMutex::new(Default::default())),
        tool_catalog: Default::default(),
        // Empty throwaway record, mirroring `EngineHost::default()`. Tests
        // that need children replace it with a seeded `SubAgentApi` double.
        subagent_api: Arc::new(runtime_traits::SubAgentManagerHost(
            new_shared_subagent_manager(std::path::PathBuf::new(), crate::config::MAX_SUBAGENTS),
        )),
    };

    MockEngineHandle {
        handle,
        rx_op,
        rx_approval,
        rx_steer,
        tx_event,
        cancel_token,
    }
}
