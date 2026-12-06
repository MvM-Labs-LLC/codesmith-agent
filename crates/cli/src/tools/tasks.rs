//! Durable task, gate, and PR-attempt tools.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use async_trait::async_trait;
use chrono::Utc;
use codesmith_agent_runtime::tools::tool_catalog::{
    EXEC_SHELL_WAIT_NAME, TASK_CREATE_NAME, TASK_LIST_NAME, TASK_READ_NAME, TASK_SHELL_START_NAME,
    TASK_SHELL_WAIT_NAME,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::task_manager::{
    NewTaskRequest, TaskArtifactRef, TaskAttemptRecord, TaskGateRecord, TaskRecord,
};
use crate::tools::shell::{ExecShellTool, ShellStatus, ShellWaitTool};
use crate::tools::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec,
    optional_bool, optional_str, optional_u64, required_str,
};
use codesmith_agent_runtime::command_safety::{SafetyLevel, analyze_command, is_read_only_command};
use codesmith_agent_runtime::dependencies::ExternalTool;
use codesmith_agent_runtime::execpolicy::{ExecPolicyDecision, load_default_policy};
use codesmith_agent_runtime::features::Feature;

const MAX_SUMMARY_CHARS: usize = 900;
const DEFAULT_GATE_TIMEOUT_MS: u64 = 120_000;
const MAX_GATE_TIMEOUT_MS: u64 = 600_000;

pub struct TaskCreateTool;
pub struct TaskListTool;
pub struct TaskReadTool;
pub struct TaskCancelTool;
pub struct TaskGateRunTool;
pub struct TaskStopTool;
pub struct TaskShellStartTool;
pub struct TaskShellWaitTool;
pub struct PrAttemptRecordTool;
pub struct PrAttemptListTool;
pub struct PrAttemptReadTool;
pub struct PrAttemptPreflightTool;

#[async_trait]
impl ToolSpec for TaskCreateTool {
    fn name(&self) -> &'static str {
        TASK_CREATE_NAME
    }

    fn description(&self) -> &'static str {
        "Create/enqueue a durable background task through TaskManager. Durable tasks are restart-aware executable work, distinct from sub-agents."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": { "type": "string", "description": "Work prompt for the durable task." },
                "model": { "type": "string" },
                "workspace": { "type": "string", "description": "Workspace path; defaults to current workspace." },
                "mode": { "type": "string", "enum": ["agent", "plan", "yolo"] },
                "allow_shell": { "type": "boolean" },
                "trust_mode": { "type": "boolean" },
                "auto_approve": { "type": "boolean" }
            },
            "required": ["prompt"],
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::RequiresApproval]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Required
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let manager = context
            .runtime
            .task_manager
            .as_ref()
            .ok_or_else(|| ToolError::not_available("TaskManager is not attached"))?;
        let workspace = optional_str(&input, "workspace")
            .map(PathBuf::from)
            .unwrap_or_else(|| context.workspace.clone());
        let req = NewTaskRequest {
            prompt: required_str(&input, "prompt")?.to_string(),
            model: optional_str(&input, "model").map(ToString::to_string),
            workspace: Some(workspace),
            mode: optional_str(&input, "mode").map(ToString::to_string),
            allow_shell: input.get("allow_shell").and_then(Value::as_bool),
            trust_mode: input.get("trust_mode").and_then(Value::as_bool),
            auto_approve: input.get("auto_approve").and_then(Value::as_bool),
        };
        let task = manager
            .add_task(req)
            .await
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        task_result("task_create", &task)
    }
}

#[async_trait]
impl ToolSpec for TaskListTool {
    fn name(&self) -> &'static str {
        TASK_LIST_NAME
    }

    fn description(&self) -> &'static str {
        "List recent durable tasks with status, linked thread/turn ids, and concise summaries."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 20 }
            },
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let manager = context
            .runtime
            .task_manager
            .as_ref()
            .ok_or_else(|| ToolError::not_available("TaskManager is not attached"))?;
        let limit = optional_u64(&input, "limit", 20)?.clamp(1, 100) as usize;
        let tasks = manager.list_tasks(Some(limit)).await;
        ToolResult::json(&json!({
            "summary": format!("{} durable task(s)", tasks.len()),
            "tasks": tasks,
        }))
        .map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

#[async_trait]
impl ToolSpec for TaskReadTool {
    fn name(&self) -> &'static str {
        TASK_READ_NAME
    }

    fn description(&self) -> &'static str {
        "Read durable task detail including timeline, checklist, gate evidence, artifacts, and PR attempts."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": { "type": "string", "description": "Full task id or unambiguous prefix." }
            },
            "required": ["task_id"],
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let manager = context
            .runtime
            .task_manager
            .as_ref()
            .ok_or_else(|| ToolError::not_available("TaskManager is not attached"))?;
        let task = manager
            .get_task(required_str(&input, "task_id")?)
            .await
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        task_result("task_read", &task)
    }
}

#[async_trait]
impl ToolSpec for TaskCancelTool {
    fn name(&self) -> &'static str {
        "task_cancel"
    }

    fn description(&self) -> &'static str {
        "Cancel a queued or running durable task through TaskManager. Requires approval because it changes work state."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": { "type": "string", "description": "Full task id or unambiguous prefix." }
            },
            "required": ["task_id"],
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::RequiresApproval]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Required
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let manager = context
            .runtime
            .task_manager
            .as_ref()
            .ok_or_else(|| ToolError::not_available("TaskManager is not attached"))?;
        let task = manager
            .cancel_task(required_str(&input, "task_id")?)
            .await
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        task_result("task_cancel", &task)
    }
}

#[async_trait]
impl ToolSpec for TaskStopTool {
    fn name(&self) -> &'static str {
        "task_stop"
    }

    fn description(&self) -> &'static str {
        "Stop a running background task, worker, teammate, shell job, or durable task. Accepts unified background task ids, agent ids/session names, teammate names, shell task ids, and durable task ids."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Task, worker, agent, teammate, shell, or durable id/name to stop." },
                "task_id": { "type": "string", "description": "Alias for id." },
                "agent_id": { "type": "string", "description": "Alias for id." },
                "name": { "type": "string", "description": "Alias for id." },
                "reason": { "type": "string", "description": "Optional reason recorded in task metadata when applicable." }
            },
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::RequiresApproval]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Required
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let target = input
            .get("id")
            .or_else(|| input.get("task_id"))
            .or_else(|| input.get("agent_id"))
            .or_else(|| input.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| ToolError::missing_field("id"))?;
        let reason = optional_str(&input, "reason").map(str::to_string);

        if let Some(registry) = context.runtime.background_task_registry.as_ref() {
            let background_id = if registry.get_task(target).await.is_some() {
                Some(target.to_string())
            } else {
                registry
                    .list_tasks()
                    .await
                    .into_iter()
                    .find(|task| task.source_id == target)
                    .map(|task| task.id)
            };
            if let Some(background_id) = background_id {
                registry
                    .cancel_task(&background_id)
                    .await
                    .map_err(|e| ToolError::execution_failed(e.to_string()))?;
                return Ok(ToolResult::success(format!(
                    "Stopped background task: {background_id}"
                ))
                .with_metadata(json!({
                    "target": target,
                    "background_task_id": background_id,
                    "kind": "background_task",
                    "stopped": true
                })));
            }
        }

        if let Some(team_context) = context.runtime.team_context.as_ref() {
            let mut slot = team_context.lock().await;
            if let Some(ctx) = slot.as_mut()
                && (ctx.teammate_cancel_tokens.contains_key(target)
                    || ctx.teammates.values().any(|info| info.name == target))
            {
                if let Some(token) = ctx.teammate_cancel_tokens.remove(target) {
                    token.cancel();
                }
                let teammate_ids = ctx
                    .teammates
                    .iter()
                    .filter_map(|(id, info)| (info.name == target).then_some(id.clone()))
                    .collect::<Vec<_>>();
                for id in teammate_ids {
                    ctx.teammates.remove(&id);
                }
                let mut metadata = json!({
                    "stopped_by": "task_stop",
                    "stopped_at": Utc::now().to_rfc3339(),
                });
                if let Some(reason) = reason.clone() {
                    metadata["reason"] = json!(reason);
                }
                // Capture everything the tail needs, then DROP the
                // team_context guard before taking the task lock: holding
                // both nested locks (plus the sync fs I/O under them)
                // stalls all team operations and invites lock-order
                // inversion.
                let task_mgr = ctx.task_v2_manager.clone();
                let team_name = ctx.team_name.clone();
                drop(slot);
                // The task store and the roster are flock-guarded file
                // work: the whole release runs on the blocking pool.
                let (target_owned, team_owned) = (target.to_string(), team_name.clone());
                let released = tokio::task::spawn_blocking(move || {
                    {
                        let mut task_mgr = task_mgr.lock().unwrap_or_else(|e| e.into_inner());
                        if let Ok(tasks) = task_mgr.list_tasks() {
                            for task in tasks {
                                if task.owner.as_deref() == Some(target_owned.as_str()) {
                                    // Only in-flight work goes back to the pool.
                                    // Resetting every owned task re-queued the
                                    // teammate's completed tasks, and the next
                                    // idle teammate redid them.
                                    let status = (task.status
                                        == crate::tools::task_v2::TaskV2Status::InProgress)
                                        .then_some(crate::tools::task_v2::TaskV2Status::Pending);
                                    let _ = task_mgr.update_task(
                                        &task.id,
                                        status,
                                        None,
                                        None,
                                        None,
                                        None,
                                        Some(metadata.clone()),
                                        None,
                                        None,
                                    );
                                }
                            }
                        }
                        let _ = task_mgr.unassign_teammate_tasks(&target_owned);
                    }
                    // One locked read-modify-write: an unguarded
                    // read→set_inactive→write could erase a concurrent roster
                    // change from another agent process.
                    crate::tools::team::with_team_file(&team_owned, |team_file| {
                        crate::tools::team::set_member_inactive(team_file, &target_owned)
                    })
                })
                .await;
                match released {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => crate::logging::warn(format!(
                        "failed to mark teammate '{target}' inactive in '{team_name}': {err:#}"
                    )),
                    Err(err) => crate::logging::warn(format!(
                        "failed to release the tasks of teammate '{target}': worker failed: {err}"
                    )),
                }
                return Ok(ToolResult::success(format!("Stopped teammate: {target}"))
                    .with_metadata(json!({
                        "target": target,
                        "kind": "teammate",
                        "stopped": true
                    })));
            }
        }

        match context.shell_manager.kill(target) {
            Ok(result) => {
                return Ok(ToolResult::success(format!("Stopped shell task: {target}"))
                    .with_metadata(json!({
                        "target": target,
                        "kind": "shell",
                        "stopped": true,
                        "result": result
                    })));
            }
            // "Not found" is the expected miss — fall through to the
            // durable-task cancel below. Any other failure (signal/IO
            // problem, poisoned manager mutex) used to be silently
            // discarded and reported as "No running task found", hiding
            // the real reason the stop failed.
            Err(err) if !is_shell_task_not_found(&err) => {
                return Err(ToolError::execution_failed(format!(
                    "failed to stop shell task '{target}': {err}"
                )));
            }
            Err(_) => {}
        }

        if let Some(manager) = context.runtime.task_manager.as_ref() {
            // "Not found" is the expected miss — fall through to the summary
            // error. An ambiguous prefix or a failed persist is a real
            // failure and must not read as "No running task found".
            match manager.cancel_task(target).await {
                Ok(task) => return task_result("task_stop", &task),
                Err(err) if err.to_string().contains("Task not found") => {}
                Err(err) => {
                    return Err(ToolError::execution_failed(format!(
                        "failed to stop durable task '{target}': {err}"
                    )));
                }
            }
        }

        Err(ToolError::execution_failed(format!(
            "No running task, worker, teammate, shell job, or durable task found for '{target}'"
        )))
    }
}

#[async_trait]
impl ToolSpec for TaskGateRunTool {
    fn name(&self) -> &'static str {
        "task_gate_run"
    }

    fn description(&self) -> &'static str {
        "Run an approved verification gate command and return structured evidence. When inside a durable task, the gate result and log artifact are attached to that task."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "gate": {
                    "type": "string",
                    "enum": ["fmt", "check", "clippy", "test", "custom"],
                    "description": "Gate category."
                },
                "command": { "type": "string", "description": "Command to run." },
                "cwd": { "type": "string", "description": "Optional working directory within the workspace." },
                "timeout_ms": { "type": "integer", "minimum": 1000, "maximum": 600000 }
            },
            "required": ["gate", "command"],
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![
            ToolCapability::ExecutesCode,
            ToolCapability::RequiresApproval,
        ]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Required
    }

    /// A command that only reads is not the gate: it changes nothing the
    /// user would be approving, so it runs unasked (a `git diff | grep` for a
    /// line the model was about to quote used to stop the turn for an
    /// answer). Everything else keeps the gate — a verification command
    /// executes whatever the workspace says it does, and the run also writes
    /// the gate's log artifact and durable-task record.
    ///
    /// Known limitations: an execpolicy rule is honored only as far as this
    /// tool ever honored it — `ask` and `deny` both keep the question in
    /// front of the user; a `deny` has never blocked the run outright, the
    /// user's answer did. The policy load runs inline here, by trait.
    fn approval_requirement_for_input(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> ApprovalRequirement {
        let Some(command) = optional_str(input, "command") else {
            return ApprovalRequirement::Required;
        };
        if !is_read_only_command(command) {
            return ApprovalRequirement::Required;
        }
        // The classification does not outrank a rule that names this
        // command, the way `exec_shell`'s sandbox auto-allow does not.
        if context.features.enabled(Feature::ExecPolicy)
            && let Ok(Some(policy)) = load_default_policy()
            && !matches!(policy.evaluate(command), ExecPolicyDecision::Allow)
        {
            return ApprovalRequirement::Required;
        }
        ApprovalRequirement::Auto
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let gate = required_str(&input, "gate")?.to_string();
        let command = required_str(&input, "command")?.to_string();
        let timeout_ms = optional_u64(&input, "timeout_ms", DEFAULT_GATE_TIMEOUT_MS)?
            .clamp(1_000, MAX_GATE_TIMEOUT_MS);
        let cwd = resolve_cwd(context, optional_str(&input, "cwd"))?;

        let safety = analyze_command(&command);
        // The dangerous-command classification blocks unconditionally:
        // `auto_approve` may skip ordinary confirmations, never this guard.
        if matches!(safety.level, SafetyLevel::Dangerous) {
            return Ok(ToolResult::error(format!(
                "BLOCKED: gate command classified dangerous: {}",
                safety.reasons.join("; ")
            ))
            .with_metadata(json!({
                "safety_level": "dangerous",
                "blocked": true,
                "reasons": safety.reasons,
            })));
        }

        let started = Instant::now();
        // Route through the session ShellManager: sandbox decision, env
        // allowlist (children no longer inherit every parent env var —
        // including API keys), a non-login shell, and process-group kill on
        // timeout (the previous tokio timeout abandoned the child running).
        // The manager API is synchronous and blocks up to the timeout, so
        // keep it off the async worker.
        let manager = context.shell_manager.clone();
        let cwd_str = cwd.to_string_lossy().to_string();
        let sandbox_runtime = context.sandbox_runtime.clone();
        let command_for_spawn = command.clone();
        let spawn = tokio::task::spawn_blocking(move || {
            manager.set_sandbox_runtime(sandbox_runtime);
            manager.execute_with_options_env(
                &command_for_spawn,
                Some(&cwd_str),
                timeout_ms,
                false,
                None,
                false,
                None,
                HashMap::new(),
            )
        })
        .await;

        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let (exit_code, stdout, stderr, timed_out, spawn_error, sandboxed, sandbox_backend) =
            match spawn {
                Ok(Ok(result)) => {
                    let timed_out = matches!(result.status, ShellStatus::TimedOut);
                    let spawn_error = if result.sandbox_denied {
                        result
                            .sandbox_unavailable_reason
                            .or_else(|| Some("sandbox denied execution".to_string()))
                    } else {
                        None
                    };
                    (
                        result.exit_code,
                        result.stdout,
                        result.stderr,
                        timed_out,
                        spawn_error,
                        result.sandboxed,
                        result.sandbox_backend,
                    )
                }
                Ok(Err(err)) => (
                    None,
                    String::new(),
                    String::new(),
                    false,
                    Some(err.to_string()),
                    false,
                    None,
                ),
                Err(join_err) => (
                    None,
                    String::new(),
                    String::new(),
                    false,
                    Some(format!("gate worker task failed: {join_err}")),
                    false,
                    None,
                ),
            };

        let full_log = format!(
            "$ {command}\n\n[stdout]\n{stdout}\n\n[stderr]\n{stderr}\n{}",
            spawn_error
                .as_ref()
                .map(|e| format!("\n[spawn_error]\n{e}\n"))
                .unwrap_or_default()
        );
        let summary_source = if !stderr.trim().is_empty() {
            stderr.as_str()
        } else if !stdout.trim().is_empty() {
            stdout.as_str()
        } else {
            spawn_error.as_deref().unwrap_or("(no output)")
        };
        let summary = summarize(summary_source, MAX_SUMMARY_CHARS);
        let status = if timed_out {
            "timeout"
        } else if spawn_error.is_some() {
            "failed"
        } else if exit_code == Some(0) {
            "passed"
        } else {
            "failed"
        };
        let classification = classify_gate_failure(&gate, status, timed_out, &stderr, &stdout);
        let log_path = write_runtime_artifact(context, "gate", &full_log)?;
        let gate_record = TaskGateRecord {
            id: format!("gate_{}", &Uuid::new_v4().to_string()[..8]),
            gate: gate.clone(),
            command: command.clone(),
            cwd: cwd.clone(),
            exit_code,
            status: status.to_string(),
            classification,
            duration_ms,
            summary: summary.clone(),
            log_path: log_path.clone(),
            recorded_at: Utc::now(),
        };

        let content = json!({
            "gate": gate_record,
            "stdout_summary": summarize(&stdout, MAX_SUMMARY_CHARS),
            "stderr_summary": summarize(&stderr, MAX_SUMMARY_CHARS),
        });
        let mut metadata = json!({
            "command": command,
            "cwd": cwd,
            "exit_code": exit_code,
            "duration_ms": duration_ms,
            "timed_out": timed_out,
            "sandboxed": sandboxed,
            "sandbox_backend": sandbox_backend,
            "task_updates": {
                "gate": gate_record,
                "artifacts": artifact_updates("gate_log", log_path.clone(), &summary)
            }
        });
        if let Some(path) = log_path {
            metadata["artifact_path"] = json!(path);
        }
        Ok(ToolResult::json(&content)
            .map_err(|e| ToolError::execution_failed(e.to_string()))?
            .with_metadata(metadata))
    }
}

#[async_trait]
impl ToolSpec for TaskShellStartTool {
    fn name(&self) -> &'static str {
        TASK_SHELL_START_NAME
    }

    fn description(&self) -> &'static str {
        "Start a long-running shell command in the background and return a shell task_id immediately. Use task_shell_wait to poll and optionally record gate evidence on the active durable task.\n\nExamples: `{\"command\": \"cargo test -p codesmith-agent-runtime\"}` (then poll: task_shell_wait with the returned task_id); `{\"command\": \"npm run dev\", \"cwd\": \"web\"}` (long-lived dev server)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string" },
                "cwd": { "type": "string", "description": "Optional working directory within the workspace." },
                "timeout_ms": { "type": "integer", "minimum": 1000, "maximum": 600000 },
                "stdin": { "type": "string" },
                "tty": { "type": "boolean" }
            },
            "required": ["command"],
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![
            ToolCapability::ExecutesCode,
            ToolCapability::RequiresApproval,
        ]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Required
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let mut shell_input = json!({
            "command": required_str(&input, "command")?,
            "background": true,
            "timeout_ms": optional_u64(&input, "timeout_ms", DEFAULT_GATE_TIMEOUT_MS)?
                .clamp(1_000, MAX_GATE_TIMEOUT_MS),
        });
        if let Some(cwd) = optional_str(&input, "cwd") {
            let cwd = resolve_cwd(context, Some(cwd))?;
            shell_input["cwd"] = json!(cwd);
        }
        if let Some(stdin) = optional_str(&input, "stdin") {
            shell_input["stdin"] = json!(stdin);
        }
        if optional_bool(&input, "tty", false)? {
            shell_input["tty"] = json!(true);
        }
        let mut result = ExecShellTool.execute(shell_input, context).await?;
        if let Some(metadata) = result.metadata.as_mut() {
            metadata["background"] = json!(true);
            metadata["task_shell"] = json!(true);
        }
        Ok(result)
    }
}

#[async_trait]
impl ToolSpec for TaskShellWaitTool {
    fn name(&self) -> &'static str {
        TASK_SHELL_WAIT_NAME
    }

    fn description(&self) -> &'static str {
        "Poll a background shell task without blocking the agent indefinitely. If `gate` is supplied and the shell task has completed, records structured gate evidence on the active durable task."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": { "type": "string", "description": "Background shell task id returned by task_shell_start or exec_shell." },
                "wait": { "type": "boolean", "default": false },
                "timeout_ms": { "type": "integer", "minimum": 1000, "maximum": 600000 },
                "gate": { "type": "string", "enum": ["fmt", "check", "clippy", "test", "custom"] },
                "command": { "type": "string", "description": "Original command, used when recording gate evidence." }
            },
            "required": ["task_id"],
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    fn approval_requirement_for_input(
        &self,
        input: &Value,
        _context: &ToolContext,
    ) -> ApprovalRequirement {
        // Recording gate evidence writes a log artifact and durable task
        // state — the same effects `task_gate_run` gates behind Required.
        // Plain polling stays read-only/auto-approved.
        if input.get("gate").is_some() {
            ApprovalRequirement::Required
        } else {
            ApprovalRequirement::Auto
        }
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        // Honour this schema: `wait` defaults to false here ("without
        // blocking the agent indefinitely"), while the exec_shell_wait tool
        // underneath defaults it to true with a 30 s timeout — an omitted
        // `wait` parked the agent for those 30 s on every poll.
        let mut inner = input.clone();
        if inner.get("wait").is_none() {
            inner["wait"] = Value::Bool(false);
        }
        let result = ShellWaitTool::new(EXEC_SHELL_WAIT_NAME)
            .execute(inner, context)
            .await?;
        let Some(gate) = optional_str(&input, "gate") else {
            return Ok(result);
        };
        let status = result
            .metadata
            .as_ref()
            .and_then(|m| m.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("Running");
        if status == "Running" {
            return Ok(result);
        }
        let exit_code = result
            .metadata
            .as_ref()
            .and_then(|m| m.get("exit_code"))
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok());
        let duration_ms = result
            .metadata
            .as_ref()
            .and_then(|m| m.get("duration_ms"))
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let command = optional_str(&input, "command").unwrap_or("(background shell)");
        // Evidence fidelity: `task_shell_start` accepts an explicit cwd, and
        // the wait result interleaves stdout/stderr (plus hints) into one
        // blob — record the job's actual cwd and the split streams instead
        // of the workspace and combined content, so `classify_gate_failure`
        // sees real stderr. Best effort: if the job was reaped, fall back to
        // the historical inputs.
        let task_id = input
            .get("task_id")
            .or_else(|| input.get("id"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let (gate_cwd, gate_stdout, gate_stderr) = match context.shell_manager.inspect_job(task_id)
        {
            Ok(detail) => (detail.snapshot.cwd.clone(), detail.stdout, detail.stderr),
            Err(_) => (
                context.workspace.clone(),
                String::new(),
                result.content.clone(),
            ),
        };
        let log_path = write_runtime_artifact(context, "background_gate", &result.content)?;
        let gate_status = if exit_code == Some(0) {
            "passed"
        } else if status == "TimedOut" {
            "timeout"
        } else {
            "failed"
        };
        let gate_record = TaskGateRecord {
            id: format!("gate_{}", &Uuid::new_v4().to_string()[..8]),
            gate: gate.to_string(),
            command: command.to_string(),
            cwd: gate_cwd,
            exit_code,
            status: gate_status.to_string(),
            classification: classify_gate_failure(
                gate,
                gate_status,
                status == "TimedOut",
                &gate_stderr,
                &gate_stdout,
            ),
            duration_ms,
            summary: summarize(&result.content, MAX_SUMMARY_CHARS),
            log_path: log_path.clone(),
            recorded_at: Utc::now(),
        };
        let mut metadata = result.metadata.clone().unwrap_or_else(|| json!({}));
        metadata["background"] = json!(true);
        metadata["task_updates"] = json!({
            "gate": gate_record,
            "artifacts": artifact_updates("background_gate_log", log_path, "Background shell gate output")
        });
        Ok(result.with_metadata(metadata))
    }
}

#[async_trait]
impl ToolSpec for PrAttemptRecordTool {
    fn name(&self) -> &'static str {
        "pr_attempt_record"
    }

    fn description(&self) -> &'static str {
        "Capture current git diff as a durable PR work attempt with patch artifact, changed files, and verification notes."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": { "type": "string", "description": "Task to attach to; defaults to active task." },
                "attempt_group_id": { "type": "string" },
                "attempt_index": { "type": "integer", "minimum": 1 },
                "attempt_count": { "type": "integer", "minimum": 1 },
                "summary": { "type": "string" },
                "verification": { "type": "array", "items": { "type": "string" } }
            },
            "required": ["summary"],
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        // Writes a patch artifact under the task data dir and appends a
        // durable attempt record — not read-only.
        vec![ToolCapability::WritesFiles]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Required
    }

    fn defer_loading(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let task_id = task_id_from_input_or_context(&input, context)?;
        // Four sequential git subprocesses — keep them off the async
        // workers, matching `pr_attempt_preflight`.
        let workspace = context.workspace.clone();
        let (base_sha, branch, diff, changed_files) = tokio::task::spawn_blocking(move || {
            let base_sha = git_output(&workspace, &["rev-parse", "HEAD"]).ok();
            let branch = git_output(&workspace, &["rev-parse", "--abbrev-ref", "HEAD"]).ok();
            let diff = git_output(&workspace, &["diff", "HEAD", "--binary", "--no-color"]);
            let changed_files = git_output(&workspace, &["diff", "HEAD", "--name-only"]);
            (base_sha, branch, diff, changed_files)
        })
        .await
        .map_err(|join_err| {
            ToolError::execution_failed(format!("git diff collection panicked: {join_err}"))
        })?;
        let head_sha = base_sha.clone();
        // `git diff HEAD` — the bare form compared the working tree to the INDEX
        // only, so a fully staged attempt yielded an empty diff ("No
        // working-tree diff to record") and a partially staged one recorded
        // an incomplete patch.
        let diff = diff?;
        if diff.trim().is_empty() {
            return Ok(ToolResult::error(
                "No working-tree diff to record as an attempt.",
            ));
        }
        let changed_files = changed_files?
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let patch_path = write_task_artifact_for(context, &task_id, "attempt_patch", &diff)?;
        let attempt = TaskAttemptRecord {
            id: format!("attempt_{}", &Uuid::new_v4().to_string()[..8]),
            attempt_group_id: optional_str(&input, "attempt_group_id")
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("attempt_group_{}", &Uuid::new_v4().to_string()[..8])),
            attempt_index: optional_u64(&input, "attempt_index", 1)?.max(1) as u32,
            attempt_count: optional_u64(&input, "attempt_count", 1)?.max(1) as u32,
            base_ref: branch.clone(),
            base_sha,
            head_ref: branch,
            head_sha,
            summary: required_str(&input, "summary")?.to_string(),
            changed_files,
            patch_path: patch_path.clone(),
            verification: input
                .get("verification")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            selected: false,
            recorded_at: Utc::now(),
        };
        let metadata = json!({
            "task_id": task_id,
            "task_updates": {
                "attempt": attempt,
                "artifacts": artifact_updates("attempt_patch", patch_path.clone(), "Captured git diff for PR attempt")
            }
        });
        if context.runtime.active_task_id.as_deref() != Some(task_id.as_str())
            && let Some(manager) = context.runtime.task_manager.as_ref()
        {
            manager
                .record_tool_metadata(&task_id, &metadata)
                .await
                .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        }
        Ok(ToolResult::json(&metadata)
            .map_err(|e| ToolError::execution_failed(e.to_string()))?
            .with_metadata(metadata))
    }
}

#[async_trait]
impl ToolSpec for PrAttemptListTool {
    fn name(&self) -> &'static str {
        "pr_attempt_list"
    }

    fn description(&self) -> &'static str {
        "List PR attempts recorded on a durable task."
    }

    fn input_schema(&self) -> Value {
        task_id_schema()
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    fn defer_loading(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let task = read_task_for_input(&input, context).await?;
        ToolResult::json(&json!({ "task_id": task.id, "attempts": task.attempts }))
            .map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

#[async_trait]
impl ToolSpec for PrAttemptReadTool {
    fn name(&self) -> &'static str {
        "pr_attempt_read"
    }

    fn description(&self) -> &'static str {
        "Read one recorded PR attempt and its patch artifact reference."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": { "type": "string", "description": "Task id; defaults to active task." },
                "attempt_id": { "type": "string" }
            },
            "required": ["attempt_id"],
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    fn defer_loading(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let task = read_task_for_input(&input, context).await?;
        let attempt_id = required_str(&input, "attempt_id")?;
        let attempt = task
            .attempts
            .iter()
            .find(|attempt| attempt.id == attempt_id)
            .ok_or_else(|| ToolError::invalid_input(format!("Attempt not found: {attempt_id}")))?;
        ToolResult::json(attempt).map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

#[async_trait]
impl ToolSpec for PrAttemptPreflightTool {
    fn name(&self) -> &'static str {
        "pr_attempt_preflight"
    }

    fn description(&self) -> &'static str {
        "Run `git apply --check` for a recorded attempt patch. This is a no-mutation preflight; actual apply remains explicit and approval-gated elsewhere."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": { "type": "string", "description": "Task id; defaults to active task." },
                "attempt_id": { "type": "string" }
            },
            "required": ["attempt_id"],
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    fn defer_loading(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let manager = context
            .runtime
            .task_manager
            .as_ref()
            .ok_or_else(|| ToolError::not_available("TaskManager is not attached"))?;
        let task = read_task_for_input(&input, context).await?;
        let attempt_id = required_str(&input, "attempt_id")?;
        let attempt = task
            .attempts
            .iter()
            .find(|attempt| attempt.id == attempt_id)
            .ok_or_else(|| ToolError::invalid_input(format!("Attempt not found: {attempt_id}")))?;
        let patch_ref = attempt
            .patch_path
            .as_ref()
            .ok_or_else(|| ToolError::invalid_input("Attempt has no patch artifact"))?;
        let patch_path = manager.artifact_absolute_path(patch_ref).map_err(|err| {
            ToolError::invalid_input(format!("invalid patch artifact reference: {err:#}"))
        })?;
        let workspace = context.workspace.clone();
        let out = tokio::task::spawn_blocking(move || {
            codesmith_agent_runtime::dependencies::Git::command()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "git not found"))?
                .args(["apply", "--check"])
                .arg(&patch_path)
                .current_dir(&workspace)
                .output()
        })
        .await
        .map_err(|join_err| {
            ToolError::execution_failed(format!("git apply --check panicked: {join_err}"))
        })?
        .map_err(|e| ToolError::execution_failed(format!("git apply --check failed: {e}")))?;
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        Ok(ToolResult::json(&json!({
            "attempt_id": attempt_id,
            "patch_path": patch_ref,
            "would_apply": out.status.success(),
            "exit_code": out.status.code(),
            "stdout_summary": summarize(&stdout, MAX_SUMMARY_CHARS),
            "stderr_summary": summarize(&stderr, MAX_SUMMARY_CHARS),
            "mutated_worktree": false
        }))
        .map_err(|e| ToolError::execution_failed(e.to_string()))?)
    }
}

fn task_result(label: &str, task: &TaskRecord) -> Result<ToolResult, ToolError> {
    ToolResult::json(&json!({
        "summary": format!("{label}: {} ({:?})", task.id, task.status),
        "task": task,
    }))
    .map_err(|e| ToolError::execution_failed(e.to_string()))
}

fn resolve_cwd(context: &ToolContext, raw: Option<&str>) -> Result<PathBuf, ToolError> {
    match raw {
        Some(path) => {
            let resolved = context.resolve_path(path)?;
            if resolved.is_dir() {
                Ok(resolved)
            } else {
                Err(ToolError::invalid_input(format!(
                    "cwd must be a directory: {path}"
                )))
            }
        }
        None => Ok(context.workspace.clone()),
    }
}

fn write_runtime_artifact(
    context: &ToolContext,
    label: &str,
    content: &str,
) -> Result<Option<PathBuf>, ToolError> {
    let Some(task_id) = context.runtime.active_task_id.as_deref() else {
        return Ok(None);
    };
    let manager = context.runtime.task_manager.as_ref();
    if let Some(manager) = manager {
        return manager
            .write_task_artifact(task_id, label, content)
            .map(Some)
            .map_err(|e| ToolError::execution_failed(e.to_string()));
    }
    let Some(data_dir) = context.runtime.task_data_dir.as_ref() else {
        return Ok(None);
    };
    let artifact_dir = data_dir.join("artifacts").join(task_id);
    std::fs::create_dir_all(&artifact_dir)
        .map_err(|e| ToolError::execution_failed(format!("create artifact dir: {e}")))?;
    let filename = format!(
        "{}_{}.txt",
        Utc::now().format("%Y%m%dT%H%M%S%.3fZ"),
        sanitize_filename(label)
    );
    let absolute = artifact_dir.join(filename);
    std::fs::write(&absolute, content)
        .map_err(|e| ToolError::execution_failed(format!("write artifact: {e}")))?;
    Ok(Some(
        absolute
            .strip_prefix(data_dir)
            .map(PathBuf::from)
            .unwrap_or(absolute),
    ))
}

// Known limitation (the blocking-call convention): the three tools that
// record an artifact write it inline — one small local file each. The
// task-store and roster work in this file runs on the blocking pool.
fn write_task_artifact_for(
    context: &ToolContext,
    task_id: &str,
    label: &str,
    content: &str,
) -> Result<Option<PathBuf>, ToolError> {
    if let Some(manager) = context.runtime.task_manager.as_ref() {
        return manager
            .write_task_artifact(task_id, label, content)
            .map(Some)
            .map_err(|e| ToolError::execution_failed(e.to_string()));
    }
    if context.runtime.active_task_id.as_deref() != Some(task_id) {
        return Ok(None);
    }
    write_runtime_artifact(context, label, content)
}

fn artifact_updates(label: &str, path: Option<PathBuf>, summary: &str) -> Value {
    match path {
        Some(path) => json!([TaskArtifactRef {
            label: label.to_string(),
            path,
            summary: summarize(summary, 240),
            created_at: Utc::now(),
        }]),
        None => json!([]),
    }
}

async fn read_task_for_input(
    input: &Value,
    context: &ToolContext,
) -> Result<TaskRecord, ToolError> {
    let manager = context
        .runtime
        .task_manager
        .as_ref()
        .ok_or_else(|| ToolError::not_available("TaskManager is not attached"))?;
    let task_id = task_id_from_input_or_context(input, context)?;
    manager
        .get_task(&task_id)
        .await
        .map_err(|e| ToolError::execution_failed(e.to_string()))
}

fn task_id_from_input_or_context(
    input: &Value,
    context: &ToolContext,
) -> Result<String, ToolError> {
    let task_id = optional_str(input, "task_id")
        .map(ToString::to_string)
        .or_else(|| context.runtime.active_task_id.clone())
        .ok_or_else(|| {
            ToolError::invalid_input("task_id is required when no durable task is active")
        })?;
    // The id is joined into artifact/data paths — a model-supplied id with
    // separators or `..` must be rejected, not resolved.
    if !codesmith_agent_runtime::utils::is_safe_path_component(&task_id) {
        return Err(ToolError::invalid_input(format!(
            "invalid task_id {task_id:?}: must be a single safe path component"
        )));
    }
    Ok(task_id)
}

fn task_id_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": { "type": "string", "description": "Task id; defaults to active task." }
        },
        "additionalProperties": false
    })
}

fn git_output(workspace: &Path, args: &[&str]) -> Result<String, ToolError> {
    let out = codesmith_agent_runtime::dependencies::Git::output(args, workspace)
        .map_err(|e| ToolError::execution_failed(format!("failed to run git: {e}")))?;
    if !out.status.success() {
        return Err(ToolError::execution_failed(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// Whether a `ShellManagerApi::kill` error is its lookup miss ("Task {id}
/// not found") rather than a real kill failure. The API is `anyhow`-typed,
/// so the message is the only discriminator available.
fn is_shell_task_not_found(err: &anyhow::Error) -> bool {
    err.to_string().contains("not found")
}

fn classify_gate_failure(
    gate: &str,
    status: &str,
    timed_out: bool,
    stderr: &str,
    stdout: &str,
) -> String {
    if timed_out {
        return "timeout".to_string();
    }
    if status == "passed" {
        return "passed".to_string();
    }
    let haystack = format!("{stderr}\n{stdout}").to_ascii_lowercase();
    if haystack.contains("address already in use")
        || haystack.contains("eaddrinuse")
        || haystack.contains("cannot assign requested address")
    {
        "environment_port_binding".to_string()
    } else if gate == "clippy" || haystack.contains("warning:") {
        "lint_failure".to_string()
    } else if gate == "test" || haystack.contains("test result: failed") {
        "test_failure".to_string()
    } else if haystack.contains("error: could not compile")
        || haystack.contains("compilation failed")
    {
        "compile_error".to_string()
    } else {
        "environment_or_tooling_failure".to_string()
    }
}

fn summarize(text: &str, limit: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= limit.saturating_sub(3) {
            out.push_str("...");
            return out;
        }
        if ch.is_control() && ch != '\n' && ch != '\t' {
            continue;
        }
        out.push(ch);
    }
    if out.trim().is_empty() {
        "(no output)".to_string()
    } else {
        out
    }
}

fn sanitize_filename(input: &str) -> String {
    let mut out = String::new();
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "artifact".to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    // Async tests hold the test-env mutex across awaits.
    #![allow(clippy::await_holding_lock)]

    use super::*;
    use crate::tools::spec::ToolSpec;

    #[test]
    fn durable_task_schema_requires_prompt() {
        let schema = TaskCreateTool.input_schema();
        assert_eq!(schema["required"][0], "prompt");
        assert!(schema["properties"]["prompt"].is_object());
    }

    #[test]
    fn gate_classifier_detects_timeout() {
        assert_eq!(
            classify_gate_failure("test", "timeout", true, "", ""),
            "timeout"
        );
    }

    #[test]
    fn background_shell_schema_is_explicit() {
        let schema = TaskShellStartTool.input_schema();
        assert_eq!(schema["required"][0], "command");
        assert_eq!(schema["properties"]["timeout_ms"]["maximum"], 600000);

        let wait_schema = TaskShellWaitTool.input_schema();
        assert_eq!(wait_schema["required"][0], "task_id");
        assert!(wait_schema["properties"]["gate"].is_object());
    }

    #[tokio::test]
    async fn gate_run_executes_through_shell_manager() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut context = ToolContext::new(tmp.path().to_path_buf());
        // The manager decides from its own policy (workspace-write by
        // default) and the runtime installed here — never from
        // `context.sandbox_policy`. Switched off, every host decides the
        // same; on the default the answer depends on the sandbox backends
        // the host has.
        context.sandbox_runtime.enabled = false;
        let input = json!({
            "gate": "test",
            "command": "echo gate-routed",
        });
        let result = TaskGateRunTool
            .execute(input, &context)
            .await
            .expect("gate execute");
        let content: Value = serde_json::from_str(&result.content).expect("json content");
        assert_eq!(
            content["gate"]["status"], "passed",
            "gate record: {content}"
        );
        assert!(
            result.content.contains("gate-routed"),
            "gate stdout must be captured"
        );
        // Routing through ShellManager carries the manager's decision: the
        // value, not merely a `sandboxed` key (the metadata literal always
        // has one).
        let metadata = result.metadata.expect("metadata");
        assert_eq!(metadata.get("sandboxed"), Some(&json!(false)), "{metadata}");
    }

    #[tokio::test]
    async fn gate_run_timeout_enforced_by_manager() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let context = ToolContext::new(tmp.path().to_path_buf());
        let input = json!({
            "gate": "test",
            "command": "sleep 30",
            "timeout_ms": 1000,
        });
        let result = TaskGateRunTool
            .execute(input, &context)
            .await
            .expect("gate execute");
        let content: Value = serde_json::from_str(&result.content).expect("json content");
        assert_eq!(
            content["gate"]["status"], "timeout",
            "sleep 30 with a 1s budget must time out: {content}"
        );
    }

    // === Coverage additions: approval surfaces, pure helpers, executes ===

    use crate::task_manager::{
        CURRENT_TASK_SCHEMA_VERSION, ExecutionTask, TaskExecutionEvent, TaskExecutionResult,
        TaskExecutor, TaskManager, TaskStatus,
    };
    use tokio::sync::mpsc;

    /// Executor stub that finishes immediately — enough for create/list/read,
    /// where the record's terminal state is not the point.
    struct InstantExecutor;

    #[async_trait]
    impl TaskExecutor for InstantExecutor {
        async fn execute(
            &self,
            _task: ExecutionTask,
            events: mpsc::UnboundedSender<TaskExecutionEvent>,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> TaskExecutionResult {
            let _ = events.send(TaskExecutionEvent::Status {
                message: "instant".to_string(),
            });
            TaskExecutionResult {
                status: TaskStatus::Completed,
                result_text: Some("done".to_string()),
                error: None,
            }
        }
    }

    /// Executor stub that runs until cancelled — keeps the task in Running
    /// so cancel paths have something to cancel.
    struct HangingExecutor;

    #[async_trait]
    impl TaskExecutor for HangingExecutor {
        async fn execute(
            &self,
            _task: ExecutionTask,
            _events: mpsc::UnboundedSender<TaskExecutionEvent>,
            cancel: tokio_util::sync::CancellationToken,
        ) -> TaskExecutionResult {
            loop {
                if cancel.is_cancelled() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            TaskExecutionResult {
                status: TaskStatus::Canceled,
                result_text: None,
                error: None,
            }
        }
    }

    fn test_task_manager_root(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "codesmith-tasks-test-{label}-{}",
            uuid::Uuid::new_v4()
        ))
    }

    #[test]
    fn durable_task_tool_approval_surfaces() {
        // State-changing durable-task tools are approval-gated; reads auto-run.
        assert!(matches!(
            TaskCreateTool.approval_requirement(),
            ApprovalRequirement::Required
        ));
        assert!(matches!(
            TaskListTool.approval_requirement(),
            ApprovalRequirement::Auto
        ));
        assert!(matches!(
            TaskReadTool.approval_requirement(),
            ApprovalRequirement::Auto
        ));
        assert!(matches!(
            TaskCancelTool.approval_requirement(),
            ApprovalRequirement::Required
        ));
        assert!(matches!(
            TaskStopTool.approval_requirement(),
            ApprovalRequirement::Required
        ));
        assert!(matches!(
            TaskGateRunTool.approval_requirement(),
            ApprovalRequirement::Required
        ));
        assert!(matches!(
            TaskShellStartTool.approval_requirement(),
            ApprovalRequirement::Required
        ));
        assert!(matches!(
            TaskShellWaitTool.approval_requirement(),
            ApprovalRequirement::Auto
        ));
        assert!(matches!(
            PrAttemptRecordTool.approval_requirement(),
            ApprovalRequirement::Required
        ));
        // Writes vs reads split cleanly on capabilities.
        assert!(
            TaskCreateTool
                .capabilities()
                .contains(&ToolCapability::RequiresApproval)
        );
        assert!(
            TaskListTool
                .capabilities()
                .contains(&ToolCapability::ReadOnly)
        );
        assert!(
            TaskReadTool
                .capabilities()
                .contains(&ToolCapability::ReadOnly)
        );
        assert!(
            PrAttemptRecordTool
                .capabilities()
                .contains(&ToolCapability::WritesFiles)
        );
        assert_eq!(TaskCancelTool.name(), "task_cancel");
        assert_eq!(TaskStopTool.name(), "task_stop");
        assert_eq!(TaskGateRunTool.name(), "task_gate_run");
        assert_eq!(PrAttemptRecordTool.name(), "pr_attempt_record");
        assert_eq!(PrAttemptListTool.name(), "pr_attempt_list");
        assert_eq!(PrAttemptReadTool.name(), "pr_attempt_read");
        assert_eq!(PrAttemptPreflightTool.name(), "pr_attempt_preflight");
        assert!(!TaskCreateTool.description().is_empty());
        // The pr_attempt family is deferred until asked for.
        assert!(PrAttemptRecordTool.defer_loading());
        assert!(PrAttemptListTool.defer_loading());
        assert!(PrAttemptReadTool.defer_loading());
        assert!(PrAttemptPreflightTool.defer_loading());
        // task_stop accepts every alias spelling the schema advertises.
        let stop_schema = TaskStopTool.input_schema();
        for alias in ["id", "task_id", "agent_id", "name"] {
            assert!(
                stop_schema["properties"][alias].is_object(),
                "task_stop alias {alias}: {stop_schema}"
            );
        }
    }

    #[test]
    fn task_shell_wait_approval_depends_on_gate() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let context = ToolContext::new(tmp.path().to_path_buf());
        // Plain polling stays auto-approved…
        assert!(matches!(
            TaskShellWaitTool.approval_requirement_for_input(&json!({"task_id": "t1"}), &context),
            ApprovalRequirement::Auto
        ));
        // …but recording gate evidence writes durable state — same gate as
        // task_gate_run.
        assert!(matches!(
            TaskShellWaitTool.approval_requirement_for_input(
                &json!({"task_id": "t1", "gate": "test"}),
                &context
            ),
            ApprovalRequirement::Required
        ));
    }

    /// A context with the `ExecPolicy` feature off. With it on, the gate
    /// resolves `CODESMITH_HOME` on every call, with no lock — the shell
    /// tools' `policy_off`.
    fn policy_off(context: ToolContext) -> ToolContext {
        let mut features = codesmith_agent_runtime::features::Features::with_defaults();
        features.disable(Feature::ExecPolicy);
        context.with_features(features)
    }

    /// The gate asks for commands that do more than read. A read-only one —
    /// the lookup a model runs to quote a line — used to stop the turn too.
    #[test]
    fn task_gate_run_asks_only_for_commands_that_do_more_than_read() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let context = policy_off(ToolContext::new(tmp.path().to_path_buf()));
        let requirement = |command: &str| {
            TaskGateRunTool.approval_requirement_for_input(
                &json!({ "gate": "custom", "command": command }),
                &context,
            )
        };

        assert_eq!(
            requirement("git diff HEAD -- a.ts | grep '^+' | grep -v '+++'"),
            ApprovalRequirement::Auto
        );
        assert_eq!(requirement("ls -la"), ApprovalRequirement::Auto);

        // A verification command executes whatever the workspace says it
        // does: that is the gate itself, and it still asks.
        for command in [
            "cargo test",
            "cargo clippy",
            "npm test",
            "sed -ni 's/a/b/p' f",
            "git branch -D main",
        ] {
            assert_eq!(
                requirement(command),
                ApprovalRequirement::Required,
                "{command}"
            );
        }
        // No command, or one that is not a string: nothing to classify.
        for input in [
            json!({ "gate": "check" }),
            json!({ "gate": "check", "command": 7 }),
        ] {
            assert_eq!(
                TaskGateRunTool.approval_requirement_for_input(&input, &context),
                ApprovalRequirement::Required,
                "{input}"
            );
        }
    }

    /// An execpolicy rule that names the command keeps the question: the
    /// read-only classification grants only what no rule has refused.
    #[test]
    fn task_gate_run_read_only_still_asks_when_execpolicy_does() {
        use codesmith_agent_runtime::test_support::{ScopedCodeSmithHome, lock_test_env};

        let _guard = lock_test_env();
        let home = ScopedCodeSmithHome::new();
        let tmp = tempfile::tempdir().expect("tempdir");
        let input = json!({ "gate": "custom", "command": "git status --short" });
        let requirement = || {
            TaskGateRunTool
                .approval_requirement_for_input(&input, &ToolContext::new(tmp.path().to_path_buf()))
        };
        let policy = home.path().join("execpolicy.toml");

        // No policy file: the classification stands on its own.
        assert_eq!(requirement(), ApprovalRequirement::Auto);

        // No allow rule: every command evaluates to AskUser.
        std::fs::write(&policy, "[rules.default]\nallow = []\ndeny = []\n").expect("write policy");
        assert_eq!(requirement(), ApprovalRequirement::Required);

        std::fs::write(
            &policy,
            "[rules.default]\nallow = [\"git status\"]\ndeny = []\n",
        )
        .expect("write policy");
        assert_eq!(requirement(), ApprovalRequirement::Auto);
    }

    #[tokio::test]
    async fn task_stop_requires_a_target_id() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let context = ToolContext::new(tmp.path().to_path_buf());
        let err = TaskStopTool
            .execute(json!({}), &context)
            .await
            .expect_err("missing id must fail");
        assert!(err.to_string().contains("id"), "{err}");
    }

    /// `task_stop <teammate>` returns the teammate's in-flight work to the
    /// pool; its completed tasks used to be rewritten as pending too, and
    /// the next idle teammate redid them.
    #[tokio::test]
    async fn task_stop_requeues_only_a_teammates_in_progress_tasks() {
        use codesmith_agent_runtime::test_support::{ScopedCodeSmithHome, lock_test_env};

        let _guard = lock_test_env();
        let _home = ScopedCodeSmithHome::new();
        let tmp = tempfile::tempdir().expect("tempdir");
        let tasks =
            crate::tools::task_v2::new_shared_task_v2_manager("stop-teammate").expect("manager");
        {
            let mut store = tasks.lock().unwrap();
            let _done = store
                .create_task(
                    "done".to_string(),
                    "d".to_string(),
                    None,
                    Some(crate::tools::task_v2::TaskV2Status::Completed),
                    Some("tester".to_string()),
                    Vec::new(),
                    Vec::new(),
                    None,
                )
                .expect("a completed task owned by tester");
            let _wip = store
                .create_task(
                    "wip".to_string(),
                    "d".to_string(),
                    None,
                    Some(crate::tools::task_v2::TaskV2Status::InProgress),
                    Some("tester".to_string()),
                    Vec::new(),
                    Vec::new(),
                    None,
                )
                .expect("an in-progress task owned by tester");
        }
        // The teammate branch fires on a name it has a cancel token for.
        let team_context: crate::tools::team::SharedTeamContext =
            std::sync::Arc::new(tokio::sync::Mutex::new(None));
        *team_context.lock().await = Some(crate::tools::team::TeamContext {
            team_name: "stop-teammate".to_string(),
            team_file_path: std::path::PathBuf::new(),
            lead_agent_id: crate::tools::team::format_lead_agent_id("stop-teammate"),
            task_v2_manager: tasks.clone(),
            teammates: std::collections::HashMap::new(),
            teammate_cancel_tokens: [(
                "tester".to_string(),
                tokio_util::sync::CancellationToken::new(),
            )]
            .into_iter()
            .collect(),
        });
        let mut context = ToolContext::new(tmp.path().to_path_buf());
        context.runtime.team_context = Some(team_context);

        TaskStopTool
            .execute(json!({"id": "tester"}), &context)
            .await
            .expect("the teammate is stopped");

        let statuses: Vec<(crate::tools::task_v2::TaskV2Status, Option<String>)> = {
            let store = tasks.lock().unwrap();
            let mut records = store.list_tasks().expect("list");
            records.sort_by(|a, b| a.subject.cmp(&b.subject));
            records
                .into_iter()
                .map(|record| (record.status, record.owner))
                .collect()
        };
        assert_eq!(
            statuses,
            vec![
                (crate::tools::task_v2::TaskV2Status::Completed, None),
                (crate::tools::task_v2::TaskV2Status::Pending, None),
            ],
            "done stays completed, in-flight work returns to the pool unowned"
        );
    }

    #[tokio::test]
    async fn task_stop_unknown_target_fails_loud_after_all_lanes_miss() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let context = ToolContext::new(tmp.path().to_path_buf());
        // No background registry, team context, live shell task, or durable
        // manager — the miss must name every lane it checked.
        let err = TaskStopTool
            .execute(json!({"id": "no-such-target-anywhere"}), &context)
            .await
            .expect_err("unknown target must fail");
        assert!(
            err.to_string()
                .contains("No running task, worker, teammate, shell job, or durable task found"),
            "{err}"
        );
    }

    /// The schema says `wait` defaults to false: a poll without `wait` must
    /// return at once while the job is still running.
    #[tokio::test]
    async fn task_shell_wait_without_wait_returns_at_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let context = ToolContext::new(tmp.path().to_path_buf());
        let started = TaskShellStartTool
            .execute(json!({"command": "sleep 30"}), &context)
            .await
            .expect("task_shell_start");
        let shell_task_id = started
            .metadata
            .as_ref()
            .and_then(|m| m["task_id"].as_str())
            .expect("background task id in metadata")
            .to_string();

        let began = Instant::now();
        let polled = TaskShellWaitTool
            .execute(json!({"task_id": shell_task_id}), &context)
            .await
            .expect("a poll of a running job");
        assert!(
            began.elapsed() < std::time::Duration::from_secs(5),
            "an omitted `wait` must not block: {:?}",
            began.elapsed()
        );
        assert!(polled.content.contains("running"), "{}", polled.content);

        let _ = TaskStopTool
            .execute(json!({"id": shell_task_id}), &context)
            .await;
    }

    /// Two durable tasks whose generated ids share a prefix: `task_stop`
    /// with that prefix must say "Ambiguous", not "No running task found".
    /// Ids are `task_` plus eight hex characters, so forty tasks always put
    /// two of them behind one `task_<digit>` prefix.
    #[tokio::test]
    async fn task_stop_reports_an_ambiguous_durable_prefix() {
        use codesmith_agent_runtime::test_support::{ScopedCodeSmithHome, lock_test_env};

        struct FinishesAtOnce;
        #[async_trait]
        impl crate::task_manager::TaskExecutor for FinishesAtOnce {
            async fn execute(
                &self,
                _task: crate::task_manager::ExecutionTask,
                _events: tokio::sync::mpsc::UnboundedSender<
                    crate::task_manager::TaskExecutionEvent,
                >,
                _cancel: tokio_util::sync::CancellationToken,
            ) -> crate::task_manager::TaskExecutionResult {
                crate::task_manager::TaskExecutionResult {
                    status: crate::task_manager::TaskStatus::Completed,
                    result_text: None,
                    error: None,
                }
            }
        }

        let _guard = lock_test_env();
        let _home = ScopedCodeSmithHome::new();
        let root = std::env::temp_dir().join(format!("codesmith-task-stop-{}", Uuid::new_v4()));
        let manager = crate::task_manager::TaskManager::start_with_executor(
            crate::task_manager::TaskManagerConfig {
                data_dir: root.clone(),
                worker_count: 1,
                default_workspace: root,
                default_model: "deepseek-v4-flash".to_string(),
                default_mode: "agent".to_string(),
                allow_shell: false,
                trust_mode: false,
                max_subagents: 2,
            },
            std::sync::Arc::new(FinishesAtOnce),
        )
        .await
        .expect("manager");
        let mut by_prefix = std::collections::HashMap::new();
        for _ in 0..40 {
            let task = manager
                .add_task(crate::task_manager::NewTaskRequest::from_prompt(
                    "never finishes",
                ))
                .await
                .expect("add");
            // `task_` plus its first id character: sixteen buckets.
            let prefix = task.id[..6].to_string();
            *by_prefix.entry(prefix).or_insert(0_usize) += 1;
        }
        let (prefix, count) = by_prefix
            .into_iter()
            .find(|(_, count)| *count >= 2)
            .expect("forty ids over sixteen prefixes: one is shared");
        assert!(count >= 2);

        let tmp = tempfile::tempdir().expect("tempdir");
        let mut context = ToolContext::new(tmp.path().to_path_buf());
        context.runtime.task_manager = Some(manager);
        let err = TaskStopTool
            .execute(json!({"id": prefix}), &context)
            .await
            .expect_err("an ambiguous prefix is refused");
        let message = err.to_string();
        assert!(message.contains("Ambiguous"), "{message}");
        assert!(
            !message.contains("No running task"),
            "the real reason is not dressed up as a miss: {message}"
        );
    }

    #[test]
    fn task_id_resolution_rejects_unsafe_and_falls_back_to_active() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut context = ToolContext::new(tmp.path().to_path_buf());
        assert_eq!(
            task_id_from_input_or_context(&json!({"task_id": "t42"}), &context)
                .expect("explicit id"),
            "t42"
        );
        context.runtime.active_task_id = Some("active-1".to_string());
        assert_eq!(
            task_id_from_input_or_context(&json!({}), &context).expect("active id"),
            "active-1"
        );
        context.runtime.active_task_id = None;
        let err = task_id_from_input_or_context(&json!({}), &context)
            .expect_err("no id anywhere must fail");
        assert!(err.to_string().contains("task_id is required"), "{err}");
        // The id is joined into artifact paths — traversal must be refused.
        let err = task_id_from_input_or_context(&json!({"task_id": "../escape"}), &context)
            .expect_err("unsafe id must fail");
        assert!(err.to_string().contains("safe path component"), "{err}");
    }

    #[test]
    fn sanitize_filename_keeps_safe_chars_and_falls_back() {
        assert_eq!(sanitize_filename("gate_log-1.2"), "gate_log-1_2"); // dots are not safe chars
        assert_eq!(sanitize_filename("gate: log/2"), "gate__log_2");
        assert_eq!(sanitize_filename("门"), "_"); // one char, char-based replacement
        assert_eq!(sanitize_filename(""), "artifact");
        assert_eq!(sanitize_filename("   "), "___");
    }

    #[test]
    fn shell_kill_not_found_is_the_expected_miss() {
        assert!(is_shell_task_not_found(&anyhow::anyhow!(
            "Task shell_123 not found"
        )));
        assert!(!is_shell_task_not_found(&anyhow::anyhow!(
            "permission denied"
        )));
    }

    fn hand_task_record(id: &str, status: TaskStatus) -> TaskRecord {
        TaskRecord {
            schema_version: CURRENT_TASK_SCHEMA_VERSION,
            id: id.to_string(),
            prompt: "hand-built record".to_string(),
            model: "deepseek-v4-flash".to_string(),
            workspace: PathBuf::from("."),
            mode: "agent".to_string(),
            allow_shell: false,
            trust_mode: false,
            auto_approve: false,
            status,
            created_at: chrono::Utc::now(),
            started_at: None,
            ended_at: None,
            duration_ms: None,
            result_summary: None,
            result_detail_path: None,
            error: None,
            thread_id: None,
            turn_id: None,
            runtime_event_count: 0,
            checklist: Default::default(),
            gates: Vec::new(),
            attempts: Vec::new(),
            artifacts: Vec::new(),
            github_events: Vec::new(),
            tool_calls: Vec::new(),
            timeline: Vec::new(),
        }
    }

    #[test]
    fn task_result_renders_label_id_and_status() {
        let result = task_result(
            "task_cancel",
            &hand_task_record("task_abc", TaskStatus::Canceled),
        )
        .expect("serialize");
        let parsed: Value = serde_json::from_str(&result.content).expect("json");
        assert_eq!(parsed["task"]["id"], "task_abc");
        assert_eq!(parsed["task"]["status"], "canceled");
        assert_eq!(parsed["summary"], "task_cancel: task_abc (Canceled)");
    }

    #[test]
    fn write_runtime_artifact_none_without_active_task() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let context = ToolContext::new(tmp.path().to_path_buf());
        assert_eq!(
            write_runtime_artifact(&context, "gate", "body")
                .expect("no active task is a soft skip"),
            None
        );
    }

    #[test]
    fn write_runtime_artifact_writes_under_task_data_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut context = ToolContext::new(tmp.path().to_path_buf());
        let data_dir = tmp.path().join("taskdata");
        context.runtime.task_data_dir = Some(data_dir.clone());
        context.runtime.active_task_id = Some("task_art".to_string());
        let rel = write_runtime_artifact(&context, "gate: 1", "gate output")
            .expect("write artifact")
            .expect("path");
        assert!(
            rel.starts_with("artifacts/task_art/"),
            "artifact path stays relative to the data dir: {}",
            rel.display()
        );
        let written = std::fs::read_to_string(data_dir.join(&rel)).expect("artifact on disk");
        assert_eq!(written, "gate output");
        assert!(
            rel.file_name()
                .and_then(|n| n.to_str())
                .expect("file name")
                .contains("gate__1"),
            "label is sanitized into the file name: {}",
            rel.display()
        );
    }

    #[test]
    fn write_task_artifact_for_requires_manager_or_active_task() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut context = ToolContext::new(tmp.path().to_path_buf());
        let data_dir = tmp.path().join("taskdata");
        context.runtime.task_data_dir = Some(data_dir);
        context.runtime.active_task_id = Some("task_mine".to_string());
        // Active task, no manager → the runtime-artifact fallback path.
        assert!(
            write_task_artifact_for(&context, "task_mine", "attempt_patch", "diff --git")
                .expect("write for active task")
                .is_some()
        );
        // Non-active task without a manager → nothing to attach to.
        assert_eq!(
            write_task_artifact_for(&context, "task_other", "attempt_patch", "diff --git")
                .expect("mismatch is a soft skip"),
            None
        );
    }

    #[tokio::test]
    async fn durable_task_tools_fail_closed_without_manager() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let context = ToolContext::new(tmp.path().to_path_buf());
        for err in [
            TaskCreateTool
                .execute(json!({"prompt": "p"}), &context)
                .await
                .expect_err("create without manager"),
            TaskListTool
                .execute(json!({}), &context)
                .await
                .expect_err("list without manager"),
            TaskReadTool
                .execute(json!({"task_id": "t1"}), &context)
                .await
                .expect_err("read without manager"),
            TaskCancelTool
                .execute(json!({"task_id": "t1"}), &context)
                .await
                .expect_err("cancel without manager"),
        ] {
            assert!(err.to_string().contains("not attached"), "{err}");
        }
    }

    #[tokio::test]
    async fn task_create_execute_attaches_durable_record() {
        let manager = TaskManager::start_with_executor(
            crate::task_manager::TaskManagerConfig {
                data_dir: test_task_manager_root("create"),
                worker_count: 2,
                default_workspace: std::env::temp_dir(),
                default_model: "test-model".to_string(),
                default_mode: "agent".to_string(),
                allow_shell: false,
                trust_mode: false,
                max_subagents: 2,
            },
            std::sync::Arc::new(InstantExecutor),
        )
        .await
        .expect("manager");
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut context = ToolContext::new(tmp.path().to_path_buf());
        context.runtime.task_manager = Some(manager.clone());

        let result = TaskCreateTool
            .execute(
                json!({
                    "prompt": "verify durable create",
                    "mode": "agent",
                    "workspace": tmp.path().display().to_string()
                }),
                &context,
            )
            .await
            .expect("task_create through the manager");
        let parsed: Value = serde_json::from_str(&result.content).expect("json");
        let task_id = parsed["task"]["id"].as_str().expect("id").to_string();
        assert!(!task_id.is_empty());
        assert!(result.content.contains("task_create"), "{}", result.content);

        // task_list sees it and task_read resolves the id prefix.
        let listed = TaskListTool
            .execute(json!({"limit": 10}), &context)
            .await
            .expect("task_list");
        let parsed: Value = serde_json::from_str(&listed.content).expect("json");
        assert!(
            parsed["tasks"]
                .as_array()
                .expect("tasks array")
                .iter()
                .any(|t| t["id"] == task_id.as_str()),
            "listed: {parsed}"
        );

        let prefix: String = task_id.chars().take(8).collect();
        let read = TaskReadTool
            .execute(json!({"task_id": prefix}), &context)
            .await
            .expect("task_read by prefix");
        assert!(read.content.contains(&task_id), "{}", read.content);

        let err = TaskReadTool
            .execute(json!({"task_id": "does-not-exist"}), &context)
            .await
            .expect_err("unknown id");
        assert!(err.to_string().contains("does-not-exist"), "{err}");
    }

    #[tokio::test]
    async fn task_cancel_execute_cancels_a_running_task() {
        // HangingExecutor keeps the task Running until the cancel lands.
        let manager = TaskManager::start_with_executor(
            crate::task_manager::TaskManagerConfig {
                data_dir: test_task_manager_root("cancel"),
                worker_count: 2,
                default_workspace: std::env::temp_dir(),
                default_model: "test-model".to_string(),
                default_mode: "agent".to_string(),
                allow_shell: false,
                trust_mode: false,
                max_subagents: 2,
            },
            std::sync::Arc::new(HangingExecutor),
        )
        .await
        .expect("manager");
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut context = ToolContext::new(tmp.path().to_path_buf());
        context.runtime.task_manager = Some(manager.clone());

        let task = manager
            .add_task(NewTaskRequest {
                prompt: "hang until cancelled".to_string(),
                model: None,
                workspace: Some(tmp.path().to_path_buf()),
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
            })
            .await
            .expect("enqueue");
        // Wait for the worker to pick it up (bounded).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let snapshot = manager.get_task(&task.id).await.expect("snapshot");
            if snapshot.status == TaskStatus::Running {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "task never started");
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }

        let result = TaskCancelTool
            .execute(json!({"task_id": task.id}), &context)
            .await
            .expect("task_cancel");
        let parsed: Value = serde_json::from_str(&result.content).expect("json");
        assert_eq!(parsed["task"]["id"], task.id.as_str());
        // Cancellation is asynchronous: the record reflects the request
        // immediately (cancel_requested timeline, or already-canceled).
        let requested = parsed["task"]["timeline"]
            .as_array()
            .is_some_and(|entries| {
                entries
                    .iter()
                    .any(|e| e["kind"] == "cancel_requested" || e["kind"] == "canceled")
            })
            || parsed["task"]["status"] == "canceled"
            || parsed["task"]["status"] == "Canceled";
        assert!(requested, "cancel result: {parsed}");

        let err = TaskCancelTool
            .execute(json!({"task_id": "missing-task"}), &context)
            .await
            .expect_err("cancel unknown id");
        assert!(err.to_string().contains("missing-task"), "{err}");
    }

    #[tokio::test]
    async fn pr_attempt_list_and_read_execute_through_manager() {
        let manager = TaskManager::start_with_executor(
            crate::task_manager::TaskManagerConfig {
                data_dir: test_task_manager_root("pr-list"),
                worker_count: 2,
                default_workspace: std::env::temp_dir(),
                default_model: "test-model".to_string(),
                default_mode: "agent".to_string(),
                allow_shell: false,
                trust_mode: false,
                max_subagents: 2,
            },
            std::sync::Arc::new(InstantExecutor),
        )
        .await
        .expect("manager");
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut context = ToolContext::new(tmp.path().to_path_buf());
        context.runtime.task_manager = Some(manager.clone());
        let task = manager
            .add_task(NewTaskRequest {
                prompt: "attempt host".to_string(),
                model: None,
                workspace: Some(tmp.path().to_path_buf()),
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
            })
            .await
            .expect("task");

        let listed = PrAttemptListTool
            .execute(json!({"task_id": task.id}), &context)
            .await
            .expect("pr_attempt_list");
        let parsed: Value = serde_json::from_str(&listed.content).expect("json");
        assert_eq!(parsed["task_id"], task.id.as_str());
        assert_eq!(
            parsed["attempts"].as_array().map(Vec::len),
            Some(0),
            "fresh task has no attempts: {parsed}"
        );

        for err in [
            PrAttemptReadTool
                .execute(
                    json!({"task_id": task.id, "attempt_id": "attempt_none"}),
                    &context,
                )
                .await
                .expect_err("read unknown attempt"),
            PrAttemptPreflightTool
                .execute(
                    json!({"task_id": task.id, "attempt_id": "attempt_none"}),
                    &context,
                )
                .await
                .expect_err("preflight unknown attempt"),
        ] {
            assert!(err.to_string().contains("Attempt not found"), "{err}");
        }
    }

    #[tokio::test]
    async fn task_shell_start_and_wait_records_gate_evidence() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let context = ToolContext::new(tmp.path().to_path_buf());

        let started = TaskShellStartTool
            .execute(json!({"command": "echo task-shell-gate-marker"}), &context)
            .await
            .expect("task_shell_start");
        let shell_task_id = started
            .metadata
            .as_ref()
            .and_then(|m| m["task_id"].as_str())
            .expect("background task id in metadata")
            .to_string();
        assert_eq!(
            started
                .metadata
                .as_ref()
                .and_then(|m| m["task_shell"].as_bool()),
            Some(true),
            "start metadata marks the task_shell lane"
        );

        let waited = TaskShellWaitTool
            .execute(
                json!({
                    "task_id": shell_task_id,
                    "wait": true,
                    "timeout_ms": 10_000,
                    "gate": "test",
                    "command": "echo task-shell-gate-marker"
                }),
                &context,
            )
            .await
            .expect("task_shell_wait with gate");
        assert!(
            waited.content.contains("task-shell-gate-marker"),
            "{}",
            waited.content
        );
        let metadata = waited.metadata.expect("wait metadata");
        let gate = &metadata["task_updates"]["gate"];
        assert_eq!(gate["status"], "passed", "gate record: {gate}");
        assert_eq!(gate["gate"], "test");
        assert_eq!(gate["exit_code"], 0);
    }
}
