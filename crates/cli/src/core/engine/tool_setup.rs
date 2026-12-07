//! Per-turn tool registry setup.
//!
//! This keeps mode/feature-specific registry construction out of the send path.

use std::sync::Arc;

use codesmith_agent_runtime::runtime_ui::RuntimeUi;

use super::*;
use crate::tools::ToolRegistryBuilder;
use crate::tools::plan::SharedPlanState;
use crate::tools::shell::wrap_shell_manager;
use crate::tools::todo::SharedTodoList;

// sandbox_policy_for_mode now lives in codesmith_sandbox::runtime
// (moved with its tests in Phase C6-2). Re-exported here so the CLI
// construction fns below and historical call sites (engine.rs, ui.rs, and
// the engine test module) keep resolving verbatim.
pub(crate) use codesmith_agent_runtime::sandbox_policy_for_mode;

/// The per-workspace trusted paths for [`build_tool_context_for`], read on
/// the blocking pool. `load_for` already tolerates an unreadable file; a
/// worker panic is treated the same way (no trusted paths).
pub(super) async fn load_trusted_external_paths(workspace: &std::path::Path) -> Vec<PathBuf> {
    let workspace = workspace.to_path_buf();
    tokio::task::spawn_blocking(move || {
        crate::workspace_trust::WorkspaceTrust::load_for(&workspace)
            .paths()
            .to_vec()
    })
    .await
    .unwrap_or_default()
}

/// Build a [`ToolContext`] from explicit inputs rather than an `&Engine`
/// borrow.
///
/// This is the host-side helper shared by the engine-body
/// `Engine::build_tool_context` (still used by `Op::SpawnSubAgent` and tests)
/// and the [`HostServices::build_turn_dispatcher`] factory. Extracting it as a
/// free function lets both call sites share one implementation while the
/// `Engine` struct + `impl Engine` blocks are still being migrated to
/// `codesmith-agent-runtime` — the factory lives on `EngineHost` and cannot
/// call `impl Engine` methods.
// Eight inputs: the trusted-path list rides in from the blocking pool.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_tool_context_for(
    host: &EngineHost,
    session: &Session,
    config: &EngineConfig,
    mode: AppMode,
    auto_approve: bool,
    cancel_token: CancellationToken,
    runtime_ui: &Arc<dyn RuntimeUi>,
    trusted_external_paths: Vec<PathBuf>,
) -> ToolContext {
    // The per-workspace trusted-paths list (#29) is reloaded for every
    // tool-context build, so it always reflects the latest `/trust add` /
    // `/trust remove` mutation without a cache refresh hook. Runtime callers
    // take it from `load_trusted_external_paths`: the read is a file plus a
    // `canonicalize`, and the per-turn dispatcher is built on the engine's
    // op-loop task.
    let mut trusted_external_paths = trusted_external_paths;
    let clipboard_images_dir = runtime_ui.clipboard_images_dir(&session.workspace);
    if !trusted_external_paths
        .iter()
        .any(|path| path == &clipboard_images_dir)
    {
        trusted_external_paths.push(clipboard_images_dir);
    }
    let mut ctx = ToolContext::with_auto_approve(
        session.workspace.clone(),
        session.trust_mode,
        session.notes_path.clone(),
        session.mcp_config_path.clone(),
        mode == AppMode::Yolo || mode == AppMode::Coordinator || auto_approve,
    )
    .with_mode(mode)
    .with_state_namespace(session.id.clone())
    .with_features(config.features.clone())
    .with_parse_gate(config.parse_gate);
    // The Agent posture's standing rule on file writes rides the context only
    // where the host opted in and the posture still asks: `never` keeps its
    // prompt for writes, as it does today.
    ctx.unprompted_workspace_writes = config.unprompted_workspace_writes
        && mode == AppMode::Agent
        && session.approval_mode == codesmith_agent::mode::ApprovalMode::Suggest;
    // A missing shell manager degrades to a runtime tool failure for
    // shell-backed tools instead of a panic in the per-turn request path —
    // `new_impl` seeds it, but any host/test path that skips `new_impl`
    // must not abort the whole process here.
    let ctx = match host.shell_manager.as_ref() {
        Some(manager) => ctx.with_shell_manager(wrap_shell_manager(manager.clone())),
        None => {
            tracing::error!(
                "shell_manager is unset at turn dispatch; shell-backed tools will fail to run"
            );
            ctx
        }
    };
    let mut ctx = ctx
        .with_runtime_services(host.runtime_services.clone())
        .with_session_objects(crate::rlm::session::SessionObjectSnapshot::new(
            session.id.clone(),
            session.model.clone(),
            session.workspace.clone(),
            session.system_prompt.clone(),
            session.messages.snapshot(),
        ))
        .with_cancel_token(cancel_token.clone())
        .with_trusted_external_paths(trusted_external_paths);

    // Set effective cwd: if a worktree session is active, shift cwd
    // to the worktree path so relative paths resolve inside it.
    {
        let wt_state = config.worktree_state.lock().unwrap();
        if wt_state.active && wt_state.worktree_path.is_some() {
            let worktree_path = wt_state.worktree_path.clone().unwrap();
            ctx = ctx.with_cwd(worktree_path.clone());
            ctx.worktree_root = Some(worktree_path);
        } else {
            ctx = ctx.with_cwd(session.cwd.clone());
        }
    }

    // P2-6: bind the turn-scoped session-cwd slot. `exec_shell` writes a
    // validated child-process cwd into it when the model `cd`s; the engine
    // reads it back post-turn and folds the change into `Session::cwd` (the
    // durable store). Fresh per turn — absent captures keep prior behavior.
    ctx = ctx.with_session_cwd(std::sync::Arc::new(std::sync::Mutex::new(None)));

    // Route B — mod-registered skills ride the context so `load_skill`
    // resolves them by name (same merge the catalogue render applies).
    // Sub-agent contexts build separately and stay empty (documented in
    // `SkillSource`'s known limitations). The configured install directory
    // rides along for the same reason: the catalogue falls back to it when
    // the workspace set is empty, and `load_skill` must resolve what the
    // catalogue lists.
    if let Some(runner) = host.extension_runner.as_ref() {
        ctx = ctx.with_registered_skills(
            codesmith_agent_runtime::skills::skills_from_registrations(&runner.registered_skills()),
        );
    }
    ctx = ctx.with_skills_dir(Some(config.skills_dir.clone()));

    // Hand the user-memory path to tools so the model-callable
    // `remember` tool can append entries (#489). `None` when the
    // feature is disabled — tools short-circuit on that.
    if config.memory_enabled {
        ctx.memory_path = Some(config.memory_path.clone());
    }
    if config.kod_enabled {
        ctx.memory_dir = Some(config.memory_dir.clone());
    }

    if let Some(decider) = config.network_policy.as_ref() {
        ctx = ctx.with_network_policy(decider.clone());
    }

    // The utility model handle rides along unconditionally so cost-saving
    // consumers (e.g. the sub-agent model router, which mirrors the main
    // turn's `resolve_utility_llm` classification) run on `[utility_model]`
    // whenever it is configured — not only when `[workshop]` is present.
    // The handle alone is inert: agent-runtime's large-output synthesis
    // reads it only when the workshop-gated router below is attached.
    if let Some(utility) = host.utility_llm.clone() {
        ctx = ctx.with_utility_llm(utility);
    }

    // The assist handle backs tool-internal model calls that must work out
    // of the box (`fetch_url`'s `prompt` extraction). Prefer the configured
    // `[utility_model]`; otherwise use the session model through the main
    // client. Distinct from `utility_llm` above: welding the main client
    // into that field would silently change large-output routing's
    // "no background model" fallback.
    let assist = host.utility_llm.clone().or_else(|| {
        host.main_llm.clone().map(|client| {
            codesmith_agent_runtime::tools::large_output_router::UtilityLlm {
                client,
                model: session.model.clone(),
            }
        })
    });
    if let Some(assist) = assist {
        ctx = ctx.with_assist_llm(assist);
    }

    // Wire the LSP manager (round-4 TODO-45): the read-only `lsp_navigate`
    // tool issues definition/references/hover requests through it. Edit
    // tools keep using the engine-side LspProbe for post-edit diagnostics,
    // so attaching the manager here changes nothing for them. Attached
    // unconditionally — the host holds a `disabled()` fallback when LSP is
    // off and the tool fails closed at runtime instead.
    ctx = ctx.with_lsp_manager(host.lsp_manager.clone());

    // Wire the large-output router (#548). Only attaches when the
    // [workshop] config table is present; sub-agents don't inherit the
    // router (their ToolContext is built separately) to prevent recursive
    // routing of the synthesis call itself. The utility model handle rides
    // along so routing synthesises through `[utility_model]` when configured;
    // without it routing falls back to the truncation preview.
    if let Some(workshop_cfg) = config.workshop.as_ref() {
        let router = codesmith_agent_runtime::tools::large_output_router::LargeOutputRouter::new(
            workshop_cfg.clone(),
        );
        ctx = ctx.with_large_output_router(router);
    }

    // Wire the external sandbox backend (#516). exec_shell checks this
    // field and routes commands through the backend instead of spawning
    // a local process when it's set.
    if let Some(backend) = host.sandbox_backend.as_ref() {
        ctx = ctx.with_sandbox_backend(std::sync::Arc::clone(backend));
    }

    // Wire the unified web service (TODO-49): provider-selected search +
    // anonymous-HTTP fetch behind one WebService seam, built once per engine
    // from `[search]` config by the host. Web tools fail closed without it.
    if let Some(web) = config.web_service.clone() {
        ctx = ctx.with_web_service(web);
    }

    let policy = sandbox_policy_for_mode(mode, &session.workspace);
    let mut ctx = ctx
        .with_elevated_sandbox_policy(policy)
        .with_sandbox_runtime(config.sandbox_runtime.clone());
    if matches!(mode, AppMode::Plan) {
        ctx = ctx.with_shell_network_denied_hint(
            "Shell command blocked: Plan mode runs shell commands in a read-only sandbox — no writes, no network. Use Agent mode (`/mode agent`) for any command that creates or modifies files, or that needs network access.",
        );
    }
    ctx
}

pub(super) fn build_turn_tool_registry_builder_for(
    session: &Session,
    config: &EngineConfig,
    llm_client: &Option<LlmClientHandle>,
    mode: AppMode,
    todo_list: SharedTodoList,
    plan_state: SharedPlanState,
    mod_reload: Option<crate::mod_ops::ModReloadCtx>,
) -> ToolRegistryBuilder {
    // The base prompt tells the model to use the `task_*_v2` tools in agent
    // and plan mode, but the registry only mounts them behind a manager —
    // and no production `EngineConfig` ever set one, so every call answered
    // "not registered". The active team's store is the one teammates claim
    // from; a session without a team keeps its tasks under its own id.
    let task_v2_manager = config.task_v2_manager.clone().or_else(|| {
        config
            .team_context
            .as_ref()
            .and_then(|team| team.try_lock().ok())
            .and_then(|team| team.as_ref().map(|ctx| ctx.task_v2_manager.clone()))
            .or_else(|| match crate::tools::task_v2::new_shared_task_v2_manager(&session.id) {
                Ok(manager) => Some(manager),
                Err(err) => {
                    crate::logging::warn(format!(
                        "task store unavailable; task_create_v2 and friends stay unregistered: {err}"
                    ));
                    None
                }
            })
    });
    let mut builder = if mode == AppMode::Plan {
        ToolRegistryBuilder::new()
            .with_read_only_file_tools()
            .with_search_tools()
            .with_git_tools()
            .with_git_history_tools()
            .with_diagnostics_tool()
            .with_skill_tools()
            .with_validation_tools()
            .with_handle_tools()
            .with_runtime_read_only_task_tools()
            .with_todo_tool(todo_list)
            .with_plan_tool(plan_state)
            .with_plan_mode_tools_read_only(
                config.plan_mode_state.clone(),
                config.plan_state.clone(),
            )
            // write_plan_file is the sole writable tool in plan mode
            .with_tool(std::sync::Arc::new(
                crate::tools::plan_mode::WritePlanFileTool::new(
                    config.plan_mode_state.clone(),
                    config.plan_state.clone(),
                ),
            ))
            .with_task_v2_read_only_tools_if_available(task_v2_manager.clone())
            .with_goal_tools(config.goal_state.clone())
    } else if mode == AppMode::Coordinator {
        // Coordinator mode: empty builder. Subagent + send_message tools
        // are added in engine.rs. User_input + recall_archive are added
        // in the common section below. Review, parallel, rlm, fim, patch,
        // web, slop_ledger are all excluded — coordinator only orchestrates.
        ToolRegistryBuilder::new()
    } else {
        ToolRegistryBuilder::new()
            .with_agent_tools(session.allow_shell, &config.features)
            .with_todo_tool(todo_list)
            .with_plan_tool(plan_state)
            .with_plan_mode_tools(config.plan_mode_state.clone(), config.plan_state.clone())
            .with_task_v2_tools_if_available(task_v2_manager.clone())
            .with_goal_tools(config.goal_state.clone())
            .with_worktree_tools(config.worktree_state.clone())
            .with_mods_tool(mod_reload)
    };

    // Code-index navigation tools: registered only when the session enabled
    // the index — a session-constant decision, so the tool catalog stays
    // stable for the KV prefix cache (#263). Applies to Plan and Agent
    // modes alike (read-only navigation).
    if config.index_enabled {
        builder = builder.with_index_tools();
    }

    // Review + parallel are NOT added for coordinator — it delegates
    // all work to workers and doesn't need review/parallel capabilities.
    if mode != AppMode::Coordinator {
        builder = builder
            .with_review_tool(llm_client.clone(), session.model.clone())
            .with_parallel_tool();
    }

    // User input, recall archive, cross-session content search
    // (round-3 TODO-43), and type-aware LSP navigation (round-4 TODO-45)
    // are needed for all modes.
    builder = builder
        .with_user_input_tool()
        .with_recall_archive_tool()
        .with_session_search_tool()
        .with_lsp_navigation_tool();

    // SlopLedger: plan gets read-only, agent/yolo get the full set.
    // Coordinator skips slop_ledger entirely — it has no direct tools.
    if mode == AppMode::Plan {
        builder = builder.with_slop_ledger_read_only_tools();
    } else if mode != AppMode::Coordinator {
        builder = builder.with_slop_ledger_tools();
    }

    if mode != AppMode::Plan && mode != AppMode::Coordinator {
        builder = builder
            .with_rlm_tool(
                llm_client.clone(),
                crate::tools::registry::rlm_child_model(
                    &session.model,
                    config
                        .auto_route
                        .tier_models
                        .as_ref()
                        .map(|tiers| tiers.light.clone()),
                ),
            )
            .with_fim_tool(llm_client.clone(), session.model.clone());
    }

    // Plan's registry is assembled from the read-only families above, so
    // the web tools are the one family it adds here. Agent and Yolo get web,
    // patch and shell from `with_agent_tools`, which reads the same
    // `[features]` switches.
    if mode == AppMode::Plan && config.features.enabled(Feature::WebSearch) {
        builder = builder.with_web_tools();
    }

    // Register the `remember` tool only when the user has opted in to
    // user-memory (#489). Without that opt-in the tool would always
    // fail; surfacing it would just waste catalog slots.
    if config.memory_enabled {
        builder = builder.with_remember_tool();
    }

    // Register KoD knowledge tools when Knowledge On Demand is enabled.
    if config.kod_enabled {
        builder = builder.with_knowledge_tools();
    }

    // Register Agent Teams tools when the feature is enabled.
    // Coordinator mode gets send_message only (added in engine.rs),
    // so skip the full team_tools here for coordinator.
    if config.features.enabled(Feature::AgentTeams) && mode != AppMode::Coordinator {
        builder = builder.with_team_tools_if_available(config.team_context.clone());
    }

    // Register image_analyze tool when vision_model is configured and feature enabled.
    if config.features.enabled(Feature::VisionModel)
        && let Some(ref vision_config) = config.vision_config
    {
        builder = builder.with_vision_tools(vision_config.clone());
    }

    // Register the `notify` tool unconditionally (#1322). It has no
    // side effects beyond a single terminal escape write and respects
    // the user's `[notifications].method` config (including `off`),
    // so there's no failure mode worth gating on.
    builder = builder.with_notify_tool();

    // Read-before-edit freshness validation: wrap the file tools against the
    // per-engine tracker. Catalog-neutral and runtime-gated by
    // `[features].file_freshness`, so modes that never write (Plan) simply
    // record reads.
    builder = builder.with_file_freshness(config.file_freshness_tracker.clone());

    builder
}
