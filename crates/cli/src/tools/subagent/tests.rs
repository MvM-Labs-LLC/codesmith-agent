use super::*;
use tempfile::tempdir;

fn make_assignment() -> SubAgentAssignment {
    SubAgentAssignment::new("prompt".to_string(), Some("worker".to_string()))
}

fn make_snapshot(status: SubAgentStatus) -> SubAgentResult {
    SubAgentResult {
        name: "agent_test".to_string(),
        agent_id: "agent_test".to_string(),
        context_mode: "fresh".to_string(),
        fork_context: false,
        agent_type: SubAgentType::General,
        assignment: make_assignment(),
        model: Some("deepseek-v4-flash".to_string()),
        nickname: None,
        status,
        agent_memory: None,
        result: None,
        steps_taken: 0,
        duration_ms: 0,
        from_prior_session: false,
    }
}

fn message_text(message: &Message) -> &str {
    match message.content.first() {
        Some(ContentBlock::Text { text, .. }) => text.as_str(),
        other => panic!("expected text content block, got {other:?}"),
    }
}

fn estimate_tool_description_tokens_conservative(text: &str) -> usize {
    text.chars().count().div_ceil(3)
}

/// A registry over the shared stub runtime, for `SubAgentToolRegistry`
/// construction tests (the stub never runs a turn).
fn make_test_registry(
    agent_type: SubAgentType,
    allowed_tools: Option<Vec<String>>,
) -> SubAgentToolRegistry {
    make_test_registry_with(agent_type, allowed_tools, false)
}

/// Run one call through the child's delegated surface — the path the shared
/// turn loop takes (`ToolSet` → `DelegatedTool::execute`).
async fn delegated_call(
    registry: SubAgentToolRegistry,
    agent_id: &str,
    name: &str,
    input: Value,
) -> Result<String> {
    let surface = registry.into_surface(agent_id);
    let tool = surface
        .tool_set
        .get(name)
        .cloned()
        .ok_or_else(|| anyhow!("Tool {name} is not registered"))?;
    let result = tool.run(input).await.map_err(|err| anyhow!(err))?;
    Ok(result.content)
}

fn make_test_registry_with(
    agent_type: SubAgentType,
    allowed_tools: Option<Vec<String>>,
    children_read_only: bool,
) -> SubAgentToolRegistry {
    SubAgentToolRegistry::new(
        stub_runtime().with_children_read_only(children_read_only),
        agent_type,
        allowed_tools,
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    )
}

#[test]
fn test_agent_type_from_str() {
    assert_eq!(
        SubAgentType::from_str("general"),
        Some(SubAgentType::General)
    );
    assert_eq!(
        SubAgentType::from_str("explore"),
        Some(SubAgentType::Explore)
    );
    assert_eq!(SubAgentType::from_str("PLAN"), Some(SubAgentType::Plan));
    assert_eq!(
        SubAgentType::from_str("code-review"),
        Some(SubAgentType::Review)
    );
    assert_eq!(
        SubAgentType::from_str("worker"),
        Some(SubAgentType::General)
    );
    assert_eq!(
        SubAgentType::from_str("default"),
        Some(SubAgentType::General)
    );
    assert_eq!(
        SubAgentType::from_str("explorer"),
        Some(SubAgentType::Explore)
    );
    assert_eq!(SubAgentType::from_str("awaiter"), Some(SubAgentType::Plan));
    assert_eq!(
        SubAgentType::from_str("tool-agent"),
        Some(SubAgentType::ToolAgent)
    );
    assert_eq!(SubAgentType::from_str("fin"), Some(SubAgentType::ToolAgent));
    assert_eq!(SubAgentType::from_str("invalid"), None);
}

#[test]
fn test_agent_type_implementer_aliases() {
    // #404 — Implementer accepts the obvious aliases the model is
    // likely to reach for when the user says "build this".
    for alias in ["implementer", "implement", "implementation", "builder"] {
        assert_eq!(
            SubAgentType::from_str(alias),
            Some(SubAgentType::Implementer),
            "alias {alias} should resolve to Implementer"
        );
    }
    // Case-insensitive.
    assert_eq!(
        SubAgentType::from_str("IMPLEMENTER"),
        Some(SubAgentType::Implementer)
    );
}

#[test]
fn test_agent_type_verifier_aliases() {
    // #404 — Verifier accepts test/validate aliases distinct from
    // Reviewer, which is for *grading* code rather than *running* it.
    for alias in ["verifier", "verify", "verification", "validator", "tester"] {
        assert_eq!(
            SubAgentType::from_str(alias),
            Some(SubAgentType::Verifier),
            "alias {alias} should resolve to Verifier"
        );
    }
    assert_eq!(
        SubAgentType::from_str("VERIFY"),
        Some(SubAgentType::Verifier)
    );
}

#[test]
fn test_agent_type_round_trips_via_as_str() {
    // Every type should serialize to a string that round-trips back
    // through `from_str`. Catches missed variants when adding a new
    // role.
    for t in [
        SubAgentType::General,
        SubAgentType::Explore,
        SubAgentType::Plan,
        SubAgentType::Review,
        SubAgentType::Implementer,
        SubAgentType::Verifier,
        SubAgentType::ToolAgent,
        SubAgentType::Custom,
    ] {
        let label = t.as_str();
        let back = SubAgentType::from_str(label)
            .unwrap_or_else(|| panic!("as_str label {label:?} doesn't round-trip via from_str"));
        assert_eq!(back, t, "round-trip failed for {t:?} via {label:?}");
    }
}

#[test]
fn test_implementer_and_verifier_have_distinct_prompts() {
    // The whole point of adding the types is that they carry distinct
    // posture. Defensive guard: catch the easy bug where copy-paste
    // leaves two new variants with the same prompt as `General`.
    let implementer = SubAgentType::Implementer.system_prompt();
    let verifier = SubAgentType::Verifier.system_prompt();
    let general = SubAgentType::General.system_prompt();
    assert_ne!(
        implementer, general,
        "Implementer prompt must differ from General"
    );
    assert_ne!(
        verifier, general,
        "Verifier prompt must differ from General"
    );
    assert_ne!(
        implementer, verifier,
        "Implementer and Verifier must differ"
    );
    // Sanity: each prompt mentions the role's defining verb so the
    // model has clear direction.
    assert!(
        implementer.to_lowercase().contains("implement")
            || implementer.to_lowercase().contains("write the code"),
        "Implementer prompt should reference its role: {implementer}"
    );
    assert!(
        verifier.to_lowercase().contains("verif")
            || verifier.to_lowercase().contains("test suite")
            || verifier.to_lowercase().contains("validation"),
        "Verifier prompt should reference its role: {verifier}"
    );
}

#[test]
fn test_agent_type_prompts_include_shared_output_contract_once() {
    for (agent_type, marker) in [
        (SubAgentType::General, "general-purpose sub-agent"),
        (SubAgentType::Explore, "exploration sub-agent"),
        (SubAgentType::Plan, "planning sub-agent"),
        (SubAgentType::Review, "code review sub-agent"),
        (SubAgentType::Implementer, "implementation sub-agent"),
        (SubAgentType::Verifier, "verification sub-agent"),
        (SubAgentType::ToolAgent, "tool execution sub-agent"),
        (SubAgentType::Custom, "custom sub-agent"),
    ] {
        let prompt = agent_type.system_prompt();
        assert!(prompt.contains(marker));
        assert_eq!(
            prompt.matches("## Output contract (mandatory)").count(),
            1,
            "{agent_type:?} prompt should include the shared output contract exactly once"
        );
        assert!(prompt.contains("### SUMMARY") && prompt.contains("### BLOCKERS"));
    }
}

#[test]
fn explore_prompt_orients_before_searching() {
    let prompt = SubAgentType::Explore.system_prompt();
    assert!(prompt.contains("role: `explore`"));
    assert!(prompt.contains("AGENTS.md/README"));
    assert!(prompt.contains("workspace/project root"));
    assert!(prompt.contains("compressed reconnaissance"));
}

#[test]
fn agent_open_description_explains_fresh_vs_forked_context_and_trust_model() {
    let tmp = tempdir().expect("tempdir");
    let manager = new_shared_subagent_manager(tmp.path().to_path_buf(), 1);
    let tool = AgentOpenTool::new(manager, stub_runtime());
    let description = tool.description();

    assert!(description.contains("fresh child with an independent prefill"));
    assert!(description.contains("fork_context=true"));
    assert!(description.contains("byte-identically"));
    assert!(description.contains("DeepSeek can reuse its prefix cache"));
    assert!(description.contains("Sub-agent results are self-reports"));
    assert!(
        estimate_tool_description_tokens_conservative(description) <= 1024,
        "agent_open description exceeds the conservative 1024-token budget"
    );
}

#[test]
fn new_session_tools_use_open_eval_close_names() {
    let manager = Arc::new(RwLock::new(SubAgentManager::new(PathBuf::from("."), 1)));
    assert_eq!(
        AgentOpenTool::new(manager.clone(), stub_runtime()).name(),
        "agent_open"
    );
    assert_eq!(AgentEvalTool::new(manager.clone()).name(), "agent_eval");
    assert_eq!(
        ToolAgentTool::new(manager.clone(), stub_runtime()).name(),
        "tool_agent"
    );
    assert_eq!(AgentCloseTool::new(manager.clone()).name(), "agent_close");

    // Deferral would contradict the prompts that name this chain for parallel
    // fan-out: a withheld schema cannot be called without a discovery round
    // trip, and the plan-mode reminder names the trio by hand.
    assert!(!AgentOpenTool::new(manager.clone(), stub_runtime()).defer_loading());
    assert!(!AgentEvalTool::new(manager.clone()).defer_loading());
    assert!(!AgentCloseTool::new(manager).defer_loading());
}

#[test]
fn tool_agent_description_explains_fast_lane() {
    let tmp = tempdir().expect("tempdir");
    let manager = new_shared_subagent_manager(tmp.path().to_path_buf(), 1);
    let tool = ToolAgentTool::new(manager, stub_runtime());
    let description = tool.description();

    assert!(description.contains("Fin"));
    // Provider-neutral routing: the light tier of the active provider, not
    // a hardcoded DeepSeek model name.
    assert!(description.contains("light tier"));
    assert!(!description.contains("Flash"));
    assert!(description.contains("thinking forced off"));
    assert!(description.contains("OCR"));
}

#[test]
fn test_implementer_allowed_tools_include_writes() {
    // Implementer is the write-heavy role; the deprecated
    // `allowed_tools()` advisory list should reflect that the role
    // can write/edit/patch even if today's runtime grants full
    // inheritance.
    #[allow(deprecated)]
    let tools = SubAgentType::Implementer.allowed_tools();
    assert!(tools.contains(&"write_file"));
    assert!(tools.contains(&"edit_file"));
    assert!(tools.contains(&"apply_patch"));
}

#[test]
fn test_verifier_allowed_tools_include_test_runner_but_no_writes() {
    // Verifier runs validation; it should not have write tools in
    // its advisory list. The runtime will still gate writes through
    // approval, but the advisory list signals intent.
    #[allow(deprecated)]
    let tools = SubAgentType::Verifier.allowed_tools();
    assert!(tools.contains(&"run_tests"));
    assert!(tools.contains(&"diagnostics"));
    assert!(!tools.contains(&"write_file"));
    assert!(!tools.contains(&"apply_patch"));
}

#[test]
fn test_parse_spawn_request_accepts_message_and_agent_type_aliases() {
    let input = json!({
        "message": "Find references to Foo",
        "agent_type": "explorer"
    });
    let parsed = parse_spawn_request(&input).expect("spawn request should parse");
    assert_eq!(parsed.prompt, "Find references to Foo");
    assert_eq!(parsed.agent_type, SubAgentType::Explore);
    assert_eq!(parsed.assignment.role.as_deref(), Some("explorer"));
}

#[test]
fn test_parse_spawn_request_accepts_objective_and_role_alias() {
    let input = json!({
        "objective": "Coordinate and wait",
        "role": "awaiter"
    });
    let parsed = parse_spawn_request(&input).expect("spawn request should parse");
    assert_eq!(parsed.prompt, "Coordinate and wait");
    assert_eq!(parsed.agent_type, SubAgentType::Plan);
    assert_eq!(parsed.assignment.role.as_deref(), Some("awaiter"));
}

#[test]
fn test_parse_spawn_request_accepts_items_payload() {
    let input = json!({
        "items": [
            {"type": "text", "text": "Analyze module"},
            {"type": "mention", "name": "drive", "path": "app://drive"}
        ],
        "agent_name": "explorer"
    });
    let parsed = parse_spawn_request(&input).expect("spawn request should parse");
    assert!(parsed.prompt.contains("Analyze module"));
    assert!(parsed.prompt.contains("[mention:$drive](app://drive)"));
    assert_eq!(parsed.agent_type, SubAgentType::Explore);
}

#[test]
fn test_parse_spawn_request_accepts_fork_context() {
    let input = json!({
        "prompt": "continue from here",
        "fork_context": true
    });
    let parsed = parse_spawn_request(&input).expect("spawn request should parse");
    assert!(parsed.fork_context);

    let input = json!({
        "prompt": "continue from here",
        "inherit_context": true
    });
    let parsed = parse_spawn_request(&input).expect("spawn request should parse");
    assert!(parsed.fork_context);
}

#[test]
fn test_parse_spawn_request_accepts_session_name_for_agent_open() {
    let input = json!({
        "name": "review.parser",
        "prompt": "inspect parser",
        "fork_context": true,
        "max_depth": 0
    });
    let parsed = parse_spawn_request(&input).expect("open request should parse");
    assert_eq!(parsed.session_name.as_deref(), Some("review.parser"));
    assert!(parsed.fork_context);
    assert_eq!(parsed.max_depth, Some(0));
}

#[test]
fn test_parse_spawn_request_accepts_tool_agent_aliases() {
    let input = json!({
        "prompt": "OCR this screenshot",
        "agent_type": "tool-agent"
    });
    let parsed = parse_spawn_request(&input).expect("spawn request should parse");
    assert_eq!(parsed.agent_type, SubAgentType::ToolAgent);
    assert_eq!(parsed.assignment.role.as_deref(), Some("tool_agent"));
}

#[test]
fn test_parse_spawn_request_rejects_invalid_session_name() {
    let input = json!({
        "name": "bad name",
        "prompt": "inspect parser"
    });
    let err = parse_spawn_request(&input).expect_err("space in name should fail");
    assert!(err.to_string().contains("name must not contain whitespace"));
}

#[test]
fn test_parse_spawn_request_rejects_out_of_range_max_depth() {
    let input = json!({
        "name": "review.parser",
        "prompt": "inspect parser",
        "max_depth": 4
    });
    let err = parse_spawn_request(&input).expect_err("max_depth should be capped at schema range");
    assert!(
        err.to_string()
            .contains("max_depth must be between 0 and 3")
    );
}

#[tokio::test]
async fn session_projection_exposes_forked_prefix_cache_contract() {
    let mut snapshot = make_snapshot(SubAgentStatus::Running);
    snapshot.name = "fanout_review".to_string();
    snapshot.context_mode = "forked".to_string();
    snapshot.fork_context = true;

    let ctx = ToolContext::new(".");
    let projection = subagent_session_projection(snapshot, false, &ctx).await;

    assert_eq!(projection.name, "fanout_review");
    assert_eq!(projection.context_mode, "forked");
    assert!(projection.fork_context);
    assert_eq!(projection.prefix_cache.mode, "forked");
    assert_eq!(
        projection.prefix_cache.parent_prefix,
        "preserved_byte_identical_when_available"
    );
    assert_eq!(projection.transcript_handle.kind, "var_handle");
    assert_eq!(projection.transcript_handle.name, "transcript");
}

#[tokio::test]
async fn terminal_session_projection_prefers_full_transcript_handle() {
    let mut snapshot = make_snapshot(SubAgentStatus::Completed);
    snapshot.result = Some("done".to_string());

    let ctx = ToolContext::new(".");
    let full_handle = {
        let mut store = ctx.runtime.handle_store.lock().await;
        store.insert_json(
            "agent:agent_test",
            "full_transcript",
            json!({
                "kind": "subagent_full_transcript",
                "agent_id": "agent_test",
                "messages": [
                    {
                        "role": "assistant",
                        "content": [
                            { "type": "text", "text": "complete child output" }
                        ]
                    }
                ]
            }),
        )
    };

    let projection = subagent_session_projection(snapshot, false, &ctx).await;

    assert_eq!(projection.transcript_handle, full_handle);
    assert_eq!(projection.transcript_handle.name, "full_transcript");
}

#[test]
fn test_parse_spawn_request_loads_custom_agent_definition_memory() {
    let tmp = tempdir().unwrap();
    let agents_dir = tmp.path().join(".codesmith").join("agents");
    std::fs::create_dir_all(&agents_dir).unwrap();
    std::fs::write(
        agents_dir.join("researcher.md"),
        r#"---
name: researcher
agent_type: explore
allowed_tools: [read_file, grep_files]
memory: project
---
Use the project research playbook.
"#,
    )
    .unwrap();

    let input = json!({
        "prompt": "Find parser notes",
        "agent_type": "researcher"
    });
    let parsed =
        parse_spawn_request_with_workspace(&input, tmp.path(), None).expect("definition parses");
    assert_eq!(parsed.agent_type, SubAgentType::Explore);
    assert_eq!(parsed.assignment.role.as_deref(), Some("researcher"));
    assert!(
        parsed
            .prompt
            .starts_with("Use the project research playbook.")
    );
    assert_eq!(
        parsed.allowed_tools,
        Some(vec!["read_file".to_string(), "grep_files".to_string()])
    );
    assert_eq!(parsed.memory.unwrap().scope, AgentMemoryScope::Project);
}

#[test]
fn test_delegate_defaults_to_fork_context() {
    let input = with_default_fork_context(json!({ "prompt": "review current work" }), true);
    let parsed = parse_spawn_request(&input).expect("delegate request should parse");
    assert!(parsed.fork_context);

    let input = with_default_fork_context(
        json!({ "prompt": "fresh exploration", "fork_context": false }),
        true,
    );
    let parsed = parse_spawn_request(&input).expect("delegate override should parse");
    assert!(!parsed.fork_context);
}

#[test]
fn forked_subagent_messages_preserve_parent_prefix_then_append_task() {
    let parent_system = SystemPrompt::Text("parent system".to_string());
    let parent_message = Message {
        role: "user".to_string(),
        content: vec![ContentBlock::Text {
            text: "parent turn".to_string(),
            cache_control: None,
        }],
    };
    let fork_context = SubAgentForkContext {
        system: Some(parent_system.clone()),
        messages: vec![parent_message.clone()],
        structured_state_block: Some(
            "## Cycle State (Auto-Preserved)\n- Mode: `AGENT`".to_string(),
        ),
    };

    let assignment = SubAgentAssignment::new("inspect parser".to_string(), Some("worker".into()));
    let messages = build_initial_subagent_messages(
        "inspect parser",
        &assignment,
        &SubAgentType::General,
        Some(&fork_context),
        None,
    );

    assert_eq!(
        subagent_request_system_prompt("child system", Some(&fork_context)),
        parent_system
    );
    assert_eq!(messages.first(), Some(&parent_message));
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[1].role, "system");
    assert!(message_text(&messages[1]).contains("<codesmith:fork_state>"));
    assert_eq!(messages[2].role, "system");
    assert!(message_text(&messages[2]).contains("<codesmith:subagent_context>"));
    assert_eq!(messages[3].role, "user");
    assert!(message_text(&messages[3]).contains("inspect parser"));
}

#[test]
fn fresh_subagent_messages_keep_existing_single_turn_shape() {
    let assignment = SubAgentAssignment::new("list files".to_string(), None);
    let messages = build_initial_subagent_messages(
        "list files",
        &assignment,
        &SubAgentType::Explore,
        None,
        None,
    );

    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].role, "user");
    assert!(message_text(&messages[0]).contains("list files"));
}

#[test]
fn test_parse_spawn_request_rejects_text_and_items_together() {
    let input = json!({
        "prompt": "Analyze module",
        "items": [{"type": "text", "text": "dup"}]
    });
    let err = parse_spawn_request(&input).expect_err("text+items should fail");
    assert!(err.to_string().contains("either prompt text or items"));
}

#[test]
fn test_parse_spawn_request_rejects_invalid_role() {
    let input = json!({
        "prompt": "do work",
        "role": "unknown_role"
    });
    let err = parse_spawn_request(&input).expect_err("invalid role should fail");
    assert!(err.to_string().contains("Invalid role alias"));
}

#[test]
fn test_parse_spawn_request_rejects_conflicting_type_and_role() {
    let input = json!({
        "prompt": "inspect internals",
        "type": "explore",
        "role": "worker"
    });
    let err = parse_spawn_request(&input).expect_err("conflicting type+role should fail");
    assert!(
        err.to_string()
            .contains("Conflicting type/agent_type and role/agent_role")
    );
}

#[test]
fn test_parse_assign_request_accepts_aliases() {
    let input = json!({
        "id": "agent_1234",
        "objective": "re-check failing tests",
        "agent_role": "explorer",
        "input": "focus on tests only",
        "interrupt": false
    });
    let request = parse_assign_request(&input).expect("assign request should parse");
    assert_eq!(request.agent_id, "agent_1234");
    assert_eq!(request.objective.as_deref(), Some("re-check failing tests"));
    assert_eq!(request.role.as_deref(), Some("explorer"));
    assert_eq!(request.message.as_deref(), Some("focus on tests only"));
}

#[test]
fn test_parse_assign_request_rejects_invalid_role() {
    let input = json!({
        "agent_id": "agent_1234",
        "role": "unknown"
    });
    let err = parse_assign_request(&input).expect_err("invalid role should fail");
    assert!(err.to_string().contains("Invalid role alias"));
}

#[test]
fn test_parse_assign_request_requires_update_fields() {
    let input = json!({
        "agent_id": "agent_1234"
    });
    let err = parse_assign_request(&input).expect_err("missing update fields should fail");
    assert!(
        err.to_string().contains(
            "Provide at least one of objective, role/agent_role, message/input, or items"
        )
    );
}

#[test]
fn test_build_allowed_tools_independent_of_allow_shell() {
    // v0.6.6: allow_shell no longer filters at the build_allowed_tools
    // level — the registry builder controls shell-tool registration.
    // Both calls return None (full inheritance) for a default General
    // agent.
    let with_shell = build_allowed_tools(&SubAgentType::General, None, true, None, false).unwrap();
    let without_shell =
        build_allowed_tools(&SubAgentType::General, None, false, None, false).unwrap();
    assert!(with_shell.is_none());
    assert!(without_shell.is_none());
}

#[test]
fn test_allowed_tools_are_deduplicated() {
    let tools = build_allowed_tools(
        &SubAgentType::Custom,
        Some(vec![
            "read_file".to_string(),
            "read_file".to_string(),
            "  ".to_string(),
            "grep_files".to_string(),
        ]),
        true,
        None,
        false,
    )
    .unwrap();
    assert_eq!(
        tools,
        Some(vec!["read_file".to_string(), "grep_files".to_string()])
    );
}

#[test]
fn test_custom_agent_requires_allowed_tools() {
    let err = build_allowed_tools(&SubAgentType::Custom, None, true, None, false).unwrap_err();
    assert!(err.to_string().contains("requires"));
}

#[test]
fn test_wait_mode_condition_any_and_all() {
    let one_done = vec![
        make_snapshot(SubAgentStatus::Running),
        make_snapshot(SubAgentStatus::Completed),
    ];
    let all_done = vec![
        make_snapshot(SubAgentStatus::Completed),
        make_snapshot(SubAgentStatus::Cancelled),
    ];

    assert!(WaitMode::Any.condition_met(&one_done));
    assert!(!WaitMode::All.condition_met(&one_done));
    assert!(WaitMode::All.condition_met(&all_done));
}

#[test]
fn test_parse_wait_mode() {
    assert_eq!(parse_wait_mode(&json!({})).unwrap(), WaitMode::Any);
    assert_eq!(
        parse_wait_mode(&json!({"wait_mode": "all"})).unwrap(),
        WaitMode::All
    );
    assert_eq!(
        parse_wait_mode(&json!({"wait_mode": "first"})).unwrap(),
        WaitMode::Any
    );
    assert!(parse_wait_mode(&json!({"wait_mode": "invalid"})).is_err());
}

#[test]
fn test_parse_wait_ids_accepts_aliases() {
    let ids = parse_wait_ids(&json!({
        "ids": ["agent_a", "agent_b"],
        "agent_id": "agent_c",
        "id": "agent_a"
    }));

    assert_eq!(ids, vec!["agent_a", "agent_b", "agent_c"]);
}

#[test]
fn test_parse_wait_ids_empty_when_omitted() {
    let ids = parse_wait_ids(&json!({}));
    assert!(ids.is_empty());
}

#[test]
fn test_build_assignment_prompt_includes_metadata() {
    let assignment = SubAgentAssignment::new(
        "Inspect parser behavior".to_string(),
        Some("explorer".to_string()),
    );
    let prompt = build_assignment_prompt(
        "Inspect parser behavior",
        &assignment,
        &SubAgentType::Explore,
    );
    assert!(prompt.contains("Assignment metadata"));
    assert!(prompt.contains("resolved_type: explore"));
    assert!(prompt.contains("role: explorer"));
}

#[test]
fn subagent_auto_model_routes_unconfigured_assignments() {
    // No tier pair configured (embedders/tests: `AutoRouteContext::default`
    // carries `tier_models: None`): tier routing falls back to the
    // runtime's main model instead of vendor-specific default IDs that may
    // not exist on the active provider.
    let runtime = stub_runtime().with_auto_model(true);

    assert_eq!(
        fallback_subagent_assignment_route(&runtime, None, "implement the release fix").model,
        runtime.model
    );
    assert_eq!(
        fallback_subagent_assignment_route(&runtime, None, "say hello").model,
        runtime.model
    );
}

#[test]
fn subagent_auto_route_respects_explicit_or_role_model() {
    let runtime = stub_runtime().with_auto_model(true);

    assert_eq!(
        fallback_subagent_assignment_route(
            &runtime,
            Some("deepseek-v4-flash".to_string()),
            "implement the release fix"
        )
        .model,
        "deepseek-v4-flash"
    );
}

/// A `tool_agent` child takes the light tier of the configured pair, with
/// thinking off whatever effort the parent runs — not the main model, and
/// not a DeepSeek id hardcoded for every provider.
#[tokio::test]
async fn tool_agent_route_takes_the_light_tier_with_thinking_off() {
    let mut runtime = stub_runtime()
        .with_auto_model(false)
        .with_reasoning_effort(Some("max".to_string()), false);
    runtime.model = "deepseek-v4-pro".to_string();
    runtime.auto_route.tier_models = Some(crate::config::TierModels {
        heavy: "deepseek-v4-pro".to_string(),
        light: "deepseek-v4-flash".to_string(),
    });

    let route = resolve_subagent_assignment_route(
        &runtime,
        Some("deepseek-v4-pro".to_string()),
        "run OCR on this screenshot",
        &SubAgentType::ToolAgent,
    )
    .await;

    assert_eq!(route.model, "deepseek-v4-flash");
    assert_eq!(route.reasoning_effort.as_deref(), Some("off"));
}

/// With no tier pair configured the route is the main model as it is: a
/// non-DeepSeek provider's own id passes through unchanged.
#[tokio::test]
async fn tool_agent_route_without_a_tier_pair_is_the_main_model() {
    let mut runtime = stub_runtime();
    runtime.model = "kimi-k2-0905-preview".to_string();

    let route = resolve_subagent_assignment_route(
        &runtime,
        None,
        "run OCR on this screenshot",
        &SubAgentType::ToolAgent,
    )
    .await;

    assert_eq!(route.model, "kimi-k2-0905-preview");
}

#[test]
fn subagent_auto_reasoning_resolves_to_distinct_v4_tiers() {
    let runtime = stub_runtime().with_reasoning_effort(Some("high".to_string()), true);

    assert_eq!(
        fallback_subagent_assignment_route(&runtime, None, "quick lookup").reasoning_effort,
        Some("high".to_string())
    );
    assert_eq!(
        fallback_subagent_assignment_route(&runtime, None, "debug this release failure")
            .reasoning_effort,
        Some("max".to_string())
    );
}

#[test]
fn fixed_model_subagent_auto_reasoning_skips_router() {
    let runtime = stub_runtime().with_reasoning_effort(Some("high".to_string()), true);

    assert!(
        !should_use_subagent_router(&runtime),
        "fixed-model auto thinking should resolve locally without a hidden router request"
    );
}

#[test]
fn auto_model_subagent_assignments_still_use_router() {
    let runtime = stub_runtime().with_auto_model(true);

    assert!(
        should_use_subagent_router(&runtime),
        "auto-model sub-agent assignments still need router guidance"
    );
}

#[test]
fn subagent_router_prompt_frames_assignment_as_auto_routing() {
    let runtime = stub_runtime()
        .with_auto_model(true)
        .with_reasoning_effort(Some("high".to_string()), true);
    let prompt = subagent_router_prompt(&runtime, "inspect one file");

    assert!(prompt.contains("Parent selected model mode: auto"));
    assert!(prompt.contains("Parent selected thinking mode: auto"));
    assert!(prompt.contains("inspect one file"));
}

#[test]
fn test_subagent_tool_registry_reports_unavailable_tools() {
    let tmp = tempdir().expect("tempdir");
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(tmp.path().to_path_buf());
    runtime.allow_shell = false;
    let registry = SubAgentToolRegistry::new(
        runtime,
        SubAgentType::Explore,
        Some(vec!["read_file".to_string(), "missing_tool".to_string()]),
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );
    assert_eq!(
        registry.unavailable_allowed_tools(),
        vec!["missing_tool".to_string()]
    );
}

#[test]
fn test_review_agent_tools_exclude_agent_spawn() {
    let tmp = tempdir().expect("tempdir");
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(tmp.path().to_path_buf());
    // None = full parent tool inheritance (the default for builtin types).
    let registry = SubAgentToolRegistry::new(
        runtime,
        SubAgentType::Review,
        None,
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );
    let tools = registry.tools_for_model(&SubAgentType::Review);
    let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();
    assert!(
        !names.contains(&"agent_spawn"),
        "Review agent must not have agent_spawn; tools: {names:?}"
    );
}

// === §F5d T4 §4b — subagent ext-tool exclusion regression =================
//
// `codesmith_agent::extension` traits are not in `super::*` (the subagent
// module doesn't import them); pull in just what the stub needs. `ToolResult`
// IS already in scope via `super::*` (re-export of `codesmith_tools::ToolResult`).
use codesmith_agent::extension::{
    Extension, ExtensionApi, ExtensionCommandContext, ExtensionContext, ExtensionError,
    ExtensionMetadata, ExtensionMode, ToolDefinition,
};

/// Stub extension that registers a single tool named `fixture_echo` — the
/// canonical ext-tool name (same name the fixture cdylib registers; the
/// cdylib's path is only emitted by `codesmith-extensions/build.rs`, so the
/// CLI can't load it directly — this stub is the closest feasible analog for the
/// §4b regression). Used ONLY to put a concrete ext tool on a parent
/// `ExtensionRunner` so the §4b test can assert it does NOT transit to a
/// sub-agent built without that runner.
struct StubFixtureEchoExt;

#[async_trait]
impl Extension for StubFixtureEchoExt {
    fn metadata(&self) -> &ExtensionMetadata {
        static M: ExtensionMetadata = ExtensionMetadata::new("stub-fixture-echo");
        &M
    }
    async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
        api.register_tool(Box::new(StubFixtureEchoTool))?;
        Ok(())
    }
}

struct StubFixtureEchoTool;

#[async_trait]
impl ToolDefinition for StubFixtureEchoTool {
    fn name(&self) -> &str {
        "fixture_echo"
    }
    fn description(&self) -> &str {
        "Stub fixture echo tool (§4b regression)."
    }
    async fn execute(
        &self,
        _input: Value,
        _ctx: &dyn ExtensionContext,
    ) -> Result<ToolResult, ExtensionError> {
        Ok(ToolResult::success("stub"))
    }
}

/// Minimal `ExtensionContext` + `ExtensionCommandContext` for `bind_core` in
/// the §4b test (mirrors the `Ctx` in `codesmith-extensions` runner tests).
/// `ExtensionContext` is `#[async_trait]` (its action methods have defaults
/// returning `Unimplemented`); only the 5 observation methods are required.
struct StubExtCtx;

#[async_trait]
impl ExtensionContext for StubExtCtx {
    fn cwd(&self) -> &Path {
        Path::new(".")
    }
    fn mode(&self) -> ExtensionMode {
        ExtensionMode::Interactive
    }
    fn is_idle(&self) -> bool {
        true
    }
    fn signal(&self) -> CancellationToken {
        CancellationToken::new()
    }
    fn generation(&self) -> u64 {
        0
    }
}
impl ExtensionCommandContext for StubExtCtx {}

/// §F5d T4 §4b → 5b restatement — a sub-agent never holds a dylib `Arc`.
/// The exclusion is now per-ORIGIN, not per-surface:
///   1. `SubAgentToolRegistry::new` mounts the child type's extension-tool
///      view via `register_extension_tools_scoped`, which resolves
///      `ExtensionRunner::mountable_tools_for_subagents` — dylib-origin
///      tools are filtered out there (a detached background child can
///      outlive a reload's two-phase `Library` drop; §F5d T4's safety
///      argument covers the main-turn executor only);
///   2. script/compiled-in origins hold statically linked code or retained
///      script ASTs and mount freely.
///
/// So a dylib-origin ext tool NEVER reaches a sub-agent's effective set —
/// even with that very runner attached to the child runtime — regardless
/// of `inherit_full_registry`; a compiled-in ext tool DOES mount (the
/// blanket exclusion was the pre-5b contract this test used to pin).
///
/// EXPECTED GREEN. If the dylib half goes Red, dylib `Arc`s are leaking
/// into sub-agents — STOP + report.
#[test]
fn subagent_ext_tool_origin_tiering() {
    let runner = Arc::new(codesmith_extensions::ExtensionRunner::new());
    let rt = tokio::runtime::Runtime::new().expect("rt");
    // A compiled-in contribution (plain `load` stamps CompiledIn)…
    rt.block_on(runner.load(&StubFixtureEchoExt))
        .expect("load compiled-in stub");
    // …and a dylib-stamped contribution (same shape, no real dylib needed:
    // the origin stamp is what the tier keys on).
    rt.block_on(runner.load_as(
        &StubDylibEchoExt,
        codesmith_extensions::RegistrationOrigin::Dylib,
    ))
    .expect("load dylib-stamped stub");
    runner.bind_core(Arc::new(StubExtCtx));
    // Precondition: BOTH are bound on the Global view (the main turn sees
    // them equally — tiering only applies to sub-agent surfaces).
    let global: Vec<String> = runner.bound_tools().into_iter().map(|(n, _)| n).collect();
    assert!(
        global.contains(&"fixture_echo".to_string()) && global.contains(&"dylib_echo".to_string()),
        "both stubs bound on the parent runner (precondition): {global:?}"
    );

    let tmp = tempdir().expect("tempdir");

    // Both inheritance modes: compiled-in mounts, dylib stays out.
    for inherit in [false, true] {
        let mut runtime = stub_runtime()
            .with_inherit_full_registry(inherit)
            .with_extension_runner(Some(runner.clone()));
        runtime.context = ToolContext::new(tmp.path().to_path_buf());
        let registry = SubAgentToolRegistry::new(
            runtime,
            SubAgentType::General,
            None,
            Arc::new(Mutex::new(TodoList::new())),
            Arc::new(Mutex::new(PlanState::default())),
        );
        let tools = registry.tools_for_model(&SubAgentType::General);
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert!(
            names.contains(&"fixture_echo"),
            "compiled-in ext tool mounts in the child (inherit={inherit}): {names:?}"
        );
        assert!(
            !names.contains(&"dylib_echo"),
            "dylib-origin ext tool stays main-turn-only (inherit={inherit}): {names:?}"
        );
    }
}

/// A `workflow` run issued from a sub-agent's own tool surface dispatches
/// its lifecycle at the child's agent-type scope: a compiled-in Global
/// handler sees `WorkflowStart`/`WorkflowEnd`, the same handler loaded as a
/// dylib sees nothing (5b — the rule the child turn itself follows). The
/// engine used to emit Global regardless of caller, so dylib code ran on a
/// child's path. Goes through the production path: `SubAgentToolRegistry::new`
/// stamps the runtime's `dispatch_scope`, `into_surface` wraps the tool, and
/// `finalize(1)` spawns no child, so the real spawner is never reached.
/// `workflow` requires approval (its kernel runs model-authored Python
/// unsandboxed), so the parent is auto-approved here: a child of any other
/// parent never reaches the run (see
/// `subagent_registry_blocks_approval_tools_without_parent_auto_approve`).
#[tokio::test]
async fn workflow_events_from_a_child_dispatch_at_its_scope() {
    use codesmith_agent::extension::{ExtensionEvent, ExtensionEventKind, HandlerOutcome};
    use codesmith_extensions::RegistrationOrigin;

    struct Probe {
        seen: Arc<std::sync::Mutex<Vec<String>>>,
        label: &'static str,
    }
    #[async_trait]
    impl codesmith_agent::extension::Handler for Probe {
        async fn handle(
            &self,
            event: &ExtensionEvent,
            _ctx: &dyn ExtensionContext,
        ) -> Result<HandlerOutcome, ExtensionError> {
            let kind = match event {
                ExtensionEvent::WorkflowStart => "WorkflowStart",
                ExtensionEvent::WorkflowEnd(_) => "WorkflowEnd",
                _ => return Ok(HandlerOutcome::Continue),
            };
            self.seen
                .lock()
                .unwrap()
                .push(format!("{}:{kind}", self.label));
            Ok(HandlerOutcome::Continue)
        }
    }
    struct ProbeExt {
        seen: Arc<std::sync::Mutex<Vec<String>>>,
        label: &'static str,
    }
    #[async_trait]
    impl Extension for ProbeExt {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("workflow-scope-probe");
            &M
        }
        async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
            for kind in [
                ExtensionEventKind::WorkflowStart,
                ExtensionEventKind::WorkflowEnd,
            ] {
                api.on_variant(
                    kind,
                    Arc::new(Probe {
                        seen: self.seen.clone(),
                        label: self.label,
                    }),
                )?;
            }
            Ok(())
        }
    }

    let runner = Arc::new(codesmith_extensions::ExtensionRunner::new());
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    runner
        .load(&ProbeExt {
            seen: seen.clone(),
            label: "compiled",
        })
        .await
        .expect("load compiled-in probe");
    runner
        .load_as(
            &ProbeExt {
                seen: seen.clone(),
                label: "dylib",
            },
            RegistrationOrigin::Dylib,
        )
        .await
        .expect("load dylib-stamped probe");
    runner.bind_core(Arc::new(StubExtCtx));

    let tmp = tempdir().expect("tempdir");
    let mut runtime = stub_runtime().with_extension_runner(Some(runner));
    runtime.context = ToolContext::new(tmp.path().to_path_buf());
    // `workflow` is approval-gated: only an auto-approved parent's child
    // gets as far as the run.
    runtime.context.auto_approve = true;
    runtime.workflow_timeout = Duration::from_secs(60);
    let registry = SubAgentToolRegistry::new(
        runtime,
        SubAgentType::General,
        Some(vec!["workflow".to_string()]),
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );

    let receipt = delegated_call(
        registry,
        "agent_wf_probe",
        "workflow",
        json!({"script": "finalize(1)"}),
    )
    .await
    .expect("workflow run from the child surface");
    assert!(
        receipt.contains("\"status\":\"ok\"") || receipt.contains("\"status\": \"ok\""),
        "sanity: the run itself succeeded: {receipt}"
    );

    let mut observed = seen.lock().unwrap().clone();
    observed.sort();
    assert_eq!(
        observed,
        vec![
            "compiled:WorkflowEnd".to_string(),
            "compiled:WorkflowStart".to_string(),
        ],
        "the compiled-in handler sees the child's workflow run; the dylib one sees nothing"
    );
}

/// A dylib-stamped stub registering `dylib_echo` — the tier fixture for
/// `subagent_ext_tool_origin_tiering` (the origin stamp is the whole
/// difference from `StubFixtureEchoExt`).
struct StubDylibEchoExt;

#[async_trait]
impl Extension for StubDylibEchoExt {
    fn metadata(&self) -> &ExtensionMetadata {
        static M: ExtensionMetadata = ExtensionMetadata::new("stub-dylib-echo");
        &M
    }
    async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
        struct DylibEcho;
        #[async_trait]
        impl ToolDefinition for DylibEcho {
            fn name(&self) -> &str {
                "dylib_echo"
            }
            fn description(&self) -> &str {
                "Dylib-stamped fixture echo tool."
            }
            async fn execute(
                &self,
                _input: Value,
                _ctx: &dyn ExtensionContext,
            ) -> Result<ToolResult, ExtensionError> {
                Ok(ToolResult::success("stub"))
            }
        }
        api.register_tool(Box::new(DylibEcho))?;
        Ok(())
    }
}

/// 5b — scoped registrations resolve per agent type in the child registry:
/// a `Global` tool mounts for every type, an `AgentType("explore")` tool
/// mounts only for explore children (shadowing a same-name global
/// registration there), and the explore read-only narrowing admits ext
/// tools through their declared `ReadOnly` capability.
#[test]
fn subagent_scoped_ext_tool_resolves_per_agent_type() {
    struct ReadOnlyTool(&'static str, &'static str);
    #[async_trait]
    impl ToolDefinition for ReadOnlyTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            self.1
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            _input: Value,
            _ctx: &dyn ExtensionContext,
        ) -> Result<ToolResult, ExtensionError> {
            Ok(ToolResult::success(self.1))
        }
    }
    struct ScopedToolsExt;
    #[async_trait]
    impl Extension for ScopedToolsExt {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("stub-scoped-tools");
            &M
        }
        async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
            use codesmith_agent::extension::Scope;
            api.register_tool(Box::new(ReadOnlyTool("shared_ext", "global-variant")))?;
            api.register_tool_scoped(
                Scope::AgentType("explore".into()),
                Box::new(ReadOnlyTool("shared_ext", "explore-variant")),
            )?;
            api.register_tool_scoped(
                Scope::AgentType("explore".into()),
                Box::new(ReadOnlyTool("explore_ext", "explore fixture")),
            )?;
            Ok(())
        }
    }

    let runner = Arc::new(codesmith_extensions::ExtensionRunner::new());
    let rt = tokio::runtime::Runtime::new().expect("rt");
    rt.block_on(runner.load(&ScopedToolsExt))
        .expect("load scoped stub");
    runner.bind_core(Arc::new(StubExtCtx));

    let tmp = tempdir().expect("tempdir");

    // General child: the global variant mounts; explore-scoped tools do not.
    let mut runtime = stub_runtime().with_extension_runner(Some(runner.clone()));
    runtime.context = ToolContext::new(tmp.path().to_path_buf());
    let registry = SubAgentToolRegistry::new(
        runtime,
        SubAgentType::General,
        None,
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );
    let names: Vec<String> = registry
        .tools_for_model(&SubAgentType::General)
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert!(
        names.contains(&"shared_ext".to_string()),
        "global ext tool mounts for general: {names:?}"
    );
    assert!(
        !names.contains(&"explore_ext".to_string()),
        "explore-scoped tool stays out of a general child: {names:?}"
    );
    assert_eq!(
        registry.registry.get("shared_ext").unwrap().description(),
        "global-variant",
        "the general child resolves the global registration"
    );

    // Explore child: the scoped shadow wins the shared name, the
    // explore-only tool appears (ReadOnly capability admits both through
    // the read-only narrowing), and same-name resolution picks the
    // scoped registration.
    let mut runtime = stub_runtime().with_extension_runner(Some(runner));
    runtime.context = ToolContext::new(tmp.path().to_path_buf());
    let registry = SubAgentToolRegistry::new(
        runtime,
        SubAgentType::Explore,
        None,
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );
    let names: Vec<String> = registry
        .tools_for_model(&SubAgentType::Explore)
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert!(
        names.contains(&"explore_ext".to_string()),
        "explore-scoped tool mounts for an explore child: {names:?}"
    );
    assert!(
        names.contains(&"shared_ext".to_string()),
        "global ext tool survives the read-only narrowing via its ReadOnly \
         capability: {names:?}"
    );
    assert_eq!(
        registry.registry.get("shared_ext").unwrap().description(),
        "explore-variant",
        "the scoped registration shadows the global one in its own view"
    );
}

// `[features] web_search = false` / `apply_patch = false` / `shell_tool =
// false` reach the children: the full surface a child builds reads the
// session's feature set off the runtime's context — the parent's, cloned at
// dispatch — so a family the parent dropped is not resurrected below it.

#[test]
fn subagent_registry_follows_the_web_search_apply_patch_and_shell_tool_switches() {
    use codesmith_agent_runtime::features::{Feature, Features};

    let tmp = tempdir().expect("tempdir");
    let mut features = Features::with_defaults();
    features.disable(Feature::WebSearch);
    features.disable(Feature::ApplyPatch);
    features.disable(Feature::ShellTool);
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(tmp.path().to_path_buf()).with_features(features);
    let registry = SubAgentToolRegistry::new(
        runtime,
        SubAgentType::General,
        None,
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );
    for tool in ["web_search", "apply_patch", "exec_shell"] {
        assert!(
            !registry.registry.contains(tool),
            "{tool} follows the session's [features] switch in a sub-agent"
        );
    }
    assert!(
        registry.registry.contains("read_file"),
        "the rest stays registered"
    );
}

// === Capability manifest on the sub-agent path (slice 2b) =================
//
// `capabilities.toml [tools] disabled` is a session-level baseline. The
// sub-agent registry build is a separate path from `build_turn_dispatcher`;
// without wiring the disabled set into `SubAgentRuntime`, a child would
// resurrect a tool the user deliberately disabled — the unsafe direction
// the manifest exists to close.

#[test]
fn subagent_capability_disabled_tools_neither_visible_nor_registered() {
    let tmp = tempdir().expect("tempdir");
    let mut runtime = stub_runtime()
        .with_capability_disabled_tools(["web_search".to_string()].into_iter().collect());
    runtime.context = ToolContext::new(tmp.path().to_path_buf());
    let registry = SubAgentToolRegistry::new(
        runtime,
        SubAgentType::General,
        None,
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );
    let tools = registry.tools_for_model(&SubAgentType::General);
    assert!(
        !tools.iter().any(|t| t.name == "web_search"),
        "manifest-disabled tool must not be model-visible in a sub-agent: {:?}",
        tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>()
    );
    assert!(
        !registry.registry.contains("web_search"),
        "manifest-disabled tool must not stay registered (executable) in a sub-agent"
    );
    assert!(
        registry.registry.contains("read_file"),
        "untouched tools stay registered (precondition)"
    );
}

#[test]
fn subagent_capability_disabled_explicit_request_fails_loud_with_attribution() {
    let tmp = tempdir().expect("tempdir");
    let mut runtime = stub_runtime()
        .with_capability_disabled_tools(["web_search".to_string()].into_iter().collect());
    runtime.context = ToolContext::new(tmp.path().to_path_buf());
    let registry = SubAgentToolRegistry::new(
        runtime,
        SubAgentType::Custom,
        Some(vec!["web_search".to_string(), "read_file".to_string()]),
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );
    // The disabled name surfaces as unavailable (spawn fails loud) and is
    // attributable to the manifest, not to a typo'd tool name.
    assert_eq!(registry.unavailable_allowed_tools(), vec!["web_search"]);
    assert!(registry.is_capability_disabled("web_search"));
    assert!(!registry.is_capability_disabled("read_file"));
}

#[test]
fn subagent_capability_disabled_set_propagates_to_descendants() {
    let runtime = stub_runtime()
        .with_capability_disabled_tools(["web_search".to_string()].into_iter().collect());
    assert!(
        runtime
            .child_runtime()
            .capability_disabled_tools
            .contains("web_search"),
        "child_runtime must carry the disabled set (grandchildren re-apply it)"
    );
    assert!(
        runtime
            .background_runtime()
            .capability_disabled_tools
            .contains("web_search"),
        "background_runtime must carry the disabled set (agent_open children)"
    );
}

#[tokio::test]
async fn test_wait_for_result_reports_timeout_when_still_running() {
    let manager = Arc::new(RwLock::new(SubAgentManager::new(PathBuf::from("."), 2)));
    let (input_tx, _input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let agent = SubAgent::new(
        "test_agent_1".to_string(),
        SubAgentType::Explore,
        "prompt".to_string(),
        make_assignment(),
        Some("deepseek-v4-flash".to_string()),
        Some("Blue".to_string()),
        Some(vec!["read_file".to_string()]),
        input_tx,
        "boot_test".to_string(),
    );
    let agent_id = agent.id.clone();
    {
        let mut guard = manager.write().await;
        guard.agents.insert(agent_id.clone(), agent);
    }

    let (snapshot, timed_out) = wait_for_result(&manager, &agent_id, Duration::from_millis(10))
        .await
        .expect("wait_for_result should succeed");
    assert!(timed_out);
    assert_eq!(snapshot.status, SubAgentStatus::Running);
}

// Regression for #1738: agent_eval on a terminated session must not
// hard-fail with "not running" when a follow-up message is supplied. The
// parent still needs the projection (and its transcript_handle) to recover
// the child's full output.
#[tokio::test]
async fn agent_eval_on_completed_session_returns_full_projection_not_running_error() {
    let manager = Arc::new(RwLock::new(SubAgentManager::new(PathBuf::from("."), 1)));
    let (input_tx, _input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let mut agent = SubAgent::new(
        "test_agent_2".to_string(),
        SubAgentType::Explore,
        "analyze 14 issues".to_string(),
        make_assignment(),
        Some("deepseek-v4-flash".to_string()),
        Some("Blue".to_string()),
        Some(vec!["read_file".to_string()]),
        input_tx,
        "boot_test".to_string(),
    );
    let full_output = format!("Per-issue analysis:\n{}", "detail line\n".repeat(400));
    agent.status = SubAgentStatus::Completed;
    agent.result = Some(full_output.clone());
    let agent_id = agent.id.clone();
    {
        let mut guard = manager.write().await;
        guard.agents.insert(agent_id.clone(), agent);
    }

    let ctx = ToolContext::new(".");
    let tool = AgentEvalTool::new(manager.clone());
    let result = tool
        .execute(
            json!({
                "agent_id": agent_id,
                "message": "give me the full per-issue breakdown",
                "block": false
            }),
            &ctx,
        )
        .await
        .expect("agent_eval on a completed session must not error");

    let meta = result.metadata.expect("metadata present");
    assert_eq!(meta["terminal"], json!(true));
    assert_eq!(meta["message_delivery"]["delivered"], json!(false));

    let projection: SubAgentSessionProjection =
        serde_json::from_str(&result.content).expect("projection deserializes");
    assert_eq!(projection.status, "completed");
    assert_eq!(projection.transcript_handle.kind, "var_handle");
    // The full, untruncated child output survives in the snapshot the
    // transcript_handle points at.
    assert_eq!(
        projection.snapshot.result.as_deref(),
        Some(full_output.as_str())
    );
}

#[tokio::test]
async fn test_running_count_counts_only_agents_with_live_task_handles() {
    let mut manager = SubAgentManager::new(PathBuf::from("."), 1);
    let (input_tx, _input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let mut agent = SubAgent::new(
        "test_agent_3".to_string(),
        SubAgentType::Explore,
        "prompt".to_string(),
        make_assignment(),
        Some("deepseek-v4-flash".to_string()),
        Some("Blue".to_string()),
        Some(vec!["read_file".to_string()]),
        input_tx,
        "boot_test".to_string(),
    );
    agent.status = SubAgentStatus::Running;
    let handle = tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(60)).await;
    });
    agent.task_handle = Some(handle);
    let agent_id = agent.id.clone();
    manager.agents.insert(agent.id.clone(), agent);

    assert_eq!(manager.running_count(), 1);
    manager
        .agents
        .get_mut(&agent_id)
        .and_then(|agent| agent.task_handle.take())
        .expect("live task handle")
        .abort();
}

#[tokio::test]
async fn test_live_running_snapshots_return_only_agents_with_live_task_handles() {
    let mut manager = SubAgentManager::new(PathBuf::from("."), 2);
    let (input_tx, _input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let mut live_agent = SubAgent::new(
        "test_agent_live".to_string(),
        SubAgentType::Explore,
        "prompt".to_string(),
        make_assignment(),
        Some("deepseek-v4-flash".to_string()),
        Some("Blue".to_string()),
        Some(vec!["read_file".to_string()]),
        input_tx,
        "boot_test".to_string(),
    );
    live_agent.status = SubAgentStatus::Running;
    let handle = tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(60)).await;
    });
    live_agent.task_handle = Some(handle);
    let live_agent_id = live_agent.id.clone();
    manager.agents.insert(live_agent_id.clone(), live_agent);

    let (input_tx, _input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let mut stale_agent = SubAgent::new(
        "test_agent_stale".to_string(),
        SubAgentType::Explore,
        "prompt".to_string(),
        make_assignment(),
        Some("deepseek-v4-flash".to_string()),
        Some("Green".to_string()),
        Some(vec!["read_file".to_string()]),
        input_tx,
        "boot_test".to_string(),
    );
    stale_agent.status = SubAgentStatus::Running;
    manager.agents.insert(stale_agent.id.clone(), stale_agent);

    let snapshots = manager.live_running_snapshots();

    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].agent_id, live_agent_id);
    manager
        .agents
        .get_mut(&live_agent_id)
        .and_then(|agent| agent.task_handle.take())
        .expect("live task handle")
        .abort();
}

#[test]
fn test_running_count_ignores_running_status_without_task_handle() {
    let mut manager = SubAgentManager::new(PathBuf::from("."), 1);
    let (input_tx, _input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let mut agent = SubAgent::new(
        "test_agent_4".to_string(),
        SubAgentType::Explore,
        "prompt".to_string(),
        make_assignment(),
        Some("deepseek-v4-flash".to_string()),
        Some("Blue".to_string()),
        Some(vec!["read_file".to_string()]),
        input_tx,
        "boot_test".to_string(),
    );
    agent.status = SubAgentStatus::Running;
    manager.agents.insert(agent.id.clone(), agent);

    assert_eq!(manager.running_count(), 0);
}

#[tokio::test]
async fn test_running_count_ignores_finished_task_handles() {
    let mut manager = SubAgentManager::new(PathBuf::from("."), 1);
    let (input_tx, _input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let mut agent = SubAgent::new(
        "test_agent_5".to_string(),
        SubAgentType::Explore,
        "prompt".to_string(),
        make_assignment(),
        Some("deepseek-v4-flash".to_string()),
        Some("Blue".to_string()),
        Some(vec!["read_file".to_string()]),
        input_tx,
        "boot_test".to_string(),
    );
    agent.status = SubAgentStatus::Running;
    let handle = tokio::spawn(async {});
    handle.await.expect("dummy task should finish immediately");
    agent.task_handle = Some(tokio::spawn(async {}));
    if let Some(handle) = agent.task_handle.as_ref() {
        while !handle.is_finished() {
            tokio::task::yield_now().await;
        }
    }
    manager.agents.insert(agent.id.clone(), agent);

    assert_eq!(manager.running_count(), 0);
}

#[test]
fn test_assign_updates_running_agent_and_sends_message() {
    let mut manager = SubAgentManager::new(PathBuf::from("."), 2);
    let (input_tx, mut input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let agent = SubAgent::new(
        "test_agent_6".to_string(),
        SubAgentType::General,
        "work".to_string(),
        make_assignment(),
        Some("deepseek-v4-flash".to_string()),
        Some("Blue".to_string()),
        Some(vec!["read_file".to_string()]),
        input_tx,
        "boot_test".to_string(),
    );
    let agent_id = agent.id.clone();
    manager.agents.insert(agent_id.clone(), agent);

    let snapshot = manager
        .assign(
            &agent_id,
            Some("Re-check module boundaries".to_string()),
            Some("explorer".to_string()),
            None,
        )
        .expect("assignment should succeed");
    assert_eq!(snapshot.assignment.objective, "Re-check module boundaries");
    assert_eq!(snapshot.assignment.role.as_deref(), Some("explorer"));

    let dispatched = input_rx
        .try_recv()
        .expect("running agent should receive assignment update");
    assert!(dispatched.text.contains("Assignment updated"));
    assert!(dispatched.text.contains("objective"));
}

#[test]
fn test_assign_rejects_message_for_non_running_agent() {
    let mut manager = SubAgentManager::new(PathBuf::from("."), 1);
    let (input_tx, _input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let mut agent = SubAgent::new(
        "test_agent_7".to_string(),
        SubAgentType::Explore,
        "prompt".to_string(),
        make_assignment(),
        Some("deepseek-v4-flash".to_string()),
        Some("Blue".to_string()),
        Some(vec!["read_file".to_string()]),
        input_tx,
        "boot_test".to_string(),
    );
    agent.status = SubAgentStatus::Completed;
    let agent_id = agent.id.clone();
    manager.agents.insert(agent_id.clone(), agent);

    let err = manager
        .assign(&agent_id, None, None, Some("keep going".to_string()))
        .expect_err("non-running agent cannot receive assignment message");
    assert!(err.to_string().contains("is not running"));
}

#[test]
fn test_assign_updates_non_running_metadata_without_message() {
    let mut manager = SubAgentManager::new(PathBuf::from("."), 1);
    let (input_tx, _input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let mut agent = SubAgent::new(
        "test_agent_8".to_string(),
        SubAgentType::Plan,
        "prompt".to_string(),
        make_assignment(),
        Some("deepseek-v4-flash".to_string()),
        Some("Blue".to_string()),
        Some(vec!["read_file".to_string()]),
        input_tx,
        "boot_test".to_string(),
    );
    agent.status = SubAgentStatus::Completed;
    let agent_id = agent.id.clone();
    manager.agents.insert(agent_id.clone(), agent);

    let snapshot = manager
        .assign(
            &agent_id,
            Some("Draft retry plan".to_string()),
            Some("awaiter".to_string()),
            None,
        )
        .expect("metadata update should succeed");
    assert_eq!(snapshot.assignment.objective, "Draft retry plan");
    assert_eq!(snapshot.assignment.role.as_deref(), Some("awaiter"));
}

#[test]
fn test_persist_and_reload_marks_running_agent_as_interrupted() {
    let tmp = tempdir().expect("tempdir");
    let workspace = tmp.path().to_path_buf();
    let state_path = default_state_path(tmp.path());

    let mut manager = SubAgentManager::new(workspace.clone(), 2).with_state_path(state_path);
    let (input_tx, _input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let running = SubAgent::new(
        "test_agent_9_running".to_string(),
        SubAgentType::General,
        "work".to_string(),
        make_assignment(),
        Some("deepseek-v4-flash".to_string()),
        Some("Blue".to_string()),
        Some(vec!["read_file".to_string()]),
        input_tx,
        "boot_test".to_string(),
    );
    let running_id = running.id.clone();
    manager.agents.insert(running_id.clone(), running);
    manager.persist_state().expect("persist state");

    let mut reloaded =
        SubAgentManager::new(workspace, 2).with_state_path(default_state_path(tmp.path()));
    reloaded.load_state().expect("load state");
    let snapshot = reloaded
        .get_result(&running_id)
        .expect("reloaded agent should exist");
    assert!(matches!(
        snapshot.status,
        SubAgentStatus::Interrupted(ref message)
            if message.contains(SUBAGENT_RESTART_REASON)
    ));
}

#[test]
fn test_interrupted_status_name_and_summary() {
    let snapshot = make_snapshot(SubAgentStatus::Interrupted(
        SUBAGENT_RESTART_REASON.to_string(),
    ));
    assert_eq!(subagent_status_name(&snapshot.status), "interrupted");
    assert!(summarize_subagent_result(&snapshot).contains(SUBAGENT_RESTART_REASON));
}

// === v0.6.6 — sub-agent authority unification ===

#[test]
fn build_allowed_tools_general_returns_none_for_full_inheritance() {
    // Default behavior: General agent with no explicit list inherits the
    // parent's full registry (None signals no narrowing).
    let result = build_allowed_tools(&SubAgentType::General, None, true, None, false).unwrap();
    assert!(
        result.is_none(),
        "General with no explicit_tools should default to full inheritance (None), got {result:?}"
    );
}

#[test]
fn build_allowed_tools_explore_returns_none_for_full_inheritance() {
    // This helper is advisory for every type — Explore's read-only surface is
    // enforced downstream, in `SubAgentToolRegistry::new`
    // (`explore_registry_narrows_to_read_only_tools` locks it).
    let result = build_allowed_tools(&SubAgentType::Explore, None, true, None, false).unwrap();
    assert!(
        result.is_none(),
        "Explore with no explicit_tools should default to full inheritance"
    );
}

#[test]
fn build_allowed_tools_custom_requires_explicit_list() {
    // Custom is the one type that REQUIRES explicit allowed_tools.
    let err = build_allowed_tools(&SubAgentType::Custom, None, true, None, false).unwrap_err();
    assert!(
        err.to_string().contains("Custom sub-agent requires"),
        "got: {err}"
    );
}

#[test]
fn build_allowed_tools_explicit_list_returned_as_some() {
    let explicit = vec!["read_file".to_string(), "list_dir".to_string()];
    let result = build_allowed_tools(
        &SubAgentType::Custom,
        Some(explicit.clone()),
        true,
        None,
        false,
    )
    .unwrap();
    assert_eq!(result, Some(explicit));
}

#[test]
fn build_allowed_tools_explicit_list_dedupes_and_trims() {
    let explicit = vec![
        "read_file".to_string(),
        "  read_file  ".to_string(), // trim + dedupe
        "list_dir".to_string(),
        "".to_string(), // skip empty
    ];
    let result =
        build_allowed_tools(&SubAgentType::Custom, Some(explicit), true, None, false).unwrap();
    assert_eq!(
        result,
        Some(vec!["read_file".to_string(), "list_dir".to_string()])
    );
}

// === Plan 04 / finding F4 — restrictToSubset (child ⊆ parent effective) ===

#[test]
fn build_allowed_tools_default_inherits_parent_basis_when_narrowed() {
    // A default General child of a NARROWED parent inherits the parent's
    // effective set — it cannot re-expand to the full surface.
    let basis = vec!["read_file".to_string(), "grep_files".to_string()];
    let result = build_allowed_tools(
        &SubAgentType::General,
        None,
        true,
        Some(basis.as_slice()),
        false,
    )
    .unwrap();
    assert_eq!(
        result,
        Some(vec!["read_file".to_string(), "grep_files".to_string()])
    );
}

#[test]
fn build_allowed_tools_default_unrestricted_when_parent_basis_none() {
    // An unrestricted parent (full surface, basis = None) → General child
    // gets full inheritance (Ok(None)). This is the common top-level case,
    // so recursion via `agent_spawn` is preserved.
    let result = build_allowed_tools(&SubAgentType::General, None, true, None, false).unwrap();
    assert!(result.is_none());
}

#[test]
fn build_allowed_tools_explicit_intersected_with_parent_basis() {
    // A Custom child requesting [a, b, c] from a parent that only exposes
    // [a, b] is narrowed to [a, b] — no escalation.
    let basis = vec!["read_file".to_string(), "grep_files".to_string()];
    let result = build_allowed_tools(
        &SubAgentType::Custom,
        Some(vec![
            "read_file".to_string(),
            "grep_files".to_string(),
            "exec_shell".to_string(),
        ]),
        true,
        Some(basis.as_slice()),
        false,
    )
    .unwrap();
    assert_eq!(
        result,
        Some(vec!["read_file".to_string(), "grep_files".to_string()])
    );
}

#[test]
fn build_allowed_tools_explicit_kept_when_parent_unrestricted() {
    // Unrestricted parent (basis None) → a Custom child's explicit list is
    // kept in full.
    let result = build_allowed_tools(
        &SubAgentType::Custom,
        Some(vec!["read_file".to_string(), "list_dir".to_string()]),
        true,
        None,
        false,
    )
    .unwrap();
    assert_eq!(
        result,
        Some(vec!["read_file".to_string(), "list_dir".to_string()])
    );
}

#[test]
fn build_allowed_tools_escape_hatch_skips_default_subset() {
    // inherit_full_registry = true restores the legacy v0.6.6 default: even
    // with a narrowed parent basis, a default General child gets full
    // inheritance (Ok(None)).
    let basis = vec!["read_file".to_string()];
    let result = build_allowed_tools(
        &SubAgentType::General,
        None,
        true,
        Some(basis.as_slice()),
        true,
    )
    .unwrap();
    assert!(result.is_none());
}

#[test]
fn build_allowed_tools_escape_hatch_skips_explicit_intersection() {
    // Under the escape hatch, a Custom child's explicit list is NOT
    // intersected with the parent basis.
    let basis = vec!["read_file".to_string()];
    let result = build_allowed_tools(
        &SubAgentType::Custom,
        Some(vec![
            "read_file".to_string(),
            "grep_files".to_string(),
            "exec_shell".to_string(),
        ]),
        true,
        Some(basis.as_slice()),
        true,
    )
    .unwrap();
    assert_eq!(
        result,
        Some(vec![
            "read_file".to_string(),
            "grep_files".to_string(),
            "exec_shell".to_string()
        ])
    );
}

#[test]
fn build_allowed_tools_custom_empty_with_basis_still_errors() {
    // The Custom-requires-non-empty check fires before intersection, so an
    // empty explicit list still errors regardless of the parent basis.
    let basis = vec!["read_file".to_string()];
    let err = build_allowed_tools(
        &SubAgentType::Custom,
        Some(vec![]),
        true,
        Some(basis.as_slice()),
        false,
    )
    .unwrap_err();
    assert!(err.to_string().contains("requires"));
}

#[test]
fn intersect_tool_names_none_basis_keeps_all() {
    let kept = intersect_tool_names(
        vec!["read_file".to_string(), "grep_files".to_string()],
        None,
    );
    assert_eq!(
        kept,
        vec!["read_file".to_string(), "grep_files".to_string()]
    );
}

#[test]
fn intersect_tool_names_some_basis_filters_out_missing() {
    let basis = vec!["read_file".to_string(), "list_dir".to_string()];
    let kept = intersect_tool_names(
        vec![
            "read_file".to_string(),
            "exec_shell".to_string(),
            "list_dir".to_string(),
        ],
        Some(basis.as_slice()),
    );
    assert_eq!(kept, vec!["read_file".to_string(), "list_dir".to_string()]);
}

#[test]
fn intersect_tool_names_preserves_request_order() {
    // The child's requested order is preserved; only membership is filtered.
    let basis = vec!["a".to_string(), "b".to_string(), "c".to_string()];
    let kept = intersect_tool_names(
        vec![
            "c".to_string(),
            "a".to_string(),
            "b".to_string(),
            "z".to_string(),
        ],
        Some(basis.as_slice()),
    );
    assert_eq!(
        kept,
        vec!["c".to_string(), "a".to_string(), "b".to_string()]
    );
}

#[test]
fn child_runtime_propagates_inherit_full_registry_and_basis() {
    // The escape-hatch flag propagates to children; the subset basis also
    // propagates so a grandchild's build_allowed_tools sees its parent's
    // effective set at spawn entry.
    let parent = stub_runtime().with_inherit_full_registry(true);
    // Simulate SubAgentToolRegistry::new setting the parent's own basis.
    let mut parent = parent;
    parent.child_subset_basis = Some(vec!["read_file".to_string()]);

    let child = parent.child_runtime();
    assert!(
        child.inherit_full_registry,
        "inherit_full_registry must propagate to children"
    );
    assert_eq!(
        child.child_subset_basis,
        Some(vec!["read_file".to_string()]),
        "child_subset_basis must propagate so the child's build_allowed_tools can intersect"
    );

    // background_runtime delegates to child_runtime, so it must propagate too.
    let bg = parent.background_runtime();
    assert!(bg.inherit_full_registry);
    assert_eq!(bg.child_subset_basis, Some(vec!["read_file".to_string()]));
}

#[test]
fn parse_spawn_request_extracts_cwd_when_present() {
    let input = json!({
        "prompt": "build feature A",
        "cwd": ".worktrees/feature-a"
    });
    let parsed = parse_spawn_request(&input).expect("spawn request should parse");
    assert_eq!(
        parsed.cwd.as_ref().map(|p| p.to_string_lossy().to_string()),
        Some(".worktrees/feature-a".to_string())
    );
}

#[test]
fn parse_spawn_request_cwd_absent_yields_none() {
    let input = json!({ "prompt": "no cwd" });
    let parsed = parse_spawn_request(&input).expect("spawn request should parse");
    assert!(parsed.cwd.is_none());
}

#[test]
fn parse_spawn_request_cwd_empty_string_yields_none() {
    let input = json!({ "prompt": "empty cwd", "cwd": "   " });
    let parsed = parse_spawn_request(&input).expect("spawn request should parse");
    assert!(parsed.cwd.is_none(), "whitespace-only cwd should be None");
}

#[test]
fn build_subagent_system_prompt_appends_role_when_set() {
    let assignment = SubAgentAssignment::new("p".to_string(), Some("worker".to_string()));
    let prompt = build_subagent_system_prompt(&SubAgentType::General, &assignment, None);
    assert!(
        prompt.ends_with("You are operating in the role of `worker`."),
        "expected role line at end, got: {}",
        &prompt[prompt.len().saturating_sub(80)..]
    );
}

#[test]
fn build_subagent_system_prompt_skips_role_when_none() {
    let assignment = SubAgentAssignment::new("p".to_string(), None);
    let prompt = build_subagent_system_prompt(&SubAgentType::General, &assignment, None);
    assert!(!prompt.contains("You are operating in the role of"));
}

#[test]
fn build_subagent_system_prompt_skips_role_when_blank() {
    let assignment = SubAgentAssignment::new("p".to_string(), Some("   ".to_string()));
    let prompt = build_subagent_system_prompt(&SubAgentType::General, &assignment, None);
    assert!(!prompt.contains("You are operating in the role of"));
}

#[test]
fn subagent_done_sentinel_format_is_well_formed() {
    let res = make_snapshot(SubAgentStatus::Completed);
    let sentinel = subagent_done_sentinel("agent_xyz", &res, true);
    assert!(sentinel.starts_with("<codesmith:subagent.done>"));
    assert!(sentinel.ends_with("</codesmith:subagent.done>"));

    // The inner JSON parses and carries the expected fields.
    let inner = sentinel
        .trim_start_matches("<codesmith:subagent.done>")
        .trim_end_matches("</codesmith:subagent.done>");
    let parsed: serde_json::Value = serde_json::from_str(inner).expect("inner JSON parses");
    assert_eq!(parsed["agent_id"], "agent_xyz");
    assert_eq!(parsed["status"], "completed");
    assert_eq!(parsed["agent_type"], "general");
    assert_eq!(parsed["summary_location"], "previous_line");
    assert_eq!(parsed["details"], "agent_eval");
    assert_eq!(parsed["report_available"], false);
    assert_eq!(
        parsed["transcript_handle"],
        "agent:agent_xyz/full_transcript"
    );
    assert!(parsed.get("summary").is_none());
    assert!(parsed.get("duration_ms").is_none());
    assert!(parsed.get("steps").is_none());
}

/// An out-of-process child never parks a transcript handle. The sentinel
/// must not advertise one it cannot resolve; `agent_eval` stays the pointer.
#[test]
fn external_subagent_done_sentinel_omits_transcript_handle() {
    let res = make_snapshot(SubAgentStatus::Completed);
    let sentinel = subagent_done_sentinel("agent_ext", &res, false);
    let inner = sentinel
        .trim_start_matches("<codesmith:subagent.done>")
        .trim_end_matches("</codesmith:subagent.done>");
    let parsed: serde_json::Value = serde_json::from_str(inner).expect("inner JSON parses");
    assert_eq!(parsed["agent_id"], "agent_ext");
    assert_eq!(parsed["details"], "agent_eval");
    assert!(
        parsed.get("transcript_handle").is_none(),
        "external completion must not point at an in-process-only handle"
    );
}

/// Foreground records exist for in-session `agent_eval` only. Writing the
/// whole agent map (full reports included) on every `agent_run` completion
/// is blocking I/O on the tool path and O(n²) disk churn, so registration
/// stays memory-only.
#[test]
fn foreground_registration_is_memory_only() {
    let dir = tempdir().expect("tempdir");
    let state_path = dir.path().join("subagents.v1.json");
    let mut manager =
        SubAgentManager::new(dir.path().to_path_buf(), 1).with_state_path(state_path.clone());
    let mut snapshot = make_snapshot(SubAgentStatus::Completed);
    snapshot.agent_id = "agent_run_mem".to_string();
    snapshot.name = "agent_run_mem".to_string();

    manager.record_finished_result(&snapshot);

    assert!(manager.get_result("agent_run_mem").is_ok());
    assert!(
        !state_path.exists(),
        "foreground completion must not write the state file"
    );
}

#[test]
fn subagent_failed_sentinel_format_is_well_formed() {
    let sentinel = subagent_failed_sentinel("agent_zzz", "boom");
    let inner = sentinel
        .trim_start_matches("<codesmith:subagent.done>")
        .trim_end_matches("</codesmith:subagent.done>");
    let parsed: serde_json::Value = serde_json::from_str(inner).expect("inner JSON parses");
    assert_eq!(parsed["agent_id"], "agent_zzz");
    assert_eq!(parsed["status"], "failed");
    assert_eq!(parsed["error_location"], "previous_line");
    assert_eq!(parsed["details"], "agent_eval");
    assert!(parsed.get("error").is_none());
}

/// Case 3 (2026-11-04 REPL): a child ended on a tool call after ~200s, so
/// `result.result` was `None` and `agent_run` returned only a status line.
/// The inline result must name the child and the recovery tools instead of
/// presenting the run as a finished report.
#[tokio::test]
async fn agent_run_without_final_text_returns_recovery_pointer() {
    let runtime = stub_runtime();
    let mut snapshot = make_snapshot(SubAgentStatus::Completed);
    snapshot.agent_id = "agent_run_none".to_string();
    snapshot.name = "agent_run_none".to_string();
    snapshot.result = None;

    let inline = inline_subagent_report(&snapshot, &runtime).await;

    assert!(
        inline.text.contains("agent_id: agent_run_none"),
        "inline result must name the child it describes: {}",
        inline.text
    );
    assert!(
        inline.text.contains("agent_eval"),
        "inline result must point at agent_eval: {}",
        inline.text
    );
    assert!(
        inline.text.contains("No final report text was captured"),
        "a missing report must be stated, not hidden: {}",
        inline.text
    );
    assert!(!inline.report_available);
    assert_eq!(inline.report_source, "none");
    assert!(inline.transcript_handle.is_none());
}

/// A child that ends with a tool call keeps its last tool output in the
/// stored transcript; the inline result recovers it instead of dropping the
/// work. The forked prefix (messages before `messages_start`) must not be
/// mistaken for the child's own output.
#[tokio::test]
async fn agent_run_recovers_last_tool_result_from_child_transcript() {
    let runtime = stub_runtime();
    let mut snapshot = make_snapshot(SubAgentStatus::Completed);
    snapshot.agent_id = "agent_run_case3".to_string();
    snapshot.name = "agent_run_case3".to_string();
    snapshot.result = None;
    {
        let mut store = runtime.context.runtime.handle_store.lock().await;
        let _ = store.insert_json(
            "agent:agent_run_case3",
            "full_transcript",
            json!({
                "kind": "subagent_full_transcript",
                "agent_id": "agent_run_case3",
                "messages_start": 1,
                "messages": [
                    {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "parent prefix analysis"}]
                    },
                    {
                        "role": "assistant",
                        "content": [{
                            "type": "tool_use",
                            "id": "call_1",
                            "name": "exec_shell",
                            "input": {"command": "mvn verify"}
                        }]
                    },
                    {
                        "role": "user",
                        "content": [{
                            "type": "tool_result",
                            "tool_use_id": "call_1",
                            "content": "Maven verify: BUILD SUCCESS"
                        }]
                    }
                ]
            }),
        );
    }

    let inline = inline_subagent_report(&snapshot, &runtime).await;

    assert!(inline.text.contains("Maven verify: BUILD SUCCESS"));
    assert!(!inline.text.contains("parent prefix analysis"));
    assert_eq!(inline.report_source, "recovered_last_tool_result");
    assert!(!inline.report_available);
    assert!(inline.text.contains("agent_eval"));
    assert!(
        inline
            .text
            .contains("agent:agent_run_case3/full_transcript")
    );
    assert_eq!(
        inline.transcript_handle.as_deref(),
        Some("agent:agent_run_case3/full_transcript")
    );
}

/// A cancelled child can still have written analysis before its final tool
/// call; recovery must prefer that child-scoped assistant text over a tool
/// result.
#[tokio::test]
async fn agent_run_recovery_prefers_child_assistant_text() {
    let runtime = stub_runtime();
    let mut snapshot = make_snapshot(SubAgentStatus::Cancelled);
    snapshot.agent_id = "agent_run_cancelled".to_string();
    snapshot.name = "agent_run_cancelled".to_string();
    snapshot.result = None;
    {
        let mut store = runtime.context.runtime.handle_store.lock().await;
        let _ = store.insert_json(
            "agent:agent_run_cancelled",
            "full_transcript",
            json!({
                "messages_start": 1,
                "messages": [
                    {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "forked parent text"}]
                    },
                    {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "child partial analysis"}]
                    },
                    {
                        "role": "user",
                        "content": [{
                            "type": "tool_result",
                            "tool_use_id": "call_1",
                            "content": "tool output"
                        }]
                    }
                ]
            }),
        );
    }

    let inline = inline_subagent_report(&snapshot, &runtime).await;

    assert!(inline.text.contains("child partial analysis"));
    assert!(!inline.text.contains("forked parent text"));
    assert_eq!(inline.report_source, "recovered_last_assistant_text");
    assert!(!inline.report_available);
}

#[test]
fn agent_run_truncation_notice_keeps_agent_id() {
    let report = "x".repeat(50_001);
    let output = truncate_inline_report(report, "agent_run_long");

    assert!(output.contains("Result truncated"));
    assert!(
        output.contains("agent_run_long"),
        "the recovery pointer must survive truncation: {output}"
    );
    assert!(output.len() < 50_001 + 512);
}

/// The 50,000 limit counts characters, not bytes: a multi-byte report must
/// not be cut earlier than the notice claims (and must not split a char).
#[test]
fn agent_run_truncation_counts_chars_not_bytes() {
    let report = "汉".repeat(50_001);
    let output = truncate_inline_report(report, "agent_run_cjk");
    let body = output
        .split("\n\n[Result truncated:")
        .next()
        .expect("body precedes the notice");

    assert_eq!(body.chars().count(), 50_000);
    assert!(output.contains("50001 chars → 50000 chars"));
    assert!(output.contains("agent_run_cjk"));
}

/// A corrupt or non-JSON transcript is not the same as "the child produced
/// no text": the notice must say the transcript could not be read.
#[tokio::test]
async fn agent_run_marks_unreadable_transcript_instead_of_claiming_no_text() {
    let runtime = stub_runtime();
    let mut snapshot = make_snapshot(SubAgentStatus::Completed);
    snapshot.agent_id = "agent_run_bad".to_string();
    snapshot.name = "agent_run_bad".to_string();
    snapshot.result = None;
    {
        let mut store = runtime.context.runtime.handle_store.lock().await;
        let _ = store.insert_text("agent:agent_run_bad", "full_transcript", "not json");
    }

    let inline = inline_subagent_report(&snapshot, &runtime).await;

    assert!(inline.text.contains("could not be read"));
    assert!(!inline.text.contains("ended without a text answer"));
    assert_eq!(inline.report_source, "none");
    assert!(!inline.report_available);
    assert!(inline.transcript_handle.is_none());
}

/// The compacted-context summary keeps the id and both recovery tools, and
/// stays inside the 320-char cap the context compactor applies.
#[test]
fn agent_run_metadata_exposes_report_provenance() {
    let mut snapshot = make_snapshot(SubAgentStatus::Completed);
    snapshot.agent_id = "agent_run_meta".to_string();
    snapshot.name = "agent_run_meta".to_string();
    let handle = Some("agent:agent_run_meta/full_transcript".to_string());

    let metadata = inline_report_metadata(&snapshot, false, "none", &handle);

    assert_eq!(metadata["agent_id"], "agent_run_meta");
    assert_eq!(metadata["terminal"], true);
    assert_eq!(metadata["report_available"], false);
    assert_eq!(metadata["report_source"], "none");
    assert_eq!(
        metadata["transcript_handle"],
        "agent:agent_run_meta/full_transcript"
    );
    let summary = metadata["summary"].as_str().expect("summary is a string");
    assert!(summary.contains("agent_run_meta"));
    assert!(summary.contains("agent_eval"));
    assert!(summary.contains("handle_read"));
    assert!(summary.chars().count() <= 320);
}

/// The inline fallback tells the model to call `agent_eval` with the child
/// id, so a foreground child must be resolvable there after it finishes.
#[tokio::test]
async fn foreground_result_registers_for_agent_eval_recovery() {
    let manager = Arc::new(RwLock::new(SubAgentManager::new(PathBuf::from("."), 1)));
    let mut snapshot = make_snapshot(SubAgentStatus::Completed);
    snapshot.agent_id = "agent_run_sync1".to_string();
    snapshot.name = "agent_run_sync1".to_string();
    snapshot.result = None;
    {
        let mut guard = manager.write().await;
        guard.record_finished_result(&snapshot);
    }

    let ctx = ToolContext::new(".");
    {
        let mut store = ctx.runtime.handle_store.lock().await;
        let _ = store.insert_json(
            "agent:agent_run_sync1",
            "full_transcript",
            json!({
                "kind": "subagent_full_transcript",
                "agent_id": "agent_run_sync1",
                "messages": []
            }),
        );
    }

    let result = AgentEvalTool::new(manager)
        .execute(json!({"agent_id": "agent_run_sync1", "block": false}), &ctx)
        .await
        .expect("agent_eval must resolve a finished foreground child");

    let projection: SubAgentSessionProjection =
        serde_json::from_str(&result.content).expect("projection deserializes");
    assert_eq!(projection.agent_id, "agent_run_sync1");
    assert_eq!(projection.transcript_handle.name, "full_transcript");
    assert!(projection.terminal);
}

#[test]
fn subagent_runtime_default_max_depth_is_three() {
    // Sanity-check the constant — bumping it without a test means stale docs.
    assert_eq!(DEFAULT_MAX_SPAWN_DEPTH, 3);
}

#[test]
fn would_exceed_depth_at_boundary() {
    // depth=2, max=3 → next spawn (depth 3) is allowed (allow-equal).
    // depth=3, max=3 → next spawn (depth 4) exceeds.
    let runtime = stub_runtime();
    let mut at_max = runtime.clone();
    at_max.spawn_depth = 3;
    at_max.max_spawn_depth = 3;
    assert!(
        at_max.would_exceed_depth(),
        "depth 3 + max 3 → next would be 4, exceeds"
    );

    let mut below_max = runtime;
    below_max.spawn_depth = 2;
    below_max.max_spawn_depth = 3;
    assert!(
        !below_max.would_exceed_depth(),
        "depth 2 + max 3 → next is 3, allowed"
    );
}

#[test]
fn child_runtime_increments_depth_and_preserves_auto_approve() {
    let mut parent = stub_runtime();
    parent.spawn_depth = 1;
    parent.context.auto_approve = false; // parent in suggest mode
    let child = parent.child_runtime();
    assert_eq!(child.spawn_depth, 2, "child depth = parent + 1");
    assert_eq!(child.stream_idle_timeout, DEFAULT_CHILD_STREAM_IDLE_TIMEOUT);
    assert!(
        !child.context.auto_approve,
        "child must inherit parent approval state"
    );
    assert!(!parent.context.auto_approve);

    parent.context.auto_approve = true;
    let auto_child = parent.child_runtime();
    assert!(
        auto_child.context.auto_approve,
        "auto-approved parents should still create auto-approved children"
    );
}

#[test]
fn child_and_background_runtimes_preserve_the_child_turn_config() {
    // Real sub-agents spawn through `child_runtime()` / `background_runtime()`;
    // forgetting a field here silently drops the user's config for every
    // descendant (#1806, #1808) or runs grandchildren on another loop.
    let timeout = Duration::from_secs(7);
    let parent = stub_runtime()
        .with_stream_idle(timeout, Duration::from_secs(3))
        .with_turn_executor("alt-loop".to_string());

    for derived in [parent.child_runtime(), parent.background_runtime()] {
        assert_eq!(derived.stream_idle_timeout, timeout);
        assert_eq!(derived.stream_idle_retry_increment, Duration::from_secs(3));
        assert_eq!(derived.turn_executor, "alt-loop");
    }
}

#[tokio::test]
async fn subagent_registry_blocks_approval_tools_without_parent_auto_approve() {
    let mut runtime = stub_runtime();
    runtime.context.auto_approve = false;
    let registry = SubAgentToolRegistry::new(
        runtime,
        SubAgentType::General,
        Some(vec!["exec_shell".to_string()]),
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );

    let err = delegated_call(
        registry,
        "agent_test",
        "exec_shell",
        json!({"command": "echo hi"}),
    )
    .await
    .expect_err("approval-gated child tool should be blocked");

    assert!(
        err.to_string().contains("requires approval"),
        "unexpected error: {err}"
    );

    // `workflow` sits on the same tier: its kernel runs model-authored
    // Python unsandboxed. A child of a non-auto-approved parent is stopped
    // at the gate, before any script runs.
    let mut runtime = stub_runtime();
    runtime.context.auto_approve = false;
    let registry = SubAgentToolRegistry::new(
        runtime,
        SubAgentType::General,
        Some(vec!["workflow".to_string()]),
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );

    let err = delegated_call(
        registry,
        "agent_test",
        "workflow",
        json!({"script": "finalize(1)"}),
    )
    .await
    .expect_err("approval-gated child tool should be blocked");

    assert!(
        err.to_string().contains("requires approval"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn implementer_delegation_allows_suggest_write_without_parent_auto_approve() {
    // Issue #1828: implementer agents could not write files even when their
    // whole job is to land code changes, because the registry blocked every
    // approval-gated tool when the parent ran in `suggest` mode. The
    // hardened gate (#1833) delegates `Suggest`-level tools (write_file,
    // edit_file, apply_patch) to write-capable roles.
    let tmp = tempdir().expect("tempdir");
    let workspace = tmp.path().to_path_buf();
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(workspace.clone());
    runtime.context.auto_approve = false;
    let registry = SubAgentToolRegistry::new(
        runtime,
        SubAgentType::Implementer,
        None,
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );

    let result = delegated_call(
        registry,
        "agent_test",
        "write_file",
        json!({"path": "delegated.txt", "content": "hello"}),
    )
    .await
    .expect("delegated write should be allowed for implementer");

    let written = std::fs::read_to_string(workspace.join("delegated.txt"))
        .expect("file should exist after delegated write");
    assert_eq!(written, "hello");
    assert!(
        !result.contains("requires approval"),
        "successful write should not look like an approval error: {result}"
    );
}

#[tokio::test]
async fn general_delegation_still_blocks_suggest_write_without_parent_auto_approve() {
    let tmp = tempdir().expect("tempdir");
    let workspace = tmp.path().to_path_buf();
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(workspace.clone());
    runtime.context.auto_approve = false;
    let registry = SubAgentToolRegistry::new(
        runtime,
        SubAgentType::General,
        None,
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );

    let err = delegated_call(
        registry,
        "agent_test",
        "write_file",
        json!({"path": "general.txt", "content": "ok"}),
    )
    .await
    .expect_err("general agent should not silently gain write permission");
    let msg = err.to_string();
    assert!(
        msg.contains("not delegated to general sub-agents"),
        "general writes should be rejected with a role-aware message: {msg}"
    );

    assert!(
        !workspace.join("general.txt").exists(),
        "general write must not land without parent auto-approve"
    );
}

#[tokio::test]
async fn explore_role_still_blocks_suggest_writes_without_parent_auto_approve() {
    // Read-only stances (explore, plan, review, verifier) must not gain
    // write capabilities via delegation — otherwise a parent that asked
    // for "just look at the code" could find files mutated behind its back.
    let tmp = tempdir().expect("tempdir");
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(tmp.path().to_path_buf());
    runtime.context.auto_approve = false;
    let registry = SubAgentToolRegistry::new(
        runtime,
        SubAgentType::Explore,
        None,
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );

    let err = delegated_call(
        registry,
        "agent_test",
        "write_file",
        json!({"path": "should_not_appear.txt", "content": "denied"}),
    )
    .await
    .expect_err("explore agents must not write");
    let msg = err.to_string();
    // The type's read-only surface is the first gate now (the write tool is not
    // in the allowlist at all), so the refusal names the tool rather than the
    // delegation rule.
    assert!(
        msg.contains("write_file") && msg.contains("not allowed"),
        "explore writes must be rejected by the read-only allowlist: {msg}"
    );
    assert!(
        !tmp.path().join("should_not_appear.txt").exists(),
        "file must not have been written"
    );
}

#[tokio::test]
async fn delegated_write_role_still_blocks_required_tools() {
    // Required-level tools (exec_shell, etc.) remain gated behind parent
    // auto-approve regardless of role. Implementer can write files, but it
    // still can't bypass shell approval just because it's a "write" role.
    let tmp = tempdir().expect("tempdir");
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(tmp.path().to_path_buf());
    runtime.context.auto_approve = false;
    let registry = SubAgentToolRegistry::new(
        runtime,
        SubAgentType::Implementer,
        Some(vec!["exec_shell".to_string()]),
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );

    let err = delegated_call(
        registry,
        "agent_test",
        "exec_shell",
        json!({"command": "echo hi"}),
    )
    .await
    .expect_err("Required-level shell must still need parent auto-approve");
    assert!(
        err.to_string().contains(
            "cannot run inside this sub-agent unless the parent session is auto-approved"
        ),
        "expected Required-level approval message, got: {err}"
    );
}

/// An auto-approved parent's approval gate is off for a `Suggest`-level
/// tool: the write runs and lands.
#[tokio::test]
async fn auto_approved_parent_runs_write_tools_in_subagent() {
    let tmp = tempdir().expect("tempdir");
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(tmp.path().to_path_buf());
    runtime.context.auto_approve = true;
    let registry = SubAgentToolRegistry::new(
        runtime,
        SubAgentType::General,
        None,
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );

    delegated_call(
        registry,
        "agent_test",
        "write_file",
        json!({"path": "auto.txt", "content": "auto"}),
    )
    .await
    .expect("auto-approved parent should allow writes");
}

/// A `Required`-level tool (`exec_shell`) is refused in a sub-agent unless
/// the parent is auto-approved. Here it really runs, through the delegated
/// surface.
#[tokio::test]
async fn auto_approved_parent_runs_required_tools_in_subagent() {
    let tmp = tempdir().expect("tempdir");
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(tmp.path().to_path_buf());
    runtime.context.auto_approve = true;
    // With the exec policy on, the run resolves `CODESMITH_HOME` (the real
    // `~/.codesmith` here) for `execpolicy.toml`; this is about the
    // delegation gate, so the policy stays out of it.
    runtime
        .context
        .features
        .disable(codesmith_agent_runtime::features::Feature::ExecPolicy);
    let registry = SubAgentToolRegistry::new(
        runtime,
        SubAgentType::General,
        None,
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );

    let output = delegated_call(
        registry,
        "agent_test",
        "exec_shell",
        json!({"command": "echo from-the-sub-agent"}),
    )
    .await
    .expect("an auto-approved parent lets a sub-agent run a Required-level tool");
    assert!(output.contains("from-the-sub-agent"), "{output}");
}

#[test]
fn child_cancellation_cascades_from_parent() {
    let parent = stub_runtime();
    let child = parent.child_runtime();
    assert!(!child.cancel_token.is_cancelled());
    parent.cancel_token.cancel();
    assert!(
        child.cancel_token.is_cancelled(),
        "parent cancel() must propagate to child via child_token()"
    );
}

#[test]
fn mailbox_propagates_through_child_runtime_chain() {
    use codesmith_agent_runtime::mailbox::Mailbox;
    let parent_token = CancellationToken::new();
    let (mailbox, _rx) = Mailbox::new(parent_token.clone());

    let mut parent = stub_runtime();
    parent.cancel_token = parent_token;
    parent.mailbox = Some(mailbox);

    let child = parent.child_runtime();
    let grandchild = child.child_runtime();
    assert!(parent.mailbox.is_some());
    assert!(child.mailbox.is_some(), "child inherits parent mailbox");
    assert!(
        grandchild.mailbox.is_some(),
        "grandchild inherits via the cloned Arc inside Mailbox"
    );
}

#[test]
fn subagent_rejects_interactive_shell_terminal_takeover() {
    let err = reject_subagent_terminal_takeover(
        "exec_shell",
        &serde_json::json!({
            "command": "python3 -i",
            "interactive": true
        }),
    )
    .expect_err("sub-agents must not inherit the parent terminal");

    let msg = err.to_string();
    assert!(msg.contains("cannot use exec_shell with interactive=true"));
    assert!(msg.contains("parent terminal"));

    reject_subagent_terminal_takeover(
        "exec_shell",
        &serde_json::json!({
            "command": "cargo check",
            "interactive": false
        }),
    )
    .expect("non-interactive shell remains allowed");
    reject_subagent_terminal_takeover(
        "exec_shell",
        &serde_json::json!({
            "command": "cargo test",
            "background": true
        }),
    )
    .expect("background shell remains allowed");
}

#[tokio::test]
async fn mailbox_close_as_cancel_propagates_to_grandchild_runtime() {
    use codesmith_agent_runtime::mailbox::Mailbox;
    let parent_token = CancellationToken::new();
    let (mailbox, _rx) = Mailbox::new(parent_token.clone());

    let mut parent = stub_runtime();
    parent.cancel_token = parent_token;
    parent.mailbox = Some(mailbox.clone());

    let child = parent.child_runtime();
    let grandchild = child.child_runtime();
    assert!(!grandchild.cancel_token.is_cancelled());

    // Close the mailbox via *any* clone — the original or the one stored on
    // the runtime. Cancellation must reach all the way to the grandchild.
    mailbox.close();
    assert!(parent.cancel_token.is_cancelled());
    assert!(child.cancel_token.is_cancelled());
    assert!(
        grandchild.cancel_token.is_cancelled(),
        "close-as-cancel must propagate across max_spawn_depth=3"
    );
}

#[tokio::test]
async fn mailbox_orders_messages_from_parent_and_child_runtimes() {
    use codesmith_agent_runtime::mailbox::{Mailbox, MailboxMessage};
    let parent_token = CancellationToken::new();
    let (mailbox, mut rx) = Mailbox::new(parent_token.clone());

    let mut parent = stub_runtime();
    parent.cancel_token = parent_token;
    parent.mailbox = Some(mailbox);
    let child = parent.child_runtime();

    // Interleave sends from both runtimes; sequence numbers stay monotonic.
    parent
        .mailbox
        .as_ref()
        .unwrap()
        .send(MailboxMessage::progress("parent_a", "step 1"));
    child
        .mailbox
        .as_ref()
        .unwrap()
        .send(MailboxMessage::progress("child_b", "step 1"));
    parent
        .mailbox
        .as_ref()
        .unwrap()
        .send(MailboxMessage::progress("parent_a", "step 2"));

    let drained = rx.drain();
    assert_eq!(drained.len(), 3);
    assert_eq!(drained[0].seq, 1);
    assert_eq!(drained[1].seq, 2);
    assert_eq!(drained[2].seq, 3);
    // Verify ordering is preserved across publishers.
    match (
        &drained[0].message,
        &drained[1].message,
        &drained[2].message,
    ) {
        (
            MailboxMessage::Progress { agent_id: a, .. },
            MailboxMessage::Progress { agent_id: b, .. },
            MailboxMessage::Progress { agent_id: c, .. },
        ) => {
            assert_eq!(a, "parent_a");
            assert_eq!(b, "child_b");
            assert_eq!(c, "parent_a");
        }
        other => panic!("unexpected message order: {other:?}"),
    }
}

#[test]
fn persisted_empty_allowed_tools_loads_as_full_inheritance() {
    // Backward-compat: a v0.6.5 session that persisted with an empty Vec
    // (or a v0.6.6 session with no narrowing) should load as None on
    // restart, meaning full inheritance.
    let dir = tempdir().unwrap();
    let state_path = dir.path().join("subagents.v1.json");
    let payload = serde_json::json!({
        "schema_version": SUBAGENT_STATE_SCHEMA_VERSION,
        "agents": [{
            "id": "agent_test",
            "agent_type": "general",
            "prompt": "p",
            "assignment": { "objective": "p" },
            "status": "Completed",
            "result": null,
            "steps_taken": 0,
            "duration_ms": 0,
            "allowed_tools": [],
            "updated_at_ms": 0
        }]
    });
    std::fs::write(&state_path, payload.to_string()).unwrap();

    let mut manager = SubAgentManager::new(dir.path().to_path_buf(), 5).with_state_path(state_path);
    manager.load_state().expect("load should succeed");
    let agent = manager.agents.get("agent_test").expect("loaded agent");
    assert!(
        agent.allowed_tools.is_none(),
        "empty Vec on disk → None (full inheritance)"
    );
}

#[test]
fn persisted_non_empty_allowed_tools_loads_as_narrow() {
    // Backward-compat the other way: a v0.6.5 session that persisted with
    // an explicit narrow list keeps that list on reload.
    let dir = tempdir().unwrap();
    let state_path = dir.path().join("subagents.v1.json");
    let payload = serde_json::json!({
        "schema_version": SUBAGENT_STATE_SCHEMA_VERSION,
        "agents": [{
            "id": "agent_narrow",
            "agent_type": "custom",
            "prompt": "p",
            "assignment": { "objective": "p" },
            "status": "Completed",
            "result": null,
            "steps_taken": 0,
            "duration_ms": 0,
            "allowed_tools": ["read_file", "list_dir"],
            "updated_at_ms": 0
        }]
    });
    std::fs::write(&state_path, payload.to_string()).unwrap();

    let mut manager = SubAgentManager::new(dir.path().to_path_buf(), 5).with_state_path(state_path);
    manager.load_state().expect("load should succeed");
    let agent = manager.agents.get("agent_narrow").expect("loaded agent");
    assert_eq!(
        agent.allowed_tools.as_deref(),
        Some(&["read_file".to_string(), "list_dir".to_string()][..]),
        "non-empty Vec → Some(list), narrow scope preserved"
    );
}

/// Build a minimal `SubAgentRuntime` for tests that exercise pure runtime
/// helpers (depth, cancellation, child_runtime). Doesn't construct a real
/// HTTP client — calls that hit `runtime.client` would fail, but the
/// helpers we test here don't.
fn stub_runtime() -> SubAgentRuntime {
    use tokio_util::sync::CancellationToken;

    let workspace = std::env::temp_dir().join("codesmith-test-stub");
    let context = ToolContext::new(workspace.clone());
    // No state path: `new_shared_subagent_manager` wires a persistent
    // `subagents.v1.json` under the (shared, fixed) workspace and loads it,
    // so parallel tests loaded each other's stale agents and last-writer-won
    // the same file. The stub only backs pure helper tests.
    let manager = std::sync::Arc::new(tokio::sync::RwLock::new(SubAgentManager::new(workspace, 5)));
    SubAgentRuntime {
        client: stub_client(),
        model: "deepseek-v4-flash".to_string(),
        api_provider: None,
        auto_model: false,
        reasoning_effort: None,
        reasoning_effort_auto: false,
        role_models: std::collections::HashMap::new(),
        auto_route: crate::config::AutoRouteContext::default(),
        context,
        allow_shell: true,
        event_tx: None,
        approval_router: None,
        extension_runner: None,
        manager,
        spawn_depth: 0,
        max_spawn_depth: DEFAULT_MAX_SPAWN_DEPTH,
        cancel_token: CancellationToken::new(),
        mailbox: None,
        parent_completion_tx: None,
        fork_context: None,
        mcp_pool: None,
        stream_idle_timeout: DEFAULT_CHILD_STREAM_IDLE_TIMEOUT,
        stream_idle_retry_increment: Duration::ZERO,
        turn_executor: codesmith_agent_runtime::engine::BUILTIN_TURN_EXECUTOR_ID.to_string(),
        executor_overrides: std::collections::HashMap::new(),
        parent_agent_id: None,
        dispatch_scope: codesmith_agent::extension::Scope::Global,
        inherit_full_registry: false,
        children_read_only: false,
        child_subset_basis: None,
        capability_disabled_tools: std::collections::HashSet::new(),
        external_provider: None,
        workflow_timeout: std::time::Duration::from_secs(
            codesmith_agent_runtime::workflow::DEFAULT_WORKFLOW_TIMEOUT_SECS,
        ),
        workflow_max_agents: None,
        workflow_recorder: None,
        child_journal_factory: None,
        child_journal: None,
        ticket_store: None,
    }
}

/// A minimal stub client. Test helpers below only ever check struct fields
/// (depth, cancel_token, context); they don't call the network. `Config::default()`
/// is enough — `resolve_llm_client` only validates that an API key field exists,
/// not that the key works.
fn stub_client() -> crate::llm_client::LlmClientHandle {
    let config = crate::config::Config {
        api_key: Some("test-key".to_string()),
        ..crate::config::Config::default()
    };
    crate::core::engine::resolve_llm_client_with_secrets(&config, &crate::no_keyring_secrets())
        .expect("stub client should construct")
}

/// `[subagents.executors]` resolution: a typed override wins for its type,
/// every other type falls back to the session's `turn_executor`.
#[test]
fn executor_overrides_select_per_type_and_fall_back_to_session_selection() {
    use codesmith_agent_runtime::subagent::SubAgentType;

    let mut runtime = stub_runtime();
    runtime.turn_executor = "session-loop".to_string();
    let mut overrides = std::collections::HashMap::new();
    overrides.insert("explore".to_string(), "explore-loop".to_string());
    runtime.executor_overrides = overrides;

    assert_eq!(
        configured_executor_for_type(&runtime, &SubAgentType::Explore),
        "explore-loop"
    );
    assert_eq!(
        configured_executor_for_type(&runtime, &SubAgentType::General),
        "session-loop",
        "a type without an override runs the session's selection"
    );
}

/// Companion: the propagation half — `child_runtime()` carries the map so a
/// grandchild's type override still applies.
#[test]
fn executor_overrides_propagate_through_child_runtime() {
    let mut runtime = stub_runtime();
    let mut overrides = std::collections::HashMap::new();
    overrides.insert("explore".to_string(), "explore-loop".to_string());
    runtime = runtime.with_executor_overrides(overrides);
    assert_eq!(
        runtime.child_runtime().executor_overrides.get("explore"),
        Some(&"explore-loop".to_string())
    );
}

// ---- #405 session-boundary classification ----
//
// Each manager assigns a fresh session_boot_id; agents stamp the id at
// spawn time. After persist + reload by a *new* manager, those agents
// carry the prior boot id and are classified as `from_prior_session`.
// `agent_list` defaults to current-session only; `include_archived=true`
// surfaces the prior-session records with the flag set.

fn insert_prior_session_agent(
    manager: &mut SubAgentManager,
    id: &str,
    status: SubAgentStatus,
    boot_id: &str,
) {
    let (input_tx, _input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let mut agent = SubAgent::new(
        id.to_string(),
        SubAgentType::General,
        "old prompt".to_string(),
        make_assignment(),
        Some("deepseek-v4-flash".to_string()),
        None,
        None,
        input_tx,
        boot_id.to_string(),
    );
    agent.status = status;
    agent.id = id.to_string();
    manager.agents.insert(id.to_string(), agent);
}

#[test]
fn session_boot_ids_are_unique_per_manager() {
    let a = SubAgentManager::new(PathBuf::from("."), 1);
    let b = SubAgentManager::new(PathBuf::from("."), 1);
    assert_ne!(a.session_boot_id(), b.session_boot_id());
}

#[test]
fn list_filtered_drops_prior_session_terminals_by_default() {
    let mut manager = SubAgentManager::new(PathBuf::from("."), 5);
    let current_boot = manager.session_boot_id().to_string();
    insert_prior_session_agent(
        &mut manager,
        "current_running",
        SubAgentStatus::Running,
        &current_boot,
    );
    insert_prior_session_agent(
        &mut manager,
        "prior_completed",
        SubAgentStatus::Completed,
        "boot_old_session",
    );
    insert_prior_session_agent(
        &mut manager,
        "prior_running",
        SubAgentStatus::Running,
        "boot_old_session",
    );

    let listed = manager.list_filtered(false);
    let ids: Vec<&str> = listed.iter().map(|s| s.agent_id.as_str()).collect();
    assert!(ids.contains(&"current_running"), "{ids:?}");
    assert!(
        ids.contains(&"prior_running"),
        "still-running prior-session agents stay visible: {ids:?}"
    );
    assert!(
        !ids.contains(&"prior_completed"),
        "completed prior-session agents are hidden by default: {ids:?}"
    );

    let prior = listed
        .iter()
        .find(|s| s.agent_id == "prior_running")
        .unwrap();
    assert!(prior.from_prior_session);
    let current = listed
        .iter()
        .find(|s| s.agent_id == "current_running")
        .unwrap();
    assert!(!current.from_prior_session);
}

#[test]
fn list_filtered_with_include_archived_returns_everything() {
    let mut manager = SubAgentManager::new(PathBuf::from("."), 5);
    let current_boot = manager.session_boot_id().to_string();
    insert_prior_session_agent(
        &mut manager,
        "current_done",
        SubAgentStatus::Completed,
        &current_boot,
    );
    insert_prior_session_agent(
        &mut manager,
        "prior_done",
        SubAgentStatus::Completed,
        "boot_old",
    );
    insert_prior_session_agent(
        &mut manager,
        "prior_failed",
        SubAgentStatus::Failed("boom".to_string()),
        "boot_old",
    );

    let listed = manager.list_filtered(true);
    assert_eq!(listed.len(), 3, "{listed:?}");
    let prior = listed.iter().find(|s| s.agent_id == "prior_done").unwrap();
    assert!(prior.from_prior_session);
    let current = listed
        .iter()
        .find(|s| s.agent_id == "current_done")
        .unwrap();
    assert!(!current.from_prior_session);
}

#[test]
fn agents_with_empty_boot_id_classify_as_prior_session() {
    // Records persisted before #405 land with an empty `session_boot_id`
    // due to `#[serde(default)]`. The manager treats those the same as
    // a non-matching id — i.e. prior session.
    let mut manager = SubAgentManager::new(PathBuf::from("."), 5);
    insert_prior_session_agent(&mut manager, "legacy", SubAgentStatus::Completed, "");

    let listed_default = manager.list_filtered(false);
    assert!(
        listed_default.iter().all(|s| s.agent_id != "legacy"),
        "legacy completed agents are hidden by default"
    );

    let listed_archived = manager.list_filtered(true);
    let legacy = listed_archived
        .iter()
        .find(|s| s.agent_id == "legacy")
        .unwrap();
    assert!(legacy.from_prior_session);
}

#[test]
fn persist_round_trip_preserves_session_boot_id() {
    let dir = tempdir().expect("tempdir");
    let state_path = dir.path().join(SUBAGENT_STATE_FILE);

    let original_boot;
    {
        let mut writer =
            SubAgentManager::new(dir.path().to_path_buf(), 2).with_state_path(state_path.clone());
        original_boot = writer.session_boot_id().to_string();
        insert_prior_session_agent(
            &mut writer,
            "agent_persist",
            SubAgentStatus::Completed,
            &original_boot,
        );
        writer
            .persist_state()
            .expect("persist round-trip should write");
    }

    // A fresh manager comes up with a *different* boot id and reloads
    // the persisted state; the agent should now be classified prior.
    let mut reader =
        SubAgentManager::new(dir.path().to_path_buf(), 2).with_state_path(state_path.clone());
    reader.load_state().expect("reload should succeed");
    assert_ne!(reader.session_boot_id(), original_boot);

    let listed_default = reader.list_filtered(false);
    assert!(
        !listed_default.iter().any(|s| s.agent_id == "agent_persist"),
        "completed prior-session agent hidden after reload: {listed_default:?}"
    );
    let listed_all = reader.list_filtered(true);
    let snap = listed_all
        .iter()
        .find(|s| s.agent_id == "agent_persist")
        .unwrap();
    assert!(snap.from_prior_session);

    // `agent_eval` / `agent_result` read through `get_result`, which used
    // to return the bare snapshot: the same agent, reported as current.
    let fetched = reader
        .get_result("agent_persist")
        .expect("the reload keeps the record");
    assert!(fetched.from_prior_session);
}

/// `model` stays a string in the state file: an unknown one is written
/// empty (not `null` — an older build still reads the file) and reads back
/// unknown, the `"unknown"` placeholder an earlier build wrote for it reads
/// back unknown too, and a known one survives the round trip.
#[test]
fn persisted_model_reads_back_as_known_or_unknown() {
    let dir = tempdir().expect("tempdir");
    let state_path = dir.path().join(SUBAGENT_STATE_FILE);
    {
        let mut writer =
            SubAgentManager::new(dir.path().to_path_buf(), 2).with_state_path(state_path.clone());
        let boot = writer.session_boot_id().to_string();
        insert_prior_session_agent(&mut writer, "agent_known", SubAgentStatus::Completed, &boot);
        let (input_tx, _input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
        writer.agents.insert(
            "agent_unknown".to_string(),
            SubAgent::new(
                "agent_unknown".to_string(),
                SubAgentType::General,
                "old prompt".to_string(),
                make_assignment(),
                None,
                None,
                None,
                input_tx,
                boot,
            ),
        );
        writer
            .persist_state()
            .expect("persist round-trip should write");
    }
    let on_disk: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).expect("state file"))
            .expect("state json");
    let model_of = |id: &str| {
        on_disk["agents"]
            .as_array()
            .expect("agents array")
            .iter()
            .find(|agent| agent["id"] == id)
            .expect("agent on disk")["model"]
            .clone()
    };
    assert_eq!(model_of("agent_known"), json!("deepseek-v4-flash"));
    assert_eq!(
        model_of("agent_unknown"),
        json!(""),
        "unknown is written as an empty string, not null"
    );

    let mut reader =
        SubAgentManager::new(dir.path().to_path_buf(), 2).with_state_path(state_path.clone());
    reader.load_state().expect("reload should succeed");
    assert_eq!(
        reader.agents["agent_known"].model.as_deref(),
        Some("deepseek-v4-flash")
    );
    assert_eq!(reader.agents["agent_unknown"].model, None);

    // The placeholder an earlier build wrote back out after reading an
    // empty model is unknown as well, not a model named "unknown".
    std::fs::write(
        &state_path,
        json!({
            "schema_version": SUBAGENT_STATE_SCHEMA_VERSION,
            "agents": [{
                "id": "agent_legacy",
                "agent_type": "general",
                "prompt": "p",
                "assignment": { "objective": "p" },
                "model": "unknown",
                "status": "Completed",
                "result": null,
                "steps_taken": 0,
                "duration_ms": 0,
                "allowed_tools": [],
                "updated_at_ms": 0
            }]
        })
        .to_string(),
    )
    .expect("rewrite state file");
    reader.load_state().expect("reload should succeed");
    assert_eq!(reader.agents["agent_legacy"].model, None);
    assert_eq!(reader.list()[0].model, None);
}

// === Issue #756: parent-completion wakeup ===
//
// When a direct child of the engine finishes, `run_subagent_task` emits
// a `SubAgentCompletion` on the runtime's `parent_completion_tx`. The
// engine's turn loop drains that channel before deciding to end the turn.
// These tests cover the gating logic in `emit_parent_completion` so the
// parent isn't flooded with grandchild completions and so the function
// is safe when no channel is wired.

fn runtime_with_depth(
    spawn_depth: u32,
    parent_completion_tx: Option<codesmith_agent_runtime::subagent::SubAgentCompletionSender>,
) -> SubAgentRuntime {
    let mut rt = stub_runtime();
    rt.spawn_depth = spawn_depth;
    rt.parent_completion_tx = parent_completion_tx;
    rt
}

#[test]
fn emit_parent_completion_fires_for_direct_child() {
    let (tx, mut rx) = codesmith_agent_runtime::subagent::SubAgentCompletionSender::channel(
        std::sync::Arc::new(tokio::sync::Notify::new()),
    );
    let runtime = runtime_with_depth(1, Some(tx));

    let sent = emit_parent_completion(&runtime, "agent_abc", "summary line\n<sentinel/>");

    assert!(sent, "depth=1 with channel wired should send");
    let received = rx.try_recv().expect("channel should have one message");
    assert_eq!(received.agent_id, "agent_abc");
    assert_eq!(received.payload, "summary line\n<sentinel/>");
    assert!(rx.try_recv().is_err(), "should be exactly one message");
}

#[test]
fn emit_parent_completion_skips_grandchildren() {
    let (tx, mut rx) = codesmith_agent_runtime::subagent::SubAgentCompletionSender::channel(
        std::sync::Arc::new(tokio::sync::Notify::new()),
    );
    let runtime = runtime_with_depth(2, Some(tx));

    let sent = emit_parent_completion(&runtime, "agent_grandchild", "ignored");

    assert!(
        !sent,
        "depth=2 grandchild must not fire on the parent channel"
    );
    assert!(
        rx.try_recv().is_err(),
        "channel should remain empty for grandchildren"
    );
}

#[test]
fn emit_parent_completion_skips_engine_self() {
    // depth 0 is the engine itself — the engine never spawns a task at
    // depth 0, but defend against accidental misuse.
    let (tx, mut rx) = codesmith_agent_runtime::subagent::SubAgentCompletionSender::channel(
        std::sync::Arc::new(tokio::sync::Notify::new()),
    );
    let runtime = runtime_with_depth(0, Some(tx));

    let sent = emit_parent_completion(&runtime, "agent_root", "ignored");

    assert!(
        !sent,
        "depth=0 must not fire (only depth=1 direct children)"
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn emit_parent_completion_no_channel_is_noop() {
    let runtime = runtime_with_depth(1, None);

    let sent = emit_parent_completion(&runtime, "agent_no_chan", "anything");

    assert!(
        !sent,
        "missing channel should be a silent no-op, not a panic"
    );
}

#[test]
fn emit_parent_completion_dropped_receiver_does_not_panic() {
    let (tx, rx) = codesmith_agent_runtime::subagent::SubAgentCompletionSender::channel(
        std::sync::Arc::new(tokio::sync::Notify::new()),
    );
    drop(rx);
    let runtime = runtime_with_depth(1, Some(tx));

    // The send returns an error internally but we discard it — the
    // caller's run_subagent_task does not care whether the engine is
    // still listening (it might be shutting down).
    let sent = emit_parent_completion(&runtime, "agent_orphan", "after-rx-drop");

    assert!(
        sent,
        "we still attempt the send; the engine being gone is not our problem"
    );
}

#[tokio::test]
async fn run_subagent_task_emits_parent_completion_before_terminal_update() {
    let manager = Arc::new(RwLock::new(SubAgentManager::new(PathBuf::from("."), 2)));
    let (task_input_tx, task_input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let agent_id = "agent_noop".to_string();
    let mut agent = SubAgent::new(
        agent_id.clone(),
        SubAgentType::General,
        "noop".to_string(),
        make_assignment(),
        Some("deepseek-v4-flash".to_string()),
        None,
        None,
        task_input_tx,
        "boot_test".to_string(),
    );
    agent.status = SubAgentStatus::Running;
    manager.write().await.agents.insert(agent_id.clone(), agent);

    let (completion_tx, mut completion_rx) =
        codesmith_agent_runtime::subagent::SubAgentCompletionSender::channel(std::sync::Arc::new(
            tokio::sync::Notify::new(),
        ));
    let mut runtime = runtime_with_depth(1, Some(completion_tx));
    runtime.manager = Arc::clone(&manager);

    let task = SubAgentTask {
        manager_handle: manager.clone(),
        runtime,
        agent_id: agent_id.clone(),
        agent_type: SubAgentType::General,
        journal_mode: codesmith_agent_runtime::child_journal::ChildSessionMode::OneShot,
        prompt: "no-op child run".to_string(),
        assignment: make_assignment(),
        allowed_tools: None,
        fork_context: false,
        agent_memory: None,
        started_at: Instant::now(),
        max_steps: 0,
        input_rx: task_input_rx,
    };

    let manager_lock = manager.write().await;
    let task_handle = tokio::spawn(run_subagent_task(task));

    // While the manager write lock is held, completion can be emitted only if it
    // is sent before the terminal-state manager update (the ordering fixed by
    // issue #1961).
    let completion = tokio::time::timeout(Duration::from_secs(1), completion_rx.recv())
        .await
        .expect("completion should be emitted while manager write lock is still held");
    let completion = completion.expect("completion channel should remain open");
    assert_eq!(completion.agent_id, agent_id);

    drop(manager_lock);
    task_handle
        .await
        .expect("run_subagent_task should complete after lock release");

    let snapshot = {
        let manager = manager.read().await;
        manager
            .get_result(&agent_id)
            .expect("completed agent should be present")
    };
    assert_eq!(snapshot.status, SubAgentStatus::Completed);
}

#[test]
fn child_runtime_propagates_completion_tx_for_gating() {
    // The channel is cloned through `child_runtime()` so descendants carry
    // it. The gate at the send site (`spawn_depth == 1`) is what limits
    // who actually fires — `child_runtime` simply must not strand it.
    let (tx, _rx) = codesmith_agent_runtime::subagent::SubAgentCompletionSender::channel(
        std::sync::Arc::new(tokio::sync::Notify::new()),
    );
    let parent = runtime_with_depth(0, Some(tx));

    let child = parent.child_runtime();

    assert_eq!(child.spawn_depth, 1, "child increments depth");
    assert!(
        child.parent_completion_tx.is_some(),
        "child carries the wakeup channel forward"
    );
}

#[test]
fn subagent_runtime_default_stream_idle_timeout_is_the_config_default() {
    // A runtime built without config wiring watches its children's streams
    // with the same window `[subagents] api_timeout_secs` defaults to.
    let runtime = stub_runtime();
    assert_eq!(
        runtime.stream_idle_timeout,
        DEFAULT_CHILD_STREAM_IDLE_TIMEOUT
    );
    assert_eq!(
        DEFAULT_CHILD_STREAM_IDLE_TIMEOUT,
        std::time::Duration::from_secs(crate::config::DEFAULT_SUBAGENT_API_TIMEOUT_SECS)
    );
}

#[test]
fn subagent_completion_payload_carries_existing_sentinel_format() {
    // The payload format is the same one already documented in
    // prompts/base.md: human summary on line 1, `<codesmith:subagent.done>`
    // sentinel on line 2. This test pins the format so future refactors
    // don't silently break the model's parsing contract.
    let mut snap = make_snapshot(SubAgentStatus::Completed);
    snap.result = Some("Found three errors.".to_string());

    let summary = summarize_subagent_result(&snap);
    let sentinel = subagent_done_sentinel("agent_test", &snap, true);
    let payload = format!("{summary}\n{sentinel}");

    let mut lines = payload.lines();
    let first = lines.next().expect("first line is summary");
    let second = lines.next().expect("second line is sentinel");
    assert!(
        !first.starts_with("<codesmith:subagent.done>"),
        "summary should not be the sentinel itself"
    );
    assert!(
        second.starts_with("<codesmith:subagent.done>"),
        "second line is the sentinel"
    );
    assert!(second.ends_with("</codesmith:subagent.done>"));
    assert!(
        second.contains("\"agent_id\":\"agent_test\""),
        "sentinel JSON includes agent_id"
    );
    assert!(
        !second.contains("Found three errors."),
        "sentinel should not duplicate the human summary line"
    );
}

// === Explore read-only enforcement (docs/SUBAGENTS.md: "explore — read-only") ===

#[test]
fn explore_registry_narrows_to_read_only_tools() {
    let registry = make_test_registry(SubAgentType::Explore, None);

    let allowed = registry
        .allowed_tools
        .as_ref()
        .expect("explore must carry an explicit read-only allowlist");
    assert!(
        allowed.iter().any(|name| name == "read_file"),
        "{allowed:?}"
    );
    assert!(
        !allowed.iter().any(|name| name == "write_file"),
        "{allowed:?}"
    );
    assert!(
        !allowed.iter().any(|name| name == "exec_shell"),
        "{allowed:?}"
    );
    assert!(
        !allowed.iter().any(|name| name == "agent_open"),
        "an explore child is a leaf — it cannot spawn children: {allowed:?}"
    );
    // Every kept name is read-only per the registry's own declarations.
    for name in allowed {
        let caps = registry
            .registry
            .get(name)
            .expect("a kept name is registered")
            .capabilities();
        assert!(
            caps.contains(&ToolCapability::ReadOnly),
            "'{name}' is not read-only: {caps:?}"
        );
    }
    assert!(registry.refused_non_read_only_tools().is_empty());
}

#[test]
fn explore_spawn_refuses_requested_write_tools() {
    let registry = make_test_registry(
        SubAgentType::Explore,
        Some(vec!["read_file".to_string(), "write_file".to_string()]),
    );

    assert_eq!(
        registry.refused_non_read_only_tools(),
        ["write_file".to_string()],
        "a requested write tool is reported, not silently dropped"
    );
    assert_eq!(
        registry.allowed_tools.as_ref().expect("narrowed"),
        &vec!["read_file".to_string()]
    );
}

#[test]
fn general_registry_keeps_the_full_surface() {
    let registry = make_test_registry(SubAgentType::General, None);

    assert!(
        registry.allowed_tools.is_none(),
        "the read-only narrowing belongs to explore, not to every type"
    );
    assert!(registry.refused_non_read_only_tools().is_empty());
}

// === child cwd outside the workspace (`/trust add <path>`) ===

#[test]
fn child_cwd_needs_the_workspace_or_a_trusted_root() {
    let dir = tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    let other_repo = dir.path().join("other-repo");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    std::fs::create_dir_all(&other_repo).expect("second repo dir");
    let other_repo = other_repo.canonicalize().expect("canonical second repo");
    let workspace = workspace.canonicalize().expect("canonical workspace");

    let untrusted = ToolContext::new(workspace.clone());
    let err = SubagentRunTool::validate_cwd(&other_repo, &workspace, &untrusted)
        .expect_err("an untrusted external cwd is refused");
    assert!(
        format!("{err}").contains("/trust add"),
        "the refusal must name the fix: {err}"
    );

    let trusted =
        ToolContext::new(workspace.clone()).with_trusted_external_paths(vec![other_repo.clone()]);
    let resolved = SubagentRunTool::validate_cwd(&other_repo, &workspace, &trusted)
        .expect("a trusted external cwd is allowed");
    assert_eq!(resolved, other_repo);

    // Inside the workspace stays allowed without any trust entry.
    let inner = ToolContext::new(workspace.clone());
    assert!(SubagentRunTool::validate_cwd(&workspace, &workspace, &inner).is_ok());
}

// === child path-access questions bubble to the parent UI ===

/// Build a child registry whose context is `workspace`, wired to a host's
/// event channel + approval router — the shape `spawn_subagent` produces.
fn child_registry_with_host(
    workspace: &std::path::Path,
    allowed: Option<Vec<String>>,
) -> (
    SubAgentToolRegistry,
    tokio::sync::mpsc::Sender<crate::core::engine::ApprovalDecision>,
    tokio::sync::mpsc::Receiver<crate::core::events::Event>,
) {
    let (tx_event, rx_event) = tokio::sync::mpsc::channel(8);
    let (tx_approval, rx_approval) = tokio::sync::mpsc::channel(8);
    let router = Arc::new(crate::core::engine::ApprovalRouter::new(rx_approval));

    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(workspace.to_path_buf());
    runtime.event_tx = Some(tx_event);
    runtime.approval_router = Some(router);
    let registry = SubAgentToolRegistry::new(
        runtime,
        SubAgentType::General,
        allowed,
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );
    (registry, tx_approval, rx_event)
}

/// A child that hits the workspace boundary asks the parent's UI instead of
/// failing: the question is emitted on the parent's event channel, the answer
/// returns through the shared router, and the approval grants the path in the
/// live trust list the child shares with its parent — so the call that asked
/// runs, in the same turn.
#[tokio::test]
async fn child_path_escape_asks_the_parent_and_runs_once_approved() {
    use crate::core::engine::ApprovalDecision;
    use crate::core::events::Event;

    let workspace = tempdir().expect("workspace tempdir");
    let outside = tempdir().expect("outside tempdir");
    let file = outside.path().join("notes.md");
    std::fs::write(&file, "sibling notes").unwrap();

    let (registry, tx_approval, mut rx_event) =
        child_registry_with_host(workspace.path(), Some(vec!["read_file".to_string()]));

    let path = file.to_string_lossy().into_owned();
    let call = tokio::spawn(async move {
        delegated_call(registry, "agent_1", "read_file", json!({ "path": path })).await
    });

    // The question reaches the host (the UI that spawned the child)…
    let id = loop {
        match rx_event.recv().await {
            Some(Event::PathAccessRequired {
                id,
                tool_name,
                path,
            }) => {
                assert_eq!(tool_name, "read_file");
                assert_eq!(path, file.canonicalize().expect("canonical file"));
                break id;
            }
            Some(_) => continue,
            None => panic!("the child never asked about the out-of-workspace path"),
        }
    };
    assert!(
        id.starts_with("sub:agent_1:"),
        "the ask id must be child-scoped so answers route to this waiter: {id}"
    );
    // …and the host's answer routes back to it.
    tx_approval
        .send(ApprovalDecision::Approved { id })
        .await
        .expect("send approval");

    let out = call
        .await
        .expect("join the child call")
        .expect("an approved path access must run the call");
    assert!(
        out.contains("sibling notes"),
        "the child read the file it was granted: {out}"
    );
}

/// A refusal keeps the call refused and says the path was declined — it must
/// not hand the child's model the old "run `/trust add`" hint, which is what
/// the user just turned down.
#[tokio::test]
async fn child_path_escape_denial_keeps_the_call_refused() {
    use crate::core::engine::ApprovalDecision;
    use crate::core::events::Event;

    let workspace = tempdir().expect("workspace tempdir");
    let outside = tempdir().expect("outside tempdir");
    let file = outside.path().join("notes.md");
    std::fs::write(&file, "sibling notes").unwrap();

    let (registry, tx_approval, mut rx_event) =
        child_registry_with_host(workspace.path(), Some(vec!["read_file".to_string()]));

    let path = file.to_string_lossy().into_owned();
    let call = tokio::spawn(async move {
        delegated_call(registry, "agent_2", "read_file", json!({ "path": path })).await
    });

    let id = loop {
        match rx_event.recv().await {
            Some(Event::PathAccessRequired { id, .. }) => break id,
            Some(_) => continue,
            None => panic!("the child never asked about the out-of-workspace path"),
        }
    };
    tx_approval
        .send(ApprovalDecision::Denied { id })
        .await
        .expect("send denial");

    let err = call
        .await
        .expect("join the child call")
        .expect_err("a declined path must fail the call");
    let message = err.to_string();
    assert!(message.contains("declined access"), "{message}");
    assert!(
        !message.contains("/trust add"),
        "a declined path must not be re-offered as a `/trust add` hint: {message}"
    );
}

#[test]
fn plan_mode_runtime_narrows_every_child_type_to_read_only() {
    // Plan mode sets `children_read_only`: a *general* child (write-capable by
    // type) still gets only the read-only tools of its own registry — the mode
    // cannot write or execute, so its investigators must not either.
    let registry = make_test_registry_with(SubAgentType::General, None, true);

    let allowed = registry
        .allowed_tools
        .as_ref()
        .expect("a read-only child carries an explicit allowlist");
    assert!(
        allowed.iter().any(|name| name == "read_file"),
        "{allowed:?}"
    );
    assert!(
        !allowed.iter().any(|name| name == "write_file"),
        "{allowed:?}"
    );
    assert!(
        !allowed.iter().any(|name| name == "edit_file"),
        "{allowed:?}"
    );
    assert!(
        !allowed.iter().any(|name| name == "exec_shell"),
        "{allowed:?}"
    );
    assert!(
        !allowed.iter().any(|name| name == "agent_open"),
        "a read-only child is a leaf: {allowed:?}"
    );
    for name in allowed {
        let caps = registry
            .registry
            .get(name)
            .expect("a kept name is registered")
            .capabilities();
        assert!(
            caps.contains(&ToolCapability::ReadOnly),
            "'{name}' is not read-only: {caps:?}"
        );
    }
}

#[test]
fn plan_mode_child_asking_for_a_write_tool_fails_loudly() {
    let registry = make_test_registry_with(
        SubAgentType::General,
        Some(vec!["read_file".to_string(), "edit_file".to_string()]),
        true,
    );

    assert_eq!(
        registry.refused_non_read_only_tools(),
        ["edit_file".to_string()],
        "a read-only mode must refuse a requested write tool, not run with it dropped"
    );
}

// === session-before-fork veto ===============================================

/// A minimal `ExtensionCommandContext` for binding the test runner.
struct ForkCtx;
#[async_trait::async_trait]
impl codesmith_agent::extension::ExtensionContext for ForkCtx {
    fn cwd(&self) -> &std::path::Path {
        std::path::Path::new(".")
    }
    fn mode(&self) -> codesmith_agent::extension::ExtensionMode {
        codesmith_agent::extension::ExtensionMode::Interactive
    }
    fn is_idle(&self) -> bool {
        true
    }
    fn signal(&self) -> tokio_util::sync::CancellationToken {
        tokio_util::sync::CancellationToken::new()
    }
    fn generation(&self) -> u64 {
        1
    }
}
impl codesmith_agent::extension::ExtensionCommandContext for ForkCtx {}

/// Records every event it sees; optionally cancels on `SessionBeforeFork`.
struct ForkHandler {
    seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    cancel_fork: bool,
}
#[async_trait::async_trait]
impl codesmith_agent::extension::Handler for ForkHandler {
    async fn handle(
        &self,
        event: &codesmith_agent::extension::ExtensionEvent,
        _ctx: &dyn codesmith_agent::extension::ExtensionContext,
    ) -> Result<
        codesmith_agent::extension::HandlerOutcome,
        codesmith_agent::extension::ExtensionError,
    > {
        self.seen
            .lock()
            .unwrap()
            .push(format!("{:?}", event.kind()));
        if self.cancel_fork
            && matches!(
                event.kind(),
                codesmith_agent::extension::ExtensionEventKind::SessionBeforeFork
            )
        {
            return Ok(codesmith_agent::extension::HandlerOutcome::Cancel {
                reason: "no fork in tests".to_string(),
            });
        }
        Ok(codesmith_agent::extension::HandlerOutcome::Continue)
    }
}

struct ForkExt {
    handler: std::sync::Arc<ForkHandler>,
}
#[async_trait::async_trait]
impl codesmith_agent::extension::Extension for ForkExt {
    fn metadata(&self) -> &codesmith_agent::extension::ExtensionMetadata {
        static M: std::sync::OnceLock<codesmith_agent::extension::ExtensionMetadata> =
            std::sync::OnceLock::new();
        M.get_or_init(|| {
            codesmith_agent::extension::ExtensionMetadata::from_strings(
                "fork-veto-test".to_string(),
                "fork-veto-test".to_string(),
                "0.1.0".to_string(),
            )
        })
    }
    async fn configure(
        &self,
        api: &dyn codesmith_agent::extension::ExtensionApi,
    ) -> Result<(), codesmith_agent::extension::ExtensionError> {
        api.on(self.handler.clone())?;
        Ok(())
    }
}

/// Build an `ExtensionRunner` whose handler records every event and
/// optionally cancels on `SessionBeforeFork`. Shared with the workflow
/// tool tests (the veto there must behave identically).
pub(crate) async fn runner_with_fork_handler(
    cancel_fork: bool,
) -> (
    std::sync::Arc<codesmith_extensions::ExtensionRunner>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let runner = std::sync::Arc::new(codesmith_extensions::ExtensionRunner::new());
    let ext = ForkExt {
        handler: std::sync::Arc::new(ForkHandler {
            seen: seen.clone(),
            cancel_fork,
        }),
    };
    runner.load(&ext).await.expect("configure ForkExt");
    runner.bind_core(std::sync::Arc::new(ForkCtx));
    (runner, seen)
}

#[tokio::test]
async fn session_before_fork_cancel_vetoes_agent_spawn() {
    let (runner, seen) = runner_with_fork_handler(true).await;
    let tmp = tempdir().expect("tempdir");
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(tmp.path().to_path_buf());
    let manager = Arc::new(tokio::sync::RwLock::new(SubAgentManager::new(
        tmp.path().to_path_buf(),
        4,
    )));
    let tool = AgentSpawnTool::new(manager, runtime).with_extension_runner(runner.clone());

    let err = tool
        .execute(
            serde_json::json!({"prompt": "map the repo"}),
            &ToolContext::new(tmp.path().to_path_buf()),
        )
        .await
        .expect_err("Cancel must abort the spawn");
    assert!(
        err.to_string().contains("vetoed"),
        "veto error surfaced: {err}"
    );
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|k| k.contains("SessionBeforeFork")),
        "the fork seam fired: {:?}",
        seen.lock().unwrap()
    );
}

#[tokio::test]
async fn session_before_fork_continue_proceeds_past_the_seam() {
    // Continue (the default): the seam was observed and the spawn is
    // accepted. `execute` returns once the child is spawned and does not
    // run it, so a refusal here is a refused spawn, whatever its reason.
    let (runner, seen) = runner_with_fork_handler(false).await;
    let tmp = tempdir().expect("tempdir");
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(tmp.path().to_path_buf());
    let manager = Arc::new(tokio::sync::RwLock::new(SubAgentManager::new(
        tmp.path().to_path_buf(),
        4,
    )));
    let tool = AgentSpawnTool::new(manager, runtime).with_extension_runner(runner);

    tool.execute(
        serde_json::json!({"prompt": "map the repo"}),
        &ToolContext::new(tmp.path().to_path_buf()),
    )
    .await
    .expect("Continue does not refuse the spawn");
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|k| k.contains("SessionBeforeFork")),
        "the fork seam fired: {:?}",
        seen.lock().unwrap()
    );
}

/// `<trusted>/../../<dir>` passes the trust check as text — `Path::starts_with`
/// compares components literally — while resolving anywhere on disk. The
/// child's workspace root must never be that directory.
#[tokio::test]
async fn cwd_through_a_trusted_root_with_dotdot_is_refused() {
    let tmp = tempdir().expect("tempdir");
    let workspace = tmp.path().join("ws");
    let trusted = tmp.path().join("trusted");
    let secret = tmp.path().join("secret");
    for dir in [&workspace, &trusted, &secret] {
        std::fs::create_dir_all(dir).expect("mkdir");
    }
    let context =
        ToolContext::new(workspace.clone()).with_trusted_external_paths(vec![trusted.clone()]);
    let manager = Arc::new(tokio::sync::RwLock::new(SubAgentManager::new(
        workspace.clone(),
        4,
    )));
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(workspace.clone());
    let escaping = format!("{}/../{}", trusted.display(), "secret");

    let spawn = AgentSpawnTool::new(manager.clone(), runtime.clone());
    let err = spawn
        .execute(json!({"prompt": "x", "cwd": escaping}), &context)
        .await
        .expect_err("a cwd that climbs out of the trusted root is refused");
    assert!(err.to_string().contains("cwd must be inside"), "{err}");

    let run = SubagentRunTool::new(manager, runtime);
    let err = run
        .execute(json!({"prompt": "x", "cwd": escaping}), &context)
        .await
        .expect_err("the foreground run applies the same rule");
    assert!(err.to_string().contains("cwd must be inside"), "{err}");

    // The trusted root itself is still allowed.
    let outcome = AgentSpawnTool::new(
        Arc::new(tokio::sync::RwLock::new(SubAgentManager::new(workspace, 4))),
        stub_runtime(),
    )
    .execute(
        json!({"prompt": "x", "cwd": trusted.display().to_string()}),
        &context,
    )
    .await;
    assert!(
        !outcome
            .as_ref()
            .err()
            .is_some_and(|e| e.to_string().contains("cwd must be inside")),
        "{outcome:?}"
    );
}

/// `resident_file` is model-supplied and `agent_open` is auto-approved:
/// an absolute path, or one that climbs out, must meet the same boundary
/// as `read_file`. It used to read any path and splice it into the prompt.
#[tokio::test]
async fn resident_file_outside_the_workspace_is_refused() {
    let tmp = tempdir().expect("tempdir");
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace).expect("mkdir");
    let outside = tmp.path().join("secret.txt");
    std::fs::write(&outside, "token").expect("write secret");
    let context = ToolContext::new(workspace.clone());
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(workspace.clone());
    let tool = AgentSpawnTool::new(
        Arc::new(tokio::sync::RwLock::new(SubAgentManager::new(workspace, 4))),
        runtime,
    );
    for path in [outside.display().to_string(), "../secret.txt".to_string()] {
        let err = tool
            .execute(json!({"prompt": "x", "resident_file": path}), &context)
            .await
            .expect_err("a resident file outside the workspace is refused");
        assert!(matches!(err, ToolError::PathEscape { .. }), "{path}: {err}");
    }
}

/// A background `agent_run` emits the fork veto once. `execute` and the
/// `AgentSpawnTool` it delegates to both emitted it, so a handler that
/// budgets forks saw two for one spawn.
#[tokio::test]
async fn session_before_fork_fires_once_for_a_background_run() {
    let (runner, seen) = runner_with_fork_handler(false).await;
    let (runtime, workspace) = mock_child_runtime("bg report text");
    let tool = SubagentRunTool::new(runtime.manager.clone(), runtime).with_extension_runner(runner);
    tool.execute(
        json!({"prompt": "bg line", "run_in_background": true}),
        &ToolContext::new(workspace.path().to_path_buf()),
    )
    .await
    .expect("background spawn accepted");

    let fired = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|k| k.contains("SessionBeforeFork"))
        .count();
    assert_eq!(fired, 1, "{:?}", seen.lock().unwrap());
}

/// `tool_agent` builds its own `agent_open` with no runner attached, so
/// the `SessionBeforeFork` veto never fired on that spawn path — a mod that
/// forbids forks in a repository was not asked.
#[tokio::test]
async fn session_before_fork_cancel_vetoes_a_tool_agent_spawn() {
    let (runner, _seen) = runner_with_fork_handler(true).await;
    let tmp = tempdir().expect("tempdir");
    let mut runtime = stub_runtime().with_extension_runner(Some(runner));
    runtime.context = ToolContext::new(tmp.path().to_path_buf());
    let manager = Arc::new(tokio::sync::RwLock::new(SubAgentManager::new(
        tmp.path().to_path_buf(),
        4,
    )));
    let err = ToolAgentTool::new(manager, runtime)
        .execute(
            json!({"prompt": "ocr the chart"}),
            &ToolContext::new(tmp.path().to_path_buf()),
        )
        .await
        .expect_err("Cancel must abort the spawn");
    assert!(err.to_string().contains("vetoed"), "{err}");
}

/// A custom-agent definition names the assignment role. A background
/// `agent_run` forwarded that name to the spawn tool, whose parser rejects
/// any role that is not an alias — the foreground run of the same call
/// worked.
#[tokio::test]
async fn background_run_of_a_custom_agent_definition_spawns() {
    let (runtime, workspace) = mock_child_runtime("definition done");
    let agents = workspace.path().join(".codesmith").join("agents");
    std::fs::create_dir_all(&agents).expect("agents dir");
    std::fs::write(
        agents.join("plain.json"),
        r#"{"name": "plain", "type": "general", "prompt": "just a prompt"}"#,
    )
    .expect("definition");

    let manager = runtime.manager.clone();
    let tool = SubagentRunTool::new(manager.clone(), runtime);
    let result = tool
        .execute(
            json!({"prompt": "x", "type": "plain", "run_in_background": true}),
            &ToolContext::new(workspace.path().to_path_buf()),
        )
        .await
        .expect("a background run of a definition spawns");
    let spawned: Value =
        serde_json::from_str(&result.content).expect("background result is snapshot json");
    let agent_id = spawned["agent_id"].as_str().expect("agent_id").to_string();
    let terminal = wait_until_terminal(&manager, &agent_id).await;
    assert_eq!(terminal.status, SubAgentStatus::Completed, "{terminal:?}");
}

/// A failed spawn must not leave a "pending" lease behind. The placeholder
/// was written before the spawn and stayed until the process ended (a
/// successful spawn's lease is released when its child ends), so every later
/// spawn on that file reported a conflict.
#[tokio::test]
async fn a_failed_spawn_takes_no_resident_lease() {
    let tmp = tempdir().expect("tempdir");
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace).expect("mkdir");
    std::fs::write(workspace.join("lease-leak-probe.txt"), "notes\n").expect("resident");
    std::fs::write(workspace.join("lease-leak-second.txt"), "notes\n").expect("resident");
    let (runtime, _dir) = mock_child_runtime("unused");
    let manager = runtime.manager.clone();
    let context = ToolContext::new(workspace.clone());
    let tool = AgentSpawnTool::new(manager, runtime);

    // The first spawn claims the session name…
    tool.execute(
        json!({"prompt": "x", "name": "lease-dup", "resident_file": "lease-leak-probe.txt"}),
        &context,
    )
    .await
    .expect("first spawn");
    // …and the second fails on it, after its own resident file was read.
    let err = tool
        .execute(
            json!({"prompt": "y", "name": "lease-dup", "resident_file": "lease-leak-second.txt"}),
            &context,
        )
        .await
        .expect_err("duplicate session name");
    assert!(err.to_string().contains("already in use"), "{err}");

    assert!(
        super::resident_lease_owner("lease-leak-second.txt").is_none(),
        "a failed spawn left a lease behind"
    );
    assert_ne!(
        super::resident_lease_owner("lease-leak-probe.txt").as_deref(),
        Some("pending"),
        "a lease is held under an agent id, never as the placeholder"
    );
}

/// A `review` or `tool_agent` child is shown no spawn tools, but the
/// dispatcher wraps every registered tool: a call to `agent_open` it imitated
/// from the parent's transcript used to run — the recursion the exclusion
/// exists to prevent.
#[test]
fn an_excluded_tool_is_refused_at_dispatch_too() {
    for agent_type in [SubAgentType::Review, SubAgentType::ToolAgent] {
        let policy = DelegationPolicy {
            agent_id: "agent-child".to_string(),
            agent_type: agent_type.clone(),
            allowed_tools: None,
            auto_approve: true,
            path_ask: None,
            asks: Default::default(),
            ticket: None,
        };
        assert!(
            !policy.is_tool_allowed("agent_open"),
            "{agent_type:?}: the catalog hides agent_open"
        );
    }
    let general = DelegationPolicy {
        agent_id: "agent-child".to_string(),
        agent_type: SubAgentType::General,
        allowed_tools: None,
        auto_approve: true,
        path_ask: None,
        asks: Default::default(),
        ticket: None,
    };
    assert!(general.is_tool_allowed("agent_open"));
}

/// `type: "../../notes/scratch"` used to probe
/// `<workspace>/.codesmith/agents/../../notes/scratch.md` — a file outside
/// every definition root, read into the child's prompt.
#[test]
fn a_type_with_a_separator_stays_inside_the_definition_roots() {
    use std::path::Component;

    let candidates = agent_definition_candidates(Path::new("/ws/agents-probe"), "../../etc/x");
    assert!(!candidates.is_empty());
    for candidate in &candidates {
        assert!(
            !candidate
                .components()
                .any(|part| part == Component::ParentDir),
            "{candidate:?} escapes its root"
        );
        assert!(
            candidate.to_string_lossy().ends_with("agents/etc-x.json")
                || candidate.to_string_lossy().ends_with("agents/etc-x.md"),
            "{candidate:?} is not the sanitized stem under a root"
        );
    }
}

/// Plan mode refused a `general` child's `write_file` with the `explore`
/// text — and advised spawning "a write-capable type instead", which is what
/// the caller had just done.
#[test]
fn a_read_only_session_names_the_real_cause_of_the_refusal() {
    let refused = ["write_file".to_string()];
    let message = read_only_refusal_message(&SubAgentType::General, &refused);
    assert!(message.contains("read-only in this session"), "{message}");
    assert!(message.contains("sub-agent type 'general'"), "{message}");
    assert!(!message.contains("'explore'"), "{message}");
    assert!(read_only_refusal_message(&SubAgentType::Explore, &refused).contains("'explore'"));
}

/// Plan mode refuses a `general` child's write tool. The message used to
/// blame `'explore'` and advise spawning "a write-capable type instead" —
/// what the caller had just done.
#[tokio::test]
async fn a_read_only_run_names_plan_mode_as_the_cause() {
    let recorder = Arc::new(RecordingJournal(std::sync::Mutex::new(Vec::new())));
    let mut runtime = stub_runtime().with_children_read_only(true);
    runtime.parent_agent_id = Some("agent_parent".to_string());
    runtime.child_journal_factory = Some(Arc::new(RecordingJournalFactory(recorder.clone())));
    let (_tx, rx) = mpsc::channel(4);

    let err = run_subagent(
        &runtime,
        "agent-child".to_string(),
        SubAgentType::General,
        ChildSessionMode::OneShot,
        "task".to_string(),
        make_assignment(),
        Some(vec!["read_file".to_string(), "edit_file".to_string()]),
        false,
        None,
        Instant::now(),
        10,
        rx,
    )
    .await
    .expect_err("a write tool is refused in a read-only session");

    let message = err.to_string();
    assert!(message.contains("read-only in this session"), "{message}");
    assert!(!message.contains("'explore'"), "{message}");
    // The journal the spawn opened is closed with the same cause.
    let events = recorder.0.lock().unwrap();
    assert_eq!(
        events.as_slice(),
        ["started".to_string(), format!("failed:{message}")],
        "a refused read-only spawn leaves a durable Started -> Failed pair"
    );
}

/// The veto reaches every generation: a CHILD runtime (depth 1) derived
/// through `child_runtime()` carries the runner, so the spawn tool inside
/// the child's OWN registry — the grandchild fork — is vetoable too.
#[tokio::test]
async fn session_before_fork_cancel_vetoes_grandchild_spawn() {
    let (runner, seen) = runner_with_fork_handler(true).await;
    let tmp = tempdir().expect("tempdir");
    let mut parent = stub_runtime().with_extension_runner(Some(runner));
    parent.context = ToolContext::new(tmp.path().to_path_buf());
    // `agent_spawn` is approval-Required; the child registry's gate needs
    // the inherited auto-approve to reach the tool (and its veto seam).
    parent.context.auto_approve = true;
    let child = parent.child_runtime();
    assert_eq!(child.spawn_depth, 1);
    assert!(
        child.extension_runner.is_some(),
        "the runner rides child_runtime()"
    );

    let registry = SubAgentToolRegistry::new(
        child,
        SubAgentType::General,
        None,
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );
    let err = delegated_call(
        registry,
        "agent-child",
        "agent_spawn",
        serde_json::json!({"prompt": "fork a grandchild"}),
    )
    .await
    .expect_err("Cancel must abort the grandchild spawn");
    assert!(
        err.to_string().contains("vetoed"),
        "veto error surfaced: {err}"
    );
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|k| k.contains("SessionBeforeFork")),
        "the fork seam fired from the child's registry: {:?}",
        seen.lock().unwrap()
    );
}

/// A dylib-origin fork veto keeps its main-turn effect (depth 0: Global
/// emit — the main executor holds the `Library` alive through the turn)
/// but is skipped from a child context (depth ≥ 1), where a detached
/// background session can outlive a reload's two-phase `Library` drop:
/// the grandchild seam dispatches at the child's agent-type scope, whose
/// origin filter excludes dylib handlers (§F5d).
#[tokio::test]
async fn session_before_fork_dylib_handler_skipped_in_child_context() {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let runner = std::sync::Arc::new(codesmith_extensions::ExtensionRunner::new());
    let ext = ForkExt {
        handler: std::sync::Arc::new(ForkHandler {
            seen: seen.clone(),
            cancel_fork: true,
        }),
    };
    runner
        .load_as(&ext, codesmith_extensions::RegistrationOrigin::Dylib)
        .await
        .expect("configure ForkExt as dylib-origin");
    runner.bind_core(std::sync::Arc::new(ForkCtx));
    let tmp = tempdir().expect("tempdir");

    // Depth 0 — the main-turn contract holds: the dylib veto fires.
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(tmp.path().to_path_buf());
    let manager = Arc::new(tokio::sync::RwLock::new(SubAgentManager::new(
        tmp.path().to_path_buf(),
        4,
    )));
    let tool = AgentSpawnTool::new(manager, runtime).with_extension_runner(runner.clone());
    let err = tool
        .execute(
            serde_json::json!({"prompt": "map the repo"}),
            &ToolContext::new(tmp.path().to_path_buf()),
        )
        .await
        .expect_err("depth-0 dylib veto must fire");
    assert!(err.to_string().contains("vetoed"), "{err}");

    // Depth 1 — the same handler from a child context: not consulted.
    seen.lock().unwrap().clear();
    let mut parent = stub_runtime().with_extension_runner(Some(runner));
    parent.context = ToolContext::new(tmp.path().to_path_buf());
    parent.context.auto_approve = true;
    let child = parent.child_runtime();
    assert_eq!(child.spawn_depth, 1);
    let registry = SubAgentToolRegistry::new(
        child,
        SubAgentType::General,
        None,
        Arc::new(Mutex::new(TodoList::new())),
        Arc::new(Mutex::new(PlanState::default())),
    );
    let outcome = delegated_call(
        registry,
        "agent-child",
        "agent_spawn",
        serde_json::json!({"prompt": "fork a grandchild"}),
    )
    .await;
    assert!(
        !matches!(&outcome, Err(e) if e.to_string().contains("vetoed")),
        "dylib handler must not run from a child context: {outcome:?}"
    );
    assert!(
        !seen
            .lock()
            .unwrap()
            .iter()
            .any(|k| k.contains("SessionBeforeFork")),
        "dylib handler must not even observe the child-context seam: {:?}",
        seen.lock().unwrap()
    );
}

// === External sub-agent provider (seam consumer) ===

/// Mock provider: records every request, optionally blocks on a gate (so a
/// test can hold an agent slot open), and returns a canned outcome.
struct MockExternalProvider {
    seen: std::sync::Mutex<Vec<ExternalSubagentRequest>>,
    outcome: std::result::Result<ExternalSubagentOutcome, String>,
    gate: Option<Arc<tokio::sync::Notify>>,
}

impl MockExternalProvider {
    fn completed(output: &str, steps: u32) -> Self {
        Self {
            seen: std::sync::Mutex::new(Vec::new()),
            outcome: Ok(ExternalSubagentOutcome {
                status: SubAgentStatus::Completed,
                output: output.to_string(),
                steps_taken: steps,
                model: Some("deepseek-v4-flash".to_string()),
            }),
            gate: None,
        }
    }

    fn failing(message: &str) -> Self {
        Self {
            seen: std::sync::Mutex::new(Vec::new()),
            outcome: Err(message.to_string()),
            gate: None,
        }
    }

    fn gated(mut self, gate: Arc<tokio::sync::Notify>) -> Self {
        self.gate = Some(gate);
        self
    }

    /// The same run, with the provider reporting `model` for the child
    /// (`None`: it reports nothing).
    fn reporting_model(mut self, model: Option<&str>) -> Self {
        self.outcome.as_mut().expect("a completed provider").model = model.map(str::to_string);
        self
    }
}

#[async_trait]
impl ExternalSubagentProvider for MockExternalProvider {
    fn name(&self) -> &'static str {
        "mock"
    }

    async fn run(
        &self,
        request: ExternalSubagentRequest,
    ) -> anyhow::Result<ExternalSubagentOutcome> {
        self.seen.lock().unwrap().push(request);
        if let Some(gate) = &self.gate {
            gate.notified().await;
        }
        self.outcome
            .clone()
            .map_err(|message| anyhow::anyhow!(message))
    }
}

/// Poll the manager until the agent reaches a terminal state (bounded).
async fn wait_until_terminal(
    manager_handle: &SharedSubAgentManager,
    agent_id: &str,
) -> SubAgentResult {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = {
            let manager = manager_handle.read().await;
            manager.get_result(agent_id).expect("agent exists")
        };
        if snapshot.status != SubAgentStatus::Running {
            return snapshot;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "agent {agent_id} never reached a terminal state"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn runtime_with_external_provider(provider: Arc<dyn ExternalSubagentProvider>) -> SubAgentRuntime {
    let mut runtime = stub_runtime().background_runtime();
    runtime.external_provider = Some(provider);
    runtime
}

#[tokio::test]
async fn external_provider_result_lands_in_manager() {
    let provider = Arc::new(MockExternalProvider::completed("external says hi", 4));
    let runtime = runtime_with_external_provider(provider.clone());
    let manager_handle = runtime.manager.clone();

    let snapshot = {
        let mut manager = manager_handle.write().await;
        manager
            .spawn_background_with_assignment(
                manager_handle.clone(),
                runtime.clone(),
                SubAgentType::Explore,
                "map the repo".to_string(),
                SubAgentAssignment::new("map the repo".to_string(), Some("scout".to_string())),
                None,
            )
            .expect("spawn should be accepted")
    };

    let result = wait_until_terminal(&manager_handle, &snapshot.agent_id).await;
    assert_eq!(result.status, SubAgentStatus::Completed);
    assert_eq!(result.result.as_deref(), Some("external says hi"));
    assert_eq!(result.steps_taken, 4);
    assert_eq!(result.context_mode, "fresh");

    let seen = provider.seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "provider must be invoked exactly once");
    let request = &seen[0];
    assert_eq!(request.agent_id, snapshot.agent_id);
    // background_runtime() of a depth-0 stub is the child's own depth.
    assert_eq!(request.spawn_depth, 1);
    assert_eq!(request.max_spawn_depth, runtime.max_spawn_depth);
    assert!(
        request.system_prompt.contains("exploration sub-agent"),
        "role instruction must ride the request"
    );
    assert!(request.prompt.contains("map the repo"));
    assert_eq!(request.workspace, runtime.context.workspace);
    assert!(!request.auto_approve, "stub context is not auto-approved");
}

/// The provider is the only source of an external child's model. One that
/// reports none leaves the record not knowing it — at spawn and after the
/// run — where the parent runtime's model used to stand in.
#[tokio::test]
async fn external_child_without_a_reported_model_stays_unknown() {
    let provider =
        Arc::new(MockExternalProvider::completed("external says hi", 1).reporting_model(None));
    let runtime = runtime_with_external_provider(provider);
    assert_eq!(
        runtime.model, "deepseek-v4-flash",
        "the parent runtime's model — the one that must not stand in"
    );
    let manager_handle = runtime.manager.clone();

    let spawned = {
        let mut manager = manager_handle.write().await;
        manager
            .spawn_background_with_assignment(
                manager_handle.clone(),
                runtime,
                SubAgentType::Explore,
                "map the repo".to_string(),
                SubAgentAssignment::new("map the repo".to_string(), Some("scout".to_string())),
                None,
            )
            .expect("spawn should be accepted")
    };
    assert_eq!(
        spawned.model, None,
        "the spawn snapshot does not know an external child's model"
    );

    let settled = wait_until_terminal(&manager_handle, &spawned.agent_id).await;
    assert_eq!(settled.status, SubAgentStatus::Completed);
    assert_eq!(
        settled.model, None,
        "no report, no model — not the parent's: {settled:?}"
    );
    let listed = serde_json::to_value(&settled).expect("the snapshot serializes");
    assert_eq!(listed["model"], Value::Null, "{listed}");
}

/// What the provider announces is what the record ends on: `vendor/default`
/// is neither the parent runtime's model nor an answer the request carried,
/// so the record can only have it from the run's report.
#[tokio::test]
async fn external_child_ends_on_the_model_its_provider_announces() {
    let provider = Arc::new(
        MockExternalProvider::completed("external says hi", 1)
            .reporting_model(Some("vendor/default")),
    );
    let runtime = runtime_with_external_provider(provider);
    let manager_handle = runtime.manager.clone();

    let spawned = {
        let mut manager = manager_handle.write().await;
        manager
            .spawn_background_with_assignment(
                manager_handle.clone(),
                runtime,
                SubAgentType::Explore,
                "map the repo".to_string(),
                SubAgentAssignment::new("map the repo".to_string(), Some("scout".to_string())),
                None,
            )
            .expect("spawn should be accepted")
    };
    assert_eq!(spawned.model, None, "not known until the run reports it");

    let settled = wait_until_terminal(&manager_handle, &spawned.agent_id).await;
    assert_eq!(settled.status, SubAgentStatus::Completed);
    assert_eq!(settled.model.as_deref(), Some("vendor/default"));
    let listed = manager_handle.read().await.list();
    assert_eq!(
        listed[0].model.as_deref(),
        Some("vendor/default"),
        "{listed:?}"
    );
}

#[tokio::test]
async fn external_provider_failure_marks_agent_failed() {
    let provider = Arc::new(MockExternalProvider::failing("child exploded"));
    let runtime = runtime_with_external_provider(provider.clone());
    let manager_handle = runtime.manager.clone();

    let snapshot = {
        let mut manager = manager_handle.write().await;
        manager
            .spawn_background_with_assignment(
                manager_handle.clone(),
                runtime,
                SubAgentType::General,
                "do the thing".to_string(),
                SubAgentAssignment::new("do the thing".to_string(), None),
                None,
            )
            .expect("spawn should be accepted")
    };

    let result = wait_until_terminal(&manager_handle, &snapshot.agent_id).await;
    let SubAgentStatus::Failed(error) = result.status else {
        panic!("expected failure, got {:?}", result.status);
    };
    assert!(error.contains("mock"), "{error}");
    assert!(error.contains("child exploded"), "{error}");
}

#[tokio::test]
async fn external_provider_respects_capacity_limit() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(MockExternalProvider::completed("held", 0).gated(gate.clone()));
    let mut runtime = stub_runtime();
    // Its own workspace: the shared manager persists `subagents.v1.json`
    // under it, and the system temp dir is everyone's.
    let tmp = tempdir().expect("tempdir");
    runtime.manager = new_shared_subagent_manager(tmp.path().to_path_buf(), 1);
    let mut runtime = runtime.background_runtime();
    runtime.external_provider = Some(provider.clone());
    let manager_handle = runtime.manager.clone();

    let first = {
        let mut manager = manager_handle.write().await;
        manager
            .spawn_background_with_assignment(
                manager_handle.clone(),
                runtime.clone(),
                SubAgentType::General,
                "first".to_string(),
                SubAgentAssignment::new("first".to_string(), None),
                None,
            )
            .expect("first spawn fills the single slot")
    };

    let second = {
        let mut manager = manager_handle.write().await;
        manager.spawn_background_with_assignment(
            manager_handle.clone(),
            runtime.clone(),
            SubAgentType::General,
            "second".to_string(),
            SubAgentAssignment::new("second".to_string(), None),
            None,
        )
    };
    let err = second.expect_err("capacity limit must reject the second spawn");
    assert!(
        err.to_string().contains("Sub-agent limit reached"),
        "{err:#}"
    );

    gate.notify_one();
    let result = wait_until_terminal(&manager_handle, &first.agent_id).await;
    assert_eq!(result.status, SubAgentStatus::Completed);
    assert_eq!(
        provider.seen.lock().unwrap().len(),
        1,
        "only the admitted spawn may reach the provider"
    );

    let third = {
        let mut manager = manager_handle.write().await;
        manager.spawn_background_with_assignment(
            manager_handle.clone(),
            runtime,
            SubAgentType::General,
            "third".to_string(),
            SubAgentAssignment::new("third".to_string(), None),
            None,
        )
    };
    third.expect("slot freed after completion must accept a new spawn");
}

#[tokio::test]
async fn external_provider_rejects_fork_context_at_spawn() {
    let provider = Arc::new(MockExternalProvider::completed("unused", 0));
    let runtime = runtime_with_external_provider(provider.clone());
    let manager_handle = runtime.manager.clone();

    let mut manager = manager_handle.write().await;
    let err = manager
        .spawn_background_with_assignment_options(
            manager_handle.clone(),
            runtime,
            SubAgentType::General,
            "forked task".to_string(),
            SubAgentAssignment::new("forked task".to_string(), None),
            None,
            SubAgentSpawnOptions {
                fork_context: true,
                ..SubAgentSpawnOptions::default()
            },
        )
        .expect_err("fork_context must be rejected before the provider runs");
    assert!(
        err.to_string().contains("fork_context is not supported"),
        "{err:#}"
    );
    assert!(
        provider.seen.lock().unwrap().is_empty(),
        "provider must not run for a rejected spawn"
    );
}

#[test]
fn team_children_bypass_external_provider() {
    let provider = Arc::new(MockExternalProvider::completed("unused", 0));
    let runtime = runtime_with_external_provider(provider);

    assert!(external_provider_for(&runtime, &SubAgentType::General).is_some());
    assert!(external_provider_for(&runtime, &SubAgentType::Explore).is_some());
    assert!(external_provider_for(&runtime, &SubAgentType::Team).is_none());
    assert!(
        external_provider_for(&runtime, &SubAgentType::CoordinatorWorker).is_none(),
        "coordinator workers share in-process state and stay in-process"
    );
}

#[test]
fn child_runtime_propagates_external_provider() {
    let provider: Arc<dyn ExternalSubagentProvider> =
        Arc::new(MockExternalProvider::completed("unused", 0));
    let runtime = runtime_with_external_provider(provider);
    assert!(runtime.child_runtime().external_provider.is_some());
}

// === Structural ownership (general agent, iteration A) — sub-agent lease + drain ===

/// A client that never answers: the child parks in its per-step
/// `create_message` race until its cancel token fires, which is exactly
/// the state a reload drain walks into.
struct HangingClient;

impl crate::llm_client::LlmClient for HangingClient {
    fn provider_name(&self) -> &'static str {
        "hanging"
    }

    fn model(&self) -> &str {
        "hanging-model"
    }

    fn create_message(
        &self,
        _request: MessageRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<crate::models::MessageResponse>> + Send + '_>,
    > {
        Box::pin(std::future::pending())
    }

    fn create_message_stream(
        &self,
        _request: MessageRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<crate::llm_client::StreamEventBox>> + Send + '_,
        >,
    > {
        Box::pin(std::future::pending())
    }
}

/// An in-process child holds its turn lease for the run's lifetime and a
/// reload drain of its runner cancels + awaits it. The mailbox `started`
/// envelope is the deterministic "the lease is now held" signal (it is
/// sent inside `run_subagent`, which `run_subagent_task` only enters
/// after acquiring the lease).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_process_subagent_holds_a_lease_and_drains_on_reload() {
    let runner = Arc::new(codesmith_extensions::ExtensionRunner::new());
    let (mailbox, mut mailbox_rx) = Mailbox::new(CancellationToken::new());
    let mut runtime = stub_runtime().background_runtime();
    runtime.client = Arc::new(HangingClient);
    runtime.extension_runner = Some(runner.clone());
    runtime.mailbox = Some(mailbox);
    let manager_handle = runtime.manager.clone();

    let spawn = {
        let mut manager = manager_handle.write().await;
        manager.spawn_background_with_assignment(
            manager_handle.clone(),
            runtime,
            SubAgentType::General,
            "drain me".to_string(),
            SubAgentAssignment::new("drain me".to_string(), None),
            None,
        )
    };
    let spawned = spawn.expect("spawn in-process child");

    // Wait for the child's loop to start (⇒ the lease is held).
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let envelope = mailbox_rx
            .recv_timeout(Duration::from_secs(10))
            .await
            .expect("mailbox envelope");
        if matches!(envelope.message, MailboxMessage::Started { .. }) {
            break;
        }
        assert!(Instant::now() < deadline, "child never started");
    }

    // Drain the runner's in-flight children exactly like
    // `reload_extension_runtime` does (blocking on a worker-capable
    // runtime via spawn_blocking; the child runs on the other workers).
    let leases = codesmith_agent_runtime::turn_lease::shared_turn_leases();
    let outcome = tokio::task::spawn_blocking({
        let runner = runner.clone();
        move || {
            leases.drain(
                &runner,
                |_, depth| depth >= 1,
                "extension reload",
                Duration::from_secs(5),
            )
        }
    })
    .await
    .expect("drain thread");
    assert!(outcome.outstanding.is_empty(), "{outcome:?}");
    assert_eq!(outcome.drained.len(), 1, "{outcome:?}");
    assert_eq!(outcome.drained[0].agent, spawned.agent_id);
    assert_eq!(
        outcome.drained[0].executor,
        codesmith_agent_runtime::engine::BUILTIN_TURN_EXECUTOR_ID
    );

    // The child reached its cancelled terminal state through the normal
    // loop path (not an abort).
    let settled = wait_until_terminal(&manager_handle, &spawned.agent_id).await;
    assert_eq!(settled.status, SubAgentStatus::Cancelled);
}

// === Iteration B — the child turn rides the one loop (TODO-72) ============

/// `run_subagent` streams: the model call is `create_message_stream` on the
/// shared turn loop, with the child's routed model and its per-type system
/// prompt on the request — the retired loop called non-streaming
/// `create_message`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_run_streams_on_the_shared_loop() {
    use codesmith_agent_runtime::test_support::mock_llm::{MockLlmClient, canned};

    let mock = Arc::new(MockLlmClient::new(vec![canned::simple_text_turn(
        "child final answer",
    )]));
    let workspace = tempdir().expect("workspace");
    let mut runtime = stub_runtime().background_runtime();
    runtime.context = ToolContext::new(workspace.path().to_path_buf());
    runtime.model = "child-routed-model".to_string();
    runtime.client = mock.clone();

    let (_input_tx, input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let result = run_subagent(
        &runtime,
        "agent_stream_probe".to_string(),
        SubAgentType::Explore,
        codesmith_agent_runtime::child_journal::ChildSessionMode::OneShot,
        "find the streaming seam".to_string(),
        make_assignment(),
        None,
        false,
        None,
        std::time::Instant::now(),
        DEFAULT_MAX_STEPS,
        input_rx,
    )
    .await
    .expect("child run");

    assert_eq!(result.status, SubAgentStatus::Completed, "{result:?}");
    assert_eq!(result.result.as_deref(), Some("child final answer"));
    assert_eq!(result.steps_taken, 1);
    assert_eq!(
        result.model.as_deref(),
        Some("child-routed-model"),
        "the result names the model the request rode on"
    );
    let requests = mock.captured_requests();
    assert_eq!(requests.len(), 1, "one model request");
    assert_eq!(
        requests[0].stream,
        Some(true),
        "the child's turn must stream on the shared loop"
    );
    assert_eq!(
        requests[0].model, "child-routed-model",
        "the routed model rides the request"
    );
    assert_eq!(
        requests[0].system,
        Some(crate::models::SystemPrompt::Text(
            build_subagent_system_prompt(&SubAgentType::Explore, &make_assignment(), None)
        )),
        "the per-type child system prompt rides the request"
    );
    assert_eq!(
        requests[0].messages.len(),
        1,
        "a fresh child opens on its assignment"
    );
    assert_eq!(requests[0].messages[0].role, "user");
}

/// A child turn dispatches its whole lifecycle at its agent-type scope: a
/// compiled-in Global handler sees the child's TurnStart, tool call and
/// TurnEnd; the same handler loaded as a dylib sees nothing of the child
/// (5b — dylib code never runs from a sub-agent dispatch). The retired loop
/// dispatched only `ToolCall`/`ToolResult`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_run_dispatches_its_lifecycle_at_its_agent_type_scope() {
    use codesmith_agent::extension::{ExtensionEvent, ExtensionEventKind, HandlerOutcome};
    use codesmith_agent_runtime::test_support::mock_llm::{MockLlmClient, canned};
    use codesmith_extensions::{ExtensionMetadata, RegistrationOrigin};

    struct Probe {
        seen: Arc<std::sync::Mutex<Vec<String>>>,
        label: &'static str,
    }
    #[async_trait::async_trait]
    impl codesmith_agent::extension::Handler for Probe {
        async fn handle(
            &self,
            event: &ExtensionEvent,
            _ctx: &dyn codesmith_agent::extension::ExtensionContext,
        ) -> Result<HandlerOutcome, codesmith_extensions::ExtensionError> {
            let kind = match event {
                ExtensionEvent::TurnStart { .. } => "TurnStart",
                ExtensionEvent::TurnEnd { .. } => "TurnEnd",
                ExtensionEvent::ToolCall(_) => "ToolCall",
                _ => return Ok(HandlerOutcome::Continue),
            };
            self.seen
                .lock()
                .unwrap()
                .push(format!("{}:{kind}", self.label));
            Ok(HandlerOutcome::Continue)
        }
    }
    struct ProbeExt {
        seen: Arc<std::sync::Mutex<Vec<String>>>,
        label: &'static str,
    }
    #[async_trait::async_trait]
    impl codesmith_extensions::Extension for ProbeExt {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("child-scope-probe");
            &M
        }
        async fn configure(
            &self,
            api: &dyn codesmith_extensions::ExtensionApi,
        ) -> Result<(), codesmith_extensions::ExtensionError> {
            for kind in [
                ExtensionEventKind::TurnStart,
                ExtensionEventKind::TurnEnd,
                ExtensionEventKind::ToolCall,
            ] {
                api.on_variant(
                    kind,
                    Arc::new(Probe {
                        seen: self.seen.clone(),
                        label: self.label,
                    }),
                )?;
            }
            Ok(())
        }
    }

    let workspace = tempdir().expect("workspace");
    std::fs::write(workspace.path().join("marker.txt"), "probe").unwrap();
    let runner = Arc::new(codesmith_extensions::ExtensionRunner::new());
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    runner
        .load(&ProbeExt {
            seen: seen.clone(),
            label: "compiled",
        })
        .await
        .expect("load compiled-in probe");
    runner
        .load_as(
            &ProbeExt {
                seen: seen.clone(),
                label: "dylib",
            },
            RegistrationOrigin::Dylib,
        )
        .await
        .expect("load dylib-stamped probe");
    runner.bind_core(Arc::new(codesmith_extensions::HostExtensionContext::new(
        workspace.path().to_path_buf(),
        codesmith_agent::extension::ExtensionMode::Interactive,
        Arc::new(std::sync::Mutex::new(true)),
        Arc::new(std::sync::Mutex::new(CancellationToken::new())),
        runner.generation_arc(),
    )));

    let mock = Arc::new(MockLlmClient::new(vec![
        canned::tool_call_turn("call_probe_read", "read_file", r#"{"path":"marker.txt"}"#),
        canned::simple_text_turn("done"),
    ]));
    let mut runtime = stub_runtime().background_runtime();
    runtime.context = ToolContext::new(workspace.path().to_path_buf());
    runtime.context.auto_approve = true;
    runtime.client = mock.clone();
    runtime.extension_runner = Some(runner);

    let (_input_tx, input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let result = run_subagent(
        &runtime,
        "agent_scope_probe".to_string(),
        SubAgentType::General,
        codesmith_agent_runtime::child_journal::ChildSessionMode::OneShot,
        "read the marker".to_string(),
        make_assignment(),
        None,
        false,
        None,
        std::time::Instant::now(),
        DEFAULT_MAX_STEPS,
        input_rx,
    )
    .await
    .expect("child run");

    assert_eq!(result.status, SubAgentStatus::Completed, "{result:?}");
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            "compiled:TurnStart".to_string(),
            "compiled:ToolCall".to_string(),
            "compiled:TurnEnd".to_string(),
        ],
        "the compiled-in handler sees the child's lifecycle; the dylib one sees nothing"
    );
}

/// The background spawn path keeps its observable contract on the shared
/// loop: the parent's completion channel receives the summary line plus the
/// `<codesmith:subagent.done>` sentinel, and the manager's record carries
/// the final text and the step count (one per model request).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_child_keeps_the_completion_contract() {
    use codesmith_agent_runtime::test_support::mock_llm::{MockLlmClient, canned};

    let workspace = tempdir().expect("workspace");
    std::fs::write(workspace.path().join("notes.md"), "contract-notes").unwrap();
    let mock = Arc::new(MockLlmClient::new(vec![
        canned::tool_call_turn("call_contract", "read_file", r#"{"path":"notes.md"}"#),
        canned::simple_text_turn("notes say contract"),
    ]));
    let (completion_tx, mut completion_rx) =
        codesmith_agent_runtime::subagent::SubAgentCompletionSender::channel(Arc::new(
            tokio::sync::Notify::new(),
        ));
    let mut parent = runtime_with_depth(0, Some(completion_tx));
    parent.client = mock.clone();
    parent.context = ToolContext::new(workspace.path().to_path_buf());
    parent.context.auto_approve = true;
    let runtime = parent.background_runtime();
    let manager_handle = runtime.manager.clone();

    let spawned = {
        let mut manager = manager_handle.write().await;
        manager.spawn_background_with_assignment(
            manager_handle.clone(),
            runtime,
            SubAgentType::General,
            "read the notes".to_string(),
            SubAgentAssignment::new("read the notes".to_string(), None),
            None,
        )
    }
    .expect("spawn in-process child");

    assert_eq!(
        spawned.model.as_deref(),
        Some("deepseek-v4-flash"),
        "an in-process child is known to run on its runtime's model"
    );

    let completion = tokio::time::timeout(Duration::from_secs(20), completion_rx.recv())
        .await
        .expect("the completion arrives")
        .expect("completion channel open");
    assert_eq!(completion.agent_id, spawned.agent_id);
    let (summary, sentinel) = completion
        .payload
        .split_once('\n')
        .expect("summary line, then sentinel");
    assert_eq!(summary, "notes say contract");
    assert!(
        sentinel.starts_with("<codesmith:subagent.done>")
            && sentinel.contains(r#""status":"completed""#)
            && sentinel.contains(&spawned.agent_id),
        "{sentinel}"
    );

    let settled = wait_until_terminal(&manager_handle, &spawned.agent_id).await;
    assert_eq!(settled.status, SubAgentStatus::Completed);
    assert_eq!(settled.result.as_deref(), Some("notes say contract"));
    assert_eq!(settled.steps_taken, 2);
    assert_eq!(
        settled.model, spawned.model,
        "the record keeps the model it was spawned with"
    );
    let requests = mock.captured_requests();
    assert_eq!(requests.len(), 2);
    let fed_back = serde_json::to_string(&requests[1].messages).unwrap();
    assert!(
        fed_back.contains("contract-notes"),
        "the tool ran and its result reached the second request: {fed_back}"
    );
}

/// The session's `turn_executor` selection applies to children (general-agent plan
/// §6 decision 3): an id no factory is registered under fails the child
/// loudly through the normal failure contract — never a silent fallback.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_turn_uses_the_session_turn_executor() {
    use codesmith_agent_runtime::test_support::mock_llm::MockLlmClient;

    let mock = Arc::new(MockLlmClient::new(Vec::new()));
    let (completion_tx, mut completion_rx) =
        codesmith_agent_runtime::subagent::SubAgentCompletionSender::channel(Arc::new(
            tokio::sync::Notify::new(),
        ));
    let mut parent =
        runtime_with_depth(0, Some(completion_tx)).with_turn_executor("no-such-loop".to_string());
    parent.client = mock.clone();
    let runtime = parent.background_runtime();
    let manager_handle = runtime.manager.clone();

    let spawned = {
        let mut manager = manager_handle.write().await;
        manager.spawn_background_with_assignment(
            manager_handle.clone(),
            runtime,
            SubAgentType::General,
            "never runs".to_string(),
            SubAgentAssignment::new("never runs".to_string(), None),
            None,
        )
    }
    .expect("spawn in-process child");

    let completion = tokio::time::timeout(Duration::from_secs(20), completion_rx.recv())
        .await
        .expect("the completion arrives")
        .expect("completion channel open");
    assert!(
        completion
            .payload
            .contains("no turn executor registered for 'no-such-loop'")
            && completion.payload.contains(r#""status":"failed""#),
        "{}",
        completion.payload
    );
    let settled = wait_until_terminal(&manager_handle, &spawned.agent_id).await;
    assert!(
        matches!(&settled.status, SubAgentStatus::Failed(reason) if reason.contains("no-such-loop")),
        "{:?}",
        settled.status
    );
    assert_eq!(mock.call_count(), 0, "nothing was sent");
}

// ---------------------------------------------------------------------------
// Delegation limits align with the main turn (round 13, TODO-83): no blanket
// delegated-call timeout (tools bound their own execution, `exec_shell` via
// `timeout_ms`), and a child's `max_tokens` derived the way the main turn
// derives it — provider-aware, not a fixed 4096.
// ---------------------------------------------------------------------------

/// A stub tool whose only job is to outlive the retired 30s delegated-call
/// cap. Paused tokio time makes the 31s virtual.
struct SlowProbeTool;
#[async_trait::async_trait]
impl codesmith_agent_runtime::tools::spec::ToolSpec for SlowProbeTool {
    fn name(&self) -> &str {
        "slow_probe"
    }
    fn description(&self) -> &str {
        "sleeps past the retired delegated-call cap"
    }
    fn input_schema(&self) -> Value {
        serde_json::json!({})
    }
    fn capabilities(&self) -> Vec<codesmith_agent_runtime::tools::spec::ToolCapability> {
        Vec::new()
    }
    async fn execute(
        &self,
        _input: Value,
        _context: &codesmith_agent_runtime::tools::spec::ToolContext,
    ) -> Result<ToolResult, ToolError> {
        tokio::time::sleep(Duration::from_secs(31)).await;
        Ok(ToolResult::success("finally done"))
    }
}

/// A delegated call older than 30 seconds runs to completion: the wrapper
/// cap is gone, and the tool's own bound (here: none; in production
/// `exec_shell`'s `timeout_ms`) governs exactly as it does in the main turn.
/// Cancellation remains the way to stop a long delegated call.
#[tokio::test(start_paused = true)]
async fn a_delegated_call_older_than_30s_runs_to_completion() {
    let workspace = std::env::temp_dir().join("codesmith-test-delegated-cap");
    let context = ToolContext::new(workspace);
    let tool = DelegatedTool {
        inner: std::sync::Arc::new(SlowProbeTool),
        policy: std::sync::Arc::new(DelegationPolicy {
            agent_id: "agent_delegated_cap".to_string(),
            agent_type: SubAgentType::Implementer,
            allowed_tools: None,
            auto_approve: true,
            path_ask: None,
            asks: std::sync::atomic::AtomicU64::new(0),
            ticket: None,
        }),
    };
    let result = tool
        .execute(serde_json::json!({}), &context)
        .await
        .expect("the delegated call completes");
    assert!(result.success);
    assert_eq!(result.content, "finally done");
}

/// Router/Worker mandate guard: once the coordinator closes a ticket, the
/// worker's every tool call is refused with the ended-ticket error. The
/// same policy with an OPEN ticket (or no ticket at all — the pre-guard
/// behavior) still runs the tool; that half is the regression pin: without
/// the guard this refusal did not exist.
#[tokio::test(start_paused = true)]
async fn ended_ticket_refuses_worker_tool_calls() {
    use crate::coordinator::tickets::{TicketOutcome, TicketStore};

    let workspace = std::env::temp_dir().join("codesmith-test-ticket-guard");
    let context = ToolContext::new(workspace);

    let mut ended = TicketStore::in_memory();
    ended.create("agent_guard", "", "guard objective");
    ended.end("agent_guard", TicketOutcome::Stopped, "coordinator");
    let ended_store = std::sync::Arc::new(std::sync::Mutex::new(ended));

    let tool = DelegatedTool {
        inner: std::sync::Arc::new(SlowProbeTool),
        policy: std::sync::Arc::new(DelegationPolicy {
            agent_id: "agent_guard".to_string(),
            agent_type: SubAgentType::CoordinatorWorker,
            allowed_tools: None,
            auto_approve: true,
            path_ask: None,
            asks: std::sync::atomic::AtomicU64::new(0),
            ticket: Some((ended_store, "agent_guard".to_string())),
        }),
    };
    let err = tool
        .execute(serde_json::json!({}), &context)
        .await
        .expect_err("a closed ticket must refuse the call");
    assert!(
        err.to_string().contains("Ticket ended"),
        "refusal names the mandate: {err}"
    );

    // Open ticket: the same call runs.
    let mut open = TicketStore::in_memory();
    open.create("agent_guard", "", "guard objective");
    let open_store = std::sync::Arc::new(std::sync::Mutex::new(open));
    let tool = DelegatedTool {
        inner: std::sync::Arc::new(SlowProbeTool),
        policy: std::sync::Arc::new(DelegationPolicy {
            agent_id: "agent_guard".to_string(),
            agent_type: SubAgentType::CoordinatorWorker,
            allowed_tools: None,
            auto_approve: true,
            path_ask: None,
            asks: std::sync::atomic::AtomicU64::new(0),
            ticket: Some((open_store, "agent_guard".to_string())),
        }),
    };
    let result = tool
        .execute(serde_json::json!({}), &context)
        .await
        .expect("an open ticket's call runs");
    assert!(result.success);
}

/// Router/Worker default type: a spawn from a coordinator-mode context
/// without an explicit type becomes `coordinator_worker` (so
/// `WORKER_EXCLUDED_TOOLS` and the worker intro apply); an Agent-mode
/// context keeps the plain `general` default, and an explicit type is the
/// coordinator's to keep.
#[tokio::test]
async fn coordinator_spawn_defaults_to_coordinator_worker() {
    let tmp = tempdir().expect("tempdir");
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(tmp.path().to_path_buf());
    // These spawns really start children: give them a client that never
    // answers, or they run on `stub_runtime()`'s real provider client and
    // open a model request to the network while the test polls them.
    runtime.client = Arc::new(HangingClient);
    let manager = Arc::new(tokio::sync::RwLock::new(SubAgentManager::new(
        tmp.path().to_path_buf(),
        4,
    )));

    // Coordinator context, no explicit type → coordinator_worker.
    let coordinator_context = ToolContext::new(tmp.path().to_path_buf())
        .with_mode(crate::app_state::AppMode::Coordinator);
    let tool = AgentSpawnTool::new(manager.clone(), runtime.clone());
    tool.execute(
        serde_json::json!({"prompt": "probe the repo"}),
        &coordinator_context,
    )
    .await
    .expect("the coordinator spawn is accepted");
    let spawned = manager.read().await.list();
    assert!(
        spawned
            .iter()
            .any(|agent| agent.agent_type == SubAgentType::CoordinatorWorker),
        "coordinator default type applied: {:?}",
        spawned
            .iter()
            .map(|agent| agent.agent_type.clone())
            .collect::<Vec<_>>()
    );

    // Agent context, no explicit type → stays general.
    let mut runtime_agent = stub_runtime();
    runtime_agent.context = ToolContext::new(tmp.path().to_path_buf());
    runtime_agent.client = Arc::new(HangingClient);
    let manager_agent = Arc::new(tokio::sync::RwLock::new(SubAgentManager::new(
        tmp.path().to_path_buf(),
        4,
    )));
    let tool = AgentSpawnTool::new(manager_agent.clone(), runtime_agent);
    tool.execute(
        serde_json::json!({"prompt": "probe the repo"}),
        &ToolContext::new(tmp.path().to_path_buf()),
    )
    .await
    .expect("the agent-mode spawn is accepted");
    let spawned = manager_agent.read().await.list();
    assert!(
        spawned
            .iter()
            .any(|agent| agent.agent_type == SubAgentType::General),
        "agent-mode default stays general: {:?}",
        spawned
            .iter()
            .map(|agent| agent.agent_type.clone())
            .collect::<Vec<_>>()
    );

    // A worker's own spawn (depth 1) is a grandchild: no ticket and no
    // ticket_report on its surface, so it must NOT be relabelled
    // coordinator_worker (whose intro would tell it to call that tool).
    let mut runtime_worker = stub_runtime();
    runtime_worker.spawn_depth = 1;
    runtime_worker.context = ToolContext::new(tmp.path().to_path_buf());
    runtime_worker.client = Arc::new(HangingClient);
    let manager_worker = Arc::new(tokio::sync::RwLock::new(SubAgentManager::new(
        tmp.path().to_path_buf(),
        4,
    )));
    let tool = AgentSpawnTool::new(manager_worker.clone(), runtime_worker);
    tool.execute(
        serde_json::json!({"prompt": "probe from a worker"}),
        &coordinator_context,
    )
    .await
    .expect("the worker's spawn is accepted");
    let spawned = manager_worker.read().await.list();
    assert!(
        !spawned.is_empty(),
        "the worker's spawn was accepted, so it is listed"
    );
    assert!(
        spawned
            .iter()
            .all(|agent| agent.agent_type == SubAgentType::General),
        "a worker's child stays general: {:?}",
        spawned
            .iter()
            .map(|agent| agent.agent_type.clone())
            .collect::<Vec<_>>()
    );
}

/// A child request carries the provider-derived `max_tokens` — the same
/// `effective_max_output_tokens_for_provider` the main turn uses, not the
/// retired flat 4096. The assertion recomputes the expectation under the
/// same env, so an env override applies to both sides.
#[tokio::test]
async fn a_child_request_carries_the_provider_derived_max_tokens() {
    use codesmith_agent_runtime::test_support::mock_llm::{MockLlmClient, canned};

    const MODEL: &str = "claude-sonnet-4-20250514";
    let workspace = tempdir().expect("workspace");
    let mock = std::sync::Arc::new(MockLlmClient::new(vec![canned::simple_text_turn("done")]));
    let mut runtime = stub_runtime().background_runtime();
    runtime.context = ToolContext::new(workspace.path().to_path_buf());
    runtime.context.auto_approve = true;
    runtime.client = mock.clone();
    runtime.model = MODEL.to_string();
    runtime.api_provider = Some(crate::config::ApiProvider::Anthropic);

    let (_input_tx, input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let result = run_subagent(
        &runtime,
        "agent_max_tokens_probe".to_string(),
        SubAgentType::General,
        codesmith_agent_runtime::child_journal::ChildSessionMode::OneShot,
        "say done".to_string(),
        make_assignment(),
        None,
        false,
        None,
        std::time::Instant::now(),
        DEFAULT_MAX_STEPS,
        input_rx,
    )
    .await
    .expect("child run");

    assert_eq!(result.status, SubAgentStatus::Completed, "{result:?}");
    let request = mock.last_request().expect("one child model request");
    assert_eq!(
        request.max_tokens,
        codesmith_agent_runtime::engine::effective_max_output_tokens_for_provider(
            crate::config::ApiProvider::Anthropic,
            MODEL
        ),
        "the child derives max_tokens the same way the main turn does"
    );
}

// === Coverage slice: legacy tool surface + pure helpers ===
//
// The tests below exercise the legacy manager tools (agent_result /
// agent_cancel / resume_agent / agent_list / agent_send_input /
// agent_assign / agent_wait / agent_close / delegate_to_agent / agent_run)
// and the small pure helpers around them (nicknames, deprecation notices,
// item/definition parsing, route/model normalization, forked-message
// shaping). Children run on the canned mock LLM client — no network, no
// live engine.

/// A running agent with a live (held-open) input channel, so `send_input`
/// and `assign` can actually deliver. Drop the receiver to exercise the
/// closed-channel refusal.
fn live_agent_with_channel(
    id: &str,
    boot: &str,
    session_name: Option<&str>,
) -> (SubAgent, mpsc::Receiver<SteerInput>) {
    let (input_tx, input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let mut agent = SubAgent::new(
        id.to_string(),
        SubAgentType::General,
        "objective".to_string(),
        make_assignment(),
        Some("deepseek-v4-flash".to_string()),
        Some("Blue".to_string()),
        Some(vec!["read_file".to_string()]),
        input_tx,
        boot.to_string(),
    );
    if let Some(name) = session_name {
        agent.session_name = name.to_string();
    }
    (agent, input_rx)
}

fn shared_manager(max_agents: usize) -> Arc<tokio::sync::RwLock<SubAgentManager>> {
    Arc::new(tokio::sync::RwLock::new(SubAgentManager::new(
        PathBuf::from("."),
        max_agents,
    )))
}

/// Insert a finished-record agent into a shared manager under its own boot
/// id (the `#405` current-session classification).
async fn insert_shared_agent(
    manager: &Arc<tokio::sync::RwLock<SubAgentManager>>,
    id: &str,
    status: SubAgentStatus,
) {
    let boot = manager.read().await.session_boot_id().to_string();
    let mut guard = manager.write().await;
    insert_prior_session_agent(&mut guard, id, status, &boot);
}

#[test]
fn smith_nickname_for_index_wraps_after_the_roster() {
    assert_eq!(smith_nickname_for_index(0), SMITH_NICKNAMES[0]);
    let last = SMITH_NICKNAMES.len() - 1;
    assert_eq!(smith_nickname_for_index(last), SMITH_NICKNAMES[last]);
    // Second lap through the roster carries a numeric suffix.
    assert_eq!(
        smith_nickname_for_index(SMITH_NICKNAMES.len()),
        format!("{} 2", SMITH_NICKNAMES[0])
    );
    assert_eq!(
        smith_nickname_for_index(SMITH_NICKNAMES.len() * 2 + 1),
        format!("{} 3", SMITH_NICKNAMES[1])
    );
}

#[test]
fn wait_mode_as_str_labels_both_modes() {
    assert_eq!(WaitMode::Any.as_str(), "any");
    assert_eq!(WaitMode::All.as_str(), "all");
}

#[test]
fn persisted_state_default_matches_current_schema() {
    let state = PersistedSubAgentState::default();
    assert_eq!(state.schema_version, SUBAGENT_STATE_SCHEMA_VERSION);
    assert!(state.agents.is_empty());
}

#[test]
fn deprecation_notice_merges_into_metadata_without_dropping_it() {
    // Fresh result: the notice is the only metadata.
    let plain =
        wrap_with_deprecation_notice(ToolResult::success("ok"), "send_input", "agent_send_input");
    let metadata = plain.metadata.expect("notice installed");
    assert_eq!(metadata["_deprecation"]["this_tool"], "send_input");
    assert_eq!(metadata["_deprecation"]["use_instead"], "agent_send_input");
    assert_eq!(
        metadata["_deprecation"]["removed_in"],
        DEPRECATION_REMOVAL_VERSION
    );

    // Existing object metadata is preserved as a sibling key.
    let mut with_status = ToolResult::success("ok");
    with_status.metadata = Some(json!({ "status": "done", "timed_out": false }));
    let merged = wrap_with_deprecation_notice(with_status, "a", "b");
    let metadata = merged.metadata.expect("metadata kept");
    assert_eq!(metadata["status"], "done");
    assert_eq!(metadata["timed_out"], false);
    assert_eq!(metadata["_deprecation"]["this_tool"], "a");

    // Non-object metadata is wrapped, not discarded.
    let mut odd = ToolResult::success("ok");
    odd.metadata = Some(json!("scalar"));
    let wrapped = wrap_with_deprecation_notice(odd, "a", "b");
    let metadata = wrapped.metadata.expect("metadata kept");
    assert_eq!(metadata["_original_metadata"], "scalar");
    assert_eq!(metadata["_deprecation"]["use_instead"], "b");
}

#[test]
fn manager_debug_summary_counts_agents_without_draining_the_map() {
    let mut manager = SubAgentManager::new(PathBuf::from("/tmp/ws-debug"), 3);
    let formatted = format!("{manager:?}");
    assert!(formatted.contains("SubAgentManager"), "{formatted}");
    assert!(formatted.contains("agent_count: 0"), "{formatted}");
    assert!(formatted.contains("max_agents: 3"), "{formatted}");

    insert_prior_session_agent(&mut manager, "dbg", SubAgentStatus::Completed, "boot");
    assert!(format!("{manager:?}").contains("agent_count: 1"));
}

#[test]
fn runtime_builder_setters_wire_approval_router_and_ticket_store() {
    let (_tx, rx) = tokio::sync::mpsc::channel::<crate::core::engine::ApprovalDecision>(4);
    let router = Arc::new(crate::core::engine::ApprovalRouter::new(rx));
    let runtime = stub_runtime().with_approval_router(Some(router));
    assert!(runtime.approval_router.is_some());
    assert!(
        stub_runtime()
            .with_approval_router(None)
            .approval_router
            .is_none()
    );

    let store: crate::coordinator::SharedTicketStore = Arc::new(std::sync::Mutex::new(
        crate::coordinator::tickets::TicketStore::in_memory(),
    ));
    let runtime = stub_runtime().with_ticket_store(Some(store));
    assert!(runtime.ticket_store.is_some());
    assert!(
        stub_runtime()
            .with_ticket_store(None)
            .ticket_store
            .is_none()
    );
}

/// The whole legacy tool family keeps a well-formed model-facing surface:
/// stable names, non-empty descriptions, object schemas with their headline
/// property, and the approval posture each tool promises.
#[test]
fn legacy_tool_metadata_stays_well_formed() {
    let manager = shared_manager(4);
    let runtime = stub_runtime();

    let tools: Vec<Box<dyn ToolSpec>> = vec![
        Box::new(AgentResultTool::new(manager.clone())),
        Box::new(AgentCancelTool::new(manager.clone())),
        Box::new(AgentResumeTool::new(manager.clone(), runtime.clone())),
        Box::new(AgentCloseTool::new(manager.clone())),
        Box::new(AgentListTool::new(manager.clone())),
        Box::new(AgentSendInputTool::new(manager.clone(), "agent_send_input")),
        Box::new(AgentAssignTool::new(manager.clone(), "agent_assign")),
        Box::new(AgentWaitTool::new(manager.clone(), "agent_wait")),
        Box::new(DelegateToAgentTool::new(manager.clone(), runtime.clone())),
        Box::new(SubagentRunTool::new(manager.clone(), runtime.clone())),
    ];
    let expected_names = [
        "agent_result",
        "agent_cancel",
        "resume_agent",
        "agent_close",
        "agent_list",
        "agent_send_input",
        "agent_assign",
        "agent_wait",
        "delegate_to_agent",
        "agent_run",
    ];
    // (tool index, headline schema property, required?)
    let headline: [(usize, &str, bool); 10] = [
        (0, "block", false),
        (1, "agent_id", true),
        (2, "id", false),
        (3, "id", false),
        (4, "include_archived", false),
        (5, "message", false),
        (6, "objective", false),
        (7, "wait_mode", false),
        (8, "agent_name", false),
        (9, "run_in_background", false),
    ];

    for (tool, name) in tools.iter().zip(expected_names) {
        assert_eq!(tool.name(), name);
        assert!(!tool.description().is_empty(), "{name} needs a description");
        let schema = tool.input_schema();
        assert_eq!(schema["type"], "object", "{name} schema must be an object");
        assert!(schema["properties"].is_object(), "{name} needs properties");
        // Every tool in the family must answer the capability probe without
        // panicking; read-only tools say so through the probe itself.
        let _ = tool.capabilities();
    }
    for (index, (_, key, required)) in headline.iter().enumerate() {
        let schema = tools[index].input_schema();
        assert!(
            schema["properties"][*key].is_object(),
            "{} schema is missing {key}",
            tools[index].name()
        );
        if *required {
            let required_list = schema["required"].as_array().expect("required list");
            assert!(
                required_list.iter().any(|v| v.as_str() == Some(key)),
                "{} must require {key}",
                tools[index].name()
            );
        }
    }

    // Approval posture: cancel/resume/delegate are operator-gated.
    assert!(matches!(
        AgentCancelTool::new(manager.clone()).approval_requirement(),
        ApprovalRequirement::Required
    ));
    assert!(matches!(
        AgentResumeTool::new(manager.clone(), runtime.clone()).approval_requirement(),
        ApprovalRequirement::Required
    ));
    assert!(matches!(
        DelegateToAgentTool::new(manager.clone(), runtime.clone()).approval_requirement(),
        ApprovalRequirement::Required
    ));

    // Capability sets: result/list/wait are read-only; cancel and delegate
    // carry the approval marker; send-input declares none.
    assert!(
        AgentResultTool::new(manager.clone())
            .capabilities()
            .iter()
            .any(|c| matches!(c, ToolCapability::ReadOnly))
    );
    assert!(
        AgentCancelTool::new(manager.clone())
            .capabilities()
            .iter()
            .any(|c| matches!(c, ToolCapability::RequiresApproval))
    );
    assert!(
        DelegateToAgentTool::new(manager.clone(), runtime.clone())
            .capabilities()
            .iter()
            .any(|c| matches!(c, ToolCapability::RequiresApproval))
    );
    assert!(
        AgentSendInputTool::new(manager.clone(), "agent_send_input")
            .capabilities()
            .is_empty()
    );

    // The delegate wrapper accepts an extension runner without changing its
    // surface (fork-veto emit rides the spawn tool, not the name).
    let delegate = DelegateToAgentTool::new(manager, runtime)
        .with_extension_runner(Arc::new(codesmith_extensions::ExtensionRunner::new()));
    assert_eq!(delegate.name(), "delegate_to_agent");
}

#[test]
fn parse_run_request_resolves_aliases_and_flags() {
    let request = parse_run_request(&json!({
        "objective": "ship the patch",
        "role": "worker",
        "run_in_background": true,
        "max_depth": 2,
        "cwd": "worktrees/fix"
    }))
    .expect("run request should parse");
    assert_eq!(request.prompt, "ship the patch");
    assert_eq!(request.agent_type, SubAgentType::General);
    assert_eq!(request.assignment.role.as_deref(), Some("worker"));
    assert!(request.run_in_background);
    assert_eq!(request.max_depth, Some(2));
    assert_eq!(request.cwd, Some(PathBuf::from("worktrees/fix")));
    assert!(!request.fork_context);
    assert!(request.memory.is_none());

    let forked = parse_run_request(&json!({
        "prompt": "continue",
        "inherit_context": true
    }))
    .expect("fork alias should parse");
    assert!(forked.fork_context);
}

#[test]
fn parse_items_text_renders_each_kind_and_rejects_malformed_items() {
    let with_items = |items: Value| json!({ "items": items });

    // Absent key is not an items payload at all.
    assert_eq!(
        parse_items_text(&json!({ "prompt": "x" }), "items").expect("absent is fine"),
        None
    );

    // Each structured kind renders to its canonical inline form.
    let rendered = parse_items_text(
        &with_items(json!([
            {"type": "text", "text": "  Analyze module  "},
            {"type": "mention", "name": "drive", "path": "app://drive"},
            {"type": "skill", "name": "ocr", "path": "skills/ocr.md"},
            {"type": "local_image", "path": "screens/shot.png"},
            {"type": "image", "image_url": "https://example.test/i.png"},
            {"type": "unknown-kind", "text": "fallback text"},
            {"type": "unknown-kind"}
        ])),
        "items",
    )
    .expect("valid items render")
    .expect("some text");
    let lines: Vec<&str> = rendered.split('\n').collect();
    assert_eq!(
        lines,
        vec![
            "Analyze module",
            "[mention:$drive](app://drive)",
            "[skill:$ocr](skills/ocr.md)",
            "[local_image:screens/shot.png]",
            "[image:https://example.test/i.png]",
            "fallback text",
            "[input]",
        ]
    );

    // Malformed payloads fail loud with the offending field named.
    let cases: [(Value, &str); 9] = [
        (json!({ "items": "nope" }), "'items' must be an array"),
        (json!({ "items": [] }), "'items' cannot be empty"),
        (
            json!({ "items": ["bare string"] }),
            "each item must be an object",
        ),
        (
            json!({ "items": [{"type": "text", "text": "  "}] }),
            "text item requires non-empty text",
        ),
        (
            json!({ "items": [{"type": "mention", "name": "n"}] }),
            "mention item requires path",
        ),
        (
            json!({ "items": [{"type": "skill", "path": "p"}] }),
            "skill item requires name",
        ),
        (
            json!({ "items": [{"type": "local_image"}] }),
            "local_image item requires path",
        ),
        (
            json!({ "items": [{"type": "image"}] }),
            "image item requires image_url",
        ),
        (
            json!({ "items": [{"type": "mention", "name": " ", "path": "p"}] }),
            "mention item requires name",
        ),
    ];
    for (input, needle) in cases {
        let err = parse_items_text(&input, "items").expect_err("malformed items must fail");
        assert!(
            err.to_string().contains(needle),
            "expected {needle} in {err} for {input}"
        );
    }
}

#[test]
fn parse_definition_document_supports_json_markdown_and_frontmatter() {
    let dir = tempdir().expect("tempdir");

    // JSON definition: full metadata round-trips.
    let json_path = dir.path().join("scout.json");
    std::fs::write(
        &json_path,
        r#"{"name":"scout","type":"explore","prompt":"map the repo",
            "allowed_tools":["read_file","search"],"model":"deepseek-v4-flash"}"#,
    )
    .expect("write json def");
    let def = parse_definition_document(&json_path, "fallback").expect("json definition parses");
    assert_eq!(def.name, "scout");
    assert_eq!(def.agent_type, Some(SubAgentType::Explore));
    assert_eq!(def.prompt.as_deref(), Some("map the repo"));
    assert_eq!(
        def.allowed_tools,
        Some(vec!["read_file".to_string(), "search".to_string()])
    );
    assert_eq!(def.model.as_deref(), Some("deepseek-v4-flash"));

    // Markdown with frontmatter: keys parsed, body becomes the prompt.
    let md_path = dir.path().join("writer.md");
    std::fs::write(
        &md_path,
        "---\nname: writer\ntype: implementer\nmodel: deepseek-v4-pro\n---\nWrite the docs.\n",
    )
    .expect("write md def");
    let def =
        parse_definition_document(&md_path, "fallback").expect("frontmatter definition parses");
    assert_eq!(def.name, "writer");
    assert_eq!(def.agent_type, Some(SubAgentType::Implementer));
    assert!(
        def.prompt
            .as_deref()
            .is_some_and(|p| p.contains("Write the docs."))
    );
    assert_eq!(def.model.as_deref(), Some("deepseek-v4-pro"));

    // The `.claude/agents` shape: `description` is the listing's one
    // line, the body is the prompt, and `tools:` is a string.
    let claude_path = dir.path().join("reviewer.md");
    std::fs::write(
        &claude_path,
        "---\nname: reviewer\ndescription: Reviews code for quality\ntools: Read, Grep\n---\nYou are a senior code reviewer.\n",
    )
    .expect("write claude-style def");
    let def = parse_definition_document(&claude_path, "fallback").expect("frontmatter parses");
    assert_eq!(def.name, "reviewer");
    assert!(
        def.prompt
            .as_deref()
            .is_some_and(|p| p.contains("senior code reviewer") && !p.contains("Reviews code")),
        "the body is the prompt: {:?}",
        def.prompt
    );
    assert_eq!(
        def.allowed_tools,
        Some(vec!["Read".to_string(), "Grep".to_string()])
    );
    // A YAML block list is not a tool list this format can read: loud, not
    // a child with the full surface.
    let block_path = dir.path().join("blocky.md");
    std::fs::write(
        &block_path,
        "---\nname: blocky\ntools:\n  - Read\n  - Grep\n---\nDo things.\n",
    )
    .expect("write block-list def");
    let err = parse_definition_document(&block_path, "fallback")
        .expect_err("a block list names no tools")
        .to_string();
    assert!(err.contains("lists no usable tools"), "{err}");

    // Plain markdown: whole file is the prompt; the direct call keeps the
    // caller's fallback name, while the loader derives it from the stem.
    let plain_path = dir.path().join("plain.md");
    std::fs::write(&plain_path, "just a prompt\n").expect("write plain md");
    let def = parse_definition_document(&plain_path, "fallback").expect("plain markdown parses");
    assert_eq!(def.name, "fallback");
    assert_eq!(def.agent_type, Some(SubAgentType::Custom));
    assert_eq!(def.prompt.as_deref(), Some("just a prompt\n"));

    let agents_dir = dir.path().join(".codesmith").join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir");
    std::fs::write(agents_dir.join("plain.md"), "just a prompt\n").expect("write agent md");
    let def = load_agent_definition(dir.path(), "plain")
        .expect("definition loads from the workspace agents dir");
    assert_eq!(
        def.name, "plain",
        "the loader names the agent from the file stem"
    );

    // Failure modes name the file and the parse stage.
    let bad_json = dir.path().join("broken.json");
    std::fs::write(&bad_json, "{nope").expect("write broken json");
    let err = parse_definition_document(&bad_json, "x").expect_err("broken json");
    assert!(
        err.to_string().contains("invalid agent definition JSON"),
        "{err}"
    );

    let non_object = dir.path().join("list.json");
    std::fs::write(&non_object, "[1,2]").expect("write list json");
    let err = parse_definition_document(&non_object, "x").expect_err("non-object json");
    assert!(err.to_string().contains("must be a JSON object"), "{err}");

    let err =
        parse_definition_document(&dir.path().join("missing.md"), "x").expect_err("missing file");
    assert!(
        err.to_string().contains("failed to read agent definition"),
        "{err}"
    );
}

#[test]
fn parse_definition_map_rejects_bad_type_and_memory() {
    let map = |value: Value| value.as_object().expect("object").clone();

    let err = parse_definition_map(
        &map(json!({"name": "x", "type": "bogus"})),
        "fallback",
        None,
    )
    .expect_err("unknown type");
    assert!(err.to_string().contains("Invalid sub-agent type"), "{err}");

    let err = parse_definition_map(
        &map(json!({"name": "x", "memory": {"scope": "galactic"}})),
        "fallback",
        None,
    )
    .expect_err("bad memory scope");
    assert!(!err.to_string().is_empty());

    let err = parse_definition_map(
        &map(json!({"name": "x", "memory": {"snapshot": "sometimes"}})),
        "fallback",
        None,
    )
    .expect_err("bad snapshot mode");
    assert!(!err.to_string().is_empty());

    // tool alias for allowed_tools + memory object both parse.
    let def = parse_definition_map(
        &map(json!({
            "name": "  keeper  ",
            "tools": ["read_file", "read_file", "search"],
            "memory": {"scope": "local", "snapshot": "initialize"}
        })),
        "fallback",
        None,
    )
    .expect("valid map parses");
    assert_eq!(def.name, "keeper");
    assert_eq!(
        def.allowed_tools,
        Some(vec!["read_file".to_string(), "search".to_string()])
    );
    let memory = def.memory.expect("memory parsed");
    assert!(matches!(memory.scope, AgentMemoryScope::Local));
    assert!(matches!(
        memory.snapshot,
        AgentMemorySnapshotMode::Initialize
    ));
}

#[test]
fn merge_allowed_tools_prefers_request_over_definition() {
    let mut definition = AgentDefinition {
        name: "scout".to_string(),
        agent_type: Some(SubAgentType::Explore),
        prompt: None,
        allowed_tools: Some(vec!["read_file".to_string()]),
        model: None,
        memory: None,
    };
    let input = json!({ "allowed_tools": ["search", "search"] });
    assert_eq!(
        merge_allowed_tools(&input, Some(&definition)),
        Some(vec!["search".to_string()])
    );

    definition.allowed_tools = None;
    assert_eq!(
        merge_allowed_tools(&input, Some(&definition)),
        Some(vec!["search".to_string()])
    );
    assert_eq!(
        merge_allowed_tools(&json!({}), Some(&definition)),
        None,
        "no request and no definition list means full inheritance"
    );

    definition.allowed_tools = Some(vec!["read_file".to_string()]);
    assert_eq!(
        merge_allowed_tools(&json!({}), Some(&definition)),
        Some(vec!["read_file".to_string()])
    );
}

#[test]
fn parse_optional_max_depth_accepts_aliases_within_bounds() {
    assert_eq!(parse_optional_max_depth(&json!({})).unwrap(), None);
    assert_eq!(
        parse_optional_max_depth(&json!({"max_depth": 3})).unwrap(),
        Some(3)
    );
    assert_eq!(
        parse_optional_max_depth(&json!({"maxDepth": 1})).unwrap(),
        Some(1)
    );
    assert_eq!(
        parse_optional_max_depth(&json!({"max_spawn_depth": 0})).unwrap(),
        Some(0)
    );
    assert!(parse_optional_max_depth(&json!({"max_depth": 4})).is_err());
    assert!(
        parse_optional_max_depth(&json!({"max_depth": u64::from(u32::MAX) + 1})).is_err(),
        "depths beyond u32 must be rejected, not truncated"
    );
}

#[test]
fn resolve_agent_memory_for_spawn_creates_workspace_scoped_dir() {
    let dir = tempdir().expect("tempdir");
    let workspace = dir.path().to_path_buf();

    for scope in [AgentMemoryScope::Project, AgentMemoryScope::Local] {
        let resolved = resolve_agent_memory_for_spawn(
            &workspace,
            "general",
            AgentMemoryRequest {
                scope,
                snapshot: AgentMemorySnapshotMode::None,
            },
        )
        .expect("memory resolves");
        assert!(
            resolved.dir.starts_with(&workspace),
            "memory dir must stay inside the workspace: {}",
            resolved.dir.display()
        );
        assert!(resolved.dir.is_dir(), "memory dir is created on demand");
        assert!(!resolved.prompt.is_empty());
    }

    // Resolution is idempotent for an already-initialized dir.
    let again =
        resolve_agent_memory_for_spawn(&workspace, "general", AgentMemoryRequest::default())
            .expect("second resolve");
    assert!(again.dir.is_dir());
}

/// The DeepSeek id normalizer only knows DeepSeek-served ids. It stays
/// on the DeepSeek provider (aliases fold, foreign ids are refused);
/// every other provider — and a host that stated none — takes the id as
/// its endpoint names it, the way the main turn does.
#[test]
fn subagent_model_normalizes_on_deepseek_and_passes_through_elsewhere() {
    use crate::config::ApiProvider;
    let deepseek = Some(ApiProvider::Deepseek);
    assert_eq!(
        normalize_requested_subagent_model("  deepseek-v4-pro ", "model", deepseek).unwrap(),
        "deepseek-v4-pro"
    );
    assert_eq!(
        normalize_requested_subagent_model("deepseek-v4flash", "model", deepseek).unwrap(),
        "deepseek-v4-flash"
    );
    let foreign =
        normalize_requested_subagent_model("gpt-4o", "model", deepseek).expect_err("foreign id");
    assert!(
        foreign.to_string().contains("Invalid model"),
        "the DeepSeek provider refuses what it does not serve: {foreign}"
    );

    for provider in [
        ApiProvider::Moonshot,
        ApiProvider::Ollama,
        ApiProvider::Openai,
        ApiProvider::Anthropic,
    ] {
        assert_eq!(
            normalize_requested_subagent_model(" kimi-k2.6 ", "model", Some(provider)).unwrap(),
            "kimi-k2.6",
            "{provider:?} takes the id verbatim"
        );
    }
    assert_eq!(
        normalize_requested_subagent_model("llama3.1", "model", None).unwrap(),
        "llama3.1"
    );

    for provider in [deepseek, Some(ApiProvider::Moonshot), None] {
        let blank =
            normalize_requested_subagent_model("   ", "model", provider).expect_err("blank");
        assert!(blank.to_string().contains("cannot be blank"), "{blank}");
    }
}

/// Both call sites read the provider off the session runtime: the
/// `model` input of an `agent_open` request, and `[subagents.<role>] model`.
#[test]
fn subagent_model_call_sites_follow_the_session_provider() {
    use crate::config::ApiProvider;
    let input = json!({ "prompt": "map the repo", "model": "kimi-k2.6" });
    let request =
        parse_spawn_request_with_workspace(&input, Path::new("."), Some(ApiProvider::Moonshot))
            .expect("Moonshot takes the id its endpoint serves");
    assert_eq!(request.model.as_deref(), Some("kimi-k2.6"));
    let err =
        parse_spawn_request_with_workspace(&input, Path::new("."), Some(ApiProvider::Deepseek))
            .expect_err("DeepSeek refuses a foreign id");
    assert!(err.to_string().contains("Invalid model"), "{err}");

    let mut runtime = stub_runtime().with_api_provider(Some(ApiProvider::Moonshot));
    runtime
        .role_models
        .insert("default".to_string(), "kimi-k2.6".to_string());
    assert_eq!(
        configured_model_for_role_or_type(&runtime, None, &SubAgentType::General).unwrap(),
        Some("kimi-k2.6".to_string())
    );
    let mut runtime = stub_runtime().with_api_provider(Some(ApiProvider::Deepseek));
    runtime
        .role_models
        .insert("default".to_string(), "kimi-k2.6".to_string());
    let err = configured_model_for_role_or_type(&runtime, None, &SubAgentType::General)
        .expect_err("DeepSeek refuses a foreign role model");
    assert!(err.to_string().contains("subagents.default.model"), "{err}");
}

#[tokio::test]
async fn subagent_model_router_is_stubbed_and_system_prompt_honors_cost_saving() {
    // Under cfg(test) the router short-circuits: no client call, no
    // recommendation — the heuristic keeps deciding.
    let recommendation = subagent_model_router(&stub_runtime(), "classify me")
        .await
        .expect("test-mode router never errors");
    assert!(recommendation.is_none());

    let mut runtime = stub_runtime();
    runtime.auto_route.cost_saving = true;
    let prompt = subagent_router_system_prompt(&runtime);
    assert!(
        prompt.starts_with(SUBAGENT_ROUTER_SYSTEM_PROMPT),
        "base router prompt stays first"
    );
    assert!(
        prompt.len() > SUBAGENT_ROUTER_SYSTEM_PROMPT.len(),
        "cost-saving opt-in appends the main-turn addendum"
    );
    assert_eq!(
        subagent_router_system_prompt(&stub_runtime()),
        SUBAGENT_ROUTER_SYSTEM_PROMPT
    );
}

#[test]
fn message_response_text_joins_text_and_thinking_blocks() {
    let blocks = vec![
        ContentBlock::Text {
            text: "first".to_string(),
            cache_control: None,
        },
        ContentBlock::ToolUse {
            id: "call_1".to_string(),
            name: "read_file".to_string(),
            input: json!({}),
            caller: None,
        },
        ContentBlock::Thinking {
            thinking: "then".to_string(),
        },
    ];
    assert_eq!(message_response_text(&blocks), "first\nthen");
    assert_eq!(message_response_text(&[]), "");
}

#[test]
fn tool_result_block_text_prefers_content_then_falls_back_to_blocks() {
    assert_eq!(tool_result_block_text("primary", &None), "primary");
    assert_eq!(
        tool_result_block_text(
            "  ",
            &Some(vec![
                json!({"text": "line one"}),
                json!({"text": "line two"}),
                json!({"other": true}),
            ])
        ),
        "line one\nline two"
    );
    assert_eq!(tool_result_block_text("", &None), "");
}

#[test]
fn inline_report_summary_names_the_recovery_pointer() {
    let mut snapshot = make_snapshot(SubAgentStatus::Completed);
    snapshot.agent_type = SubAgentType::Explore;
    snapshot.steps_taken = 4;

    let with_handle =
        inline_report_summary(&snapshot, true, &Some("agent:t/full_transcript".into()));
    assert!(
        with_handle.contains("final report follows"),
        "{with_handle}"
    );
    assert!(
        with_handle.contains("handle_read 'agent:t/full_transcript'"),
        "{with_handle}"
    );
    assert!(with_handle.contains("explore"), "{with_handle}");

    let missing = inline_report_summary(&snapshot, false, &None);
    assert!(missing.contains("No final report text"), "{missing}");
    assert!(missing.contains("agent_eval id 'agent_test'"), "{missing}");
}

/// A journal that records the event labels it was handed.
#[derive(Debug)]
struct RecordingJournal(std::sync::Mutex<Vec<String>>);

#[async_trait]
impl ChildSessionJournal for RecordingJournal {
    async fn record(&self, event: ChildSessionEvent) {
        let label = match event {
            ChildSessionEvent::Started => "started".to_string(),
            ChildSessionEvent::Finished {
                status: ChildSessionStatus::Failed(message),
                ..
            } => format!("failed:{message}"),
            ChildSessionEvent::Finished { .. } => "finished:other".to_string(),
            _ => "other".to_string(),
        };
        self.0.lock().unwrap().push(label);
    }
}

#[tokio::test]
async fn close_child_journal_with_failure_records_started_then_failed() {
    // No journal wired: closing is a no-op, not an error.
    close_child_journal_with_failure(&None, "spawn refused").await;

    let recorder = Arc::new(RecordingJournal(std::sync::Mutex::new(Vec::new())));
    let journal: Arc<dyn ChildSessionJournal> = recorder.clone();
    close_child_journal_with_failure(&Some(journal), "requested unavailable tools").await;

    let events = recorder.0.lock().unwrap();
    assert_eq!(
        events.as_slice(),
        [
            "started".to_string(),
            "failed:requested unavailable tools".to_string()
        ],
        "a refused spawn still gets a durable Started → Failed pair"
    );
}

/// A factory that hands every child the one journal it was built with, so a
/// test holds the events a refused spawn writes.
#[derive(Debug)]
struct RecordingJournalFactory(Arc<dyn ChildSessionJournal>);

impl ChildSessionJournalFactory for RecordingJournalFactory {
    fn open(
        &self,
        _descriptor: ChildSessionDescriptor,
    ) -> Option<std::sync::Arc<dyn ChildSessionJournal>> {
        Some(self.0.clone())
    }
}

#[tokio::test]
async fn run_subagent_refuses_unavailable_tools_and_closes_the_journal() {
    let workspace = tempdir().expect("tempdir");
    let recorder = Arc::new(RecordingJournal(std::sync::Mutex::new(Vec::new())));
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(workspace.path().to_path_buf());
    runtime.child_journal_factory = Some(Arc::new(RecordingJournalFactory(recorder.clone())));
    // A child session is opened for a parent id: with none the factory is
    // never asked and there is no journal to close.
    runtime.parent_agent_id = Some("agent_parent".to_string());
    let (_input_tx, input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);

    // A requested tool the registry does not carry refuses the child before
    // any model call; the opened journal is closed with the terminal
    // failure so a catalog reader never sees a dangling child.
    let err = run_subagent(
        &runtime,
        "agent_refused".to_string(),
        SubAgentType::Custom,
        ChildSessionMode::OneShot,
        "map the repo".to_string(),
        make_assignment(),
        Some(vec!["no_such_tool".to_string()]),
        false,
        None,
        std::time::Instant::now(),
        DEFAULT_MAX_STEPS,
        input_rx,
    )
    .await
    .expect_err("unavailable tools must refuse the spawn");
    assert!(
        err.to_string()
            .contains("Sub-agent requested unavailable tools: no_such_tool"),
        "{err}"
    );
    // The journal the spawn opened is closed with the same cause.
    let events = recorder.0.lock().unwrap();
    assert_eq!(
        events.as_slice(),
        ["started".to_string(), format!("failed:{err}")],
        "a refused spawn leaves a durable Started -> Failed pair"
    );
}

/// `DelegatedTool` forwards the ToolSpec default probes to the inner tool
/// unchanged — the wrapper only re-owns approval and execution.
#[test]
fn delegated_tool_forwards_spec_default_probes_to_inner() {
    let inner_registry =
        make_test_registry(SubAgentType::General, Some(vec!["read_file".to_string()]));
    let inner = inner_registry
        .registry
        .get("read_file")
        .expect("read_file registered");

    // Wrap it exactly the way `into_surface` does for the shared turn loop.
    let delegated = DelegatedTool {
        inner: inner.clone(),
        policy: Arc::new(DelegationPolicy {
            agent_id: "agent_fwd".to_string(),
            agent_type: SubAgentType::General,
            allowed_tools: Some(vec!["read_file".to_string()]),
            auto_approve: false,
            path_ask: None,
            asks: std::sync::atomic::AtomicU64::new(0),
            ticket: None,
        }),
    };

    let context = ToolContext::new(PathBuf::from("."));
    let input = json!({ "path": "Cargo.toml" });

    // Identity probes pass straight through to the inner tool.
    assert_eq!(delegated.name(), inner.name());
    assert_eq!(delegated.description(), inner.description());
    assert_eq!(delegated.is_read_only(), inner.is_read_only());
    assert_eq!(delegated.is_sandboxable(), inner.is_sandboxable());
    assert_eq!(delegated.output_schema(), inner.output_schema());
    assert_eq!(
        delegated.validate_input(&input, &context).is_ok(),
        inner.validate_input(&input, &context).is_ok()
    );
}

#[tokio::test]
async fn send_input_delivers_to_running_agents_and_refuses_loudly() {
    let manager = shared_manager(4);
    let boot = manager.read().await.session_boot_id().to_string();

    // Unknown agent.
    let err = manager
        .write()
        .await
        .send_input("ghost", "hi".to_string())
        .expect_err("unknown agent");
    assert!(err.to_string().contains("not found"), "{err}");

    // Not running.
    insert_shared_agent(&manager, "agent_done", SubAgentStatus::Completed).await;
    let err = manager
        .write()
        .await
        .send_input("agent_done", "hi".to_string())
        .expect_err("completed agent cannot take input");
    assert!(err.to_string().contains("is not running"), "{err}");

    // Running with a held channel: delivered.
    let (agent, _rx) = live_agent_with_channel("agent_live", &boot, None);
    manager
        .write()
        .await
        .agents
        .insert("agent_live".to_string(), agent);
    manager
        .write()
        .await
        .send_input("agent_live", "steer left".to_string())
        .expect("running agent accepts input");

    // Queue full: the capacity bound is a loud refusal, not a silent drop.
    let (agent, _rx_full) = live_agent_with_channel("agent_full", &boot, None);
    manager
        .write()
        .await
        .agents
        .insert("agent_full".to_string(), agent);
    {
        let mut guard = manager.write().await;
        for i in 0..CHILD_INPUT_CAPACITY {
            guard
                .send_input("agent_full", format!("msg {i}"))
                .expect("capacity allows this many");
        }
        let err = guard
            .send_input("agent_full", "one too many".to_string())
            .expect_err("capacity bound must refuse");
        assert!(
            err.to_string()
                .contains(&format!("{CHILD_INPUT_CAPACITY} unread inputs")),
            "{err}"
        );
    }

    // Closed channel (receiver dropped): the child has ended.
    insert_shared_agent(&manager, "agent_ended", SubAgentStatus::Running).await;
    let err = manager
        .write()
        .await
        .send_input("agent_ended", "anyone?".to_string())
        .expect_err("closed channel must refuse");
    assert!(err.to_string().contains("Failed to send input"), "{err}");
}

#[tokio::test]
async fn cancel_transitions_running_agents_and_reports_unknown_ids() {
    let manager = shared_manager(4);
    let boot = manager.read().await.session_boot_id().to_string();

    let err = manager
        .write()
        .await
        .cancel("ghost")
        .expect_err("unknown id");
    assert!(err.to_string().contains("not found"), "{err}");

    let (agent, _rx) = live_agent_with_channel("agent_live", &boot, None);
    manager
        .write()
        .await
        .agents
        .insert("agent_live".to_string(), agent);

    let snapshot = manager
        .write()
        .await
        .cancel("agent_live")
        .expect("running agent is cancellable");
    assert_eq!(snapshot.status, SubAgentStatus::Cancelled);

    // Cancelling a terminal agent is a no-op that still returns the snapshot.
    let again = manager
        .write()
        .await
        .cancel("agent_live")
        .expect("idempotent");
    assert_eq!(again.status, SubAgentStatus::Cancelled);
}

#[tokio::test]
async fn resume_errors_refuses_under_capacity_and_restarts_to_completion() {
    use codesmith_agent_runtime::test_support::mock_llm::{MockLlmClient, canned};

    let workspace = tempdir().expect("tempdir");
    let mock = Arc::new(MockLlmClient::new(vec![canned::simple_text_turn(
        "resumed done",
    )]));
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(workspace.path().to_path_buf());
    runtime.context.auto_approve = true;
    runtime.client = mock.clone();
    let manager = runtime.manager.clone();
    let boot = manager.read().await.session_boot_id().to_string();

    // Unknown agent.
    let err = manager
        .write()
        .await
        .resume(manager.clone(), runtime.clone(), "ghost")
        .expect_err("unknown id");
    assert!(err.to_string().contains("not found"), "{err}");

    // A still-running agent resumes to itself without spawning.
    let live_id = manager
        .write()
        .await
        .insert_test_live_agent("agent_hot".to_string(), make_assignment());
    let snapshot = manager
        .write()
        .await
        .resume(manager.clone(), runtime.clone(), &live_id)
        .expect("running agent returns its snapshot");
    assert_eq!(snapshot.status, SubAgentStatus::Running);

    // Capacity: a single live agent fills a max-1 manager, so a completed
    // peer cannot be resumed into it.
    {
        let tight = shared_manager(1);
        let held = tight
            .write()
            .await
            .insert_test_live_agent("agent_slot".to_string(), make_assignment());
        insert_shared_agent(&tight, "agent_cold", SubAgentStatus::Completed).await;
        let err = tight
            .write()
            .await
            .resume(tight.clone(), runtime.clone(), "agent_cold")
            .expect_err("limit reached");
        assert!(err.to_string().contains("Sub-agent limit reached"), "{err}");
        tight.write().await.abort_test_agent(&held);
    }

    // Happy path: a completed agent with memory restarts and finishes on the
    // canned client.
    let (input_tx, _input_rx) = mpsc::channel(CHILD_INPUT_CAPACITY);
    let mut agent = SubAgent::new(
        "agent_restart".to_string(),
        SubAgentType::General,
        "original objective".to_string(),
        make_assignment(),
        Some("deepseek-v4-flash".to_string()),
        None,
        Some(vec!["read_file".to_string()]),
        input_tx,
        boot,
    );
    agent.status = SubAgentStatus::Completed;
    agent.result = Some("first run".to_string());
    agent.agent_memory = Some(AgentMemoryMetadata {
        agent_type: "general".to_string(),
        scope: AgentMemoryScope::Project,
        dir: workspace.path().join("mem"),
    });
    manager
        .write()
        .await
        .agents
        .insert("agent_restart".to_string(), agent);

    let snapshot = manager
        .write()
        .await
        .resume(manager.clone(), runtime.clone(), "agent_restart")
        .expect("completed agent restarts");
    assert_eq!(snapshot.status, SubAgentStatus::Running);

    let terminal = wait_until_terminal(&manager, "agent_restart").await;
    assert_eq!(terminal.status, SubAgentStatus::Completed, "{terminal:?}");
    assert_eq!(terminal.result.as_deref(), Some("resumed done"));

    manager.write().await.abort_test_agent(&live_id);
}

#[tokio::test]
async fn wait_for_agents_any_short_circuits_and_all_times_out() {
    let manager = shared_manager(4);
    let boot = manager.read().await.session_boot_id().to_string();
    insert_shared_agent(&manager, "agent_done", SubAgentStatus::Completed).await;
    let (agent, _rx) = live_agent_with_channel("agent_live", &boot, None);
    manager
        .write()
        .await
        .agents
        .insert("agent_live".to_string(), agent);

    // Any: one terminal agent satisfies the wait immediately.
    let (snapshots, timed_out) = wait_for_agents(
        &manager,
        &["agent_done".to_string(), "agent_live".to_string()],
        WaitMode::Any,
        Duration::from_millis(50),
    )
    .await
    .expect("any-mode wait succeeds");
    assert!(!timed_out);
    assert_eq!(snapshots[0].status, SubAgentStatus::Completed);

    // All: the still-running agent holds it past the deadline.
    let (snapshots, timed_out) = wait_for_agents(
        &manager,
        &["agent_done".to_string(), "agent_live".to_string()],
        WaitMode::All,
        Duration::from_millis(50),
    )
    .await
    .expect("all-mode wait still returns snapshots");
    assert!(timed_out);
    assert_eq!(snapshots.len(), 2);

    // A missing id fails the wait instead of hanging on it.
    let err = wait_for_agents(
        &manager,
        &["ghost".to_string()],
        WaitMode::Any,
        Duration::from_millis(50),
    )
    .await
    .expect_err("unknown id");
    assert!(!err.to_string().is_empty());
}

/// A runtime whose client is a canned mock: children complete in one turn
/// with `text` as the final answer. No network, no live engine.
fn mock_child_runtime(text: &str) -> (SubAgentRuntime, tempfile::TempDir) {
    use codesmith_agent_runtime::test_support::mock_llm::{MockLlmClient, canned};

    let workspace = tempdir().expect("tempdir");
    let mock = Arc::new(MockLlmClient::new(vec![canned::simple_text_turn(text)]));
    let mut runtime = stub_runtime();
    runtime.context = ToolContext::new(workspace.path().to_path_buf());
    runtime.context.auto_approve = true;
    runtime.client = mock;
    (runtime, workspace)
}

#[tokio::test]
async fn spawn_background_wrapper_completes_and_assigns_a_smith_name() {
    let (runtime, _workspace) = mock_child_runtime("background done");
    let manager_handle = runtime.manager.clone();

    let snapshot = {
        let mut manager = manager_handle.write().await;
        manager
            .spawn_background(
                manager_handle.clone(),
                runtime,
                SubAgentType::Explore,
                "scan the tree".to_string(),
                None,
            )
            .expect("spawn_background accepts the plain five-arg form")
    };
    assert_eq!(snapshot.status, SubAgentStatus::Running);
    assert!(
        snapshot.nickname.is_some(),
        "an un-named spawn gets a deterministic smith nickname"
    );

    let terminal = wait_until_terminal(&manager_handle, &snapshot.agent_id).await;
    assert_eq!(terminal.status, SubAgentStatus::Completed, "{terminal:?}");
    assert_eq!(terminal.result.as_deref(), Some("background done"));
}

#[tokio::test]
async fn legacy_manager_tools_execute_against_real_agents() {
    let manager = shared_manager(8);
    let boot = manager.read().await.session_boot_id().to_string();
    insert_shared_agent(&manager, "agent_done", SubAgentStatus::Completed).await;
    let (agent, _rx) = live_agent_with_channel("agent_live", &boot, None);
    manager
        .write()
        .await
        .agents
        .insert("agent_live".to_string(), agent);
    let (closer, _closer_rx) = live_agent_with_channel("agent_closer", &boot, Some("close-me"));
    manager
        .write()
        .await
        .agents
        .insert("agent_closer".to_string(), closer);

    let context = ToolContext::new(PathBuf::from("."));

    // agent_result: no-block fetch, unknown id, and a block=true timeout on
    // a running agent.
    let result_tool = AgentResultTool::new(manager.clone());
    let result = result_tool
        .execute(json!({ "id": "agent_done" }), &context)
        .await
        .expect("completed agent resolves");
    assert!(result.content.contains("agent_done"), "{}", result.content);
    assert!(
        result_tool
            .execute(json!({ "agent_id": "ghost" }), &context)
            .await
            .is_err(),
        "unknown id must fail"
    );
    let blocked = result_tool
        .execute(
            json!({ "agent_id": "agent_live", "block": true, "timeout_ms": 1 }),
            &context,
        )
        .await
        .expect("blocked wait still returns the snapshot");
    let metadata = blocked.metadata.expect("timeout metadata");
    assert_eq!(metadata["timed_out"], true);
    assert_eq!(
        metadata["timeout_ms"], 1_000,
        "tool-level clamp floor is 1s"
    );

    // agent_send_input: canonical name is clean, alias carries the notice.
    manager
        .write()
        .await
        .send_input("agent_live", "seed".to_string())
        .expect("seed message");
    let canonical = AgentSendInputTool::new(manager.clone(), "agent_send_input");
    let result = canonical
        .execute(
            json!({ "agent_id": "agent_live", "message": "status?" }),
            &context,
        )
        .await
        .expect("canonical send_input runs");
    assert!(
        result
            .metadata
            .as_ref()
            .is_none_or(|m| m.get("_deprecation").is_none()),
        "canonical name carries no deprecation notice"
    );
    let alias = AgentSendInputTool::new(manager.clone(), "send_input");
    let result = alias
        .execute(
            json!({ "agent_id": "agent_live", "message": "status?" }),
            &context,
        )
        .await
        .expect("alias still executes");
    assert_eq!(
        result.metadata.expect("notice attached")["_deprecation"]["use_instead"],
        "agent_send_input"
    );

    // agent_assign: objective update reaches a running agent.
    let result = AgentAssignTool::new(manager.clone(), "agent_assign")
        .execute(
            json!({ "agent_id": "agent_live", "objective": "refocus on tests" }),
            &context,
        )
        .await
        .expect("assign runs");
    assert!(
        result.content.contains("refocus on tests"),
        "{}",
        result.content
    );

    // agent_wait: named ids resolve to per-id status.
    let result = AgentWaitTool::new(manager.clone(), "agent_wait")
        .execute(json!({ "ids": ["agent_done"] }), &context)
        .await
        .expect("wait on a terminal id returns immediately");
    let metadata = result.metadata.expect("wait metadata");
    assert_eq!(metadata["status"], "Completed");
    assert_eq!(metadata["wait_mode"], "any");
    assert_eq!(metadata["status_by_id"]["agent_done"], "completed");

    // agent_cancel: the running agent lands in Cancelled.
    let result = AgentCancelTool::new(manager.clone())
        .execute(json!({ "agent_id": "agent_live" }), &context)
        .await
        .expect("cancel runs");
    assert!(result.content.contains("Cancelled"), "{}", result.content);
    assert!(
        AgentCancelTool::new(manager.clone())
            .execute(json!({}), &context)
            .await
            .is_err(),
        "missing agent_id must fail"
    );

    // agent_list: current-session completed agents stay visible.
    let result = AgentListTool::new(manager.clone())
        .execute(json!({ "include_archived": true }), &context)
        .await
        .expect("list runs");
    assert!(result.content.contains("agent_done"), "{}", result.content);

    // agent_close resolves by session name and cancels.
    let result = AgentCloseTool::new(manager.clone())
        .execute(json!({ "name": "close-me" }), &context)
        .await
        .expect("close by session name");
    assert!(
        result.content.contains("agent_closer"),
        "{}",
        result.content
    );
    let status = manager
        .read()
        .await
        .get_result("agent_closer")
        .expect("closer");
    assert_eq!(status.status, SubAgentStatus::Cancelled);
    assert!(
        AgentCloseTool::new(manager.clone())
            .execute(json!({ "name": "no-such-session" }), &context)
            .await
            .is_err(),
        "unknown session name must fail"
    );

    // agent_wait with no ids and nothing left running: empty wait, mode label.
    let result = AgentWaitTool::new(manager.clone(), "agent_wait")
        .execute(json!({}), &context)
        .await
        .expect("empty wait succeeds");
    let metadata = result.metadata.expect("empty-wait metadata");
    assert_eq!(metadata["waited_ids"].as_array().map(Vec::len), Some(0));
    assert_eq!(metadata["status"], "Completed");
    assert_eq!(metadata["wait_mode"], "any");

    // resume_agent: unknown id fails through the tool surface.
    assert!(
        AgentResumeTool::new(manager.clone(), stub_runtime())
            .execute(json!({ "id": "ghost" }), &context)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn subagent_run_tool_runs_foreground_inline_and_background_async() {
    let (runtime, workspace) = mock_child_runtime("inline report text");
    let manager = runtime.manager.clone();
    let tool = SubagentRunTool::new(manager.clone(), runtime.clone());
    let context = ToolContext::new(workspace.path().to_path_buf());

    // Foreground: blocks until the child finishes and returns its report.
    let result = tool
        .execute(json!({ "prompt": "say the line" }), &context)
        .await
        .expect("foreground run completes");
    assert!(
        result.content.contains("inline report text"),
        "inline report: {}",
        result.content
    );
    let metadata = result.metadata.expect("provenance metadata");
    assert_eq!(metadata["report_source"], "child_final_text");
    assert_eq!(metadata["report_available"], true);
    assert!(
        metadata["agent_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );

    // Background: returns an agent id immediately, finishes async.
    let (bg_runtime, bg_workspace) = mock_child_runtime("bg report text");
    let bg_manager = bg_runtime.manager.clone();
    let bg_tool = SubagentRunTool::new(bg_manager.clone(), bg_runtime);
    let result = bg_tool
        .execute(
            json!({ "prompt": "bg line", "run_in_background": true }),
            &ToolContext::new(bg_workspace.path().to_path_buf()),
        )
        .await
        .expect("background spawn accepted");
    let spawned: Value =
        serde_json::from_str(&result.content).expect("background result is snapshot json");
    let agent_id = spawned["agent_id"].as_str().expect("agent_id").to_string();
    let terminal = wait_until_terminal(&bg_manager, &agent_id).await;
    assert_eq!(terminal.status, SubAgentStatus::Completed, "{terminal:?}");
    assert_eq!(terminal.result.as_deref(), Some("bg report text"));
}

#[tokio::test]
async fn agent_open_and_tool_agent_execute_spawn_real_sessions() {
    let (runtime, workspace) = mock_child_runtime("open done");
    let manager = runtime.manager.clone();
    let context = ToolContext::new(workspace.path().to_path_buf());

    let result = AgentOpenTool::new(manager.clone(), runtime.clone())
        .execute(json!({ "prompt": "map it" }), &context)
        .await
        .expect("agent_open executes");
    let metadata = result.metadata.expect("projection metadata");
    assert_eq!(metadata["context_mode"], "fresh");
    assert_eq!(metadata["terminal"], false);
    let opened: Value = serde_json::from_str(&result.content).expect("projection json");
    let open_id = opened["agent_id"].as_str().expect("agent_id").to_string();
    let terminal = wait_until_terminal(&manager, &open_id).await;
    assert_eq!(terminal.status, SubAgentStatus::Completed, "{terminal:?}");

    // tool_agent forwards through the same runtime with its type forced.
    let (ta_runtime, ta_workspace) = mock_child_runtime("fast lane done");
    let ta_manager = ta_runtime.manager.clone();
    let result = ToolAgentTool::new(ta_manager.clone(), ta_runtime)
        .execute(
            json!({ "prompt": "ocr the chart" }),
            &ToolContext::new(ta_workspace.path().to_path_buf()),
        )
        .await
        .expect("tool_agent executes");
    let spawned: Value = serde_json::from_str(&result.content).expect("snapshot json");
    assert_eq!(spawned["snapshot"]["agent_type"], "tool_agent");
    let ta_id = spawned["agent_id"].as_str().expect("agent_id").to_string();
    let terminal = wait_until_terminal(&ta_manager, &ta_id).await;
    assert_eq!(terminal.status, SubAgentStatus::Completed, "{terminal:?}");
}

#[tokio::test]
async fn delegate_to_agent_wraps_a_forked_spawn_in_a_deprecation_notice() {
    let (runtime, workspace) = mock_child_runtime("delegated done");
    let manager = runtime.manager.clone();
    let tool = DelegateToAgentTool::new(manager.clone(), runtime);
    let context = ToolContext::new(workspace.path().to_path_buf());

    let result = tool
        .execute(json!({ "objective": "continue this work" }), &context)
        .await
        .expect("delegate executes through agent_spawn");
    let metadata = result.metadata.expect("deprecation notice present");
    assert_eq!(metadata["_deprecation"]["this_tool"], "delegate_to_agent");
    assert_eq!(metadata["_deprecation"]["use_instead"], "agent_spawn");

    let spawned: Value = serde_json::from_str(&result.content).expect("snapshot json");
    assert_eq!(
        spawned["fork_context"], true,
        "delegation defaults to a forked child"
    );
    let agent_id = spawned["agent_id"].as_str().expect("agent_id").to_string();
    let terminal = wait_until_terminal(&manager, &agent_id).await;
    assert_eq!(terminal.status, SubAgentStatus::Completed, "{terminal:?}");
}

#[tokio::test]
async fn spawn_team_teammate_requires_an_attached_team_runtime() {
    let spawn_request = SpawnRequest {
        session_name: None,
        prompt: "join the team".to_string(),
        agent_type: SubAgentType::Team,
        assignment: make_assignment(),
        allowed_tools: None,
        model: None,
        cwd: None,
        resident_file: None,
        fork_context: false,
        max_depth: None,
        memory: None,
        team_name: None,
    };
    let manager = shared_manager(2);

    // The dispatcher refuses without a team context, whichever backend the
    // host environment would pick.
    let err = spawn_team_teammate(
        manager.clone(),
        stub_runtime(),
        spawn_request.clone(),
        None,
        "join the team".to_string(),
        None,
    )
    .await
    .expect_err("team runtime must be attached");
    assert!(
        err.to_string()
            .contains("AgentTeams runtime is not attached"),
        "{err}"
    );

    let err = spawn_team_teammate_in_process(
        manager.clone(),
        stub_runtime(),
        spawn_request.clone(),
        None,
        "join the team".to_string(),
        None,
    )
    .await
    .expect_err("in-process teammate needs a team context");
    assert!(
        err.to_string()
            .contains("AgentTeams runtime is not attached"),
        "{err}"
    );

    let err = spawn_team_teammate_in_pane(
        crate::tools::team::backend::BackendKind::Tmux,
        stub_runtime(),
        spawn_request,
        None,
        "join the team".to_string(),
        None,
    )
    .await
    .expect_err("pane teammate needs a team context before any tmux call");
    assert!(
        err.to_string()
            .contains("AgentTeams runtime is not attached"),
        "{err}"
    );
}
