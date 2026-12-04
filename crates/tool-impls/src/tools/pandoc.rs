//! `pandoc_convert` tool — universal document conversion via the
//! `pandoc` binary (<https://pandoc.org>).
//!
//! Pandoc is the de-facto Swiss Army knife for moving prose between
//! the formats writers and engineers actually use: Markdown to HTML,
//! HTML to Markdown, anything to LaTeX or DOCX, RST to Markdown,
//! ReST imports, etc. Surfacing it as a model-callable tool unblocks
//! a large class of "rewrite this report as ..." / "publish this
//! changelog as ..." workflows that previously required the user
//! to drop into a terminal between turns.
//!
//! Registration is gated by [`codesmith_agent_runtime::dependencies::resolve_pandoc`]
//! (see `crate::tools::registry::ToolRegistryBuilder::with_pandoc_tools`).
//! When pandoc isn't installed the tool simply doesn't appear in the
//! catalog, so the model never sees a binary it can't actually use.
//!
//! ## Format whitelist
//!
//! Pandoc supports ~30 input and ~50 output formats, and exposing
//! every one of them as a free-text string would let the model
//! ask for `pdf` (which needs LaTeX installed), `epub3` (works
//! everywhere but ambiguous vs. `epub`), or typos like `markown`.
//! The whitelist below is the curated subset that a) covers ~95%
//! of real document-handling needs and b) doesn't require additional
//! system dependencies (LaTeX engines, ImageMagick) beyond pandoc
//! itself.
//!
//! Adding a format: append to `SUPPORTED_TARGET_FORMATS` and the
//! schema description; the dispatch logic is whitelist-driven so
//! anything in the list goes through unchanged.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use codesmith_agent_runtime::tools::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec,
    optional_str, required_str,
};

/// Wall-clock cap for one pandoc conversion. Model-selected inputs can be
/// pathological (deeply nested markup, huge documents) and hang pandoc —
/// without a cap the tool call (and its worker thread) wedges indefinitely.
const PANDOC_TIMEOUT: Duration = Duration::from_secs(60);
/// Grace the pipe readers get once pandoc has exited. A helper that leaves a
/// background child holding a pipe's write end never EOFs, and the post-exit
/// joins used to wait for as long as that child lived — the tool call hung.
/// Same bound as the plugin runner's `PLUGIN_PIPE_GRACE`
/// (`crates/cli/src/tools/plugin.rs`, its P45-1 fix); not one shared
/// constant, because that one is private to `codesmith-cli`, which depends
/// on this crate. Unlike the plugin runner this does not take the leftover
/// process down: the read end is dropped and the process is left to exit.
const PANDOC_PIPE_GRACE: Duration = Duration::from_secs(2);
/// Per-stream capture cap: converted text is KBs–MBs in practice; a
/// pathological input must not buffer whole into memory.
const PANDOC_OUTPUT_CAP_BYTES: usize = 32 * 1024 * 1024;
/// Cap on captured output before it lands in ToolResult/ToolError strings,
/// so a runaway conversion cannot flood the model context.
const MAX_INLINE_CHARS: usize = 100_000;
const MAX_ERROR_CHARS: usize = 2_000;

/// Curated whitelist of pandoc target formats. Each entry corresponds
/// to a `--to=<format>` value pandoc accepts natively without
/// additional system tooling. Keep this list short and intentional —
/// the schema enum below references it verbatim, and the prose lists in
/// `description()` and the schema description must list every entry
/// (guarded by `format_whitelist_prose_lists_every_supported_format`).
pub(crate) const SUPPORTED_TARGET_FORMATS: &[&str] = &[
    "markdown",   // Pandoc-flavored Markdown (the safe round-trip default)
    "gfm",        // GitHub-Flavored Markdown
    "commonmark", // strict CommonMark
    "html",       // HTML5
    "rst",        // reStructuredText
    "latex",      // LaTeX source (does not require a TeX install to *generate*)
    "docx",       // Microsoft Word .docx
    "odt",        // OpenDocument Text
    "epub",       // EPUB 2/3
    "plain",      // plain text (formatting stripped)
    "asciidoc",   // AsciiDoc
];

/// Tool implementing `pandoc_convert`. Converts a source file into
/// a target format and either writes the output to disk or returns
/// the converted text inline.
pub struct PandocConvertTool;

#[async_trait]
impl ToolSpec for PandocConvertTool {
    fn name(&self) -> &'static str {
        "pandoc_convert"
    }

    fn description(&self) -> &'static str {
        "Convert a document between formats via pandoc. Reads `source_path` (any pandoc-supported input format — pandoc autodetects from extension), converts to `target_format`, and either writes the result to `output_path` (when provided) or returns the converted text inline. Supported targets: markdown, gfm, commonmark, html, rst, latex, docx, odt, epub, plain, asciidoc. Use this instead of shelling out to pandoc via `exec_shell` — structured errors and a curated format whitelist."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "source_path": {
                    "type": "string",
                    "description": "Path to the source document (relative to workspace or absolute). Pandoc autodetects the input format from the file extension."
                },
                "target_format": {
                    "type": "string",
                    "description": "One of: markdown, gfm, commonmark, html, rst, latex, docx, odt, epub, plain, asciidoc.",
                    "enum": SUPPORTED_TARGET_FORMATS,
                },
                "output_path": {
                    "type": "string",
                    "description": "Optional path to write the converted document to. An existing file at that path is overwritten — prefer a fresh output path. When omitted, the converted text is returned inline (text formats only — binary formats like docx/odt/epub require output_path)."
                }
            },
            "required": ["source_path", "target_format"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![
            ToolCapability::WritesFiles,
            ToolCapability::Sandboxable,
            ToolCapability::RequiresApproval,
        ]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Suggest
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let source_path_str = required_str(&input, "source_path")?;
        let target_format = required_str(&input, "target_format")?.trim().to_lowercase();
        let output_path_str = optional_str(&input, "output_path");

        if !SUPPORTED_TARGET_FORMATS.contains(&target_format.as_str()) {
            return Err(ToolError::invalid_input(format!(
                "unsupported target_format `{target_format}`. Pick one of: {}",
                SUPPORTED_TARGET_FORMATS.join(", ")
            )));
        }

        let source_path = context.resolve_path(source_path_str)?;
        if !source_path.exists() {
            return Err(ToolError::execution_failed(format!(
                "source_path does not exist: {}",
                source_path.display()
            )));
        }

        let resolved_output_path: Option<PathBuf> = match output_path_str {
            Some(p) => Some(context.resolve_path(p)?),
            None => None,
        };

        // Binary formats can't round-trip through stdout reliably —
        // require an output_path so the bytes survive the trip.
        if resolved_output_path.is_none() && format_is_binary(&target_format) {
            return Err(ToolError::invalid_input(format!(
                "target_format `{target_format}` is binary; provide an `output_path` to write the converted file."
            )));
        }

        // Resolve the pandoc binary at execution time too — registration
        // gated on resolve_pandoc(), but a concurrent uninstall between
        // catalog build and the model's call should produce a clear
        // error rather than the cryptic "program not found" from raw
        // Command::spawn.
        let pandoc = codesmith_agent_runtime::dependencies::resolve_pandoc().ok_or_else(|| {
            ToolError::execution_failed(
                "pandoc_convert: pandoc binary not found on PATH. \
                 Install pandoc (macOS: `brew install pandoc`; \
                 Debian/Ubuntu: `apt install pandoc`; \
                 Windows: `winget install JohnMacFarlane.Pandoc`) and restart codesmith.",
            )
        })?;

        // Convert into a sibling temp file and rename into place on
        // success: pandoc writing straight to the final output_path leaves
        // a truncated/corrupt artifact there on a mid-write crash or the
        // timeout kill, indistinguishable from a complete conversion.
        let mut tmp_out: Option<PathBuf> = None;
        let mut cmd = tokio::process::Command::new(&pandoc);
        cmd.arg(&source_path);
        cmd.arg("--to").arg(&target_format);
        if let Some(out) = resolved_output_path.as_ref() {
            let tmp = PathBuf::from(format!(
                "{}.pandoc-{}.tmp",
                out.display(),
                std::process::id()
            ));
            cmd.arg("--output").arg(&tmp);
            tmp_out = Some(tmp);
        }
        // Own process group + kill_on_drop: when the timeout below fires,
        // the whole tree (pandoc filters, lua helpers) goes down, not just
        // the direct child.
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        codesmith_agent_runtime::shell_manager::tokio_own_process_group(&mut cmd);

        let mut child = cmd
            .spawn()
            .map_err(|e| ToolError::execution_failed(format!("failed to launch pandoc: {e}")))?;
        let stdout_pipe = child.stdout.take().expect("stdout piped above");
        let stderr_pipe = child.stderr.take().expect("stderr piped above");
        let stdout_kept: Kept = Default::default();
        let stderr_kept: Kept = Default::default();
        let stdout_task = tokio::spawn(read_pipe(stdout_pipe, stdout_kept.clone()));
        let stderr_task = tokio::spawn(read_pipe(stderr_pipe, stderr_kept.clone()));
        let status = match tokio::time::timeout(PANDOC_TIMEOUT, child.wait()).await {
            Ok(result) => result
                .map_err(|e| ToolError::execution_failed(format!("pandoc wait failed: {e}")))?,
            Err(_) => {
                codesmith_agent_runtime::shell_manager::kill_process_group_of_opt(child.id());
                let _ = child.start_kill();
                // Reap the killed child (start_kill only signals) so it does
                // not linger as a zombie until tokio's orphan queue happens
                // to run, and drop the partial temp output.
                let _ = child.wait().await;
                if let Some(tmp) = tmp_out.as_ref() {
                    let _ = tokio::fs::remove_file(tmp).await;
                }
                return Err(ToolError::Timeout {
                    seconds: PANDOC_TIMEOUT.as_secs(),
                });
            }
        };
        // pandoc has exited, but a pipe a leftover helper still holds does
        // not EOF: bound both joins alike, keep what was read, drop the rest.
        let ((stdout, _), (stderr, _)) = tokio::join!(
            join_reader("stdout", stdout_task, &stdout_kept, PANDOC_PIPE_GRACE),
            join_reader("stderr", stderr_task, &stderr_kept, PANDOC_PIPE_GRACE),
        );

        if !status.success() {
            if let Some(tmp) = tmp_out.as_ref() {
                let _ = tokio::fs::remove_file(tmp).await;
            }
            let stderr = truncate_chars(
                String::from_utf8_lossy(&stderr).trim().to_string(),
                MAX_ERROR_CHARS,
            );
            return Err(ToolError::execution_failed(format!(
                "pandoc failed (exit {:?}): {stderr}",
                status.code()
            )));
        }

        // pandoc exits 0 with warnings on stderr (an image it could not
        // fetch is replaced by its description): the document is incomplete,
        // so the warnings ride along instead of being dropped.
        let warnings = truncate_chars(
            String::from_utf8_lossy(&stderr).trim().to_string(),
            MAX_ERROR_CHARS,
        );
        let summary = if let (Some(out), Some(tmp)) = (resolved_output_path, tmp_out.as_ref()) {
            tokio::fs::rename(tmp, &out).await.map_err(|e| {
                ToolError::execution_failed(format!(
                    "failed to move converted file {} -> {}: {e}",
                    tmp.display(),
                    out.display()
                ))
            })?;
            format!(
                "Converted {} → {} via pandoc; wrote {}",
                source_path.display(),
                target_format,
                out.display()
            )
        } else {
            let text = truncate_chars(
                String::from_utf8_lossy(&stdout).to_string(),
                MAX_INLINE_CHARS,
            );
            return Ok(ToolResult::success(with_warnings(text, &warnings)));
        };
        Ok(ToolResult::success(with_warnings(summary, &warnings)))
    }
}

/// What a pipe reader has taken so far, shared with its task: a reader cut
/// off at [`PANDOC_PIPE_GRACE`] must still hand over what it read.
type Kept = Arc<Mutex<Vec<u8>>>;

/// `utils::read_capped`'s read, capped the same way, into a [`Kept`]
/// buffer. `read_capped` itself returns its bytes only at EOF, so a reader
/// stopped early would take them with it.
async fn read_pipe<R: tokio::io::AsyncRead + Unpin>(mut pipe: R, kept: Kept) {
    use tokio::io::AsyncReadExt;
    let mut buf = [0u8; 8192];
    loop {
        match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                let mut kept = kept.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let room = PANDOC_OUTPUT_CAP_BYTES.saturating_sub(kept.len());
                kept.extend_from_slice(&buf[..n.min(room)]);
            }
        }
    }
}

/// Await a pipe reader for at most `grace` once pandoc has exited and hand
/// back what it read. `true` when the reader reached EOF. On elapse the
/// reader is stopped — that drops the read end — and whatever comes after
/// is dropped.
async fn join_reader(
    pipe: &'static str,
    mut reader: JoinHandle<()>,
    kept: &Kept,
    grace: Duration,
) -> (Vec<u8>, bool) {
    let reached_eof = matches!(tokio::time::timeout(grace, &mut reader).await, Ok(Ok(())));
    if !reached_eof {
        reader.abort();
        tracing::warn!(
            pipe,
            grace_secs = grace.as_secs(),
            "pandoc exited but its pipe never closed; a leftover helper holds the write end. Keeping what was read and dropping the rest"
        );
    }
    let mut kept = kept.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    (std::mem::take(&mut *kept), reached_eof)
}

/// Append pandoc's (already bounded) stderr to a successful result.
fn with_warnings(text: String, warnings: &str) -> String {
    if warnings.is_empty() {
        text
    } else {
        format!("{text}\n\npandoc warnings:\n{warnings}")
    }
}

/// Truncate to at most `max_chars` characters on char boundaries,
/// appending a `[truncated]` marker when text was cut.
fn truncate_chars(text: String, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text;
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("\n[truncated]");
    out
}

/// Whitelist of target formats whose output is binary (and therefore
/// can't be returned as inline text). `docx`, `odt`, and `epub` are
/// ZIP archives; everything else in [`SUPPORTED_TARGET_FORMATS`]
/// renders to UTF-8 text.
pub(crate) fn format_is_binary(target_format: &str) -> bool {
    matches!(target_format, "docx" | "odt" | "epub")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;
    use tokio::io::AsyncWriteExt;

    /// pandoc is an optional install and no CI lane installs it: a test that
    /// needs it is `#[ignore]`d with the reason and, run `--ignored` where
    /// pandoc is not on PATH, fails naming it.
    fn require_pandoc() {
        assert!(
            codesmith_agent_runtime::dependencies::resolve_pandoc().is_some(),
            "pandoc-backed test needs pandoc on PATH"
        );
    }

    /// The enum is the whitelist constant, so the equality alone cannot
    /// fail. What can drift is `execute`: a value the schema offers must get
    /// past its whitelist check — a missing source is refused next, before
    /// any pandoc would spawn.
    #[tokio::test]
    async fn supported_target_formats_match_schema_enum() {
        let tool = PandocConvertTool;
        let schema = tool.input_schema();
        let enum_vals = schema
            .get("properties")
            .and_then(|p| p.get("target_format"))
            .and_then(|t| t.get("enum"))
            .and_then(|e| e.as_array())
            .expect("target_format enum must be present in schema");
        let from_schema: Vec<&str> = enum_vals.iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(
            from_schema, SUPPORTED_TARGET_FORMATS,
            "schema enum must mirror the SUPPORTED_TARGET_FORMATS constant exactly",
        );

        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        for value in from_schema {
            let err = tool
                .execute(
                    json!({"source_path": "missing.md", "target_format": value}),
                    &ctx,
                )
                .await
                .expect_err("a missing source is refused")
                .to_string();
            assert!(
                err.contains("source_path does not exist"),
                "`{value}` is in the schema enum and must pass the whitelist: {err}"
            );
        }
    }

    #[test]
    fn format_whitelist_prose_lists_every_supported_format() {
        let tool = PandocConvertTool;
        let schema = tool.input_schema();
        let schema_desc = schema
            .get("properties")
            .and_then(|p| p.get("target_format"))
            .and_then(|t| t.get("description"))
            .and_then(|d| d.as_str())
            .expect("target_format description must be present in schema");
        for fmt in SUPPORTED_TARGET_FORMATS {
            assert!(
                tool.description().contains(fmt),
                "tool description() must list `{fmt}`"
            );
            assert!(
                schema_desc.contains(fmt),
                "schema target_format description must list `{fmt}`"
            );
        }
    }

    #[test]
    fn binary_formats_require_output_path() {
        for fmt in ["docx", "odt", "epub"] {
            assert!(format_is_binary(fmt));
        }
        for fmt in [
            "markdown",
            "html",
            "rst",
            "latex",
            "plain",
            "gfm",
            "commonmark",
        ] {
            assert!(!format_is_binary(fmt));
        }
    }

    #[tokio::test]
    async fn pandoc_convert_rejects_unsupported_target_format() {
        let tmp = tempdir().expect("tempdir");
        let src = tmp.path().join("in.md");
        fs::write(&src, "# hi").unwrap();
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let err = PandocConvertTool
            .execute(
                json!({"source_path": "in.md", "target_format": "definitely-not-real"}),
                &ctx,
            )
            .await
            .expect_err("unsupported target format must reject before pandoc spawn");
        assert!(
            err.to_string().contains("unsupported target_format"),
            "error must call out the unsupported format; got {err}"
        );
    }

    #[tokio::test]
    async fn pandoc_convert_rejects_inline_request_for_binary_format() {
        let tmp = tempdir().expect("tempdir");
        let src = tmp.path().join("in.md");
        fs::write(&src, "# hi").unwrap();
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let err = PandocConvertTool
            .execute(
                json!({"source_path": "in.md", "target_format": "docx"}),
                &ctx,
            )
            .await
            .expect_err("missing output_path for docx must reject");
        assert!(
            err.to_string().contains("binary") && err.to_string().contains("output_path"),
            "error must explain why output_path is required; got {err}"
        );
    }

    #[tokio::test]
    #[ignore = "needs pandoc on PATH"]
    async fn pandoc_convert_roundtrips_markdown_to_html_inline() {
        require_pandoc();
        let tmp = tempdir().expect("tempdir");
        let src = tmp.path().join("note.md");
        fs::write(&src, "# Title\n\nA paragraph with `inline code`.\n").unwrap();
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let result = PandocConvertTool
            .execute(
                json!({"source_path": "note.md", "target_format": "html"}),
                &ctx,
            )
            .await
            .expect("execute");
        assert!(result.success);
        assert!(
            result.content.contains("<h1") && result.content.contains("Title"),
            "html output must contain the heading; got {}",
            result.content
        );
        assert!(
            result.content.contains("<code") || result.content.contains("inline code"),
            "html output must preserve inline code; got {}",
            result.content
        );
    }

    #[tokio::test]
    #[ignore = "needs pandoc on PATH"]
    async fn pandoc_convert_writes_output_path_and_reports_summary() {
        require_pandoc();
        let tmp = tempdir().expect("tempdir");
        let src = tmp.path().join("note.md");
        fs::write(&src, "# Title\n").unwrap();
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let result = PandocConvertTool
            .execute(
                json!({
                    "source_path": "note.md",
                    "target_format": "html",
                    "output_path": "out.html",
                }),
                &ctx,
            )
            .await
            .expect("execute");
        assert!(result.success);
        assert!(result.content.contains("wrote"));
        let written = fs::read_to_string(tmp.path().join("out.html")).expect("read");
        assert!(
            written.contains("Title"),
            "written file must contain converted body; got {written}"
        );
    }

    /// pandoc exits 0 with a warning when it cannot fetch an image: the
    /// document is missing its figure, and the result used to be a clean
    /// success.
    #[tokio::test]
    #[ignore = "needs pandoc on PATH"]
    async fn pandoc_convert_surfaces_warnings_from_a_successful_run() {
        require_pandoc();
        let tmp = tempdir().expect("tempdir");
        fs::write(tmp.path().join("note.md"), "![x](missing.png)\n").unwrap();
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let result = PandocConvertTool
            .execute(
                json!({
                    "source_path": "note.md",
                    "target_format": "docx",
                    "output_path": "out.docx",
                }),
                &ctx,
            )
            .await
            .expect("execute");
        assert!(result.success);
        assert!(
            result.content.contains("Could not fetch resource"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn pandoc_convert_surfaces_missing_source_path_clearly() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let err = PandocConvertTool
            .execute(
                json!({"source_path": "missing.md", "target_format": "html"}),
                &ctx,
            )
            .await
            .expect_err("nonexistent source must reject");
        assert!(
            err.to_string().contains("source_path") && err.to_string().contains("does not exist"),
            "error must call out missing source; got {err}"
        );
    }

    /// Let the reader task take the bytes already waiting in the pipe, so
    /// the grace under test starts with them in the buffer.
    async fn wait_until_taken(kept: &Kept, len: usize) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while kept.lock().unwrap().len() < len {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the reader task must take what the pipe holds");
    }

    /// A helper that leaves a background child holding the pipe
    /// (`sleep 30 &`): the write end never closes, and the post-exit join
    /// used to wait for as long as that child lived — the tool call hung.
    #[tokio::test]
    async fn a_pipe_that_never_closes_is_cut_off_at_the_grace_and_keeps_what_was_read() {
        const GRACE: Duration = Duration::from_millis(100);
        let (mut writer, pipe) = tokio::io::duplex(64);
        writer.write_all(b"<h1>hi</h1>").await.unwrap();
        let kept: Kept = Default::default();
        let reader = tokio::spawn(read_pipe(pipe, kept.clone()));
        wait_until_taken(&kept, b"<h1>hi</h1>".len()).await;

        // `writer` is still open: this pipe never EOFs.
        let (bytes, reached_eof) = tokio::time::timeout(
            Duration::from_secs(30),
            join_reader("stdout", reader, &kept, GRACE),
        )
        .await
        .expect("the join must end at the grace although the pipe never closes");

        assert!(!reached_eof, "a held pipe never reaches EOF");
        assert_eq!(bytes, b"<h1>hi</h1>");
    }

    /// The ordinary case: the last writer closes the pipe, and the join
    /// hands back everything that was read.
    #[tokio::test]
    async fn a_pipe_that_closes_hands_back_everything_it_read() {
        let (mut writer, pipe) = tokio::io::duplex(64);
        writer.write_all(b"<h1>hi</h1>").await.unwrap();
        drop(writer);
        let kept: Kept = Default::default();
        let reader = tokio::spawn(read_pipe(pipe, kept.clone()));

        let (bytes, reached_eof) =
            join_reader("stderr", reader, &kept, Duration::from_secs(5)).await;

        assert!(reached_eof, "a closed pipe reaches EOF");
        assert_eq!(bytes, b"<h1>hi</h1>");
    }
}
