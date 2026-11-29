//! CLI-side implementations of the agent-runtime trait contracts.
//!
//! `ToolDispatcher` is implemented for [`ToolRegistry`], delegating to its
//! inherent methods and passing the registry's internal `ToolContext` to
//! tools. [`ReplRuntimeUi`] implements [`RuntimeUi`] by calling the CLI's
//! notification and clipboard free functions.
//!
//! These impls are the "bridge" that lets the engine core (once moved to
//! `codesmith-agent-runtime`) invoke tools and UI side-effects through trait
//! objects without depending on the concrete CLI types.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use codesmith_agent_runtime::background_task::{
    BackgroundTaskNotification, BackgroundTaskStatus, BackgroundTaskSummary, BackgroundTaskType,
};
use codesmith_agent_runtime::hooks::HookHost;
use codesmith_agent_runtime::host_services::{
    BgRegistryApi, HostServices, LspManagerApi, LspNavigationMethod, SeamManagerApi,
    SpawnSubAgentRequest, StructuredStateRequest, SubAgentApi, SubAgentSpawnResult,
    TurnDispatchPlan, TurnDispatchRequest,
};
use codesmith_agent_runtime::lsp_config::LspConfig;
use codesmith_agent_runtime::lsp_diagnostics::DiagnosticBlock;
use codesmith_agent_runtime::models::Message;
use codesmith_agent_runtime::runtime_ui::RuntimeUi;
use codesmith_agent_runtime::tool_dispatch::ToolDispatcher;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::tool_setup::{
    build_tool_context_for, build_turn_tool_registry_builder_for, load_trusted_external_paths,
    sandbox_policy_for_mode,
};
use super::{
    Event, Op, TOOL_SEARCH_NAME, apply_tool_selection, build_model_tool_catalog,
    configure_plugin_tools_off_thread, progressive_disclosure_active, tool_search_control_tool,
};
use crate::app_state::AppMode;
use crate::background_task::SharedBackgroundTaskRegistry;
use crate::cycle_manager::StructuredState;
use crate::lsp::LspManager;
use crate::seam_manager::SeamManager;
use crate::tools::subagent::{
    Mailbox, SharedSubAgentManager, SubAgentForkContext, SubAgentManager, SubAgentResult,
    SubAgentRuntime, SubAgentType, resolve_subagent_assignment_route,
};
use crate::tools::team::run_leader_inbox_poller;
use codesmith_agent_runtime::features::Feature;
use codesmith_agent_runtime::utils::spawn_supervised;
use codesmith_sandbox::runtime::SandboxPolicy;

/// Zero-sized runtime-UI bridge: resolves the clipboard-image directory the
/// sandbox trusts. Constructed where the engine needs `Arc<dyn RuntimeUi>`.
pub(crate) struct ReplRuntimeUi;

impl RuntimeUi for ReplRuntimeUi {
    fn clipboard_images_dir(&self, workspace: &std::path::Path) -> PathBuf {
        crate::media::clipboard_images_dir(workspace)
    }
}

/// Bridge the CLI's concrete [`LspManager`] onto the engine-core trait
/// [`LspManagerApi`] by delegating to its inherent `config` /
/// `diagnostics_for` / `navigation_request`. Uses fully-qualified call
/// syntax so the trait method and the inherent method (same names) stay
/// unambiguous.
#[async_trait::async_trait]
impl LspManagerApi for LspManager {
    fn config(&self) -> &LspConfig {
        LspManager::config(self)
    }

    async fn diagnostics_for(&self, file: &Path, edit_seq: u64) -> Option<DiagnosticBlock> {
        LspManager::diagnostics_for(self, file, edit_seq).await
    }

    async fn navigation_request(
        &self,
        file: &Path,
        method: LspNavigationMethod,
        params: serde_json::Value,
    ) -> Option<serde_json::Value> {
        LspManager::navigation_request(self, file, method, params).await
    }
}

/// Bridge the CLI's concrete [`EngineHost`] onto the engine-core trait
/// [`HostServices`]. The sync accessors (`lsp` / `bg_registry` / `seam`)
/// return trait-erased views of services whose concrete types live in the
/// host; the async [`HostServices::build_turn_dispatcher`] factory assembles
/// the per-turn `ToolContext` / `ToolRegistryBuilder` / `SubAgentRuntime`
/// from a portable [`TurnDispatchRequest`] plus the host's own
/// terminal-coupled managers, returning the trait-erased registry and
/// catalog the streaming turn loop consumes. Keeping all of this here (the
/// bridge file) means the `Engine` body — which moves to
/// `codesmith-agent-runtime` in a later phase — only calls the trait method
/// and stays free of these concrete CLI types.
#[async_trait::async_trait]
impl HostServices for super::EngineHost {
    fn lsp(&self) -> Arc<dyn LspManagerApi> {
        // `lsp_manager` is held as `Arc<LspManager>` (see `engine.rs`);
        // cloning the Arc and coercing `Arc<LspManager>` →
        // `Arc<dyn LspManagerApi>` is a cheap refcount bump (no per-call
        // re-wrap), matching `bg_registry` / `subagents` / `shell`.
        self.lsp_manager.clone()
    }

    fn list_shell_jobs(
        &self,
    ) -> Vec<codesmith_agent_runtime::tools::shell_types::ShellJobSnapshot> {
        // Round 10 TODO-70 — the engine's shell-job watcher polls this; the
        // trait-erased manager locks internally (synchronous methods).
        self.runtime_services
            .shell_manager
            .as_ref()
            .map(|shell| shell.list_jobs())
            .unwrap_or_default()
    }

    fn bg_registry(&self) -> Arc<dyn BgRegistryApi> {
        // Pre-erased once at construction (`Default` / `build_engine` — the
        // only site that ever reassigns the registry) so this is a cheap
        // `Arc` bump, not a per-call re-wrap. A host built outside
        // `build_engine` (embeds, tests) carries an empty registry — a
        // well-defined no-op poll/cancel — instead of the accessor panic
        // this field replaces.
        Arc::clone(&self.bg_registry_api)
    }

    fn seam(&self) -> Option<&dyn SeamManagerApi> {
        match &self.seam_manager {
            Some(s) => Some(s),
            None => None,
        }
    }

    fn subagents(&self) -> Arc<dyn SubAgentApi> {
        // Pre-erased once in `Default` / `build_engine` — cloning the cached
        // `Arc<dyn SubAgentApi>` is a cheap refcount bump (no per-call
        // re-wrap), matching `lsp` / `bg_registry`.
        Arc::clone(&self.subagent_api)
    }

    fn task_data_dir(&self) -> Option<PathBuf> {
        self.runtime_services.task_data_dir.clone()
    }

    fn hooks(&self) -> Option<Arc<dyn HookHost>> {
        // The executor lives behind one shared `Arc` (see the field docs in
        // `engine.rs`): cloning it is a refcount bump, and every caller
        // observes the host's live executor instead of a diverging snapshot.
        self.hooks.clone().map(|h| -> Arc<dyn HookHost> { h })
    }

    async fn spawn_subagent(
        &self,
        req: SpawnSubAgentRequest<'_>,
    ) -> anyhow::Result<SubAgentSpawnResult> {
        // Sub-agents don't inherit YOLO mode — use Agent-mode defaults, same
        // as the pre-factory `Op::SpawnSubAgent` body did.
        let trusted_external_paths = load_trusted_external_paths(&req.session.workspace).await;
        let tool_context = build_tool_context_for(
            self,
            req.session,
            req.config,
            AppMode::Agent,
            req.session.auto_approve,
            req.cancel_token.clone(),
            req.runtime_ui,
            trusted_external_paths,
        );
        // §F2c — `ProjectTrust` for the sub-agent context (symmetric with the
        // main turn's `build_turn_dispatcher`; distinct context — no
        // double-fire). `FirstLoad` → §F5 trust prompt, as above.
        if let Some(runner) = &self.extension_runner {
            let _ = runner
                .emit(codesmith_agent::extension::ExtensionEvent::ProjectTrust {
                    reason: if req.session.trust_mode {
                        codesmith_agent::extension::TrustReason::Trusted
                    } else {
                        codesmith_agent::extension::TrustReason::Untrusted
                    },
                })
                .await;
            // `SessionBeforeFork` — this engine-internal spawn path forks
            // session state exactly like the spawn-family tools, so it
            // runs the same serial (veto) seam on the same terms.
            let out = runner
                .emit(codesmith_agent::extension::ExtensionEvent::SessionBeforeFork)
                .await;
            if matches!(
                out.outcome,
                codesmith_agent::extension::HandlerOutcome::Cancel { .. }
            ) {
                anyhow::bail!("sub-agent fork vetoed by an extension (session-before-fork)");
            }
        }
        let mut runtime = SubAgentRuntime::new(
            req.llm_client,
            req.session.model.clone(),
            tool_context,
            req.session.allow_shell,
            Some(req.tx_event.clone()),
            Arc::clone(&self.subagent_manager),
        )
        .with_role_models(req.config.subagent_model_overrides.clone())
        .with_auto_route(req.config.auto_route.clone())
        .with_api_provider(self.api_provider)
        .with_auto_model(req.session.auto_model)
        .with_reasoning_effort(
            req.session.reasoning_effort.clone(),
            req.session.reasoning_effort_auto,
        )
        .with_max_spawn_depth(req.config.max_spawn_depth)
        .with_stream_idle(
            req.config.subagent_api_timeout,
            req.config.stream_idle_retry_increment,
        )
        .with_turn_executor(req.config.turn_executor.clone())
        .with_executor_overrides(req.config.subagent_executor_overrides.clone())
        .with_inherit_full_registry(req.config.subagent_inherit_full_registry)
        .with_external_provider(req.config.subagent_external_provider.clone())
        .with_capability_disabled_tools(req.config.disabled_tools.clone())
        .with_mcp_pool(req.mcp_pool)
        // A child's path-access questions surface in the UI that spawned it,
        // and the answer comes back through the same router the parent turn's
        // own approval gate waits on.
        .with_approval_router(self.approval_router.clone())
        .with_extension_runner(self.extension_runner.clone())
        .with_child_journal_factory(req.config.child_session_journal.clone())
        .background_runtime();
        let route =
            resolve_subagent_assignment_route(&runtime, None, req.prompt, &SubAgentType::General)
                .await;
        runtime.model = route.model;
        runtime.reasoning_effort = route.reasoning_effort;
        runtime.reasoning_effort_auto = false;

        let result = {
            let mut manager = self.subagent_manager.write().await;
            manager.spawn_background(
                Arc::clone(&self.subagent_manager),
                runtime,
                SubAgentType::General,
                req.prompt.to_string(),
                None,
            )
        };
        result.map(|snapshot| SubAgentSpawnResult {
            agent_id: snapshot.agent_id,
        })
    }

    async fn capture_structured_state(&self, req: StructuredStateRequest<'_>) -> Option<String> {
        let state = StructuredState::capture(
            req.mode_label,
            req.workspace,
            req.cwd,
            req.working_set,
            req.todos,
            req.plan_state,
            Some(&self.subagent_manager),
        )
        .await;
        state.to_system_block()
    }

    async fn build_turn_dispatcher(&self, req: TurnDispatchRequest<'_>) -> TurnDispatchPlan {
        let mode = req.mode;
        let auto_approve = req.auto_approve;
        let session = req.session;
        let config = req.config;

        let todo_list = config.todos.clone();
        let plan_state = config.plan_state.clone();

        let trusted_external_paths = load_trusted_external_paths(&session.workspace).await;
        let tool_context = build_tool_context_for(
            self,
            session,
            config,
            mode,
            auto_approve,
            req.cancel_token.clone(),
            req.runtime_ui,
            trusted_external_paths,
        );
        // Sub-agent runtimes take the context BEFORE the progress sink is
        // attached: the sink dispatches `tool-execution-update` at the main
        // turn's Global scope (dylib handlers included), so a child's tool
        // progress must not ride it — children report none (known
        // limitation).
        let subagent_context = tool_context
            .clone()
            .with_elevated_sandbox_policy(subagent_sandbox_policy(mode, &session.workspace));
        let tool_context = tool_context.with_progress_sink(Some(Arc::new(
            codesmith_agent_runtime::callback_bridge::RunnerProgressSink::new(
                self.extension_runner.clone(),
                Some(req.tx_event.clone()),
            ),
        )));
        // §F2c — `ProjectTrust`: the session's trust decision is known once the
        // tool context is built. Per-turn emit-only dispatch. `FirstLoad` (the
        // §F5 trust-prompt site) is not derivable per-turn; a handler wanting
        // once-per-session should dedup on the first `Trusted`/`Untrusted`.
        if let Some(runner) = &self.extension_runner {
            let _ = runner
                .emit(codesmith_agent::extension::ExtensionEvent::ProjectTrust {
                    reason: if session.trust_mode {
                        codesmith_agent::extension::TrustReason::Trusted
                    } else {
                        codesmith_agent::extension::TrustReason::Untrusted
                    },
                })
                .await;
        }
        let mut builder = build_turn_tool_registry_builder_for(
            session,
            config,
            &req.llm_client,
            mode,
            todo_list,
            plan_state,
            self.mod_reload.clone(),
        );

        let fork_context_for_runtime = if config.features.enabled(Feature::Subagents) {
            Some(fork_context(self, session, config, mode).await)
        } else {
            None
        };

        // Mailbox for structured sub-agent envelopes (#128/#130). One per
        // turn: the receiver is drained by a short-lived task that converts
        // envelopes into `Event::SubAgentMailbox` so the UI can route them
        // to the matching in-transcript card. The drainer exits when every
        // cloned sender is dropped OR the turn token is cancelled — a
        // detached background agent can retain a sender past turn-end, and
        // `recv()` alone never observes the token, so without the select
        // the drainer (and its `tx_event` clone) stayed alive indefinitely
        // and could wedge shutdown paths awaiting channel closure.
        let mailbox_for_runtime = if config.features.enabled(Feature::Subagents) {
            let mailbox_cancel = req.cancel_token.child_token();
            let (mailbox, mut receiver) = Mailbox::new(mailbox_cancel.clone());
            let tx_event_clone = req.tx_event.clone();
            let drainer_cancel = mailbox_cancel.clone();
            spawn_supervised(
                "subagent-mailbox-drainer",
                std::panic::Location::caller(),
                async move {
                    loop {
                        let envelope = tokio::select! {
                            _ = drainer_cancel.cancelled() => break,
                            envelope = receiver.recv() => match envelope {
                                Some(envelope) => envelope,
                                None => break,
                            },
                        };
                        if tx_event_clone
                            .send(Event::SubAgentMailbox {
                                seq: envelope.seq,
                                message: envelope.message,
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                },
            );
            Some((mailbox, mailbox_cancel))
        } else {
            None
        };

        let mcp_pool = req.mcp_pool;

        let mut tool_registry = match mode {
            AppMode::Agent | AppMode::Yolo | AppMode::Plan => {
                if config.features.enabled(Feature::Subagents) {
                    let runtime = if let Some(client) = req.llm_client.clone() {
                        let mut rt = SubAgentRuntime::new(
                            client,
                            session.model.clone(),
                            subagent_context.clone(),
                            // Plan mode has no shell at all; its children must
                            // not regain one through the sub-agent surface.
                            session.allow_shell && mode != AppMode::Plan,
                            Some(req.tx_event.clone()),
                            Arc::clone(&self.subagent_manager),
                        )
                        .with_role_models(config.subagent_model_overrides.clone())
                        .with_auto_route(config.auto_route.clone())
                        .with_api_provider(self.api_provider)
                        .with_auto_model(session.auto_model)
                        .with_reasoning_effort(
                            session.reasoning_effort.clone(),
                            session.reasoning_effort_auto,
                        )
                        .with_max_spawn_depth(config.max_spawn_depth)
                        .with_stream_idle(
                            config.subagent_api_timeout,
                            config.stream_idle_retry_increment,
                        )
                        .with_turn_executor(config.turn_executor.clone())
                        .with_executor_overrides(config.subagent_executor_overrides.clone())
                        .with_inherit_full_registry(config.subagent_inherit_full_registry)
                        .with_external_provider(config.subagent_external_provider.clone())
                        .with_capability_disabled_tools(config.disabled_tools.clone())
                        .with_mcp_pool(mcp_pool.clone())
                        .with_extension_runner(self.extension_runner.clone())
                        .with_parent_completion_tx(req.tx_subagent_completion.clone())
                        .with_workflow_limits(config.workflow_timeout, config.workflow_max_agents)
                        .with_workflow_recorder(config.workflow_recorder.clone())
                        .with_child_journal_factory(config.child_session_journal.clone());
                        if let Some(context) = fork_context_for_runtime.clone() {
                            rt = rt.with_fork_context(context);
                        }
                        if let Some((mailbox, cancel_token)) = mailbox_for_runtime.as_ref() {
                            rt = rt
                                .with_mailbox(mailbox.clone())
                                .with_cancel_token(cancel_token.clone());
                        }
                        // Plan mode is read-only by contract, and
                        // `prompts/modes/plan.md` tells the model to open
                        // read-only sub-agents for parallel investigation —
                        // register them, with every child narrowed to the
                        // read-only tools of its own surface so it can neither
                        // write nor shell out.
                        //
                        // The flag is OR-ed with the *live* plan session a model
                        // opens by itself: that axis is enforced per call in the
                        // turn loop (`plan_mode_refusal`), and a child built
                        // here would otherwise be the way around it — its turn
                        // carries its own registry and no plan-session gate,
                        // so the parent's gate never sees its calls.
                        let plan_session_open = config.plan_mode_state.lock().await.active;
                        if children_are_read_only_in(mode) || plan_session_open {
                            rt = rt.with_children_read_only(true);
                        }
                        Some(rt)
                    } else {
                        // Sub-agents are on but no LLM client is bound (provider
                        // unavailable): run the turn without the family rather
                        // than panicking. The parent's own request fails loudly
                        // on the same missing client.
                        tracing::warn!(
                            target: "codesmith_subagents",
                            "sub-agents enabled but no LLM client is bound — this turn runs \
                             without agent_open/agent_eval/agent_close"
                        );
                        None
                    };
                    match runtime {
                        Some(runtime) => Some(
                            builder
                                .with_subagent_tools(
                                    self.subagent_manager.clone(),
                                    runtime,
                                    self.extension_runner.clone(),
                                )
                                .build(tool_context),
                        ),
                        None => Some(builder.build(tool_context)),
                    }
                } else {
                    Some(builder.build(tool_context))
                }
            }
            AppMode::Coordinator => {
                // Coordinator mode requires subagents — it must be able to
                // spawn worker agents. Add subagent + send_message tools.
                if config.features.enabled(Feature::Subagents)
                    && let Some(client) = req.llm_client.clone()
                {
                    let mut rt = SubAgentRuntime::new(
                        client,
                        session.model.clone(),
                        subagent_context.clone(),
                        // Inherit the session's shell gate rather than
                        // hard-coding it on: `set_mode` forces `allow_shell`
                        // on Coordinator entry (mirroring the Yolo branch),
                        // so a user who opted out of shell keeps workers
                        // shell-less — the gate stays truthful.
                        session.allow_shell,
                        Some(req.tx_event.clone()),
                        Arc::clone(&self.subagent_manager),
                    )
                    // Router/Worker: the ticket store marks coordinator
                    // lineage — spawns create tickets, workers get
                    // ticket_report, and the board tools register below.
                    .with_ticket_store(Some(Arc::clone(&self.ticket_store)))
                    .with_role_models(config.subagent_model_overrides.clone())
                    .with_auto_route(config.auto_route.clone())
                    .with_api_provider(self.api_provider)
                    .with_auto_model(session.auto_model)
                    .with_reasoning_effort(
                        session.reasoning_effort.clone(),
                        session.reasoning_effort_auto,
                    )
                    .with_max_spawn_depth(config.max_spawn_depth)
                    .with_stream_idle(
                        config.subagent_api_timeout,
                        config.stream_idle_retry_increment,
                    )
                    .with_turn_executor(config.turn_executor.clone())
                    .with_executor_overrides(config.subagent_executor_overrides.clone())
                    .with_inherit_full_registry(config.subagent_inherit_full_registry)
                    .with_external_provider(config.subagent_external_provider.clone())
                    .with_capability_disabled_tools(config.disabled_tools.clone())
                    .with_mcp_pool(mcp_pool.clone())
                    .with_extension_runner(self.extension_runner.clone())
                    .with_parent_completion_tx(req.tx_subagent_completion.clone())
                    .with_workflow_limits(config.workflow_timeout, config.workflow_max_agents)
                    .with_workflow_recorder(config.workflow_recorder.clone())
                    .with_child_journal_factory(config.child_session_journal.clone());
                    if let Some(context) = fork_context_for_runtime.clone() {
                        rt = rt.with_fork_context(context);
                    }
                    if let Some((mailbox, cancel_token)) = mailbox_for_runtime.as_ref() {
                        rt = rt
                            .with_mailbox(mailbox.clone())
                            .with_cancel_token(cancel_token.clone());
                    }
                    builder = builder.with_subagent_tools(
                        self.subagent_manager.clone(),
                        rt,
                        self.extension_runner.clone(),
                    );
                    // The Router's board: ticket_list / ticket_read /
                    // ticket_close (the worker-side ticket_report rides the
                    // sub-agent registry build instead).
                    builder = builder.with_coordinator_ticket_tools(
                        Arc::clone(&self.ticket_store),
                        Arc::clone(&self.subagent_manager),
                    );
                } else {
                    // Mirror the Agent-mode branch's diagnostics above: a
                    // Coordinator turn without agent-spawn tools is quietly
                    // broken, so make the misconfiguration observable
                    // instead of silently falling through.
                    if config.features.enabled(Feature::Subagents) {
                        tracing::warn!(
                            target: "codesmith_subagents",
                            "coordinator mode: sub-agents enabled but no LLM client is bound — \
                             this turn runs without agent_open/agent_eval/agent_close"
                        );
                    } else {
                        tracing::warn!(
                            target: "codesmith_subagents",
                            "coordinator mode requires the subagents feature, but it is disabled \
                             — this turn runs without agent-spawn tools"
                        );
                    }
                }
                // send_message — coordinator needs messaging but NOT
                // team_create/team_delete. Registered only when a team is
                // actually active (the shared context's inner `Option` is
                // `Some` only then) — a coordinator without a team would
                // otherwise carry a tool whose every call errors.
                if config.features.enabled(Feature::AgentTeams)
                    && let Some(tc) = config.team_context.clone()
                    && tc.lock().await.is_some()
                {
                    builder = builder.with_send_message_tool(tc);
                }
                builder = builder.with_task_stop_tool();
                Some(builder.build(tool_context))
            }
        };

        // Load plugin tools from the user's tools directory and apply any
        // config.toml overrides. Explicit overrides win over auto-discovered
        // scripts with the same tool name.
        //
        // Origin bookkeeping for the catalog snapshot: mirror the
        // registry's later-registration-replaces rule by recording who last
        // wrote each name, in registration order — the builtin snapshot
        // taken here, then the plugin phase's writes just below, then the
        // extension phase's writes further down. The snapshot then reports
        // the winner's origin instead of re-deriving it from the source
        // sets (which could mislabel, e.g., a plugin tool an extension
        // later replaced).
        let builtin_names: Vec<String> = tool_registry
            .as_ref()
            .map(|r| r.names().into_iter().map(str::to_string).collect())
            .unwrap_or_default();
        let mut plugin_tool_names: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        if let Some(ref mut tool_registry) = tool_registry {
            plugin_tool_names =
                configure_plugin_tools_off_thread(tool_registry, config.tools.as_ref()).await;
        }

        // §F5d T1 — register extension tools (main-turn-only; not inherited
        // by subagents — §4b: subagents build their own fresh built-in-only
        // registry). Per-turn rebuild; clearing `runner.tools[id]` before the
        // next turn suffices.
        if let Some(ref mut tool_registry) = tool_registry
            && let Some(runner) = &self.extension_runner
        {
            codesmith_agent_runtime::tools::extension::register_extension_tools(
                tool_registry,
                runner,
            );
        }

        // Mod-declared replacements (general-agent pattern d) — wrap each target's
        // incumbent after the extension-tool mount (a replacement may also
        // wrap an extension tool of the same name). Applied before the
        // capability removal so a disabled name still prunes a replaced
        // entry, and after config overrides so a mod replacement composes
        // outside them (its `delegate` reaches the overridden incumbent).
        let mut replaced_names: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        if let Some(ref mut tool_registry) = tool_registry
            && let Some(runner) = &self.extension_runner
        {
            replaced_names =
                codesmith_agent_runtime::tools::replacement::apply_extension_tool_replacements(
                    tool_registry,
                    runner,
                )
                .into_iter()
                .collect();
        }

        // Capability manifest (composition point, slice 2): session-level
        // selection. Remove disabled names from the registry itself (not
        // just the catalog) so a disabled tool is neither visible nor
        // executable; per-turn masks apply on top afterwards and cannot
        // resurrect these. Covers every origin: builtins/plugins (registry),
        // extension tools (registered just above), and mcp tools (filtered
        // below before they merge into the catalog).
        if let Some(ref mut tool_registry) = tool_registry {
            for name in &config.disabled_tools {
                if tool_registry.remove_tool(name) {
                    tracing::info!(
                        target: "codesmith_capabilities",
                        "tool '{name}' disabled by capability manifest"
                    );
                } else {
                    tracing::debug!(
                        target: "codesmith_capabilities",
                        "capability manifest disables '{name}' but no such registered tool"
                    );
                }
            }
        }
        let mcp_tools: Vec<_> = req
            .mcp_tools
            .into_iter()
            .filter(|t| !config.disabled_tools.contains(&t.name))
            .collect();
        // Capability composition point — capture the mcp names before the
        // closure below consumes `mcp_tools`, for the catalog snapshot.
        let mcp_names: std::collections::HashSet<String> =
            mcp_tools.iter().map(|t| t.name.clone()).collect();
        let tools = tool_registry.as_ref().map(|registry| {
            let mut catalog = build_model_tool_catalog(
                registry.to_api_tools_with_cache(true),
                mcp_tools,
                mode,
                &config.tools_always_load,
            );
            for tool in &mut catalog {
                // Replaced tools join the eager set — a schema override
                // changes the declaration, so it must be visible without a
                // tool search.
                if plugin_tool_names.contains(&tool.name) || replaced_names.contains(&tool.name) {
                    tool.defer_loading = Some(false);
                }
            }
            apply_tool_selection(
                &mut catalog,
                config.allowed_tools.as_deref(),
                &config.blocked_tools,
            );
            // Progressive disclosure: the `tool_search` control tool exists
            // only while the mode can bite (a withheld tool is registered), and
            // it is inserted in sorted position so the catalog's byte order —
            // and with it the request prefix — stays stable across turns.
            if progressive_disclosure_active(&catalog, config.progressive_disclosure)
                && !catalog.iter().any(|tool| tool.name == TOOL_SEARCH_NAME)
            {
                catalog.push(tool_search_control_tool());
                catalog.sort_by(|a, b| a.name.cmp(&b.name));
            }
            catalog
        });

        // Capability composition point (tools-change): diff the final
        // model-visible catalog — after every selection source has been
        // applied — against the previous main-turn baseline and notify
        // (emit-only) when it changed. The first build establishes the
        // baseline silently; sub-agent toolsets build on a separate path
        // (`spawn_subagent`) and never reach here, so the baseline cannot
        // flap between main and sub catalogs.
        let mut extension_names: std::collections::HashSet<String> = self
            .extension_runner
            .as_ref()
            .map(|r| r.bound_tools().into_iter().map(|(n, _)| n).collect())
            .unwrap_or_default();
        // A replaced tool's surviving entry is the mod's wrapper — label it
        // Extension, same as an extension tool of that name.
        extension_names.extend(replaced_names.iter().cloned());
        // The origin map's write order mirrors the registration order
        // above (builtin snapshot → plugin writes → extension writes), so
        // the surviving entry per name is the registry winner's origin.
        let mut resolved_origins: std::collections::HashMap<
            String,
            crate::core::tool_catalog::ToolOrigin,
        > = builtin_names
            .into_iter()
            .map(|n| (n, crate::core::tool_catalog::ToolOrigin::Builtin))
            .collect();
        for name in &plugin_tool_names {
            resolved_origins.insert(name.clone(), crate::core::tool_catalog::ToolOrigin::Plugin);
        }
        for name in &extension_names {
            resolved_origins.insert(
                name.clone(),
                crate::core::tool_catalog::ToolOrigin::Extension,
            );
        }
        let catalog_names: Vec<String> = tools
            .as_ref()
            .map(|c| c.iter().map(|t| t.name.clone()).collect())
            .unwrap_or_default();
        // A catalog name the registry does not own is an MCP tool — unless
        // it is one of the catalog's own control tools (e.g.
        // `tool_search`, pushed into the catalog below the registry),
        // which count as builtin. A same-name MCP copy was dropped at the
        // catalog merge, so the registry's winner stays the origin there.
        let resolved: Vec<(String, crate::core::tool_catalog::ToolOrigin)> =
            catalog_names
                .iter()
                .map(|name| {
                    let origin = resolved_origins.get(name).copied().unwrap_or(
                        if mcp_names.contains(name) {
                            crate::core::tool_catalog::ToolOrigin::Mcp
                        } else {
                            crate::core::tool_catalog::ToolOrigin::Builtin
                        },
                    );
                    (name.clone(), origin)
                })
                .collect();
        let snapshot = crate::core::tool_catalog::ToolCatalogSnapshot::capture(
            &resolved,
            &config.disabled_tools,
        );
        if let Some((added, removed)) = self.tool_catalog.update(snapshot)
            && let Some(runner) = &self.extension_runner
        {
            let _ = runner
                .emit(codesmith_agent::extension::ExtensionEvent::ToolsChange { added, removed })
                .await;
        }

        // The registry, its catalog, and the framework `ToolSet` (§E) are
        // populated together or not at all. `to_framework_tool_set()` takes
        // `&self` so it must run *before* the type erase below — after the
        // erase the concrete type is unrecoverable from
        // `Arc<dyn ToolDispatcher>`.
        match (tool_registry, tools) {
            (Some(registry), Some(tools)) => TurnDispatchPlan::Tools {
                framework_tool_set: Arc::new(registry.to_framework_tool_set()),
                tool_registry: Arc::new(registry) as Arc<dyn ToolDispatcher>,
                tools,
            },
            // `tools` derives from the same `tool_registry` option above, so
            // the pair is Some/None together; if that derivation ever breaks,
            // fail toward NoTools — a partial plan is unrepresentable now.
            _ => TurnDispatchPlan::NoTools,
        }
    }

    fn preflight_apply_patch_paths(&self, input: &serde_json::Value) -> Vec<PathBuf> {
        // Best-effort: a parse failure must never block the agent — return an
        // empty vec so the post-edit LSP hook simply skips diagnostics.
        match crate::tools::apply_patch::preflight_apply_patch(input) {
            // A deleted file has nothing to diagnose: `+++ /dev/null`
            // sections are excluded (they used to drop out only because the
            // parser swallowed the section — now that it parses correctly,
            // the exclusion is explicit).
            Ok(preflight) => preflight
                .touched_files
                .into_iter()
                .filter(|path| !preflight.deletes.contains(path))
                .map(PathBuf::from)
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    fn spawn_leader_inbox_poller(
        &self,
        team_name: String,
        tx_op: mpsc::Sender<Op>,
        cancel_token: CancellationToken,
    ) -> anyhow::Result<()> {
        // `spawn_supervised` catches panics in the poller future and logs
        // them itself; the `Ok` here is the "spawned" acknowledgement the
        // engine logs failures against.
        spawn_supervised(
            "leader-inbox-poller",
            std::panic::Location::caller(),
            run_leader_inbox_poller(team_name, tx_op, cancel_token),
        );
        Ok(())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Modes whose sub-agent children are read-only whatever their type.
///
/// Plan mode cannot write or execute, so the investigators it spawns must not
/// be able to either — and `prompts/modes/plan.md` asks for exactly those
/// spawns. The narrowing happens against each child's own registry (see
/// `SubAgentToolRegistry::new`), so a child keeps the read-only tools it has
/// instead of a name list borrowed from the parent's differently-shaped
/// surface.
pub(super) fn children_are_read_only_in(mode: AppMode) -> bool {
    matches!(mode, AppMode::Plan)
}

/// The elevated sandbox policy a mode's sub-agent contexts carry.
///
/// Every mode inherits its own stance — except Coordinator: its ReadOnly is
/// the ROUTER's ("executes nothing"), and riding the clone into workers
/// made their shells read-only while the mode's contract promises builds
/// and tests. Coordinator workers therefore get the Agent-mode policy
/// (workspace-write + network); the coordinator's own context keeps
/// ReadOnly (it is built separately in `build_tool_context_for`).
pub(super) fn subagent_sandbox_policy(mode: AppMode, workspace: &Path) -> SandboxPolicy {
    match mode {
        AppMode::Coordinator => sandbox_policy_for_mode(AppMode::Agent, workspace),
        other => sandbox_policy_for_mode(other, workspace),
    }
}

/// The fork context a child opened with `fork_context: true` inherits: the
/// parent's system prompt and transcript plus the structured state block.
///
/// The block's `cwd` is the session's effective cwd — the value the engine's
/// own cycle capture passes — because the block is model-visible and must
/// match where the child's tools resolve relative paths (its context is the
/// parent's).
pub(super) async fn fork_context(
    host: &super::EngineHost,
    session: &crate::core::session::Session,
    config: &super::EngineConfig,
    mode: AppMode,
) -> SubAgentForkContext {
    let ws_snapshot = session
        .working_set
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let state = StructuredState::capture(
        mode.label(),
        config.workspace.clone(),
        Some(session.cwd.clone()),
        &ws_snapshot,
        &config.todos,
        &config.plan_state,
        Some(&host.subagent_manager),
    )
    .await;
    SubAgentForkContext {
        system: session.system_prompt.clone(),
        messages: session.messages.to_vec(),
        structured_state_block: state.to_system_block(),
    }
}

/// Bridge the CLI's concrete [`SeamManager`] onto the engine-core trait
/// [`SeamManagerApi`] by delegating to its inherent API. `enabled` substitutes
/// for the old `config().enabled` read so `SeamConfig` stays CLI-local.
#[async_trait::async_trait]
impl SeamManagerApi for SeamManager {
    fn enabled(&self) -> bool {
        SeamManager::config(self).enabled
    }

    fn seam_level_for(
        &self,
        active_input_tokens: usize,
        highest_existing_level: Option<u8>,
    ) -> Option<u8> {
        SeamManager::seam_level_for(self, active_input_tokens, highest_existing_level)
    }

    fn verbatim_window_start(&self, message_count: usize) -> usize {
        SeamManager::verbatim_window_start(self, message_count)
    }

    async fn seam_count(&self) -> usize {
        SeamManager::seam_count(self).await
    }

    async fn highest_level(&self) -> Option<u8> {
        SeamManager::highest_level(self).await
    }

    async fn collect_seam_texts(&self, messages: &[Message]) -> Vec<String> {
        SeamManager::collect_seam_texts(self, messages).await
    }

    async fn produce_soft_seam(
        &self,
        messages: &[Message],
        level: u8,
        start_idx: usize,
        end_idx: usize,
        workspace: Option<&Path>,
        pinned_indices: &[usize],
    ) -> anyhow::Result<String> {
        SeamManager::produce_soft_seam(
            self,
            messages,
            level,
            start_idx,
            end_idx,
            workspace,
            pinned_indices,
        )
        .await
    }

    async fn recompact(
        &self,
        existing_seams: &[String],
        new_messages: &[&Message],
        level: u8,
        start_idx: usize,
        end_idx: usize,
    ) -> anyhow::Result<String> {
        SeamManager::recompact(
            self,
            existing_seams,
            new_messages,
            level,
            start_idx,
            end_idx,
        )
        .await
    }

    async fn produce_flash_briefing(
        &self,
        existing_seams: &[String],
        structured_state: Option<&str>,
        max_briefing_tokens: usize,
    ) -> anyhow::Result<String> {
        SeamManager::produce_flash_briefing(
            self,
            existing_seams,
            structured_state,
            max_briefing_tokens,
        )
        .await
    }

    async fn reset(&self) {
        SeamManager::reset(self).await;
    }
}

/// Bridge the CLI's [`SharedBackgroundTaskRegistry`] onto the engine-core
/// trait [`BgRegistryApi`]. A newtype is required: the orphan rule forbids
/// `impl`-ing a foreign trait for `Arc<Mutex<..>>`. Each method locks the
/// inner registry and converts `BackgroundTaskState` results into the
/// portable `BackgroundTaskSummary`.
///
/// Lock ordering (registry ↔ sub-agent manager): the registry guard is
/// NEVER held across a sub-agent-manager lock acquisition. The manager side
/// of cancel/poll runs with the guard dropped, and the guard is re-taken
/// only for the status write-back — a spawn path holds the manager write
/// lock while registering here (`agent_open` drops it first on purpose), so
/// nesting manager → registry against registry → manager would deadlock.
#[derive(Clone)]
pub(crate) struct BgRegistryHost {
    pub(crate) registry: SharedBackgroundTaskRegistry,
    pub(crate) subagent_manager: SharedSubAgentManager,
}

#[async_trait::async_trait]
impl BgRegistryApi for BgRegistryHost {
    async fn register_agent_task(
        &self,
        agent_id: String,
        agent_type: SubAgentType,
        model: String,
        prompt: String,
    ) -> BackgroundTaskSummary {
        let mut g = self.registry.lock().await;
        BackgroundTaskSummary::from(&g.register_agent_task(agent_id, agent_type, model, prompt))
    }

    async fn cancel_task(&self, id: &str) -> anyhow::Result<()> {
        // Three steps, per the lock-ordering note above: (1) resolve under
        // a short-lived guard …
        let (task_type, source_id) = {
            let g = self.registry.lock().await;
            g.cancel_target(id)?
        };
        // … (2) delegate to the source subsystem with no guard held (dream
        // tasks don't delegate — they only mark cancelled) …
        if task_type == BackgroundTaskType::Agent {
            let mut mgr = self.subagent_manager.write().await;
            mgr.cancel(&source_id)?;
        }
        // … (3) re-lock only for the status write-back.
        let mut g = self.registry.lock().await;
        g.update_task_status(id, BackgroundTaskStatus::Cancelled, None);
        Ok(())
    }

    async fn list_tasks(&self) -> Vec<BackgroundTaskSummary> {
        let g = self.registry.lock().await;
        g.list_tasks()
    }

    async fn get_task(&self, id: &str) -> Option<BackgroundTaskSummary> {
        let g = self.registry.lock().await;
        g.get_task(id).map(|s| BackgroundTaskSummary::from(&s))
    }

    async fn background_all(&self) {
        let mut g = self.registry.lock().await;
        g.background_all();
    }

    async fn register_dream_task(&self, memory_path: PathBuf) -> BackgroundTaskSummary {
        let mut g = self.registry.lock().await;
        BackgroundTaskSummary::from(&g.register_dream_task(memory_path))
    }

    async fn update_task_status(
        &self,
        id: &str,
        new_status: BackgroundTaskStatus,
        error: Option<String>,
    ) -> Option<BackgroundTaskStatus> {
        let mut g = self.registry.lock().await;
        g.update_task_status(id, new_status, error)
    }

    async fn poll_once(&self) -> Vec<BackgroundTaskNotification> {
        // Three steps, per the lock-ordering note above. (1) Snapshot the
        // running agent ids under a short-lived guard …
        let agent_ids = {
            let g = self.registry.lock().await;
            g.running_agent_ids()
        };
        // … (2) one manager read pass with no registry guard held. The
        // unfiltered list, not `list_filtered(false)`: the filter drops
        // prior-session terminal agents and `cleanup` evicts old terminal
        // agents, so a background agent that finished and was cleaned up
        // before this poll vanished from the filtered view — the task then
        // fails as record-disappeared instead of staying `Running` forever.
        let agents = {
            let mgr = self.subagent_manager.read().await;
            mgr.list()
        };
        // … (3) re-lock to write each result back, then drain + evict in
        // the same pass (the previous poller loop's granularity).
        let mut g = self.registry.lock().await;
        for (bg_id, agent_id) in agent_ids {
            let info = agents.iter().find(|a| a.agent_id == agent_id).map(|r| {
                (
                    r.status.clone().into(),
                    crate::background_task::agent_bridge::subagent_error(&r.status),
                    r.steps_taken,
                )
            });
            g.apply_agent_poll(&bg_id, info);
        }
        let notifications = g.drain_notifications();
        g.evict_notified();
        notifications
    }
}

/// Bridge the CLI's [`SharedSubAgentManager`] onto the engine-core trait
/// [`SubAgentApi`]. A newtype is required (orphan rule forbids impl-ing a
/// foreign trait for `Arc<RwLock<..>>`); each method locks the inner `RwLock`
/// itself and fully-qualifies the inherent call so the trait method and the
/// inherent method (same names) stay unambiguous — mirroring the
/// [`LspManagerApi`] / [`SeamManagerApi`] bridges above.
#[derive(Clone)]
pub(crate) struct SubAgentManagerHost(pub SharedSubAgentManager);

#[async_trait::async_trait]
impl SubAgentApi for SubAgentManagerHost {
    async fn running_count(&self) -> usize {
        let g = self.0.read().await;
        SubAgentManager::running_count(&g)
    }

    async fn list(&self) -> Vec<SubAgentResult> {
        let g = self.0.read().await;
        SubAgentManager::list(&g)
    }

    async fn cleanup(&self, max_age: Duration) {
        let mut g = self.0.write().await;
        SubAgentManager::cleanup(&mut g, max_age);
    }

    async fn live_running_snapshots(&self) -> Vec<SubAgentResult> {
        let g = self.0.read().await;
        SubAgentManager::live_running_snapshots(&g)
    }

    async fn owns(&self, agent_id: &str) -> bool {
        let g = self.0.read().await;
        SubAgentManager::get_result(&g, agent_id).is_ok()
    }

    async fn send_input(&self, agent_id: &str, text: String) -> anyhow::Result<()> {
        let mut g = self.0.write().await;
        SubAgentManager::send_input(&mut g, agent_id, text)
    }

    async fn cancel(&self, agent_id: &str) -> anyhow::Result<()> {
        let mut g = self.0.write().await;
        SubAgentManager::cancel(&mut g, agent_id).map(|_| ())
    }
}
