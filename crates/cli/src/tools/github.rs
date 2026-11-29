//! GitHub context and guarded write tools backed by the `gh` CLI.

use std::path::{Path, PathBuf};

use tokio::process::Command;

use async_trait::async_trait;
use chrono::Utc;
use codesmith_agent_runtime::dependencies::ExternalTool;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::task_manager::{TaskArtifactRef, TaskGithubEvent};
use crate::tools::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec,
    optional_bool, optional_str, required_str, required_u64,
};

const BODY_ARTIFACT_THRESHOLD: usize = 4_000;
const DIFF_ARTIFACT_THRESHOLD: usize = 8_000;

pub struct GithubIssueContextTool;
pub struct GithubPrContextTool;
pub struct GithubCommentTool;
pub struct GithubCloseIssueTool;
pub struct GithubClosePrTool;

#[async_trait]
impl ToolSpec for GithubIssueContextTool {
    fn name(&self) -> &'static str {
        "github_issue_context"
    }

    fn description(&self) -> &'static str {
        "Read GitHub issue context using gh. Read-only: body/comments/labels/state are summarized and large bodies become task artifacts when a durable task is active."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "number": { "type": "integer", "minimum": 1 },
                "include_comments": { "type": "boolean", "default": true }
            },
            "required": ["number"],
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly, ToolCapability::Network]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    fn defer_loading(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        ensure_github_repo(context).await?;
        let number = required_u64(&input, "number")?;
        let include_comments = optional_bool(&input, "include_comments", true)?;
        let fields = if include_comments {
            "number,title,state,author,labels,assignees,milestone,body,comments,url,createdAt,updatedAt"
        } else {
            "number,title,state,author,labels,assignees,milestone,body,url,createdAt,updatedAt"
        };
        let number_s = number.to_string();
        let raw = run_gh_json(context, &["issue", "view", &number_s, "--json", fields]).await?;
        let shaped = shape_large_text(context, raw, "issue_body", BODY_ARTIFACT_THRESHOLD).await?;
        let mut result = ToolResult::json(&json!({
            "summary": format!("Issue #{number}: {}", shaped["title"].as_str().unwrap_or("")),
            "issue": shaped,
        }))
        .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        let artifacts = artifact_refs_from_context(&result.content, "github_issue_body");
        if !artifacts.is_empty() {
            result = result.with_metadata(json!({ "task_updates": { "artifacts": artifacts } }));
        }
        Ok(result)
    }
}

#[async_trait]
impl ToolSpec for GithubPrContextTool {
    fn name(&self) -> &'static str {
        "github_pr_context"
    }

    fn description(&self) -> &'static str {
        "Read GitHub PR context using gh: body/comments/reviews/check status/files and optional diff artifact. Read-only; no push/merge/close."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "number": { "type": "integer", "minimum": 1 },
                "include_diff": { "type": "boolean", "default": false }
            },
            "required": ["number"],
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly, ToolCapability::Network]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    fn defer_loading(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        ensure_github_repo(context).await?;
        let number = required_u64(&input, "number")?;
        let number_s = number.to_string();
        let raw = run_gh_json(
            context,
            &[
                "pr",
                "view",
                &number_s,
                "--json",
                "number,title,state,author,body,comments,reviews,reviewDecision,statusCheckRollup,baseRefName,headRefName,headRefOid,baseRefOid,files,url,createdAt,updatedAt",
            ],
        )
        .await?;
        let mut shaped = shape_large_text(context, raw, "pr_body", BODY_ARTIFACT_THRESHOLD).await?;
        if optional_bool(&input, "include_diff", false)? {
            let diff = run_gh_text(context, &["pr", "diff", &number_s, "--patch"]).await?;
            let diff_ref =
                write_artifact_if_needed(context, "pr_diff", &diff, DIFF_ARTIFACT_THRESHOLD)
                    .await?;
            shaped["diff_summary"] = json!(summarize(&diff, 900));
            shaped["diff_artifact"] = json!(diff_ref.clone());
            if diff_ref.is_none() {
                // Below the offload threshold or no artifact backend: keep
                // the fetched diff inline instead of discarding everything
                // past the 900-char summary — fetching it was the point of
                // `include_diff`.
                shaped["diff"] = json!(diff);
            }
        }
        let mut result = ToolResult::json(&json!({
            "summary": format!("PR #{number}: {}", shaped["title"].as_str().unwrap_or("")),
            "pr": shaped,
        }))
        .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        let mut artifacts = artifact_refs_from_context(&result.content, "github_pr_body");
        artifacts.extend(artifact_refs_from_context(
            &result.content,
            "github_pr_diff",
        ));
        if !artifacts.is_empty() {
            result = result.with_metadata(json!({ "task_updates": { "artifacts": artifacts } }));
        }
        Ok(result)
    }
}

#[async_trait]
impl ToolSpec for GithubCommentTool {
    fn name(&self) -> &'static str {
        "github_comment"
    }

    fn description(&self) -> &'static str {
        "Post an evidence-backed GitHub issue/PR comment with gh. Requires approval. Use blocker comments for partial work; do not claim closure without evidence."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "target": { "type": "string", "enum": ["issue", "pr"] },
                "number": { "type": "integer", "minimum": 1 },
                "body": { "type": "string" },
                "evidence": { "type": "object" },
                "dry_run": { "type": "boolean", "default": false }
            },
            "required": ["target", "number", "body", "evidence"],
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::Network, ToolCapability::RequiresApproval]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Required
    }

    fn defer_loading(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        validate_evidence(&input, false)?;
        let target = required_str(&input, "target")?;
        let number = required_u64(&input, "number")?;
        let body = required_str(&input, "body")?;
        if optional_bool(&input, "dry_run", false)? {
            return Ok(ToolResult::success(format!(
                "Dry run: would comment on {target} #{number}."
            )));
        }
        let subcmd = if target == "pr" { "pr" } else { "issue" };
        let number_s = number.to_string();
        run_gh_text(context, &[subcmd, "comment", &number_s, "--body", body]).await?;
        // The comment is already live; a failed artifact offload must not
        // turn the call into an Err — a retry would post the comment twice.
        // Record the miss instead: no artifact ref in the metadata.
        let artifact = match write_artifact_if_needed(
            context,
            "github_comment",
            body,
            BODY_ARTIFACT_THRESHOLD,
        )
        .await
        {
            Ok(artifact) => artifact,
            Err(err) => {
                tracing::warn!("comment artifact offload failed (comment posted): {err}");
                None
            }
        };
        let metadata = github_event_metadata(
            "comment",
            target,
            number,
            summarize(body, 240),
            None,
            artifact,
        );
        Ok(
            ToolResult::success(format!("Commented on {target} #{number}."))
                .with_metadata(metadata),
        )
    }
}

#[async_trait]
impl ToolSpec for GithubCloseIssueTool {
    fn name(&self) -> &'static str {
        "github_close_issue"
    }

    fn description(&self) -> &'static str {
        "Close a GitHub issue only when structured acceptance evidence is present and approved. For pull requests use github_close_pr; do not call PRs issues in user-facing output. Never close merely because the agent is stopping."
    }

    fn input_schema(&self) -> Value {
        close_input_schema()
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::Network, ToolCapability::RequiresApproval]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Required
    }

    fn defer_loading(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        close_github_thread(input, context, GithubCloseTarget::Issue).await
    }
}

#[async_trait]
impl ToolSpec for GithubClosePrTool {
    fn name(&self) -> &'static str {
        "github_close_pr"
    }

    fn description(&self) -> &'static str {
        "Close a GitHub pull request only when structured acceptance evidence is present and approved. Use this for PRs instead of github_close_issue so the UI, audit trail, and comments keep PR wording clear."
    }

    fn input_schema(&self) -> Value {
        close_input_schema()
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::Network, ToolCapability::RequiresApproval]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Required
    }

    fn defer_loading(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        close_github_thread(input, context, GithubCloseTarget::Pr).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GithubCloseTarget {
    Issue,
    Pr,
}

impl GithubCloseTarget {
    fn cli_subcommand(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::Pr => "pr",
        }
    }

    fn metadata_target(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::Pr => "pr",
        }
    }

    fn display(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::Pr => "PR",
        }
    }

    fn summary_subject(self) -> &'static str {
        match self {
            Self::Issue => "Issue",
            Self::Pr => "PR",
        }
    }
}

fn close_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "number": { "type": "integer", "minimum": 1 },
            "acceptance_criteria": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
            "evidence": {
                "type": "object",
                "properties": {
                    "files_changed": { "type": "array", "items": { "type": "string" } },
                    "tests_run": { "type": "array", "items": { "type": "string" } },
                    "commits": { "type": "array", "items": { "type": "string" } },
                    "final_status": { "type": "string" }
                },
                "required": ["files_changed", "tests_run", "final_status"]
            },
            "comment": { "type": "string" },
            "allow_dirty": { "type": "boolean", "default": false },
            "dry_run": { "type": "boolean", "default": false }
        },
        "required": ["number", "acceptance_criteria", "evidence"],
        "additionalProperties": false
    })
}

async fn close_github_thread(
    input: Value,
    context: &ToolContext,
    target: GithubCloseTarget,
) -> Result<ToolResult, ToolError> {
    validate_evidence(&input, true)?;
    let number = required_u64(&input, "number")?;
    let allow_dirty = optional_bool(&input, "allow_dirty", false)?;
    // A dry run changes nothing, so it owes no clean worktree: the probe —
    // and its failure outside a git repository — is the real close's
    // precondition. Every field is still validated above; what the preview
    // does not promise is that the real close will pass that probe.
    if optional_bool(&input, "dry_run", false)? {
        return Ok(ToolResult::success(format!(
            "Dry run: would close {} #{number}.",
            target.display()
        )));
    }
    if !allow_dirty {
        let status = git_status_porcelain(context).await?;
        if !status.trim().is_empty() {
            return Ok(ToolResult::error(format!(
                "Refusing to close {}: worktree is dirty and allow_dirty was false.",
                target.display()
            ))
            .with_metadata(json!({ "dirty_status": status })));
        }
    }
    let subcmd = target.cli_subcommand();
    let number_s = number.to_string();
    // Close first, comment after: if the comment post fails the thread is
    // still closed (the intended outcome), and a retry re-posts only the
    // comment — whereas comment-first left a posted comment behind an Err
    // that invited a duplicate on retry.
    let close_args: Vec<&str> = match target {
        GithubCloseTarget::Issue => vec!["issue", "close", &number_s, "--reason", "completed"],
        GithubCloseTarget::Pr => vec!["pr", "close", &number_s],
    };
    run_gh_text(context, &close_args).await?;
    let mut comment_failure = None;
    if let Some(comment) = optional_str(&input, "comment")
        && let Err(err) =
            run_gh_text(context, &[subcmd, "comment", &number_s, "--body", comment]).await
    {
        // The thread is closed (the intended outcome): the close must still
        // be recorded below, or the task timeline loses it. The model is told
        // the comment failed; a retry re-posts only the comment.
        tracing::warn!("close-comment post failed (thread closed): {err}");
        comment_failure = Some(err.to_string());
    }
    // A failed artifact write after the close+comment must not fail the
    // call (both side effects are live); log it so the audit trail's
    // missing artifact ref is explainable, instead of silently vanishing.
    let comment_artifact = match optional_str(&input, "comment") {
        Some(comment) => match write_artifact_if_needed(
            context,
            "github_close_comment",
            comment,
            BODY_ARTIFACT_THRESHOLD,
        )
        .await
        {
            Ok(artifact) => artifact,
            Err(err) => {
                tracing::warn!("close-comment artifact offload failed (comment posted): {err}");
                None
            }
        },
        None => None,
    };
    let metadata = github_event_metadata(
        "close",
        target.metadata_target(),
        number,
        format!(
            "{} closed as completed with structured evidence",
            target.summary_subject()
        ),
        None,
        comment_artifact,
    );
    let summary = format!("Closed {} #{number}.", target.display());
    match comment_failure {
        None => Ok(ToolResult::success(summary).with_metadata(metadata)),
        Some(err) => Ok(ToolResult::error(format!(
            "{summary} The follow-up comment failed: {err}"
        ))
        .with_metadata(metadata)),
    }
}

/// gh calls are bounded: a hung gh (credential prompt, network stall) must
/// not park the tool — and its caller's turn — forever.
const GH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

fn gh_bin() -> String {
    // The env override is a user contract; everything else resolves from
    // PATH through the shared dependency helper instead of a hardcoded
    // per-platform path list.
    if let Some(bin) = codesmith_config::codesmith_env("GH_BIN") {
        return bin;
    }
    codesmith_agent_runtime::dependencies::Gh::resolve().unwrap_or_else(|| "gh".to_string())
}

/// Render gh args for an error line without echoing payload values: the arg
/// after `--body` (a full comment/PR body) is replaced with a placeholder and
/// credential-shaped runs are scrubbed. Error strings reach the transcript
/// and the user's terminal verbatim.
fn error_args_label(args: &[&str]) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(args.len());
    let mut elide_next = false;
    for arg in args {
        if elide_next {
            parts.push("<body>".to_string());
            elide_next = false;
        } else if *arg == "--body" {
            parts.push((*arg).to_string());
            elide_next = true;
        } else {
            parts.push(crate::doctor_llm::redact_credentials(arg));
        }
    }
    parts.join(" ")
}

async fn run_gh_text(context: &ToolContext, args: &[&str]) -> Result<String, ToolError> {
    let out = tokio::time::timeout(
        GH_TIMEOUT,
        Command::new(gh_bin())
            .args(args)
            .current_dir(&context.workspace)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| {
        ToolError::execution_failed(format!(
            "gh {} timed out after {}s",
            error_args_label(args),
            GH_TIMEOUT.as_secs()
        ))
    })?
    .map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ToolError::not_available("gh CLI not found; install it or set CODESMITH_GH_BIN")
        } else {
            ToolError::execution_failed(format!("failed to run gh: {e}"))
        }
    })?;
    if !out.status.success() {
        return Err(ToolError::execution_failed(format!(
            "gh {} failed: {}",
            error_args_label(args),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

async fn run_gh_json(context: &ToolContext, args: &[&str]) -> Result<Value, ToolError> {
    let text = run_gh_text(context, args).await?;
    serde_json::from_str(&text).map_err(|e| ToolError::execution_failed(e.to_string()))
}

/// Run git for a probe, awaited and bounded like the `gh` calls. The sync
/// `Git::output` blocked the runtime thread (an index refresh on a large
/// repository can take seconds).
async fn git_output(
    context: &ToolContext,
    args: &[&str],
) -> Result<std::process::Output, ToolError> {
    let Some(mut cmd) = codesmith_agent_runtime::dependencies::Git::tokio_command() else {
        return Err(ToolError::not_available(
            "git is not installed or not in PATH",
        ));
    };
    cmd.args(args)
        .current_dir(&context.workspace)
        .kill_on_drop(true);
    tokio::time::timeout(GH_TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            ToolError::execution_failed(format!(
                "git {} timed out after {}s",
                args.join(" "),
                GH_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|e| {
            ToolError::execution_failed(format!("failed to run git {}: {e}", args.join(" ")))
        })
}

async fn ensure_github_repo(context: &ToolContext) -> Result<(), ToolError> {
    let out = git_output(context, &["rev-parse", "--is-inside-work-tree"]).await?;
    if out.status.success() {
        Ok(())
    } else {
        Err(ToolError::not_available(
            "current workspace is not a git repository",
        ))
    }
}

async fn git_status_porcelain(context: &ToolContext) -> Result<String, ToolError> {
    let out = git_output(context, &["status", "--porcelain"]).await?;
    // Fail closed: `Git::output` returns Ok even on a non-zero exit, and
    // an empty stdout from a FAILED status run read as "clean worktree" —
    // the close proceeded on an unverified tree (or from a non-git
    // workspace entirely).
    if !out.status.success() {
        return Err(ToolError::execution_failed(format!(
            "git status --porcelain failed ({}); refusing to close on an unverified worktree",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

async fn shape_large_text(
    context: &ToolContext,
    mut value: Value,
    label: &str,
    threshold: usize,
) -> Result<Value, ToolError> {
    let body = value
        .get("body")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    if let Some(body) = body
        && body.len() > threshold
    {
        // Truncate only when the offload actually produced an artifact;
        // with no active task and no task_data_dir the full body would be
        // replaced by a 1200-char summary with no copy retained anywhere —
        // silent data loss for a body the tool already fetched.
        if let Some(artifact) = write_artifact_if_needed(context, label, &body, threshold).await? {
            value["body_summary"] = json!(summarize(&body, 900));
            value["body_artifact"] = json!(artifact);
            value["body"] = json!(summarize(&body, 1200));
        }
    }
    Ok(value)
}

async fn write_artifact_if_needed(
    context: &ToolContext,
    label: &str,
    content: &str,
    threshold: usize,
) -> Result<Option<PathBuf>, ToolError> {
    if content.len() <= threshold {
        return Ok(None);
    }
    let Some(task_id) = context.runtime.active_task_id.as_deref() else {
        return Ok(None);
    };
    if let Some(manager) = context.runtime.task_manager.as_ref() {
        // The host write is synchronous file IO: off the runtime thread.
        let manager = std::sync::Arc::clone(manager);
        let (task_id, label, content) =
            (task_id.to_string(), label.to_string(), content.to_string());
        return tokio::task::spawn_blocking(move || {
            manager.write_task_artifact(&task_id, &label, &content)
        })
        .await
        .map_err(|e| ToolError::execution_failed(format!("artifact task failed: {e}")))?
        .map(Some)
        .map_err(|e| ToolError::execution_failed(e.to_string()));
    }
    let Some(data_dir) = context.runtime.task_data_dir.as_ref() else {
        return Ok(None);
    };
    let dir = data_dir.join("artifacts").join(task_id);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| ToolError::execution_failed(format!("create artifact dir: {e}")))?;
    let absolute = dir.join(format!(
        "{}_{}.txt",
        Utc::now().format("%Y%m%dT%H%M%S%.3fZ"),
        sanitize_filename(label)
    ));
    tokio::fs::write(&absolute, content)
        .await
        .map_err(|e| ToolError::execution_failed(format!("write artifact: {e}")))?;
    Ok(Some(
        absolute
            .strip_prefix(data_dir)
            .map(Path::to_path_buf)
            .unwrap_or(absolute),
    ))
}

fn artifact_refs_from_context(content: &str, label: &str) -> Vec<TaskArtifactRef> {
    let Ok(value) = serde_json::from_str::<Value>(content) else {
        return Vec::new();
    };
    let (path_key, summary_key) = if label.ends_with("_diff") {
        ("diff_artifact", "diff_summary")
    } else {
        ("body_artifact", "body_summary")
    };
    let mut refs = Vec::new();
    collect_artifact_refs(&value, path_key, summary_key, label, &mut refs);
    refs
}

fn collect_artifact_refs(
    value: &Value,
    path_key: &str,
    summary_key: &str,
    label: &str,
    refs: &mut Vec<TaskArtifactRef>,
) {
    match value {
        Value::Object(map) => {
            if let Some(path) = map.get(path_key).and_then(Value::as_str) {
                let summary = map
                    .get(summary_key)
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("GitHub {label} artifact"));
                refs.push(TaskArtifactRef {
                    label: label.to_string(),
                    path: PathBuf::from(path),
                    summary,
                    created_at: Utc::now(),
                });
            }
            for child in map.values() {
                collect_artifact_refs(child, path_key, summary_key, label, refs);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_artifact_refs(child, path_key, summary_key, label, refs);
            }
        }
        _ => {}
    }
}

fn github_event_metadata(
    action: &str,
    target: &str,
    number: u64,
    summary: String,
    url: Option<String>,
    artifact: Option<PathBuf>,
) -> Value {
    let artifacts = artifact
        .map(|path| {
            json!([TaskArtifactRef {
                label: format!("github_{action}"),
                path,
                summary: summary.clone(),
                created_at: Utc::now(),
            }])
        })
        .unwrap_or_else(|| json!([]));
    json!({
        "task_updates": {
            "github_event": TaskGithubEvent {
                id: format!("gh_{}", &Uuid::new_v4().to_string()[..8]),
                action: action.to_string(),
                target: target.to_string(),
                number,
                summary,
                url,
                recorded_at: Utc::now(),
            },
            "artifacts": artifacts
        }
    })
}

fn validate_evidence(input: &Value, closing: bool) -> Result<(), ToolError> {
    let evidence = input
        .get("evidence")
        .and_then(Value::as_object)
        .ok_or_else(|| ToolError::invalid_input("evidence object is required"))?;
    if closing {
        let criteria = input
            .get("acceptance_criteria")
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
            .ok_or_else(|| ToolError::invalid_input("acceptance_criteria must be non-empty"))?;
        if criteria
            .iter()
            .any(|item| item.as_str().unwrap_or("").trim().is_empty())
        {
            return Err(ToolError::invalid_input(
                "acceptance_criteria entries must be non-empty",
            ));
        }
        // Presence-only checks accepted `{"files_changed": [], "tests_run":
        // [], "final_status": ""}` — exactly the no-evidence case the guard
        // exists to block. Require non-empty substance.
        for key in ["files_changed", "tests_run"] {
            let non_empty = evidence
                .get(key)
                .and_then(Value::as_array)
                .is_some_and(|items| !items.is_empty());
            if !non_empty {
                return Err(ToolError::invalid_input(format!(
                    "closure evidence {key} must be a non-empty array"
                )));
            }
        }
        let status_ok = evidence
            .get("final_status")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !status_ok {
            return Err(ToolError::invalid_input(
                "closure evidence final_status must be a non-empty string",
            ));
        }
    } else if evidence.is_empty() {
        // The tool promises an "evidence-backed comment"; `{}` carried no
        // evidence at all.
        return Err(ToolError::invalid_input(
            "comment evidence must include at least one field",
        ));
    }
    Ok(())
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
    out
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
    fn close_schema_requires_structured_evidence() {
        let schema = GithubCloseIssueTool.input_schema();
        assert!(
            schema["properties"]["evidence"]["required"]
                .as_array()
                .expect("required")
                .contains(&json!("tests_run"))
        );
    }

    #[test]
    fn close_pr_schema_requires_structured_evidence() {
        let schema = GithubClosePrTool.input_schema();
        assert!(
            schema["properties"]["evidence"]["required"]
                .as_array()
                .expect("required")
                .contains(&json!("tests_run"))
        );
    }

    #[test]
    fn close_tools_distinguish_issue_and_pr_wording() {
        assert_eq!(GithubCloseTarget::Issue.display(), "issue");
        assert_eq!(GithubCloseTarget::Pr.display(), "PR");
        assert!(
            GithubCloseIssueTool
                .description()
                .contains("github_close_pr")
        );
        assert!(GithubClosePrTool.description().contains("pull request"));
    }

    #[test]
    fn missing_close_evidence_refuses() {
        let input = json!({
            "number": 1,
            "acceptance_criteria": ["done"],
            "evidence": { "files_changed": [] }
        });
        let err = validate_evidence(&input, true).expect_err("should refuse");
        // The empty array is rejected before the missing key would be.
        assert!(err.to_string().contains("files_changed"));
    }

    /// Presence-only checks used to accept all-empty evidence — the exact
    /// no-evidence case the closure guard exists to block.
    #[test]
    fn empty_closure_evidence_refuses() {
        let input = json!({
            "number": 1,
            "acceptance_criteria": ["done"],
            "evidence": {
                "files_changed": [],
                "tests_run": ["cargo test"],
                "final_status": "  "
            }
        });
        let err = validate_evidence(&input, true).expect_err("should refuse");
        assert!(err.to_string().contains("files_changed"));
    }

    #[test]
    fn blank_final_status_refuses() {
        let input = json!({
            "number": 1,
            "acceptance_criteria": ["done"],
            "evidence": {
                "files_changed": ["src/a.rs"],
                "tests_run": ["cargo test"],
                "final_status": ""
            }
        });
        let err = validate_evidence(&input, true).expect_err("should refuse");
        assert!(err.to_string().contains("final_status"));
    }

    #[test]
    fn empty_comment_evidence_object_refuses() {
        let input = json!({ "target": "issue", "number": 1, "body": "b", "evidence": {} });
        let err = validate_evidence(&input, false).expect_err("should refuse");
        assert!(err.to_string().contains("at least one field"));
    }

    #[test]
    fn missing_evidence_object_refuses_for_comments_and_closures() {
        let comment = json!({ "target": "issue", "number": 1, "body": "b" });
        let err = validate_evidence(&comment, false).expect_err("should refuse");
        assert!(err.to_string().contains("evidence object is required"));

        let close = json!({ "number": 1, "acceptance_criteria": ["done"] });
        let err = validate_evidence(&close, true).expect_err("should refuse");
        assert!(err.to_string().contains("evidence object is required"));
    }

    #[test]
    fn acceptance_criteria_must_be_present_and_substantive() {
        let missing = json!({
            "number": 1,
            "evidence": { "files_changed": ["a"], "tests_run": ["t"], "final_status": "ok" }
        });
        let err = validate_evidence(&missing, true).expect_err("should refuse");
        assert!(err.to_string().contains("acceptance_criteria"), "{err}");

        let empty_entry = json!({
            "number": 1,
            "acceptance_criteria": ["done", "  "],
            "evidence": { "files_changed": ["a"], "tests_run": ["t"], "final_status": "ok" }
        });
        let err = validate_evidence(&empty_entry, true).expect_err("should refuse");
        assert!(
            err.to_string().contains("entries must be non-empty"),
            "{err}"
        );
    }

    #[test]
    fn substantive_evidence_passes_validation() {
        let closing = json!({
            "number": 1,
            "acceptance_criteria": ["tests green"],
            "evidence": { "files_changed": ["src/a.rs"], "tests_run": ["cargo test"], "final_status": "green" }
        });
        validate_evidence(&closing, true).expect("substantive closure evidence passes");

        let comment = json!({ "evidence": { "note": "partial work" } });
        validate_evidence(&comment, false).expect("non-empty comment evidence passes");
    }

    #[test]
    fn close_target_mapping_table() {
        for (target, subcmd, metadata, subject, display) in [
            (GithubCloseTarget::Issue, "issue", "issue", "Issue", "issue"),
            (GithubCloseTarget::Pr, "pr", "pr", "PR", "PR"),
        ] {
            assert_eq!(target.cli_subcommand(), subcmd);
            assert_eq!(target.metadata_target(), metadata);
            assert_eq!(target.summary_subject(), subject);
            assert_eq!(target.display(), display);
        }
    }

    #[test]
    fn error_args_label_elides_bodies_and_redacts_credentials() {
        assert_eq!(
            error_args_label(&["issue", "comment", "7", "--body", "secret text"]),
            "issue comment 7 --body <body>",
            "the arg after --body is replaced, not echoed"
        );
        assert_eq!(
            error_args_label(&["pr", "view", "--body"]),
            "pr view --body",
            "a trailing --body with no value labels nothing"
        );
        assert_eq!(
            error_args_label(&["issue", "view", "9"]),
            "issue view 9",
            "plain args pass through joined"
        );
        let labelled = error_args_label(&["issue", "comment", "api_key=sk-123456"]);
        assert_eq!(labelled, "issue comment <redacted>", "{labelled}");
    }

    #[test]
    fn summarize_truncates_long_text_and_strips_control_chars() {
        assert_eq!(summarize("short", 10), "short");
        let truncated = summarize("0123456789a", 8);
        assert_eq!(truncated, "01234...", "{truncated}");
        assert_eq!(summarize("exactly-five", 16), "exactly-five");
        assert_eq!(
            summarize("a\u{1}b\u{7}", 10),
            "ab",
            "control chars (except newline/tab) are dropped"
        );
        assert_eq!(summarize("a\nb\tc", 10), "a\nb\tc");
        assert_eq!(summarize("", 10), "");
    }

    #[test]
    fn sanitize_filename_folds_unsafe_chars() {
        assert_eq!(sanitize_filename("pr_diff"), "pr_diff");
        assert_eq!(sanitize_filename("issue body/back:1"), "issue_body_back_1");
        assert_eq!(sanitize_filename("###"), "___");
        assert_eq!(sanitize_filename(""), "artifact");
        assert_eq!(sanitize_filename("café"), "caf_");
    }

    fn gh_ctx(workspace: &std::path::Path) -> ToolContext {
        let mut ctx = ToolContext::new(workspace);
        ctx.runtime = crate::tools::spec::RuntimeToolServices::default();
        ctx
    }

    /// A test's git setup step: a failure names the command instead of
    /// leaving the test to fail on the repository it never got.
    async fn git(repo: &std::path::Path, args: &[&str]) {
        let out = tokio::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .await
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn gh_bin_honors_the_env_override() {
        let _guard = codesmith_agent_runtime::test_support::lock_test_env();
        let override_bin = std::env::temp_dir().join(format!(
            "gh-override-{}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let guard = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_GH_BIN",
            &override_bin,
        );
        assert_eq!(gh_bin(), override_bin.to_string_lossy());
        drop(guard);
        // Without the override the shared resolver runs: any non-empty binary name.
        assert!(!gh_bin().is_empty());
    }

    #[tokio::test]
    async fn write_artifact_offloads_only_large_content_with_a_task() {
        let dir = std::env::temp_dir().join(format!("gh-artifacts-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dirs");
        let small = "x".repeat(100);
        let large = "y".repeat(BODY_ARTIFACT_THRESHOLD + 1);

        // No active task: never offloads, even above the threshold.
        let mut ctx = gh_ctx(&dir);
        ctx.runtime.task_data_dir = Some(dir.clone());
        assert_eq!(
            write_artifact_if_needed(&ctx, "issue_body", &large, BODY_ARTIFACT_THRESHOLD)
                .await
                .expect("no-task path is Ok"),
            None
        );

        // Below the threshold: no artifact even with a task.
        let mut ctx = gh_ctx(&dir);
        ctx.runtime.active_task_id = Some("task_1".to_string());
        ctx.runtime.task_data_dir = Some(dir.clone());
        assert_eq!(
            write_artifact_if_needed(&ctx, "issue_body", &small, BODY_ARTIFACT_THRESHOLD)
                .await
                .expect("small content is Ok"),
            None
        );

        // Large + task + data dir: writes under artifacts/<task>/ and returns
        // a path relative to the data dir.
        let reference =
            write_artifact_if_needed(&ctx, "issue body/1", &large, BODY_ARTIFACT_THRESHOLD)
                .await
                .expect("offload")
                .expect("artifact path");
        assert!(
            reference.starts_with("artifacts/task_1/"),
            "relative to the data dir: {reference:?}"
        );
        let absolute = dir.join(&reference);
        let on_disk = std::fs::read_to_string(&absolute).expect("artifact written");
        assert_eq!(on_disk, large);
        assert!(
            absolute
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("2") && n.contains("issue_body_1")),
            "timestamped, sanitized file name: {absolute:?}"
        );

        // Large + task but no data dir and no manager: nothing to write to.
        let mut ctx = gh_ctx(&dir);
        ctx.runtime.active_task_id = Some("task_2".to_string());
        assert_eq!(
            write_artifact_if_needed(&ctx, "issue_body", &large, BODY_ARTIFACT_THRESHOLD)
                .await
                .expect("no backend is Ok"),
            None
        );
    }

    #[tokio::test]
    async fn shape_large_text_offloads_and_summarizes_only_with_artifact_backend() {
        let dir = std::env::temp_dir().join(format!("gh-shape-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dirs");
        let big_body = "z".repeat(BODY_ARTIFACT_THRESHOLD + 10);
        let value = json!({ "title": "T", "body": big_body });

        // No backend: the fetched body must be kept whole (data-loss guard).
        let ctx = gh_ctx(&dir);
        let shaped = shape_large_text(&ctx, value.clone(), "issue_body", BODY_ARTIFACT_THRESHOLD)
            .await
            .expect("shape");
        assert_eq!(shaped["body"].as_str(), Some(big_body.as_str()));
        assert!(shaped.get("body_summary").is_none());

        // With a task backend: body is summarized, artifact referenced.
        let mut ctx = gh_ctx(&dir);
        ctx.runtime.active_task_id = Some("task_1".to_string());
        ctx.runtime.task_data_dir = Some(dir.clone());
        let shaped = shape_large_text(&ctx, value, "issue_body", BODY_ARTIFACT_THRESHOLD)
            .await
            .expect("shape");
        assert!(
            shaped["body"]
                .as_str()
                .is_some_and(|body| body.len() < big_body.len()),
            "body truncated once the artifact retains the copy"
        );
        assert!(shaped["body_summary"].is_string());
        assert!(shaped["body_artifact"].is_string());

        // Small bodies pass through untouched even with a backend.
        let small = json!({ "title": "T", "body": "tiny" });
        let shaped = shape_large_text(&ctx, small.clone(), "issue_body", BODY_ARTIFACT_THRESHOLD)
            .await
            .expect("shape");
        assert_eq!(shaped, small);
    }

    #[test]
    fn artifact_refs_from_context_collects_nested_references() {
        assert!(
            artifact_refs_from_context("not json", "github_issue_body").is_empty(),
            "non-JSON tool content yields no refs"
        );

        let body = json!({
            "summary": "Issue #1: T",
            "issue": {
                "title": "T",
                "body_artifact": "artifacts/t1/issue_body_1.txt",
                "body_summary": "first 900 chars"
            }
        })
        .to_string();
        let refs = artifact_refs_from_context(&body, "github_issue_body");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].label, "github_issue_body");
        assert_eq!(refs[0].path, PathBuf::from("artifacts/t1/issue_body_1.txt"));
        assert_eq!(refs[0].summary, "first 900 chars");

        // Diff label keys + default summary when the summary key is absent.
        let diff = json!({
            "pr": { "diff_artifact": "artifacts/t2/pr_diff.txt", "nested": [{ "diff_artifact": "artifacts/t3/pr_diff.txt" }] }
        })
        .to_string();
        let refs = artifact_refs_from_context(&diff, "github_pr_diff");
        assert_eq!(refs.len(), 2, "objects and arrays are walked");
        assert_eq!(refs[0].path, PathBuf::from("artifacts/t2/pr_diff.txt"));
        assert_eq!(
            refs[1].summary, "GitHub github_pr_diff artifact",
            "fallback summary names the label"
        );

        // A body-shaped payload under a diff label finds nothing.
        let mismatch = json!({ "body_artifact": "x" }).to_string();
        assert!(artifact_refs_from_context(&mismatch, "github_pr_diff").is_empty());
    }

    #[test]
    fn github_event_metadata_carries_event_and_optional_artifact() {
        let bare = github_event_metadata(
            "comment",
            "issue",
            5,
            "did the thing".to_string(),
            None,
            None,
        );
        assert_eq!(bare["task_updates"]["github_event"]["action"], "comment");
        assert_eq!(bare["task_updates"]["github_event"]["target"], "issue");
        assert_eq!(bare["task_updates"]["github_event"]["number"], 5);
        assert_eq!(
            bare["task_updates"]["github_event"]["summary"],
            "did the thing"
        );
        assert!(
            bare["task_updates"]["github_event"]["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("gh_")),
            "event id is a prefixed uuid"
        );
        assert_eq!(bare["task_updates"]["artifacts"], json!([]));

        let with_artifact = github_event_metadata(
            "close",
            "pr",
            9,
            "closed".to_string(),
            None,
            Some(PathBuf::from("artifacts/t9/close.txt")),
        );
        let artifacts = with_artifact["task_updates"]["artifacts"]
            .as_array()
            .unwrap();
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0]["label"], "github_close");
        assert_eq!(artifacts[0]["path"], "artifacts/t9/close.txt");
    }

    #[test]
    fn close_and_comment_tool_metadata_surface() {
        let comment = GithubCommentTool;
        assert_eq!(comment.name(), "github_comment");
        assert!(comment.description().contains("evidence-backed"));
        assert_eq!(
            comment.approval_requirement(),
            ApprovalRequirement::Required
        );
        assert!(comment.capabilities().contains(&ToolCapability::Network));
        assert!(
            comment
                .capabilities()
                .contains(&ToolCapability::RequiresApproval)
        );
        assert!(
            comment.input_schema()["required"]
                .as_array()
                .unwrap()
                .contains(&json!("evidence"))
        );

        let issue_ctx = GithubIssueContextTool;
        assert_eq!(issue_ctx.approval_requirement(), ApprovalRequirement::Auto);
        assert!(issue_ctx.capabilities().contains(&ToolCapability::ReadOnly));
        assert_eq!(
            issue_ctx.input_schema()["properties"]["include_comments"]["default"],
            true
        );

        let pr_ctx = GithubPrContextTool;
        assert_eq!(pr_ctx.approval_requirement(), ApprovalRequirement::Auto);
        assert_eq!(
            pr_ctx.input_schema()["properties"]["include_diff"]["default"],
            false
        );

        for tool_name in ["github_close_issue", "github_close_pr"] {
            let tool: Box<dyn ToolSpec> = if tool_name == "github_close_issue" {
                Box::new(GithubCloseIssueTool)
            } else {
                Box::new(GithubClosePrTool)
            };
            assert_eq!(tool.name(), tool_name);
            assert_eq!(tool.approval_requirement(), ApprovalRequirement::Required);
            assert!(
                tool.input_schema()["properties"]["evidence"]["required"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("final_status"))
            );
        }
    }

    /// A valid closure call with `allow_dirty` at its default: a real close
    /// then owes a clean worktree, so a test that needs the probe skipped
    /// sets the override itself.
    fn closing_input(number: u64, dry_run: bool) -> serde_json::Value {
        json!({
            "number": number,
            "acceptance_criteria": ["tests green"],
            "evidence": {
                "files_changed": ["src/a.rs"],
                "tests_run": ["cargo test"],
                "final_status": "green"
            },
            "dry_run": dry_run,
        })
    }

    /// `gh issue close` succeeds and the follow-up comment fails: the call
    /// used to end in the comment's error, and the close never reached the
    /// task record.
    #[tokio::test]
    async fn a_failed_close_comment_still_records_the_close() {
        let _guard = codesmith_agent_runtime::test_support::lock_test_env();
        let workspace = std::env::temp_dir().join(format!("gh-close-comment-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).expect("dirs");
        let script = workspace.join("gh-close-only.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\ncase \"$1 $2\" in\n  \"issue close\") exit 0 ;;\n  *) echo 'comment rejected' >&2; exit 1 ;;\nesac\n",
        )
        .expect("script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        let _gh =
            codesmith_agent_runtime::test_support::EnvVarGuard::set("CODESMITH_GH_BIN", &script);
        let ctx = gh_ctx(&workspace);

        // Not a git repository: only `allow_dirty` gets a real close past
        // the worktree probe.
        let mut input = closing_input(7, false);
        input["allow_dirty"] = json!(true);
        input["comment"] = json!("done here");
        let result = GithubCloseIssueTool
            .execute(input, &ctx)
            .await
            .expect("the close is reported, not failed with the comment");

        assert!(!result.success, "the comment failure is visible");
        assert!(result.content.contains("#7"), "{}", result.content);
        let metadata = result.metadata.expect("the close event is recorded");
        assert_eq!(metadata["task_updates"]["github_event"]["action"], "close");
    }

    /// A dry run never reaches `gh` and never runs the git worktree probe —
    /// on any host: `gh` is pointed at nothing and the workspace is not a
    /// git repository, so reaching either would fail. `allow_dirty` keeps its
    /// default: the probe is skipped by `dry_run` itself, not by the
    /// override the fixture used to carry.
    #[tokio::test]
    async fn close_tools_dry_run_skips_gh_and_git_entirely() {
        let _guard = codesmith_agent_runtime::test_support::lock_test_env();
        let workspace = std::env::temp_dir().join(format!("gh-close-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).expect("dirs");
        let _gh = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_GH_BIN",
            workspace.join("gh-not-on-this-path"),
        );
        let ctx = gh_ctx(&workspace);

        let result = GithubCloseIssueTool
            .execute(closing_input(7, true), &ctx)
            .await
            .expect("a dry run needs no gh");
        assert!(
            result.content.contains("Dry run: would close issue #7."),
            "{}",
            result.content
        );

        let result = GithubClosePrTool
            .execute(closing_input(8, true), &ctx)
            .await
            .expect("a dry run needs no gh");
        assert!(
            result.content.contains("Dry run: would close PR #8."),
            "{}",
            result.content
        );
    }

    /// A real close owes a clean worktree: it is refused on a dirty one, and
    /// `allow_dirty` is what gets it past the probe. A dry run never runs the
    /// probe, so the same dirty tree still gets its preview.
    #[tokio::test]
    async fn close_tool_refuses_a_dirty_worktree_but_a_dry_run_previews() {
        let _guard = codesmith_agent_runtime::test_support::lock_test_env();
        let repo = std::env::temp_dir().join(format!("gh-dirty-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&repo).expect("dirs");
        git(&repo, &["init", "-q"]).await;
        std::fs::write(repo.join("staged.txt"), "pending\n").expect("file");
        // Staged rather than left untracked: `A  staged.txt` is reported
        // whatever the host's `status.showUntrackedFiles` says.
        git(&repo, &["add", "staged.txt"]).await;
        // Reached only once the probe is passed — and nothing is there.
        let _gh = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_GH_BIN",
            repo.join("gh-not-on-this-path"),
        );
        let ctx = gh_ctx(&repo);

        let result = GithubCloseIssueTool
            .execute(closing_input(7, false), &ctx)
            .await
            .expect("a dirty worktree is refused, not closed");
        assert!(!result.success, "{}", result.content);
        assert!(
            result
                .content
                .contains("worktree is dirty and allow_dirty was false."),
            "{}",
            result.content
        );
        let metadata = result.metadata.expect("the refusal reports the tree");
        assert_eq!(metadata["dirty_status"], json!("A  staged.txt\n"));

        let mut input = closing_input(7, false);
        input["allow_dirty"] = json!(true);
        let err = GithubCloseIssueTool
            .execute(input, &ctx)
            .await
            .expect_err("the probe is skipped, so the missing gh is what fails");
        assert!(err.to_string().contains("gh CLI not found"), "{err}");

        let result = GithubCloseIssueTool
            .execute(closing_input(7, true), &ctx)
            .await
            .expect("a dry run owes neither a clean worktree nor gh");
        assert!(
            result.content.contains("Dry run: would close issue #7."),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn close_tool_without_a_gh_binary_fails_loud_not_available() {
        let _guard = codesmith_agent_runtime::test_support::lock_test_env();
        let workspace = std::env::temp_dir().join(format!("gh-missing-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).expect("dirs");
        let missing = workspace.join("gh-definitely-not-here");
        let _gh =
            codesmith_agent_runtime::test_support::EnvVarGuard::set("CODESMITH_GH_BIN", &missing);
        let ctx = gh_ctx(&workspace);

        // Not a git repository: only `allow_dirty` gets a real close past
        // the worktree probe to the missing binary.
        let mut input = closing_input(7, false);
        input["allow_dirty"] = json!(true);
        let err = GithubCloseIssueTool
            .execute(input, &ctx)
            .await
            .expect_err("spawn fails, nothing runs");
        assert!(
            err.to_string().contains("gh CLI not found"),
            "not_available surfaces the install hint: {err}"
        );
    }

    #[tokio::test]
    async fn comment_tool_dry_run_returns_without_gh() {
        let workspace = std::env::temp_dir().join(format!("gh-comment-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).expect("dirs");
        let ctx = gh_ctx(&workspace);

        let result = GithubCommentTool
            .execute(
                json!({
                    "target": "issue",
                    "number": 3,
                    "body": "partial work: tests added",
                    "evidence": { "tests": ["cargo test cli"] },
                    "dry_run": true,
                }),
                &ctx,
            )
            .await
            .expect("dry run needs no gh");
        assert!(
            result
                .content
                .contains("Dry run: would comment on issue #3."),
            "{}",
            result.content
        );

        let err = GithubCommentTool
            .execute(
                json!({
                    "target": "pr",
                    "number": 3,
                    "body": "b",
                    "evidence": {},
                    "dry_run": true,
                }),
                &ctx,
            )
            .await
            .expect_err("empty evidence refuses before anything runs");
        assert!(err.to_string().contains("at least one field"), "{err}");
    }
}
