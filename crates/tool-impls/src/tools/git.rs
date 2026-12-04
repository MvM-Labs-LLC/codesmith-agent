//! Git power tools: `git_status` and `git_diff`.
//!
//! These tools are read-only wrappers around common git inspection commands,
//! scoped to the workspace and optionally to a sub-path within it.

use std::fs;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::{Value, json};

use codesmith_agent_runtime::dependencies::ExternalTool;

use codesmith_agent_runtime::tools::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec,
    optional_bool, optional_str, optional_u64,
};
use codesmith_agent_runtime::tools::tool_catalog::{GIT_DIFF_NAME, GIT_STATUS_NAME};

const MAX_OUTPUT_CHARS: usize = 40_000;
const DEFAULT_UNIFIED: u64 = 3;
const MAX_UNIFIED: u64 = 50;

// === GitStatusTool ===

/// Tool for reading the concise git status of the workspace.
pub struct GitStatusTool;

#[async_trait]
impl ToolSpec for GitStatusTool {
    fn name(&self) -> &'static str {
        GIT_STATUS_NAME
    }

    fn description(&self) -> &'static str {
        "Run `git status --porcelain=v1 -b` in the workspace (optionally scoped to a path)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Optional subdirectory or file to scope the status to (must be within the workspace)."
                }
            },
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly, ToolCapability::Sandboxable]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let git_ctx = resolve_git_context(context, optional_str(&input, "path"))?;

        // `--no-optional-locks`: a read-only status must not opportunistically
        // refresh and write `.git/index` (and so never contend the index lock
        // with a concurrent real git invocation).
        let mut args = vec![
            "--no-optional-locks".to_string(),
            "-c".to_string(),
            "core.quotepath=false".to_string(),
            "status".to_string(),
            "--porcelain=v1".to_string(),
            "-b".to_string(),
        ];
        if let Some(pathspec) = &git_ctx.pathspec {
            args.push("--".to_string());
            args.push(pathspec.display().to_string());
        }

        let command_str = format_command(&git_ctx.working_dir, &args);
        let output = run_git_command(&git_ctx.working_dir, &args).await?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let message = format!("git status failed: {}", stderr.trim());
            return Ok(ToolResult::error(message).with_metadata(json!({
                "command": command_str,
                "exit_code": output.status.code(),
                "stderr": stderr.trim(),
            })));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let (content, truncated, omitted_chars) = truncate_with_note(&stdout, MAX_OUTPUT_CHARS);

        Ok(ToolResult::success(content).with_metadata(json!({
            "command": command_str,
            "working_dir": git_ctx.working_dir,
            "pathspec": git_ctx.pathspec,
            "truncated": truncated,
            "omitted_chars": omitted_chars,
        })))
    }
}

// === GitDiffTool ===

/// Tool for reading git diffs in the workspace.
pub struct GitDiffTool;

#[async_trait]
impl ToolSpec for GitDiffTool {
    fn name(&self) -> &'static str {
        GIT_DIFF_NAME
    }

    fn description(&self) -> &'static str {
        "Run `git diff` in the workspace with sensible defaults and safe truncation."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Optional subdirectory or file to scope the diff to (must be within the workspace)."
                },
                "cached": {
                    "type": "boolean",
                    "description": "When true, diff staged changes (`--cached`)."
                },
                "unified": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_UNIFIED,
                    "default": DEFAULT_UNIFIED,
                    "description": "Number of context lines to include around changes."
                }
            },
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly, ToolCapability::Sandboxable]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let git_ctx = resolve_git_context(context, optional_str(&input, "path"))?;
        let cached = optional_bool(&input, "cached", false)?;
        let unified = optional_u64(&input, "unified", DEFAULT_UNIFIED)?.min(MAX_UNIFIED);

        let mut args = vec![
            "-c".to_string(),
            "core.quotepath=false".to_string(),
            "diff".to_string(),
            "--no-color".to_string(),
            "--no-ext-diff".to_string(),
            format!("--unified={unified}"),
        ];
        if cached {
            args.push("--cached".to_string());
        }
        if let Some(pathspec) = &git_ctx.pathspec {
            args.push("--".to_string());
            args.push(pathspec.display().to_string());
        }

        let command_str = format_command(&git_ctx.working_dir, &args);
        let output = run_git_command(&git_ctx.working_dir, &args).await?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let message = format!("git diff failed: {}", stderr.trim());
            return Ok(ToolResult::error(message).with_metadata(json!({
                "command": command_str,
                "exit_code": output.status.code(),
                "stderr": stderr.trim(),
            })));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let (content, truncated, omitted_chars) = truncate_with_note(&stdout, MAX_OUTPUT_CHARS);

        Ok(ToolResult::success(content).with_metadata(json!({
            "command": command_str,
            "working_dir": git_ctx.working_dir,
            "pathspec": git_ctx.pathspec,
            "cached": cached,
            "unified": unified,
            "truncated": truncated,
            "omitted_chars": omitted_chars,
        })))
    }
}

// === Helpers ===

struct GitContext {
    working_dir: PathBuf,
    pathspec: Option<PathBuf>,
}

/// Where a git query with no `path` runs, and what it is scoped to: the
/// session's effective directory. After `enter_worktree` that is the
/// worktree — the session's edits are there, and the queries used to report
/// the main checkout. A worktree is its own repository root (a `.git` file
/// where a checkout has the directory), so the query is scoped to it even
/// when it sits inside the workspace (`.worktrees/…`). A plain `cd` into a
/// subdirectory does not narrow the query: the scope stays the workspace
/// root, as it would in a terminal.
pub(super) fn default_scope(context: &ToolContext) -> (PathBuf, Option<PathBuf>) {
    let workspace = canonical_or_workspace(&context.workspace);
    let cwd = canonical_or_workspace(&context.cwd);
    let dot = || Some(PathBuf::from("."));
    if cwd.join(".git").exists() || cwd == workspace || !cwd.starts_with(&workspace) {
        (cwd, dot())
    } else {
        let root = PathBuf::from(format!(":(literal){}", workspace.display()));
        (cwd, Some(root))
    }
}

fn resolve_git_context(context: &ToolContext, path: Option<&str>) -> Result<GitContext, ToolError> {
    // Default to "." so git's upward repository discovery can never report
    // paths (or diff contents) outside the session's directory when it sits
    // inside a larger repo; both callers append this after `--`.
    let (mut working_dir, mut pathspec) = default_scope(context);

    if let Some(raw) = path {
        let resolved = context.resolve_path(raw)?;
        let metadata = fs::metadata(&resolved).map_err(|e| {
            ToolError::invalid_input(format!(
                "Path does not exist or is not accessible: {raw} ({e})"
            ))
        })?;

        if metadata.is_dir() {
            working_dir = resolved;
            pathspec = Some(PathBuf::from("."));
        } else {
            // For file paths, run from the parent and scope to the file name.
            let parent = resolved.parent().ok_or_else(|| {
                ToolError::invalid_input(format!("Path has no parent directory: {raw}"))
            })?;
            working_dir = parent.to_path_buf();
            pathspec = Some(pathspec_from(&working_dir, &resolved));
        }
    }

    if !working_dir.exists() {
        return Err(ToolError::invalid_input(format!(
            "Working directory does not exist: {}",
            working_dir.display()
        )));
    }

    Ok(GitContext {
        working_dir,
        pathspec,
    })
}

fn canonical_or_workspace(workspace: &Path) -> PathBuf {
    workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf())
}

fn pathspec_from(working_dir: &Path, resolved: &Path) -> PathBuf {
    match resolved.strip_prefix(working_dir) {
        Ok(rel) if rel.as_os_str().is_empty() => PathBuf::from("."),
        // `:(literal)` disables pathspec globbing/magic: a file literally
        // named `*.rs` must not act as a glob, and `:!secret.txt` must not
        // become an exclude pathspec that silently widens the scoping.
        Ok(rel) => PathBuf::from(format!(":(literal){}", rel.display())),
        // Unreachable for canonical paths (working_dir == resolved.parent()),
        // but never silently widen a file-scoped query to the whole
        // directory: git accepts absolute pathspecs, so fall back to the
        // full literal path instead of ".".
        Err(_) => PathBuf::from(format!(":(literal){}", resolved.display())),
    }
}

/// Per-stream capture cap for git output: a pathological diff (minified
/// churn) must not buffer whole into memory before the display truncation
/// runs. Bounds memory; the head of the stream is what display keeps.
const GIT_OUTPUT_CAP_BYTES: usize = 32 * 1024 * 1024;

pub(super) async fn run_git_command(
    working_dir: &Path,
    args: &[String],
) -> Result<std::process::Output, ToolError> {
    let Some(mut cmd) = codesmith_agent_runtime::dependencies::Git::tokio_command() else {
        return Err(ToolError::not_available(
            "git is not installed or not in PATH",
        ));
    };
    cmd.args(args)
        .current_dir(working_dir)
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ToolError::not_available("git is not installed or not in PATH")
        } else {
            ToolError::execution_failed(format!("Failed to run git: {e}"))
        }
    })?;
    let mut stdout = child.stdout.take().expect("stdout piped above");
    let mut stderr = child.stderr.take().expect("stderr piped above");
    let stdout_task = tokio::spawn(async move {
        codesmith_agent_runtime::utils::read_capped(&mut stdout, GIT_OUTPUT_CAP_BYTES).await
    });
    let stderr_task = tokio::spawn(async move {
        codesmith_agent_runtime::utils::read_capped(&mut stderr, GIT_OUTPUT_CAP_BYTES).await
    });
    let status = child
        .wait()
        .await
        .map_err(|e| ToolError::execution_failed(format!("Failed to run git: {e}")))?;
    let (stdout, _dropped_out) = stdout_task.await.unwrap_or_default();
    let (stderr, _dropped_err) = stderr_task.await.unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

fn format_command(working_dir: &Path, args: &[String]) -> String {
    format!(
        "git -C {} {}",
        working_dir.display(),
        args.iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ")
    )
}

fn truncate_with_note(text: &str, max_chars: usize) -> (String, bool, usize) {
    if text.chars().count() <= max_chars {
        return (text.to_string(), false, 0);
    }
    let end = char_boundary_index(text, max_chars);
    let truncated = &text[..end];
    let omitted_chars = text
        .chars()
        .count()
        .saturating_sub(truncated.chars().count());
    let note = format!(
        "\n\n[output truncated to {max_chars} characters; {omitted_chars} characters omitted]"
    );
    (format!("{truncated}{note}"), true, omitted_chars)
}

fn char_boundary_index(text: &str, max_chars: usize) -> usize {
    if max_chars == 0 {
        return 0;
    }
    for (count, (idx, _)) in text.char_indices().enumerate() {
        if count == max_chars {
            return idx;
        }
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    /// Git is required to build this workspace, so a test that needs it says
    /// so instead of passing silently where it is not installed.
    fn git_available() -> bool {
        codesmith_agent_runtime::dependencies::Git::available()
    }

    fn init_git_repo(root: &Path) {
        let run = |args: &[&str]| {
            let status = codesmith_agent_runtime::dependencies::Git::status(args, root)
                .expect("git should spawn");
            assert!(status.success(), "git {:?} failed", args);
        };

        run(&["init", "-q"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test User"]);
    }

    fn commit_all(root: &Path, message: &str) {
        let run = |args: &[&str]| {
            let status = codesmith_agent_runtime::dependencies::Git::status(args, root)
                .expect("git should spawn");
            assert!(status.success(), "git {:?} failed", args);
        };
        run(&["add", "."]);
        run(&["commit", "-q", "-m", message]);
    }

    /// After `enter_worktree` the session's cwd is the worktree: a git
    /// query with no `path` used to run in `context.workspace` and report
    /// the main checkout.
    #[tokio::test]
    async fn git_status_follows_the_session_cwd_into_a_worktree() {
        assert!(git_available(), "git-backed test needs git on PATH");
        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());
        fs::write(tmp.path().join("file.txt"), "one\n").expect("write");
        commit_all(tmp.path(), "init");
        let added = codesmith_agent_runtime::dependencies::Git::status(
            &["worktree", "add", "-q", "-b", "topic", "wt"],
            tmp.path(),
        )
        .expect("git should spawn");
        assert!(added.success(), "git worktree add failed");
        fs::write(tmp.path().join("wt").join("file.txt"), "two\n").expect("modify");

        let ctx = ToolContext::new(tmp.path().to_path_buf()).with_cwd(tmp.path().join("wt"));
        let result = GitStatusTool
            .execute(json!({}), &ctx)
            .await
            .expect("execute");
        assert!(result.success);
        assert!(result.content.contains("topic"), "{}", result.content);
        assert!(result.content.contains("file.txt"), "{}", result.content);
    }

    /// A `cd` into a subdirectory does not narrow the query: the workspace
    /// root stays the scope, as it would in a terminal.
    #[tokio::test]
    async fn git_status_from_a_subdirectory_still_covers_the_workspace() {
        assert!(git_available(), "git-backed test needs git on PATH");
        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());
        fs::create_dir_all(tmp.path().join("sub")).expect("mkdir");
        fs::write(tmp.path().join("file.txt"), "one\n").expect("write");
        commit_all(tmp.path(), "init");
        fs::write(tmp.path().join("file.txt"), "two\n").expect("modify");

        let ctx = ToolContext::new(tmp.path().to_path_buf()).with_cwd(tmp.path().join("sub"));
        let result = GitStatusTool
            .execute(json!({}), &ctx)
            .await
            .expect("execute");
        assert!(result.success);
        assert!(result.content.contains("file.txt"), "{}", result.content);
    }

    #[tokio::test]
    async fn git_status_reports_branch_and_changes() {
        assert!(git_available(), "git-backed test needs git on PATH");
        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());

        let file = tmp.path().join("file.txt");
        fs::write(&file, "hello\n").expect("write");
        commit_all(tmp.path(), "init");

        fs::write(&file, "hello\nworld\n").expect("modify");

        let ctx = ToolContext::new(tmp.path());
        let tool = GitStatusTool;
        let result = tool.execute(json!({}), &ctx).await.expect("execute");
        assert!(result.success);
        assert!(result.content.contains("##"));
        assert!(result.content.contains("file.txt"));
    }

    #[tokio::test]
    async fn git_status_reports_unquoted_unicode_paths() {
        assert!(git_available(), "git-backed test needs git on PATH");

        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());

        let file = tmp.path().join("中文-данные.txt");
        fs::write(&file, "hello\n").expect("write");
        commit_all(tmp.path(), "init");

        fs::write(&file, "hello\nworld\n").expect("modify");

        let ctx = ToolContext::new(tmp.path());
        let tool = GitStatusTool;
        let result = tool.execute(json!({}), &ctx).await.expect("execute");
        assert!(result.success);
        assert!(
            result
                .metadata
                .as_ref()
                .and_then(|m| m.get("command"))
                .and_then(Value::as_str)
                .is_some_and(|command| command.contains("-c core.quotepath=false"))
        );
        assert!(result.content.contains("中文-данные.txt"));
        assert!(!result.content.contains("\\344"));
        assert!(!result.content.contains("\\320"));
    }

    #[tokio::test]
    async fn git_diff_supports_cached_and_path_scoping() {
        assert!(git_available(), "git-backed test needs git on PATH");
        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());

        let subdir = tmp.path().join("src");
        fs::create_dir_all(&subdir).expect("mkdir");
        let file = subdir.join("lib.rs");
        fs::write(&file, "pub fn one() -> i32 { 1 }\n").expect("write");
        let readme = tmp.path().join("README.md");
        fs::write(&readme, "one\n").expect("write");
        commit_all(tmp.path(), "init");

        fs::write(&file, "pub fn one() -> i32 { 2 }\n").expect("modify");
        // A tracked change outside the scope: only its absence shows the
        // `path` argument was honoured.
        fs::write(&readme, "two\n").expect("modify");

        let ctx = ToolContext::new(tmp.path());
        let tool = GitDiffTool;

        let uncached = tool
            .execute(json!({ "path": "src" }), &ctx)
            .await
            .expect("diff");
        assert!(uncached.success);
        assert!(uncached.content.contains("diff --git"));
        assert!(uncached.content.contains("lib.rs"));
        assert!(
            !uncached.content.contains("README.md"),
            "the `path` scope must leave a change outside `src` out: {}",
            uncached.content
        );

        let _ =
            codesmith_agent_runtime::dependencies::Git::status(&["add", "src/lib.rs"], tmp.path())
                .expect("git add");

        let cached = tool
            .execute(json!({ "path": "src", "cached": true }), &ctx)
            .await
            .expect("diff cached");
        assert!(cached.success);
        assert!(cached.content.contains("diff --git"));
        assert!(
            cached
                .metadata
                .as_ref()
                .and_then(|m| m.get("cached"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        );
    }

    #[tokio::test]
    async fn git_diff_reports_unquoted_unicode_paths() {
        assert!(git_available(), "git-backed test needs git on PATH");

        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());

        let unicode_name = "\u{4e2d}\u{6587}-\u{0434}\u{0430}\u{043d}\u{043d}\u{044b}\u{0435}.txt";
        let file = tmp.path().join(unicode_name);
        fs::write(&file, "hello\n").expect("write");
        commit_all(tmp.path(), "init");

        fs::write(&file, "hello\nworld\n").expect("modify");

        let ctx = ToolContext::new(tmp.path());
        let tool = GitDiffTool;
        let result = tool.execute(json!({}), &ctx).await.expect("execute");

        assert!(result.success);
        assert!(
            result
                .metadata
                .as_ref()
                .and_then(|m| m.get("command"))
                .and_then(Value::as_str)
                .is_some_and(|command| command.contains("-c core.quotepath=false"))
        );
        assert!(result.content.contains(unicode_name));
        assert!(!result.content.contains("\\344"));
        assert!(!result.content.contains("\\320"));
    }

    #[test]
    fn truncation_adds_note() {
        let long = "a".repeat(MAX_OUTPUT_CHARS + 100);
        let (truncated, did_truncate, omitted) = truncate_with_note(&long, MAX_OUTPUT_CHARS);
        assert!(did_truncate);
        assert!(omitted > 0);
        assert!(truncated.contains("output truncated"));
    }
}
