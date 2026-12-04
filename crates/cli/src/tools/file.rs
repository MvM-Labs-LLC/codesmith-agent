//! File system tools: `read_file`, `write_file`, `edit_file`, `list_dir`
//!
//! These tools provide safe file system operations within the workspace,
//! with path validation to prevent escaping the workspace boundary.

use super::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec,
    lsp_diagnostics_for_paths, optional_bool, optional_str, required_str,
};
use async_trait::async_trait;
use codesmith_agent_runtime::tools::diff_format::make_unified_diff;
use codesmith_agent_runtime::tools::parse_gate;
use codesmith_agent_runtime::tools::tool_catalog::{
    EDIT_FILE_NAME, LIST_DIR_NAME, READ_FILE_NAME, WRITE_FILE_NAME,
};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// `escaped_path_for_input` body shared by the four file tools: the path this
/// call names that `resolve_path` would refuse (outside the workspace and not
/// trusted). The input field read here is the one the tool's `execute`
/// resolves, so the question the engine asks is about the path the call will
/// actually touch. `Some` turns that refusal into a user approval.
fn escaped_input_path(input: &Value, context: &ToolContext) -> Option<PathBuf> {
    let raw = optional_str(input, "path").unwrap_or(".");
    context.escaped_path(raw)
}

// === ReadFileTool ===

/// Tool for reading UTF-8 files from the workspace.
pub struct ReadFileTool;

#[async_trait]
impl ToolSpec for ReadFileTool {
    fn name(&self) -> &'static str {
        READ_FILE_NAME
    }

    fn description(&self) -> &'static str {
        "Read a UTF-8 file from the workspace. Use this instead of `cat`, `head`, `tail`, or `sed -n '..p'` in `exec_shell` — it's faster, sandbox-aware, and skips the approval prompt. Plain text is returned as-is; PDFs are auto-extracted via the bundled pure-Rust extractor (no Poppler install required). Image screenshots are OCR-extracted when local OCR is available. Cannot read other non-PDF binaries.\n\nFor large files, use `start_line` and `max_lines` to read in chunks. By default, returns at most 200 lines (~16KB). If `truncated=\"true\"` in the response, use `next_start_line` to continue reading. For PDFs, use `pages` instead — `start_line`/`max_lines` only apply to text files.\n\nExamples: `{\"path\": \"src/main.rs\"}` (first 200 lines); `{\"path\": \"src/big.rs\", \"start_line\": 201, \"max_lines\": 200}` (next chunk after a truncated read); `{\"path\": \"docs/spec.pdf\", \"pages\": \"1-3\"}`."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file (relative to workspace or absolute)"
                },
                "start_line": {
                    "type": "integer",
                    "description": "Starting line (1-based, default 1)"
                },
                "max_lines": {
                    "type": "integer",
                    "description": "Maximum lines to return (default 200, max 500)"
                },
                "pages": {
                    "type": "string",
                    "description": "PDF only: page range to extract, e.g. \"1-5\" or \"10\". Ignored for non-PDF files."
                }
            },
            "required": ["path"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly, ToolCapability::Sandboxable]
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    fn escaped_path_for_input(&self, input: &Value, context: &ToolContext) -> Option<PathBuf> {
        escaped_input_path(input, context)
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        // Bounded output for large files. The small-file fast path keeps the
        // historical "return contents unchanged" behavior so existing flows
        // (small configs, single source files, etc.) don't suddenly start
        // seeing wrapped output. Once a file is large or the caller asks
        // for an explicit range, we switch to a numbered, line-tagged
        // window with continuation hints so the model can page through
        // without re-loading the entire file on every turn. Harvested
        // from PR #1451 by @Oliver-ZPLiu, closes part of #1450.
        //
        // The window budgets ride the `tool-output-gate` policy seam
        // (omp-style unified tiers, docs/MODS.md); the compiled values are
        // the fallback when no policy is published.
        const SMALL_FILE_LINES: usize = 200;
        const SMALL_FILE_BYTES: usize = 16 * 1024;
        let gate = codesmith_agent::policy::PolicyKind::ToolOutputGate;
        let default_read_lines =
            codesmith_agent::policy::policy_usize(gate, "read_max_lines", 200, 5_000);
        let hard_max_read_lines =
            codesmith_agent::policy::policy_usize(gate, "read_hard_max_lines", 500, 20_000);
        let max_visible_bytes =
            codesmith_agent::policy::policy_usize(gate, "read_max_bytes", 16 * 1024, 1024 * 1024);

        let path_str = required_str(&input, "path")?;
        let file_path = context.resolve_path(path_str)?;
        let pages = optional_str(&input, "pages");

        if is_pdf(&file_path)? {
            return read_pdf(&file_path, pages, context.cancel_token.clone()).await;
        }
        if is_image_for_ocr(&file_path) {
            return read_image_via_ocr(&file_path, path_str).await;
        }

        // Whole-file read on the blocking pool — a large log/CSV must not
        // stall the async worker (same convention as `list_dir`).
        let read_path = file_path.clone();
        let contents = tokio::task::spawn_blocking(move || fs::read_to_string(&read_path))
            .await
            .map_err(|e| ToolError::execution_failed(format!("read task failed: {e}")))?
            .map_err(|e| {
                ToolError::execution_failed(format!(
                    "Failed to read {}: {}",
                    file_path.display(),
                    e
                ))
            })?;

        let total_lines = contents.lines().count();
        let total_bytes = contents.len();
        let explicit_range = input
            .get("start_line")
            .or_else(|| input.get("max_lines"))
            .is_some();

        // Small-file fast path. Only applies when the caller didn't pass an
        // explicit range — otherwise an explicit `start_line = 5` on a
        // tiny file would silently ignore the request.
        if !explicit_range && total_lines <= SMALL_FILE_LINES && total_bytes <= SMALL_FILE_BYTES {
            return Ok(ToolResult::success(contents));
        }

        // Reject non-positive AND non-integer values alike: `as_u64` mapped
        // `-5` / `"3"` / floats to a silent default of 1, so the model got
        // no signal that its paging request was ignored and could re-read
        // the same window repeatedly.
        let start_line = match input.get("start_line") {
            None => 1,
            Some(v) => match v.as_i64() {
                Some(n) if n > 0 => n as usize,
                _ => {
                    return Err(ToolError::invalid_input(
                        "start_line must be a positive 1-based integer".to_string(),
                    ));
                }
            },
        };

        let max_lines = match input.get("max_lines") {
            None => default_read_lines,
            Some(v) => match v.as_i64() {
                Some(n) if n > 0 => std::cmp::min(n as usize, hard_max_read_lines),
                _ => {
                    return Err(ToolError::invalid_input(
                        "max_lines must be a positive integer".to_string(),
                    ));
                }
            },
        };

        // `start_line > total_lines` is not an error — it lets the model
        // page past the end without raising. Returns an empty-content
        // sentinel so subsequent reads can stop.
        if start_line > total_lines {
            let output = format!(
                "<file path=\"{path_str}\" total_lines=\"{total_lines}\" shown_lines=\"none\" truncated=\"false\">\n\
                 \n\
                 [NO CONTENT] start_line {start_line} is beyond total_lines {total_lines}.\n\
                 </file>"
            );
            return Ok(ToolResult::success(output));
        }

        let lines: Vec<&str> = contents.lines().collect();
        let zero_based_start = start_line - 1;
        let zero_based_end = std::cmp::min(zero_based_start + max_lines, total_lines);
        let shown_first = start_line;

        let mut numbered = String::new();
        for (offset, line) in lines[zero_based_start..zero_based_end].iter().enumerate() {
            let line_no = start_line + offset;
            numbered.push_str(&format!("{line_no:>6}│ {line}\n"));
        }

        // UTF-8-safe byte truncation of the rendered range.
        let truncated_by_bytes = numbered.len() > max_visible_bytes;
        let shown_content = if truncated_by_bytes {
            let mut end = max_visible_bytes;
            while end > 0 && !numbered.is_char_boundary(end) {
                end -= 1;
            }
            &numbered[..end]
        } else {
            &numbered
        };

        // A byte cut ends inside a line: the continuation must start at the
        // first line that was not fully shown, or every line cut off is
        // skipped. A first line longer than the whole budget can never be
        // shown in full — the cut resumes after it.
        let (shown_last, next_start, truncated_by_lines) = if truncated_by_bytes {
            let shown = shown_content.matches('\n').count().max(1);
            let last = start_line + shown - 1;
            (last, last + 1, last < total_lines)
        } else {
            (
                zero_based_end,
                zero_based_end + 1,
                zero_based_end < total_lines,
            )
        };
        let truncated = truncated_by_lines || truncated_by_bytes;

        let mut attrs = format!(
            "path=\"{path_str}\" total_lines=\"{total_lines}\" shown_lines=\"{shown_first}-{shown_last}\" truncated=\"{truncated}\""
        );
        if truncated_by_lines {
            attrs.push_str(&format!(" next_start_line=\"{next_start}\""));
        }

        let mut output = format!("<file {attrs}>\n{shown_content}");
        if truncated_by_lines {
            output.push_str(&format!(
                "\n[TRUNCATED] Showing lines {shown_first}-{shown_last} of {total_lines}. To continue, call read_file with path=\"{path_str}\" start_line={next_start} max_lines={max_lines}\n"
            ));
        }
        if truncated_by_bytes {
            output.push_str(&format!(
                "\n[TRUNCATED] The selected range exceeded the {max_visible_bytes}-byte budget. Continue with a smaller max_lines value.\n",
            ));
        }
        output.push_str("</file>");

        Ok(ToolResult::success(output))
    }
}

async fn read_image_via_ocr(path: &Path, requested_path: &str) -> Result<ToolResult, ToolError> {
    // Native Vision OCR and the tesseract subprocess are both potentially
    // slow synchronous operations — keep them off the async worker.
    let ocr_path = path.to_path_buf();
    let text =
        tokio::task::spawn_blocking(move || crate::tools::image_ocr::ocr_image_path(&ocr_path))
            .await
            .map_err(|e| ToolError::execution_failed(format!("ocr task failed: {e}")))??;
    Ok(ToolResult::success(format!(
        "<image_ocr path=\"{requested_path}\">\n{text}\n</image_ocr>"
    )))
}

/// Detect a PDF by extension OR by sniffing the `%PDF-` magic bytes.
/// Files without an extension are still recognized as PDFs when the header
/// matches.
fn is_pdf(path: &Path) -> Result<bool, ToolError> {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
    {
        return Ok(true);
    }
    // Sniff first 4 bytes. Don't error if the file doesn't exist — let the
    // caller's `read_to_string` produce the canonical not-found error.
    let mut buf = [0u8; 4];
    let result = match fs::File::open(path) {
        Ok(mut f) => {
            use std::io::Read;
            f.read_exact(&mut buf).map(|_| buf)
        }
        Err(_) => return Ok(false),
    };
    Ok(matches!(result, Ok(b) if &b == b"%PDF"))
}

fn is_image_for_ocr(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "tif" | "tiff" | "bmp"
            )
        })
}

fn parse_pages_arg(spec: &str) -> Option<(u32, u32)> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((a, b)) = trimmed.split_once('-') {
        let start: u32 = a.trim().parse().ok()?;
        let end: u32 = b.trim().parse().ok()?;
        if start == 0 || end < start {
            return None;
        }
        Some((start, end))
    } else {
        let n: u32 = trimmed.parse().ok()?;
        if n == 0 {
            return None;
        }
        Some((n, n))
    }
}

/// Clean PDF-extracted text for terminal display: collapse consecutive blank
/// lines (more than 1 becomes 1), replace NUL bytes with U+FFFD, replace
/// non-breaking spaces with regular spaces, and trim trailing whitespace
/// on each line. Produces output that won't clutter the transcript with
/// vertical gaps or invisible control characters.
fn clean_pdf_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut blank_run = 0usize;
    let mut any_content = false;
    for line in raw.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            blank_run = blank_run.saturating_add(1);
            if blank_run <= 1 {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            any_content = true;
            // Push cleaned characters directly — avoids a per-line
            // temporary String allocation.
            for c in trimmed.chars() {
                match c {
                    '\0' => out.push('\u{FFFD}'),
                    '\u{A0}' => out.push(' '),
                    other => out.push(other),
                }
            }
            out.push('\n');
        }
    }
    // Trim leading blank lines only — don't use str::trim() which
    // would also strip intentional indentation (e.g. centred titles).
    if any_content {
        let start = out.find(|c: char| c != '\n').unwrap_or(0);
        // Strip the trailing '\n' run: `rfind(..) + 1` returned the START
        // byte of the last non-newline char and sliced mid-character when
        // that char was multi-byte (CJK PDF text).
        let end = out.trim_end_matches('\n').len();
        out[start..end].to_string()
    } else {
        String::new()
    }
}

async fn read_pdf(
    path: &Path,
    pages: Option<&str>,
    cancel_token: Option<CancellationToken>,
) -> Result<ToolResult, ToolError> {
    // Validate the `pages` spec once, up front, so both extractor paths
    // surface the same error shape on bad input.
    let page_range = match pages {
        Some(spec) => match parse_pages_arg(spec) {
            Some((start, end)) => Some((start, end)),
            None => {
                return Err(ToolError::invalid_input(format!(
                    "invalid `pages` value `{spec}` (expected `N` or `N-M`, e.g. `1-5`)"
                )));
            }
        },
        None => None,
    };

    // Default to the bundled pure-Rust `pdf-extract` reader: it removes
    // the install-poppler prerequisite that bit every new user, and the
    // crate is already a workspace dep (used by `web_run`'s URL fetch
    // path). Users with column-heavy / complex-table PDFs (academic
    // papers, financial filings) can opt into the historical
    // `pdftotext -layout` route by setting
    // `prefer_external_pdftotext = true` in `~/.config/deepseek/settings.toml`.
    //
    // The settings read hits the config file synchronously — it goes to
    // the blocking pool, like the CPU-heavy extraction below.
    let prefer_external = crate::settings::Settings::load_off_runtime()
        .await
        .map(|s| s.prefer_external_pdftotext)
        .unwrap_or(false);

    if prefer_external {
        read_pdf_via_pdftotext(path, page_range, cancel_token).await
    } else {
        let extract_path = path.to_path_buf();
        tokio::task::spawn_blocking(move || read_pdf_via_pdf_extract(&extract_path, page_range))
            .await
            .map_err(|e| ToolError::execution_failed(format!("pdf extraction task failed: {e}")))?
    }
}

fn read_pdf_via_pdf_extract(
    path: &Path,
    page_range: Option<(u32, u32)>,
) -> Result<ToolResult, ToolError> {
    let text = if let Some((start, end)) = page_range {
        // Page-by-page extraction so we can slice the requested window
        // without dragging every page through the caller's context.
        // pdf-extract returns pages in document order; `start`/`end` are
        // 1-indexed inclusive (validated above), so we convert to a
        // 0-indexed half-open slice with bounds clamping.
        let pages = pdf_extract::extract_text_by_pages(path).map_err(|e| {
            ToolError::execution_failed(format!(
                "pdf-extract failed on {}: {e} (set `prefer_external_pdftotext = true` in settings.toml to retry via pdftotext)",
                path.display()
            ))
        })?;
        let total = pages.len();
        if total == 0 {
            String::new()
        } else {
            let start_idx = (start as usize).saturating_sub(1).min(total);
            let end_idx = (end as usize).min(total);
            if start_idx >= end_idx {
                String::new()
            } else {
                pages[start_idx..end_idx].join("\n")
            }
        }
    } else {
        pdf_extract::extract_text(path).map_err(|e| {
            ToolError::execution_failed(format!(
                "pdf-extract failed on {}: {e} (set `prefer_external_pdftotext = true` in settings.toml to retry via pdftotext)",
                path.display()
            ))
        })?
    };
    Ok(ToolResult::success(clean_pdf_text(&text)))
}

/// Upper bound on the external `pdftotext` run: a malformed PDF that makes
/// poppler spin (or a stuck pipe) must not wedge the tool call forever.
const PDFTOTEXT_TIMEOUT: Duration = Duration::from_secs(60);

async fn read_pdf_via_pdftotext(
    path: &Path,
    page_range: Option<(u32, u32)>,
    cancel_token: Option<CancellationToken>,
) -> Result<ToolResult, ToolError> {
    let mut cmd = tokio::process::Command::new("pdftotext");
    cmd.arg("-layout");

    if let Some((start, end)) = page_range {
        cmd.arg("-f").arg(start.to_string());
        cmd.arg("-l").arg(end.to_string());
    }

    cmd.arg(path).arg("-"); // output to stdout
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Dropping the waiter on timeout/cancellation kills the child
        // instead of abandoning a hung pdftotext process.
        .kill_on_drop(true);

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Structured "binary unavailable" — only reachable when the
            // user explicitly opted into the external path. Hints back at
            // both the install command and the in-tree default.
            return ToolResult::json(&json!({
                "type": "binary_unavailable",
                "path": path.display().to_string(),
                "kind": "pdf",
                "reason": "pdftotext not installed (prefer_external_pdftotext = true in settings)",
                "hint": "install poppler (macOS: `brew install poppler`; Debian/Ubuntu: `apt install poppler-utils`) — or unset `prefer_external_pdftotext` to use the bundled pure-Rust extractor"
            }))
            .map_err(|e| {
                ToolError::execution_failed(format!("failed to serialize response: {e}"))
            });
        }
        Err(e) => {
            return Err(ToolError::execution_failed(format!(
                "failed to launch pdftotext: {e}"
            )));
        }
    };

    let wait = child.wait_with_output();
    let output = match cancel_token {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => {
                return Err(ToolError::execution_failed(
                    "pdftotext cancelled before completion",
                ));
            }
            output = tokio::time::timeout(PDFTOTEXT_TIMEOUT, wait) => output,
        },
        None => tokio::time::timeout(PDFTOTEXT_TIMEOUT, wait).await,
    };

    let output = output
        .map_err(|_| ToolError::Timeout {
            seconds: PDFTOTEXT_TIMEOUT.as_secs(),
        })?
        .map_err(|e| ToolError::execution_failed(format!("pdftotext failed to complete: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(ToolError::execution_failed(format!(
            "pdftotext failed (exit {:?}): {stderr}",
            output.status.code()
        )));
    }

    let text = String::from_utf8_lossy(&output.stdout).to_string();
    Ok(ToolResult::success(clean_pdf_text(&text)))
}

// === WriteFileTool ===

/// Tool for writing UTF-8 files to the workspace.
pub struct WriteFileTool;

#[async_trait]
impl ToolSpec for WriteFileTool {
    fn name(&self) -> &'static str {
        WRITE_FILE_NAME
    }

    fn description(&self) -> &'static str {
        "Write content to a UTF-8 file in the workspace. Use this instead of heredocs (`cat <<EOF > file`) or `echo > file` in `exec_shell` — diffs render inline and approval is handled cleanly. Creates or overwrites; parent directories are auto-created. Writes to `.rs`/`.toml`/`.json` files are parse-checked before saving: content that would break a file which parsed cleanly before is rejected with the error location, so keep the content syntactically complete."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file"
                },
                "content": {
                    "type": "string",
                    "description": "Content to write"
                }
            },
            "required": ["path", "content"]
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

    fn escaped_path_for_input(&self, input: &Value, context: &ToolContext) -> Option<PathBuf> {
        escaped_input_path(input, context)
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let path_str = required_str(&input, "path")?;
        let file_content = required_str(&input, "content")?;

        let file_path = context.resolve_path(path_str)?;

        // Snapshot the existing contents (if any) before we overwrite — used
        // to render an inline diff in the tool result. Only a missing file
        // maps to "no prior content": swallowing permission/IO/UTF-8 errors
        // here would render a misleading whole-file-added diff and hide the
        // real failure behind the subsequent overwrite.
        let existed_before = file_path.exists();
        let prior_contents = if existed_before {
            fs::read_to_string(&file_path).map_err(|e| {
                ToolError::execution_failed(format!(
                    "Failed to read {}: {}",
                    file_path.display(),
                    e
                ))
            })?
        } else {
            String::new()
        };

        // Create parent directories if needed
        if let Some(parent) = file_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                ToolError::execution_failed(format!(
                    "Failed to create directory {}: {}",
                    parent.display(),
                    e
                ))
            })?;
        }

        // P0-1 parse gate: reject writes that would break a previously
        // parsing .rs/.toml/.json file before anything touches disk, and
        // re-normalize Rust files that were rustfmt-clean.
        let gated = if context.parse_gate {
            // The gate parses both texts and runs rustfmt twice (up to 10 s
            // each on a wedged binary): off the async worker, like the write.
            let gate_path = file_path.clone();
            let prior = existed_before.then(|| prior_contents.clone());
            let new_content = file_content.to_owned();
            Some(
                tokio::task::spawn_blocking(move || {
                    parse_gate::gate(&gate_path, prior.as_deref(), &new_content)
                })
                .await
                .map_err(|e| ToolError::execution_failed(format!("parse gate failed: {e}")))??,
            )
        } else {
            None
        };
        let final_content = gated
            .as_ref()
            .map_or(file_content, |outcome| outcome.content.as_str());

        // Atomic temp-file + rename (the helper fsyncs, hence the blocking
        // pool): a crash or ENOSPC mid-write must not truncate a previously
        // intact file.
        let write_path = file_path.clone();
        let content_bytes = final_content.as_bytes().to_vec();
        tokio::task::spawn_blocking(move || {
            codesmith_agent_runtime::utils::write_atomic(&write_path, &content_bytes)
        })
        .await
        .map_err(|e| ToolError::execution_failed(format!("write task failed: {e}")))?
        .map_err(|e| {
            ToolError::execution_failed(format!("Failed to write {}: {}", file_path.display(), e))
        })?;

        let display = file_path.display().to_string();
        let diff = make_unified_diff(&display, &prior_contents, final_content);
        let summary = if existed_before {
            format!("Wrote {} bytes to {}", final_content.len(), display)
        } else {
            format!("Created {} ({} bytes)", display, final_content.len())
        };
        let mut body = if diff.is_empty() {
            format!("{summary}\n(no changes)")
        } else {
            format!("{diff}\n{summary}")
        };
        if let Some(outcome) = gated.as_ref()
            && let Some(note) = outcome.normalization_note.as_ref()
        {
            body.push('\n');
            body.push_str(note);
        }

        // Append LSP diagnostics for the written file when enabled (#428).
        let diag_block = lsp_diagnostics_for_paths(context, &[file_path]).await;
        let full_body = if diag_block.is_empty() {
            body
        } else {
            format!("{body}\n{diag_block}")
        };

        Ok(ToolResult::success(full_body))
    }
}

// === EditFileTool ===

/// Tool for search/replace editing of files.
pub struct EditFileTool;

#[async_trait]
impl ToolSpec for EditFileTool {
    fn name(&self) -> &'static str {
        EDIT_FILE_NAME
    }

    fn description(&self) -> &'static str {
        "Replace text in a single file via exact search/replace. Use this instead of `sed -i` in `exec_shell` for one unambiguous in-place edit. `search` matches exactly by default; when no exact match is found the tool retries automatically with, in order: leading-whitespace-tolerant matching, typographic-punctuation normalization, and line-number-prefix stripping (if you paste a read_file/cat -n/grep -n excerpt into `search`, its leading `  12│ ` / `12\\t` / `12:` numbers are ignored — do not rely on this, copy text without numbers). The optional `fuzz` parameter is accepted for backward compatibility and is no longer needed. When `search` matches multiple locations the call FAILS unless you pass `replace_all: true` (replace every occurrence) or `occurrence: N` (replace the N-th match, 1-based). Returns a compact unified diff, not the full file. For structural, multi-block, or cross-file changes, use `apply_patch` or `write_file` instead.\n\nAnchor mode for long spans (40+ lines): pass `search_start` + `search_end` (instead of `search`) quoting only the first and last lines of the region — everything between the two anchors is replaced by `replace` without quoting it. `search_start` must be unique in the file; the first `search_end` after it closes the span.\n\nExamples: `{\"path\": \"src/lib.rs\", \"search\": \"let timeout = 30;\", \"replace\": \"let timeout = 60;\"}` (single unique match); `{\"path\": \"a.txt\", \"search\": \"TODO\", \"replace\": \"DONE\", \"replace_all\": true}` (several identical matches); `{\"path\": \"gen.rs\", \"search_start\": \"fn generated_table() {\", \"search_end\": \"// END generated_table\", \"replace\": \"fn generated_table() {\\n    // regenerated\"}` (replace a huge block without quoting its middle). Include enough surrounding context in `search` to make it unique — copy the text verbatim from a prior read_file result.\n\nEdits to `.rs`/`.toml`/`.json` files are parse-checked before saving: an edit that would break a file which parsed cleanly before is rejected with the error location, so keep edits syntactically complete (close every brace you open)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file"
                },
                "search": {
                    "type": "string",
                    "description": "Exact text to search for, including whitespace, indentation, and newlines. Mutually exclusive with anchor mode (search_start/search_end)."
                },
                "search_start": {
                    "type": "string",
                    "description": "Anchor mode: the first lines of the span to replace (verbatim). Must be unique in the file. Provide together with search_end, instead of search."
                },
                "search_end": {
                    "type": "string",
                    "description": "Anchor mode: the last lines of the span to replace (verbatim). The first occurrence after search_start closes the span."
                },
                "replace": {
                    "type": "string",
                    "description": "Text to replace with"
                },
                "fuzz": {
                    "type": "boolean",
                    "description": "Deprecated: fuzzy fallback is now automatic. Accepted for backward compatibility but ignored."
                },
                "replace_all": {
                    "type": "boolean",
                    "description": "Replace every occurrence of `search`. Required when `search` matches multiple locations and all of them should be replaced. Mutually exclusive with `occurrence` and with anchor mode."
                },
                "occurrence": {
                    "type": "integer",
                    "description": "Replace only the N-th match of `search` (1-based). Required when `search` matches multiple locations and a specific one should be replaced. Mutually exclusive with `replace_all` and with anchor mode."
                }
            },
            "required": ["path", "replace"]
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

    fn escaped_path_for_input(&self, input: &Value, context: &ToolContext) -> Option<PathBuf> {
        escaped_input_path(input, context)
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let path_str = required_str(&input, "path")?;
        let replace = required_str(&input, "replace")?;
        let _fuzz = optional_bool(&input, "fuzz", false)?;

        // P2-7 anchor mode: `search_start` + `search_end` replace `search`
        // for spans too long to quote in full. Exactly-one-of validation.
        let search_start = optional_str(&input, "search_start");
        let search_end = optional_str(&input, "search_end");
        let anchor_mode = match (search_start, search_end) {
            (Some(_), None) | (None, Some(_)) => {
                return Err(ToolError::invalid_input(
                    "pass search_start and search_end together, or neither (use search for full-quote edits)"
                        .to_string(),
                ));
            }
            (Some(_), Some(_)) => true,
            (None, None) => false,
        };
        let search = if anchor_mode {
            if input.get("search").is_some() {
                return Err(ToolError::invalid_input(
                    "pass either search or search_start/search_end, not both".to_string(),
                ));
            }
            String::new() // unused in anchor mode; equality check below uses anchors
        } else {
            // An empty needle matches at every boundary: `replace_all` splices
            // `replace` between every character, and `occurrence` inserts at a
            // raw byte offset (a panic off a char boundary).
            let search = required_str(&input, "search")?;
            if search.is_empty() {
                return Err(ToolError::invalid_input("search must not be empty"));
            }
            search.to_string()
        };

        if !anchor_mode && search == replace {
            return Err(ToolError::invalid_input(
                "search and replace are identical, no change intended",
            ));
        }

        let replace_all = optional_bool(&input, "replace_all", false)?;
        let occurrence = match input.get("occurrence") {
            None => None,
            Some(v) => match v.as_u64() {
                None => {
                    return Err(ToolError::invalid_input(
                        "occurrence must be a positive 1-based integer".to_string(),
                    ));
                }
                Some(0) => {
                    return Err(ToolError::invalid_input(
                        "occurrence is 1-based and must be greater than 0".to_string(),
                    ));
                }
                Some(n) => Some(n as usize),
            },
        };
        if replace_all && occurrence.is_some() {
            return Err(ToolError::invalid_input(
                "pass either replace_all or occurrence, not both".to_string(),
            ));
        }
        if anchor_mode && (replace_all || occurrence.is_some()) {
            return Err(ToolError::invalid_input(
                "replace_all / occurrence apply to search mode only; anchor mode replaces one unique span"
                    .to_string(),
            ));
        }

        let file_path = context.resolve_path(path_str)?;

        let read_path = file_path.clone();
        let contents = tokio::task::spawn_blocking(move || fs::read_to_string(&read_path))
            .await
            .map_err(|e| ToolError::execution_failed(format!("read task failed: {e}")))?
            .map_err(|e| {
                ToolError::execution_failed(format!(
                    "Failed to read {}: {}",
                    file_path.display(),
                    e
                ))
            })?;

        let count = if anchor_mode {
            0 // unused in anchor mode
        } else {
            contents.matches(&search).count()
        };
        // `occurrence_of` records the 1-based index the caller selected when
        // disambiguating a multi-match search.
        let (updated, replaced_count, fuzz_kind, occurrence_of) = if anchor_mode {
            let display = file_path.display().to_string();
            let (start, end) = anchor_match_range(
                &contents,
                input
                    .get("search_start")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default(),
                input
                    .get("search_end")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default(),
                &display,
            )?;
            let mut updated = contents.clone();
            updated.replace_range(start..end, replace);
            (updated, 1, Some("start/end anchor"), None)
        } else if count == 0 {
            // First fallback: tolerate indentation differences.
            let indent_matches = leading_whitespace_fuzzy_matches(&contents, &search);
            match indent_matches.as_slice() {
                [(start, end)] => {
                    // The match is the file's own span; the model's
                    // `replace` was written against its copy of `search`.
                    // Rebuild it from the span so a drifting snippet only
                    // fixes the hit rate, never rewrites untouched lines.
                    let reindented =
                        reindent_fuzzy_replacement(&contents[*start..*end], &search, replace);
                    let mut updated = contents.clone();
                    updated.replace_range(*start..*end, &reindented);
                    (updated, 1, Some("indentation"), None)
                }
                [] => {
                    // Second fallback: tolerate typographic-punctuation
                    // drift (smart quotes, em-dashes, NBSP). Picks up the
                    // copy-paste failure mode where a browser/chat client
                    // silently substituted Unicode punctuation in for the
                    // ASCII the file actually contains.
                    let punct_matches = punctuation_normalized_matches(&contents, &search);
                    match punct_matches.as_slice() {
                        [(start, end)] => {
                            let mut updated = contents.clone();
                            updated.replace_range(*start..*end, replace);
                            (updated, 1, Some("punctuation"), None)
                        }
                        _ if punct_matches.is_empty() => {
                            // Third fallback (P1-3): the model copied a
                            // read_file / cat -n / grep -n excerpt back
                            // verbatim, line numbers included — strip the
                            // prefixes from `search` and match the file
                            // contents directly.
                            let line_no_matches = line_number_prefix_matches(&contents, &search);
                            match line_no_matches.as_slice() {
                                [(start, end)] => {
                                    let mut updated = contents.clone();
                                    updated.replace_range(*start..*end, replace);
                                    (updated, 1, Some("line_numbers"), None)
                                }
                                [] => {
                                    return Err(ToolError::execution_failed(format!(
                                        "Search string not found in {}",
                                        file_path.display()
                                    )));
                                }
                                _ => {
                                    return Err(ToolError::execution_failed(format!(
                                        "Fuzzy line-number-stripped search matched {} locations in {}; refine search text",
                                        line_no_matches.len(),
                                        file_path.display()
                                    )));
                                }
                            }
                        }
                        _ => {
                            return Err(ToolError::execution_failed(format!(
                                "Fuzzy punctuation search matched {} locations in {}; refine search text",
                                punct_matches.len(),
                                file_path.display()
                            )));
                        }
                    }
                }
                _ => {
                    return Err(ToolError::execution_failed(format!(
                        "Fuzzy search matched {} locations in {}; refine search text",
                        indent_matches.len(),
                        file_path.display()
                    )));
                }
            }
        } else if count > 1 && !replace_all {
            // Replacing every occurrence of an ambiguous search without an
            // explicit choice is a silent-corruption failure mode, so a
            // multi-match call must pick `replace_all` or a 1-based
            // `occurrence`.
            match occurrence {
                None => {
                    return Err(ToolError::execution_failed(format!(
                        "Search string matched {count} locations in {}; pass replace_all=true to replace every occurrence, or occurrence=N (1..={count}) to replace a specific one",
                        file_path.display()
                    )));
                }
                Some(n) if n > count => {
                    return Err(ToolError::execution_failed(format!(
                        "occurrence {n} is out of range: search string matched {count} locations in {}",
                        file_path.display()
                    )));
                }
                Some(n) => {
                    let (start, end) =
                        nth_match_range(&contents, &search, n).expect("n <= count is validated");
                    let mut updated = contents.clone();
                    updated.replace_range(start..end, replace);
                    (updated, 1, None, Some(n))
                }
            }
        } else {
            // Single match (with or without an explicit occurrence=1), or an
            // explicit replace_all over any match count.
            if count == 1
                && let Some(n) = occurrence
                && n != 1
            {
                return Err(ToolError::execution_failed(format!(
                    "occurrence {n} is out of range: search string matched 1 location in {}",
                    file_path.display()
                )));
            }
            (
                contents.replace(search.as_str(), replace),
                count,
                None,
                None,
            )
        };

        // P0-1 parse gate: reject edits that would break a previously
        // parsing .rs/.toml/.json file before anything touches disk, and
        // re-normalize Rust files that were rustfmt-clean.
        let gated = if context.parse_gate {
            // Off the async worker, like the write (see WriteFileTool).
            let gate_path = file_path.clone();
            let (old_content, new_content) = (contents.clone(), updated.clone());
            Some(
                tokio::task::spawn_blocking(move || {
                    parse_gate::gate(&gate_path, Some(old_content.as_str()), &new_content)
                })
                .await
                .map_err(|e| ToolError::execution_failed(format!("parse gate failed: {e}")))??,
            )
        } else {
            None
        };
        let final_updated = gated
            .as_ref()
            .map_or(updated.as_str(), |o| o.content.as_str());

        // Atomic temp-file + rename on the blocking pool — never truncate
        // in place (see WriteFileTool).
        let write_path = file_path.clone();
        let content_bytes = final_updated.as_bytes().to_vec();
        tokio::task::spawn_blocking(move || {
            codesmith_agent_runtime::utils::write_atomic(&write_path, &content_bytes)
        })
        .await
        .map_err(|e| ToolError::execution_failed(format!("write task failed: {e}")))?
        .map_err(|e| {
            ToolError::execution_failed(format!("Failed to write {}: {}", file_path.display(), e))
        })?;

        let display = file_path.display().to_string();
        let diff = make_unified_diff(&display, &contents, final_updated);
        let summary = if let Some(n) = occurrence_of {
            format!("Replaced occurrence {n} of {count} in {display}")
        } else if replaced_count > 1 {
            format!("Replaced {replaced_count} occurrences (replace_all) in {display}")
        } else {
            let fuzz_note = match fuzz_kind {
                Some("indentation") => " (fuzzy indentation match)",
                Some("punctuation") => {
                    " (fuzzy punctuation match — typographic quotes/dashes normalized)"
                }
                Some("line_numbers") => {
                    " (fuzzy line-number match — read_file/cat -n/grep -n line-number prefixes stripped from search)"
                }
                Some("start/end anchor") => " (start/end anchor match)",
                Some(other) => other,
                None => "",
            };
            format!("Replaced 1 occurrence in {display}{fuzz_note}")
        };
        let mut body = if diff.is_empty() {
            format!("{summary}\n(no textual changes)")
        } else {
            format!("{diff}\n{summary}")
        };
        if let Some(outcome) = gated.as_ref()
            && let Some(note) = outcome.normalization_note.as_ref()
        {
            body.push('\n');
            body.push_str(note);
        }

        // Append LSP diagnostics for the edited file when enabled (#428).
        let diag_block = lsp_diagnostics_for_paths(context, &[file_path]).await;
        let full_body = if diag_block.is_empty() {
            body
        } else {
            format!("{body}\n{diag_block}")
        };

        Ok(ToolResult::success(full_body))
    }
}

/// Anchor mode (P2-7): locate a span by its first and last lines without
/// quoting the middle. `search_start` must match exactly once; the first
/// `search_end` occurrence at/after the start anchor's end closes the span.
/// Returns the byte range to replace. Exact matching only — the fuzzy
/// fallbacks exist to absorb copy-drift in a *full* quote; an anchor pair
/// that doesn't match verbatim is a model error worth surfacing, not
/// papering over (the span it would silently select is unreviewable).
fn anchor_match_range(
    contents: &str,
    start_anchor: &str,
    end_anchor: &str,
    display: &str,
) -> Result<(usize, usize), ToolError> {
    if start_anchor.is_empty() || end_anchor.is_empty() {
        return Err(ToolError::invalid_input(
            "search_start and search_end must be non-empty".to_string(),
        ));
    }
    let start_count = contents.matches(start_anchor).count();
    match start_count {
        0 => {
            return Err(ToolError::execution_failed(format!(
                "search_start not found in {display}"
            )));
        }
        1 => {}
        n => {
            return Err(ToolError::execution_failed(format!(
                "search_start matched {n} locations in {display}; add more lines to make it unique"
            )));
        }
    }
    let start = contents.find(start_anchor).expect("count == 1 checked");
    let search_from = start + start_anchor.len();
    let end = contents[search_from..]
        .find(end_anchor)
        .map(|offset| search_from + offset + end_anchor.len())
        .ok_or_else(|| {
            ToolError::execution_failed(format!(
                "search_end not found after search_start in {display}"
            ))
        })?;
    Ok((start, end))
}

fn strip_line_leading_whitespace_with_map(input: &str) -> (String, Vec<usize>) {
    let mut normalized = String::with_capacity(input.len());
    let mut byte_map = Vec::with_capacity(input.len());
    let mut at_line_start = true;
    for (idx, ch) in input.char_indices() {
        if at_line_start && matches!(ch, ' ' | '\t') {
            continue;
        }
        normalized.push(ch);
        for _ in 0..ch.len_utf8() {
            byte_map.push(idx);
        }
        at_line_start = ch == '\n';
    }
    (normalized, byte_map)
}

fn line_start_before(input: &str, idx: usize) -> usize {
    input[..idx]
        .rfind('\n')
        .map_or(0, |newline| newline.saturating_add(1))
}

fn leading_whitespace_fuzzy_matches(contents: &str, search: &str) -> Vec<(usize, usize)> {
    let (normalized_contents, byte_map) = strip_line_leading_whitespace_with_map(contents);
    let (normalized_search, _) = strip_line_leading_whitespace_with_map(search);
    if normalized_search.is_empty() {
        return Vec::new();
    }

    let mut matches = Vec::new();
    let mut cursor = 0;
    while let Some(rel_idx) = normalized_contents[cursor..].find(&normalized_search) {
        let norm_start = cursor + rel_idx;
        let norm_end = norm_start + normalized_search.len();
        let Some(&mapped_start) = byte_map.get(norm_start) else {
            break;
        };
        let line_start = line_start_before(contents, mapped_start);
        // Indentation-tolerant matches must begin at a line start modulo
        // whitespace: a mid-line hit (the snippet inside a string literal
        // or comment) used to expand the replace range back to column 0,
        // deleting the entire preceding prefix and corrupting the file.
        if !contents[line_start..mapped_start]
            .chars()
            .all(|c| matches!(c, ' ' | '\t'))
        {
            cursor = norm_end;
            continue;
        }
        let original_start = line_start;
        // End right after the last matched character. `byte_map[norm_end]` is
        // the first KEPT character after the match: when the stripped last
        // search line is empty (a trailing newline), that is the next line's
        // first non-blank character, and the span swallowed its indentation.
        // `normalized_search` is non-empty here, so `norm_end >= 1`.
        let last_start = byte_map[norm_end - 1];
        let original_end = contents[last_start..]
            .chars()
            .next()
            .map_or(contents.len(), |ch| last_start + ch.len_utf8());
        matches.push((original_start, original_end));
        // Advance past the whole match (a char boundary): advancing one
        // byte could land inside a multi-byte first character and panic
        // on the next `normalized_contents[cursor..]` slice.
        cursor = norm_end;
    }
    matches
}

/// Rebuild a fuzzy replacement against the file's matched span.
///
/// [`leading_whitespace_fuzzy_matches`] locates the span in the file, but
/// `replace` is the model's text, written against its copy of `search` — which
/// is exactly where the indentation drift lives. Applying it verbatim
/// re-indents lines the edit never meant to touch (case1's 8→9/10-space
/// template churn). Line-align `search` → `replace` and use the file's own
/// leading whitespace for every line that corresponds to one in the span:
///
/// - unchanged lines use the file's line verbatim;
/// - a changed line keeps the file's indentation and the model's content;
/// - inserted lines keep their indentation relative to the snippet's first
///   line, shifted by the first-line indent delta.
///
/// Falls back to `replace` unchanged when the span's line count no longer
/// matches `search` (the matcher guarantees it does; this is defensive).
fn reindent_fuzzy_replacement(original: &str, search: &str, replace: &str) -> String {
    let original_lines: Vec<&str> = original.split_inclusive('\n').collect();
    let search_lines: Vec<&str> = search.split_inclusive('\n').collect();
    let replace_lines: Vec<&str> = replace.split_inclusive('\n').collect();
    if original_lines.len() != search_lines.len() {
        return replace.to_string();
    }
    // The model's snippet base indent vs the file's. An empty snippet indent
    // carries no relative signal (there is nothing to strip), so it leaves
    // inserted lines alone.
    let search_base = leading_whitespace(search_lines.first().copied().unwrap_or(""));
    let original_base = leading_whitespace(original_lines.first().copied().unwrap_or(""));
    let shift = (!search_base.is_empty()).then_some((search_base, original_base));
    let shifted = |line: &str| match shift {
        Some((from, to)) => match line.strip_prefix(from) {
            Some(rest) => format!("{to}{rest}"),
            None => line.to_string(),
        },
        None => line.to_string(),
    };

    let diff = similar::TextDiff::from_lines(search, replace);
    let mut out = String::with_capacity(replace.len());
    for op in diff.ops() {
        match *op {
            similar::DiffOp::Equal { old_index, len, .. } => {
                for offset in 0..len {
                    // The span's final line can be partial (the match ends
                    // mid-line); taking the file's line for an equal one is
                    // still exact, since equality covers that line's whole
                    // matched content.
                    out.push_str(original_lines[old_index + offset]);
                }
            }
            similar::DiffOp::Delete { .. } => {}
            similar::DiffOp::Insert {
                new_index, new_len, ..
            } => {
                for offset in 0..new_len {
                    out.push_str(&shifted(replace_lines[new_index + offset]));
                }
            }
            similar::DiffOp::Replace {
                old_index,
                old_len,
                new_index,
                new_len,
            } => {
                if old_len == new_len {
                    for offset in 0..new_len {
                        out.push_str(leading_whitespace(original_lines[old_index + offset]));
                        out.push_str(
                            replace_lines[new_index + offset].trim_start_matches([' ', '\t']),
                        );
                    }
                } else {
                    for offset in 0..new_len {
                        out.push_str(&shifted(replace_lines[new_index + offset]));
                    }
                }
            }
        }
    }
    out
}

/// The leading run of spaces/tabs on `line` (empty when it starts with
/// content). Returned as a slice so callers can prepend it verbatim.
fn leading_whitespace(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

/// Normalize typographic punctuation to its ASCII counterpart:
///
/// * `"` `"` / U+201C U+201D → `"`
/// * `'` `'` / U+2018 U+2019 → `'`
/// * `–` `—` / U+2013 U+2014 → `-`
/// * U+00A0 (non-breaking space) → ASCII space
///
/// Returns the normalized string plus a byte-map sized to
/// `normalized.len()` whose i-th entry is the original byte offset of
/// the character that produced normalized byte i. Used to recover the
/// original-byte range after finding a match in normalized space.
fn punctuation_normalized_with_map(input: &str) -> (String, Vec<usize>) {
    let mut normalized = String::with_capacity(input.len());
    let mut byte_map = Vec::with_capacity(input.len());
    for (idx, ch) in input.char_indices() {
        let replacement: Option<char> = match ch {
            '\u{201C}' | '\u{201D}' => Some('"'),
            '\u{2018}' | '\u{2019}' => Some('\''),
            '\u{2013}' | '\u{2014}' => Some('-'),
            '\u{00A0}' => Some(' '),
            _ => None,
        };
        let written = replacement.unwrap_or(ch);
        normalized.push(written);
        for _ in 0..written.len_utf8() {
            byte_map.push(idx);
        }
    }
    (normalized, byte_map)
}

/// Try to find `search` inside `contents` after normalizing typographic
/// punctuation in both. Catches the copy-paste failure mode where a
/// browser, word processor, or chat client silently converted ASCII
/// quotes/dashes to their Unicode "pretty" forms.
fn punctuation_normalized_matches(contents: &str, search: &str) -> Vec<(usize, usize)> {
    let (norm_contents, byte_map) = punctuation_normalized_with_map(contents);
    let (norm_search, _) = punctuation_normalized_with_map(search);
    if norm_search.is_empty() {
        return Vec::new();
    }
    // If normalization didn't change anything, the exact-match pass
    // already considered this case — skip to avoid double-reporting.
    if norm_contents == contents && norm_search == search {
        return Vec::new();
    }

    let mut matches = Vec::new();
    let mut cursor = 0;
    while let Some(rel_idx) = norm_contents[cursor..].find(&norm_search) {
        let norm_start = cursor + rel_idx;
        let norm_end = norm_start + norm_search.len();
        let Some(&original_start) = byte_map.get(norm_start) else {
            break;
        };
        let original_end = byte_map.get(norm_end).copied().unwrap_or(contents.len());
        matches.push((original_start, original_end));
        // Advance past the whole match (a char boundary): advancing one
        // byte could land inside a multi-byte first character and panic
        // on the next `norm_contents[cursor..]` slice.
        cursor = norm_end;
    }
    matches
}

/// Parse one line's line-number prefix into `(remainder, number)`. The
/// accepted shapes are the forms the model actually copies back:
/// * read_file windows: `<spaces><digits>│<space>` (U+2502 separator)
/// * cat -n:            `<spaces><digits>\t`
/// * grep -n / ripgrep: `<spaces><digits>:`
fn split_line_number_prefix(line: &str) -> Option<(&str, u64)> {
    let after_spaces = line.trim_start_matches(' ');
    let digit_end = after_spaces.bytes().take_while(u8::is_ascii_digit).count();
    if digit_end == 0 {
        return None;
    }
    let (digits, rest) = after_spaces.split_at(digit_end);
    let number: u64 = digits.parse().ok()?;
    let rest = rest.trim_start_matches(' ');
    let rest = if let Some(r) = rest.strip_prefix('│') {
        // read_file's marker is `│ ` — the space is part of the prefix.
        r.strip_prefix(' ').unwrap_or(r)
    } else if let Some(r) = rest.strip_prefix('\t') {
        r
    } else if let Some(r) = rest.strip_prefix(':') {
        r
    } else {
        return None;
    };
    Some((rest, number))
}

/// Strip a line-number prefix from every line of `search` (P1-3),
/// returning `(stripped text, first gutter number)`. Returns `None`
/// unless every non-empty line carries a prefix AND the extracted numbers
/// strictly increase. For multi-line text that monotonic guard is what
/// keeps ordinary text whose lines merely start with digits (timestamps,
/// hex offsets) from being mangled; for single-line text (where the guard
/// is vacuous) the line-alignment check in
/// [`line_number_prefix_matches`] does that job instead.
fn strip_line_number_prefixes(search: &str) -> Option<(String, u64)> {
    let mut stripped = String::with_capacity(search.len());
    let mut first_number: Option<u64> = None;
    let mut last_number: Option<u64> = None;
    for line in search.split_inclusive('\n') {
        // Preserve each line's trailing newline on the stripped slice.
        let (body, newline) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        if body.is_empty() {
            stripped.push_str(newline);
            continue;
        }
        let (rest, number) = split_line_number_prefix(body)?;
        if last_number.is_some_and(|prev| number <= prev) {
            return None;
        }
        first_number.get_or_insert(number);
        last_number = Some(number);
        stripped.push_str(rest);
        stripped.push_str(newline);
    }
    Some((stripped, first_number?))
}

/// Try to find `search` inside `contents` after stripping line-number
/// prefixes from `search` only (the file itself never carries them).
/// Catches the failure mode where the model copied a read_file / cat -n /
/// grep -n excerpt back into `old_string` verbatim, numbers included.
///
/// Occurrences are scanned left-to-right and non-overlapping (the same
/// scan as `str::matches` / `nth_match_range`), and a match only counts
/// when it begins on the line the first gutter number points at —
/// read_file / cat -n / grep -n gutters all use absolute file line
/// numbers, so legitimate copies align, while digit-leading prose (a
/// timestamp like `"12:30:00"` stripping to `"30:00"`) lands on the
/// wrong line and is rejected.
fn line_number_prefix_matches(contents: &str, search: &str) -> Vec<(usize, usize)> {
    let Some((stripped, first_line)) = strip_line_number_prefixes(search) else {
        return Vec::new();
    };
    if stripped.trim().is_empty() || stripped == search {
        // Nothing usable, or nothing was actually stripped — the exact
        // pass already considered this text.
        return Vec::new();
    }
    let mut matches = Vec::new();
    let mut cursor = 0;
    // Newlines before each match start, counted incrementally so files
    // with very many occurrences still scan in linear time.
    let mut newlines = 0usize;
    let mut counted_through = 0usize;
    while let Some(rel) = contents[cursor..].find(&stripped) {
        let start = cursor + rel;
        let end = start + stripped.len();
        newlines += contents[counted_through..start].matches('\n').count();
        counted_through = start;
        if (newlines + 1) as u64 == first_line {
            matches.push((start, end));
        }
        cursor = end;
    }
    matches
}

/// Byte range of the n-th (1-based) non-overlapping occurrence of `search`
/// in `contents`, using the same left-to-right, non-overlapping scan as
/// `str::matches` so `count` and `occurrence` agree on match numbering.
fn nth_match_range(contents: &str, search: &str, n: usize) -> Option<(usize, usize)> {
    let mut cursor = 0;
    let mut seen = 0;
    while let Some(rel) = contents[cursor..].find(search) {
        seen += 1;
        let start = cursor + rel;
        let end = start + search.len();
        if seen == n {
            return Some((start, end));
        }
        cursor = end;
    }
    None
}

// === ListDirTool ===

/// Tool for listing directory contents.
pub struct ListDirTool;

const LIST_DIR_TIMEOUT: Duration = Duration::from_secs(30);

#[async_trait]
impl ToolSpec for ListDirTool {
    fn name(&self) -> &'static str {
        LIST_DIR_NAME
    }

    fn description(&self) -> &'static str {
        "List entries in a directory relative to the workspace. Use this instead of `ls`, `ls -la`, or `find . -maxdepth 1` in `exec_shell` for directory listings."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Relative path (default: .)"
                }
            },
            "required": []
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly, ToolCapability::Sandboxable]
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    fn escaped_path_for_input(&self, input: &Value, context: &ToolContext) -> Option<PathBuf> {
        escaped_input_path(input, context)
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let path_str = optional_str(&input, "path").unwrap_or(".");
        let dir_path = context.resolve_path(path_str)?;

        let entries =
            list_dir_entries_async(dir_path, context.cancel_token.clone(), LIST_DIR_TIMEOUT)
                .await?;

        ToolResult::json(&entries).map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

async fn list_dir_entries_async(
    dir_path: PathBuf,
    cancel_token: Option<CancellationToken>,
    timeout: Duration,
) -> Result<Vec<Value>, ToolError> {
    let worker_cancel_token = cancel_token.clone();
    run_blocking_list_dir(timeout, cancel_token, move || {
        list_dir_entries(&dir_path, worker_cancel_token.as_ref())
    })
    .await
}

async fn run_blocking_list_dir<F>(
    timeout: Duration,
    cancel_token: Option<CancellationToken>,
    list_dir: F,
) -> Result<Vec<Value>, ToolError>
where
    F: FnOnce() -> Result<Vec<Value>, ToolError> + Send + 'static,
{
    if cancel_token
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        return Err(list_dir_cancelled());
    }

    let task = tokio::task::spawn_blocking(list_dir);
    let result = match cancel_token {
        Some(token) => {
            tokio::select! {
                biased;
                () = token.cancelled() => return Err(list_dir_cancelled()),
                result = tokio::time::timeout(timeout, task) => result,
            }
        }
        None => tokio::time::timeout(timeout, task).await,
    };
    // Deliberate detach: on the cancel/timeout arms above the JoinHandle is
    // dropped, leaving the scan running unobserved on the blocking pool (a
    // dropped blocking task cannot be aborted). The result is no longer
    // needed at that point, and the cooperative `check_list_dir_cancelled`
    // checks inside `list_dir_entries` bound the leak between entries; the
    // residual window is one stalled `read_dir`/`entry` syscall (e.g. a
    // hung NFS/FUSE mount) holding a single blocking-pool thread.

    let joined = result.map_err(|_| list_dir_timeout(timeout))?;
    joined.map_err(|err| {
        ToolError::execution_failed(format!("list_dir worker failed before completion: {err}"))
    })?
}

fn list_dir_entries(
    dir_path: &Path,
    cancel_token: Option<&CancellationToken>,
) -> Result<Vec<Value>, ToolError> {
    check_list_dir_cancelled(cancel_token)?;

    let mut entries = Vec::new();

    for entry in fs::read_dir(dir_path).map_err(|e| {
        ToolError::execution_failed(format!(
            "Failed to read directory {}: {}",
            dir_path.display(),
            e
        ))
    })? {
        check_list_dir_cancelled(cancel_token)?;

        let entry = entry.map_err(|e| ToolError::execution_failed(e.to_string()))?;
        let file_type = entry
            .file_type()
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;

        entries.push(json!({
            "name": entry.file_name().to_string_lossy().to_string(),
            "is_dir": file_type.is_dir(),
        }));
    }

    Ok(entries)
}

fn check_list_dir_cancelled(cancel_token: Option<&CancellationToken>) -> Result<(), ToolError> {
    if cancel_token.is_some_and(CancellationToken::is_cancelled) {
        return Err(list_dir_cancelled());
    }
    Ok(())
}

fn list_dir_cancelled() -> ToolError {
    ToolError::execution_failed("list_dir cancelled before completion")
}

fn list_dir_timeout(timeout: Duration) -> ToolError {
    ToolError::Timeout {
        seconds: timeout.as_secs().max(1),
    }
}

// === Unit Tests ===

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_read_file_tool() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        // Create a test file
        let test_file = tmp.path().join("test.txt");
        fs::write(&test_file, "hello world").expect("write");

        let tool = ReadFileTool;
        let result = tool
            .execute(json!({"path": "test.txt"}), &ctx)
            .await
            .expect("execute");

        assert!(result.success);
        assert_eq!(result.content, "hello world");
    }

    /// The `tool-output-gate` policy seam owns the read window budgets
    /// (omp-style tiers): a published `read_max_lines` shrinks the default
    /// window and the continuation notice names the next start line. The
    /// policy is published to a PRIVATE store scoped around the read — the
    /// seam `Engine::run` wraps a turn in — never to the process default:
    /// nothing is left behind for a failed assertion to leak, and no other
    /// `read_file` test can observe the 3-line window (every one of them
    /// reads the ambient store, so the two default-window tests did).
    #[tokio::test]
    async fn read_window_budgets_follow_the_tool_output_gate_policy() {
        use codesmith_agent::policy::{PolicyKind, PolicyStore};
        let store = PolicyStore::new();
        store.publish(std::collections::HashMap::from([(
            PolicyKind::ToolOutputGate,
            json!({"read_max_lines": 3}),
        )]));

        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        // Over the small-file fast path (200 lines) so the windowed path
        // with the policy budget runs.
        let body: String = (0..300).map(|i| format!("line {i}\n")).collect();
        fs::write(tmp.path().join("big.txt"), body).expect("write");

        let result = store
            .scope(ReadFileTool.execute(json!({"path": "big.txt"}), &ctx))
            .await
            .expect("execute");

        // Exactly the policy window: lines 1-3, with the executable
        // continuation notice naming start_line=4.
        assert!(result.content.contains("line 0"));
        assert!(result.content.contains("line 2"));
        assert!(!result.content.contains("line 3"), "window shrunk to 3");
        assert!(result.content.contains("start_line=4"), "continue hint");
    }

    /// The fixture is the tool-impls crate's committed one — the cli crate
    /// has none, so the old path here returned before any assertion on
    /// every machine. A missing fixture fails now, and a host with no OCR
    /// backend asserts the refusal instead of passing silently.
    #[tokio::test]
    async fn read_file_ocr_extracts_text_from_image_when_backend_exists() {
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../tool-impls/tests/fixtures/ocr_hello.png");
        assert!(
            fixture.exists(),
            "ocr fixture missing: {}",
            fixture.display()
        );
        let tmp = tempdir().expect("tempdir");
        fs::copy(&fixture, tmp.path().join("ocr_hello.png")).expect("copy fixture");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let read = ReadFileTool.execute(json!({"path": "ocr_hello.png"}), &ctx);

        if !crate::tools::image_ocr::ocr_available() {
            // No OCR backend on this host (a CI image without tesseract):
            // the image read is refused with the install hint — never an
            // empty or garbled success.
            let err = read.await.expect_err("no OCR backend, no image read");
            assert!(
                err.to_string().contains("no local OCR backend"),
                "the refusal names the remedy: {err}"
            );
            return;
        }

        let result = read.await.expect("read image through OCR");

        assert!(result.success);
        assert!(result.content.contains("<image_ocr"));
        let normalized = result.content.to_uppercase();
        assert!(
            normalized.contains("HELLO") && normalized.contains("OCR"),
            "expected OCR text in read_file result, got {:?}",
            result.content
        );
    }

    #[test]
    fn parse_pages_arg_accepts_single_page() {
        assert_eq!(parse_pages_arg("3"), Some((3, 3)));
        assert_eq!(parse_pages_arg("  7  "), Some((7, 7)));
    }

    #[test]
    fn parse_pages_arg_accepts_range() {
        assert_eq!(parse_pages_arg("1-5"), Some((1, 5)));
        assert_eq!(parse_pages_arg("10-20"), Some((10, 20)));
        // Whitespace around either side of the dash is tolerated so
        // hand-typed `pages: "1 - 5"` still works.
        assert_eq!(parse_pages_arg(" 1 - 5 "), Some((1, 5)));
    }

    #[test]
    fn parse_pages_arg_rejects_invalid_ranges() {
        // Caller would otherwise feed `pdftotext -f 5 -l 1`, which
        // prints nothing — fail loudly so the model can re-issue.
        assert!(parse_pages_arg("5-1").is_none(), "end < start must reject");
        // 0-indexed pages aren't a thing in pdftotext; reject so the
        // caller doesn't get a confusing "no output" silent fail.
        assert!(
            parse_pages_arg("0").is_none(),
            "zero single-page must reject"
        );
        assert!(parse_pages_arg("0-3").is_none(), "zero start must reject");
        // Empty / whitespace-only / non-numeric inputs must reject.
        assert!(parse_pages_arg("").is_none());
        assert!(parse_pages_arg("   ").is_none());
        assert!(parse_pages_arg("abc").is_none());
        assert!(parse_pages_arg("3.5").is_none(), "floats must reject");
    }

    #[test]
    fn parse_pages_arg_rejects_half_open_ranges() {
        // Half-open ranges like `1-` or `-5` are almost certainly a
        // typo for `1-N`/`N` rather than intentional input. Reject
        // them rather than silently extending to u32::MAX or 0.
        assert!(parse_pages_arg("1-").is_none());
        assert!(parse_pages_arg("-5").is_none());
        assert!(parse_pages_arg("-").is_none());
    }

    #[test]
    fn parse_pages_arg_rejects_negative_numbers() {
        // u32::parse on a negative literal returns Err, so the
        // function reports `None` rather than wrapping into a giant
        // positive number — defensive but worth pinning.
        assert!(parse_pages_arg("-3-5").is_none());
    }

    #[tokio::test]
    async fn test_read_file_not_found() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        let tool = ReadFileTool;
        let result = tool.execute(json!({"path": "nonexistent.txt"}), &ctx).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn read_file_small_file_returns_unwrapped_contents() {
        // Small files (≤ 200 lines AND ≤ 16KB, no explicit range) keep
        // the historical "return contents unchanged" behavior so
        // existing prompts don't suddenly see <file> tags appear.
        // Harvested from #1451 — pin the fast-path contract.
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let file = tmp.path().join("small.txt");
        fs::write(&file, "line 1\nline 2\nline 3\n").expect("write");
        let tool = ReadFileTool;
        let result = tool
            .execute(json!({ "path": "small.txt" }), &ctx)
            .await
            .expect("execute");
        assert!(result.success);
        assert_eq!(result.content, "line 1\nline 2\nline 3\n");
        assert!(
            !result.content.contains("<file"),
            "small-file fast path must not wrap output"
        );
    }

    #[tokio::test]
    async fn read_file_explicit_range_wraps_in_file_tag_with_one_based_lines() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let file = tmp.path().join("ranged.txt");
        let body: String = (1..=10).map(|n| format!("line {n}\n")).collect();
        fs::write(&file, &body).expect("write");
        let tool = ReadFileTool;
        let result = tool
            .execute(
                json!({ "path": "ranged.txt", "start_line": 3, "max_lines": 4 }),
                &ctx,
            )
            .await
            .expect("execute");
        assert!(result.success);
        assert!(
            result.content.contains("shown_lines=\"3-6\""),
            "1-based inclusive range must be reflected in shown_lines: {}",
            result.content
        );
        assert!(
            result.content.contains("next_start_line=\"7\""),
            "next_start_line must point one past the last shown line: {}",
            result.content
        );
        assert!(
            result.content.contains("     3│ line 3"),
            "rendered lines must start at the requested line number"
        );
        assert!(
            result.content.contains("     6│ line 6"),
            "rendered lines must end at the last in-range line"
        );
        assert!(
            !result.content.contains("     7│ line 7"),
            "lines past max_lines must be excluded"
        );
        assert!(result.content.contains("truncated=\"true\""));
    }

    #[tokio::test]
    async fn read_file_range_beyond_total_returns_no_content_sentinel() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let file = tmp.path().join("short.txt");
        fs::write(&file, "only\nthree\nlines\n").expect("write");
        let tool = ReadFileTool;
        let result = tool
            .execute(json!({ "path": "short.txt", "start_line": 99 }), &ctx)
            .await
            .expect("execute");
        assert!(
            result.success,
            "out-of-range must not raise — it's a sentinel"
        );
        assert!(result.content.contains("[NO CONTENT]"));
        assert!(result.content.contains("shown_lines=\"none\""));
        assert!(result.content.contains("truncated=\"false\""));
    }

    #[tokio::test]
    async fn read_file_rejects_zero_start_line_and_zero_max_lines() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        fs::write(tmp.path().join("any.txt"), "x\n").expect("write");
        let tool = ReadFileTool;
        let zero_start = tool
            .execute(json!({ "path": "any.txt", "start_line": 0 }), &ctx)
            .await;
        assert!(zero_start.is_err(), "start_line=0 must error (1-based)");
        let zero_max = tool
            .execute(json!({ "path": "any.txt", "max_lines": 0 }), &ctx)
            .await;
        assert!(zero_max.is_err(), "max_lines=0 must error");
    }

    #[tokio::test]
    async fn read_file_rejects_non_positive_or_non_integer_range_values() {
        // `-5`, strings, and floats used to fall through `as_u64` → silent
        // default of 1; invalid paging input must surface instead.
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        fs::write(tmp.path().join("any.txt"), "x\n").expect("write");
        let tool = ReadFileTool;
        for bad_start in [json!(-5), json!("3"), json!(2.5)] {
            let result = tool
                .execute(json!({ "path": "any.txt", "start_line": bad_start }), &ctx)
                .await;
            assert!(result.is_err(), "start_line={bad_start} must error");
        }
        for bad_max in [json!(-1), json!("10"), json!(1.5)] {
            let result = tool
                .execute(json!({ "path": "any.txt", "max_lines": bad_max }), &ctx)
                .await;
            assert!(result.is_err(), "max_lines={bad_max} must error");
        }
        // Sanity: a valid explicit range still works.
        let ok = tool
            .execute(
                json!({ "path": "any.txt", "start_line": 1, "max_lines": 1 }),
                &ctx,
            )
            .await;
        assert!(ok.is_ok(), "valid range must be accepted");
    }

    #[tokio::test]
    async fn read_file_clamps_max_lines_to_hard_cap() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let file = tmp.path().join("bigish.txt");
        let body: String = (1..=600).map(|n| format!("L{n}\n")).collect();
        fs::write(&file, &body).expect("write");
        let tool = ReadFileTool;
        let result = tool
            .execute(json!({ "path": "bigish.txt", "max_lines": 5000 }), &ctx)
            .await
            .expect("execute");
        // Hard cap is 500 lines; line 500 must appear, line 501 must not.
        assert!(
            result.content.contains("   500│ L500"),
            "line 500 should be in the window (max_lines clamped to 500)"
        );
        assert!(
            !result.content.contains("   501│ L501"),
            "line 501 must be outside the clamped window"
        );
        assert!(result.content.contains("next_start_line=\"501\""));
        assert!(result.content.contains("truncated=\"true\""));
    }

    #[tokio::test]
    async fn read_file_large_file_without_range_uses_default_window() {
        // A file over 200 lines / 16KB with no explicit range still
        // gets the default window, not the unbounded raw content —
        // this is the entire point of the patch (token-budget control).
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let file = tmp.path().join("big.txt");
        let body: String = (1..=250).map(|n| format!("row {n}\n")).collect();
        fs::write(&file, &body).expect("write");
        let tool = ReadFileTool;
        let result = tool
            .execute(json!({ "path": "big.txt" }), &ctx)
            .await
            .expect("execute");
        assert!(result.content.contains("<file "));
        assert!(result.content.contains("shown_lines=\"1-200\""));
        assert!(result.content.contains("next_start_line=\"201\""));
        assert!(result.content.contains("     1│ row 1"));
        assert!(result.content.contains("   200│ row 200"));
        assert!(
            !result.content.contains("   201│ row 201"),
            "default max_lines=200 must hold"
        );
    }

    /// A window whose lines are long enough to hit the byte budget used
    /// to advertise the whole line window: `next_start_line="201"` skipped
    /// every line the byte cut removed.
    #[tokio::test]
    async fn read_file_byte_cut_continues_at_the_first_line_not_shown() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let file = tmp.path().join("wide.txt");
        // 100-byte lines: 110 rendered bytes each, 148 to the 16 KiB budget.
        let body: String = (1..=250)
            .map(|n| format!("{n:04} {}\n", "x".repeat(94)))
            .collect();
        fs::write(&file, &body).expect("write");

        let result = ReadFileTool
            .execute(json!({ "path": "wide.txt" }), &ctx)
            .await
            .expect("execute");

        assert!(
            result.content.contains("shown_lines=\"1-148\""),
            "{}",
            result.content
        );
        assert!(result.content.contains("next_start_line=\"149\""));
        assert!(
            !result.content.contains("   200│ 0200"),
            "a line the cut removed is not claimed as shown"
        );
    }

    #[tokio::test]
    async fn test_read_file_missing_path() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        let tool = ReadFileTool;
        let result = tool.execute(json!({}), &ctx).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string()
                .contains("Failed to validate input: missing required field 'path'")
        );
    }

    #[test]
    fn pdf_detected_by_extension() {
        let tmp = tempdir().expect("tempdir");
        let path = tmp.path().join("paper.PDF");
        fs::write(&path, b"not really a pdf, but extension says yes").unwrap();
        assert!(is_pdf(&path).unwrap());
    }

    #[test]
    fn pdf_detected_by_magic_bytes_without_extension() {
        let tmp = tempdir().expect("tempdir");
        let path = tmp.path().join("blob");
        fs::write(&path, b"%PDF-1.7\nrest of bytes").unwrap();
        assert!(is_pdf(&path).unwrap());
    }

    #[test]
    fn non_pdf_not_detected() {
        let tmp = tempdir().expect("tempdir");
        let path = tmp.path().join("notes.txt");
        fs::write(&path, "hello").unwrap();
        assert!(!is_pdf(&path).unwrap());
    }

    #[test]
    fn pages_arg_parses_single_and_range() {
        assert_eq!(parse_pages_arg("5"), Some((5, 5)));
        assert_eq!(parse_pages_arg("1-10"), Some((1, 10)));
        assert_eq!(parse_pages_arg(" 3 - 7 "), Some((3, 7)));
        assert_eq!(parse_pages_arg("0"), None);
        assert_eq!(parse_pages_arg("10-3"), None);
        assert_eq!(parse_pages_arg(""), None);
        assert_eq!(parse_pages_arg("abc"), None);
    }

    /// A minimal three-page PDF, one marker line per page — the fixture
    /// for the extractor tests. Built here rather than committed: a
    /// kilobyte of ASCII whose xref table must agree with the byte offsets.
    /// (The arXiv paper these tests used to read is git-ignored, so they
    /// returned before any assertion on every clean checkout.)
    fn three_page_pdf(dir: &std::path::Path) -> std::path::PathBuf {
        const MARKERS: [&str; 3] = ["PAGE ONE", "PAGE TWO", "PAGE THREE"];
        // Objects 1-2 are the catalog and the page tree; each page is then
        // followed by its content stream (pages 3/5/7, streams 4/6/8); the
        // font is object 9.
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R 5 0 R 7 0 R] /Count 3 >>".to_string(),
        ];
        for (page, marker) in MARKERS.iter().enumerate() {
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
                 /Resources << /Font << /F1 9 0 R >> >> /Contents {} 0 R >>",
                4 + 2 * page
            ));
            let stream = format!("BT /F1 24 Tf 72 700 Td ({marker}) Tj ET\n");
            objects.push(format!(
                "<< /Length {} >>\nstream\n{stream}endstream",
                stream.len()
            ));
        }
        objects.push(
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
                .to_string(),
        );
        let mut pdf = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (number, body) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.push_str(&format!("{} 0 obj\n{body}\nendobj\n", number + 1));
        }
        let xref = pdf.len();
        pdf.push_str(&format!(
            "xref\n0 {}\n0000000000 65535 f \n",
            objects.len() + 1
        ));
        for offset in offsets {
            pdf.push_str(&format!("{offset:010} 00000 n \n"));
        }
        pdf.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        ));
        let path = dir.join("three_pages.pdf");
        fs::write(&path, pdf).expect("write the PDF fixture");
        path
    }

    /// Which of the three pages a text carries, matched by the word that
    /// tells the markers apart — an extractor that drops or widens the
    /// space in `PAGE ONE` still identifies the page.
    fn pages_in(text: &str) -> Vec<u8> {
        let mut pages = Vec::new();
        for (word, page) in [("ONE", 1), ("TWO", 2), ("THREE", 3)] {
            if text.contains(word) {
                pages.push(page);
            }
        }
        pages
    }

    #[test]
    fn clean_pdf_text_handles_multibyte_last_char() {
        // `rfind(..) + 1` sliced mid-character when the last content char
        // was multi-byte (CJK PDF text) and panicked.
        let cleaned = clean_pdf_text("\n\n正文结尾\n\n\n");
        assert_eq!(cleaned, "正文结尾");
    }

    #[test]
    fn clean_pdf_text_collapses_consecutive_blank_lines() {
        let raw = "line1\n\n\n\n\nline2\n\n\nline3";
        let cleaned = super::clean_pdf_text(raw);
        assert_eq!(cleaned, "line1\n\nline2\n\nline3");
    }

    #[test]
    fn clean_pdf_text_replaces_nul_bytes_with_replacement_char() {
        let raw = "hello\0world";
        let cleaned = super::clean_pdf_text(raw);
        assert!(!cleaned.contains('\0'));
        assert!(cleaned.contains('\u{FFFD}'));
    }

    #[test]
    fn clean_pdf_text_replaces_non_breaking_spaces() {
        let raw = "hello\u{A0}world";
        let cleaned = super::clean_pdf_text(raw);
        assert!(!cleaned.contains('\u{A0}'));
        assert_eq!(cleaned, "hello world");
    }

    #[test]
    fn clean_pdf_text_trims_trailing_whitespace() {
        let raw = "hello   ";
        let cleaned = super::clean_pdf_text(raw);
        assert_eq!(cleaned, "hello");
    }

    #[test]
    fn clean_pdf_text_preserves_leading_indentation() {
        let raw = "   indented line\nregular line";
        let cleaned = super::clean_pdf_text(raw);
        assert_eq!(cleaned, "   indented line\nregular line");
    }

    #[test]
    fn read_pdf_via_pdf_extract_recovers_each_pages_text() {
        let tmp = tempdir().expect("tempdir");
        let path = three_page_pdf(tmp.path());
        let result = read_pdf_via_pdf_extract(&path, None).expect("extract whole PDF");
        assert!(result.success);
        assert_eq!(
            pages_in(&result.content),
            [1, 2, 3],
            "every page in document order: {:?}",
            result.content
        );
    }

    #[test]
    fn read_pdf_via_pdf_extract_respects_pages_window() {
        let tmp = tempdir().expect("tempdir");
        let path = three_page_pdf(tmp.path());
        let whole = read_pdf_via_pdf_extract(&path, None).expect("whole document");
        let single = read_pdf_via_pdf_extract(&path, Some((2, 2))).expect("page 2");
        let two = read_pdf_via_pdf_extract(&path, Some((1, 2))).expect("pages 1-2");
        let beyond = read_pdf_via_pdf_extract(&path, Some((9, 9))).expect("past the end");
        // The window crops in both directions, by page. The old
        // `two.len() >= single.len()` held for an extractor that ignored
        // the window and returned the whole document every time.
        assert_eq!(pages_in(&whole.content), [1, 2, 3], "{}", whole.content);
        assert_eq!(
            pages_in(&single.content),
            [2],
            "pages=\"2\": {}",
            single.content
        );
        assert_eq!(pages_in(&two.content), [1, 2], "pages 1-2: {}", two.content);
        assert!(
            single.content.len() < two.content.len() && two.content.len() < whole.content.len(),
            "a wider window is more text: {} < {} < {}",
            single.content.len(),
            two.content.len(),
            whole.content.len()
        );
        // A window past the last page is empty, never the whole document.
        assert!(
            pages_in(&beyond.content).is_empty(),
            "an out-of-range window yields nothing: {:?}",
            beyond.content
        );
    }

    #[tokio::test]
    async fn read_file_pdf_path_uses_pdf_extract_by_default() {
        // The env lock behind `_config` is held across the awaits below.
        #![allow(clippy::await_holding_lock)]
        // No settings.toml: `prefer_external_pdftotext` is its compiled
        // default whatever the developer's real config says.
        let _config = scoped_config(None);
        // The fixture is generated inside the workspace: this exercises the
        // full ReadFileTool::execute → is_pdf → read_pdf dispatch on the
        // bundled extractor (no pdftotext required on the test host), and
        // the `pages` argument reaching the extractor.
        let tmp = tempdir().expect("tempdir");
        three_page_pdf(tmp.path());
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let result = ReadFileTool
            .execute(json!({"path": "three_pages.pdf", "pages": "2"}), &ctx)
            .await
            .expect("execute");
        assert!(result.success);
        assert_eq!(pages_in(&result.content), [2], "{}", result.content);

        // Which extractor answered. Both routes return the same text for a
        // parseable PDF, so the route is told apart on a stub neither can
        // parse: each fails in its own words, and with the setting at its
        // default the failure must be the bundled extractor's — on a host
        // with poppler too.
        fs::write(tmp.path().join("stub.pdf"), b"%PDF-1.7\n%%EOF").expect("stub");
        let err = ReadFileTool
            .execute(json!({"path": "stub.pdf"}), &ctx)
            .await
            .expect_err("an unparseable PDF fails the read");
        let msg = err.to_string();
        assert!(
            msg.contains("pdf-extract failed on"),
            "the bundled extractor must answer by default: {msg}"
        );
        assert!(
            !msg.contains("pdftotext failed (exit") && !msg.contains("binary_unavailable"),
            "not the Poppler route: {msg}"
        );
    }

    /// A throwaway config dir for `CODESMITH_CONFIG_PATH`, held with the
    /// process-wide env lock for as long as it lives. The module used to
    /// keep a private mutex here, which excluded none of the other tests
    /// in this binary that set the same variable under the shared lock.
    /// Field order is drop order: the variable is restored, then the lock
    /// released, only then is the directory removed.
    struct ScopedConfigPath {
        _path: codesmith_agent_runtime::test_support::EnvVarGuard,
        _lock: std::sync::MutexGuard<'static, ()>,
        _dir: tempfile::TempDir,
    }

    /// `settings` is written as the sibling `settings.toml` `Settings::load()`
    /// reads; `None` leaves it absent, so the compiled defaults apply.
    fn scoped_config(settings: Option<&str>) -> ScopedConfigPath {
        let dir = tempdir().expect("config tempdir");
        let config_dir = dir.path().join("cfg");
        fs::create_dir_all(&config_dir).expect("config dir");
        let config_path = config_dir.join("config.toml");
        fs::write(&config_path, "").expect("config.toml");
        if let Some(settings) = settings {
            fs::write(config_dir.join("settings.toml"), settings).expect("settings.toml");
        }
        let lock = codesmith_agent_runtime::test_support::lock_test_env();
        let path = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_CONFIG_PATH",
            config_path,
        );
        ScopedConfigPath {
            _path: path,
            _lock: lock,
            _dir: dir,
        }
    }

    #[tokio::test]
    async fn read_pdf_routes_to_pdftotext_when_setting_opted_in() {
        // Two concerns in one test: with `prefer_external_pdftotext = true`
        // the dispatch must (a) call pdftotext when present, and (b) return
        // the structured `binary_unavailable` response when pdftotext is
        // missing.
        // Holds the shared env lock across the single `.await` (the
        // pdftotext child spawn); the runtime is current-thread and the
        // other users of the lock are separate test threads, so they block
        // rather than deadlock.
        #![allow(clippy::await_holding_lock)]
        let _config = scoped_config(Some("prefer_external_pdftotext = true\n"));

        let tmp = tempdir().expect("tempdir");
        let pdf_path = tmp.path().join("doc.pdf");
        fs::write(&pdf_path, b"%PDF-1.7\n%%EOF").unwrap();
        let outcome = read_pdf(&pdf_path, None, None).await;

        let pdftotext_present = std::process::Command::new("pdftotext")
            .arg("-v")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok();

        if pdftotext_present {
            // pdftotext on a stub `%PDF-1.7\n%%EOF` cannot find a real
            // trailer/xref table and fails with `exit 1`. That failure
            // text names the Poppler route in its own words. The bare word
            // `pdftotext` proved nothing: the bundled extractor's failure
            // carries it too, in its "retry via pdftotext" hint, so a
            // dispatch that fell back to the bundled route passed here on
            // every poppler-equipped host.
            let err = outcome.expect_err("malformed PDF must surface the pdftotext error");
            let msg = err.to_string();
            assert!(
                msg.contains("pdftotext failed (exit"),
                "not the Poppler route's failure; got {msg}"
            );
            assert!(
                !msg.contains("pdf-extract failed"),
                "the bundled extractor answered instead; got {msg}"
            );
        } else {
            let result = outcome.expect("binary_unavailable is a structured success, not an Err");
            assert!(result.success);
            assert!(result.content.contains("binary_unavailable"));
            assert!(result.content.contains("pdftotext"));
            assert!(
                result.content.contains("prefer_external_pdftotext"),
                "hint must reference the opt-in flag the user set"
            );
        }
    }

    #[tokio::test]
    async fn test_write_file_tool() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        let tool = WriteFileTool;
        let result = tool
            .execute(
                json!({"path": "output.txt", "content": "test content"}),
                &ctx,
            )
            .await
            .expect("execute");

        assert!(result.success);
        // New file → "Created …" summary; the unified diff lands above the
        // summary (the #505 output contract).
        assert!(result.content.contains("Created"), "{}", result.content);
        assert!(result.content.contains("--- a/"), "{}", result.content);
        assert!(
            result.content.contains("+test content"),
            "{}",
            result.content
        );

        // Verify file was written
        let written = fs::read_to_string(tmp.path().join("output.txt")).expect("read");
        assert_eq!(written, "test content");
    }

    #[tokio::test]
    async fn test_write_file_creates_dirs() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        let tool = WriteFileTool;
        let result = tool
            .execute(
                json!({"path": "subdir/nested/file.txt", "content": "nested content"}),
                &ctx,
            )
            .await
            .expect("execute");

        assert!(result.success);

        // Verify nested file was created
        let written = fs::read_to_string(tmp.path().join("subdir/nested/file.txt")).expect("read");
        assert_eq!(written, "nested content");
    }

    // === P0-1 parse gate ===

    const GATE_VALID_RS: &str = "fn main() {\n    let answer = 42;\n}\n";
    const GATE_BROKEN_RS: &str = "fn main() {\n    let answer = ;\n}\n";

    #[tokio::test]
    async fn test_write_file_parse_gate_rejects_rust_regression() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let target = tmp.path().join("src/lib.rs");
        fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
        fs::write(&target, GATE_VALID_RS).expect("seed");

        let tool = WriteFileTool;
        let result = tool
            .execute(
                json!({"path": "src/lib.rs", "content": GATE_BROKEN_RS}),
                &ctx,
            )
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("Parse gate rejected write to") && err.contains("line 2"),
            "error must name the gate and the broken line: {err}"
        );
        assert!(
            err.contains("NOT modified"),
            "error must say the file is untouched: {err}"
        );
        // The file on disk is untouched.
        let unchanged = fs::read_to_string(&target).expect("read");
        assert_eq!(unchanged, GATE_VALID_RS);
    }

    #[tokio::test]
    async fn test_write_file_parse_gate_allows_already_broken_file() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let target = tmp.path().join("src/lib.rs");
        fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
        fs::write(&target, GATE_BROKEN_RS).expect("seed");

        let tool = WriteFileTool;
        // Even worse content: the gate never locks an already-broken file.
        let result = tool
            .execute(
                json!({"path": "src/lib.rs", "content": "fn main() { let also_broken = "}),
                &ctx,
            )
            .await
            .expect("execute");

        assert!(result.success);
        let written = fs::read_to_string(&target).expect("read");
        assert_eq!(written, "fn main() { let also_broken = ");
    }

    #[tokio::test]
    async fn test_write_file_parse_gate_off_restores_write_through() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf()).with_parse_gate(false);
        let target = tmp.path().join("src/lib.rs");
        fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
        fs::write(&target, GATE_VALID_RS).expect("seed");

        let tool = WriteFileTool;
        let result = tool
            .execute(
                json!({"path": "src/lib.rs", "content": GATE_BROKEN_RS}),
                &ctx,
            )
            .await
            .expect("execute");

        assert!(result.success);
        let written = fs::read_to_string(&target).expect("read");
        assert_eq!(written, GATE_BROKEN_RS);
    }

    #[tokio::test]
    async fn test_edit_file_parse_gate_rejects_rust_regression() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let target = tmp.path().join("src/lib.rs");
        fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
        fs::write(&target, GATE_VALID_RS).expect("seed");

        let tool = EditFileTool;
        let result = tool
            .execute(
                json!({"path": "src/lib.rs", "search": "42;", "replace": "};"}),
                &ctx,
            )
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("Parse gate rejected write to"), "{err}");
        let unchanged = fs::read_to_string(&target).expect("read");
        assert_eq!(unchanged, GATE_VALID_RS);
    }

    #[tokio::test]
    async fn test_write_file_parse_gate_ignores_ungated_extensions() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        let tool = WriteFileTool;
        // .md is not gated; broken-looking markdown writes fine.
        let result = tool
            .execute(
                json!({"path": "notes.md", "content": "}}} broken {{{"}),
                &ctx,
            )
            .await
            .expect("execute");

        assert!(result.success);
        let written = fs::read_to_string(tmp.path().join("notes.md")).expect("read");
        assert_eq!(written, "}}} broken {{{");
    }

    #[tokio::test]
    async fn test_write_file_parse_gate_rejects_json_regression() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let target = tmp.path().join("data.json");
        fs::write(&target, "{\"a\": 1}").expect("seed");

        let tool = WriteFileTool;
        let result = tool
            .execute(
                json!({"path": "data.json", "content": "{\"a\": 1, }"}),
                &ctx,
            )
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("valid JSON"), "{err}");
        let unchanged = fs::read_to_string(&target).expect("read");
        assert_eq!(unchanged, "{\"a\": 1}");
    }

    #[tokio::test]
    async fn test_write_file_rustfmt_renormalizes_clean_files() {
        // Skip silently when rustfmt is not installed in this environment.
        let Ok(out) = std::process::Command::new("rustfmt")
            .arg("--version")
            .output()
        else {
            return;
        };
        if !out.status.success() {
            return;
        }

        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let target = tmp.path().join("src/lib.rs");
        fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
        // Seed with a rustfmt-clean file.
        fs::write(&target, GATE_VALID_RS).expect("seed");

        let tool = WriteFileTool;
        // Valid but messy Rust: the gate passes and rustfmt normalizes.
        let result = tool
            .execute(
                json!({"path": "src/lib.rs", "content": "fn main(){let x=1;}\n"}),
                &ctx,
            )
            .await
            .expect("execute");

        assert!(result.success);
        assert!(
            result.content.contains("[parse-gate]"),
            "result must disclose the re-normalization: {}",
            result.content
        );
        let written = fs::read_to_string(&target).expect("read");
        assert!(written.contains("fn main() {"), "formatted: {written}");
        // The summary and diff reflect the normalized bytes.
        assert!(result.content.contains("Wrote"), "{}", result.content);
    }

    #[tokio::test]
    async fn test_edit_file_tool() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        // Create a file to edit
        let test_file = tmp.path().join("edit_me.txt");
        fs::write(&test_file, "hello world hello").expect("write");

        let tool = EditFileTool;
        // A multi-match search without replace_all/occurrence is rejected.
        let result = tool
            .execute(
                json!({"path": "edit_me.txt", "search": "hello", "replace": "hi"}),
                &ctx,
            )
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("matched 2 locations") && err.contains("replace_all"),
            "error must explain the disambiguation options: {err}"
        );
        // The file is untouched after the rejection.
        let unchanged = fs::read_to_string(&test_file).expect("read");
        assert_eq!(unchanged, "hello world hello");

        // With replace_all the edit applies and reports every occurrence.
        let result = tool
            .execute(
                json!({"path": "edit_me.txt", "search": "hello", "replace": "hi", "replace_all": true}),
                &ctx,
            )
            .await
            .expect("execute");

        assert!(result.success);
        assert!(
            result
                .content
                .contains("Replaced 2 occurrences (replace_all)")
        );
        // Inline diff (#505) — the unified diff lands above the summary
        // line (the output contract the file tools keep).
        assert!(result.content.contains("--- a/"), "{}", result.content);
        assert!(
            result.content.contains("-hello world hello"),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("+hi world hi"),
            "{}",
            result.content
        );

        // Verify edit was applied
        let edited = fs::read_to_string(&test_file).expect("read");
        assert_eq!(edited, "hi world hi");
    }

    #[tokio::test]
    async fn test_edit_file_occurrence_replaces_nth_match_only() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        let test_file = tmp.path().join("nth.txt");
        fs::write(&test_file, "a b a b a").expect("write");

        let tool = EditFileTool;
        let result = tool
            .execute(
                json!({"path": "nth.txt", "search": "a", "replace": "X", "occurrence": 2}),
                &ctx,
            )
            .await
            .expect("execute");

        assert!(result.success);
        assert!(
            result.content.contains("Replaced occurrence 2 of 3"),
            "{}",
            result.content
        );
        let edited = fs::read_to_string(&test_file).expect("read");
        assert_eq!(edited, "a b X b a");
    }

    #[tokio::test]
    async fn test_edit_file_occurrence_out_of_range() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        let test_file = tmp.path().join("range.txt");
        fs::write(&test_file, "a b a").expect("write");

        let tool = EditFileTool;
        // 4 is beyond the 2 matches in the file.
        let result = tool
            .execute(
                json!({"path": "range.txt", "search": "a", "replace": "X", "occurrence": 4}),
                &ctx,
            )
            .await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("out of range"));

        // occurrence=2 against a file with a single match is also out of range.
        let single = tmp.path().join("single_range.txt");
        fs::write(&single, "only one a here").expect("write");
        let result = tool
            .execute(
                json!({"path": "single_range.txt", "search": "a", "replace": "X", "occurrence": 2}),
                &ctx,
            )
            .await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("out of range"));

        // occurrence=1 on a single match succeeds.
        let result = tool
            .execute(
                json!({"path": "single_range.txt", "search": "a", "replace": "X", "occurrence": 1}),
                &ctx,
            )
            .await
            .expect("execute");
        assert!(result.success);
    }

    #[tokio::test]
    async fn test_edit_file_rejects_replace_all_and_occurrence_together() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        let test_file = tmp.path().join("both.txt");
        fs::write(&test_file, "a a").expect("write");

        let tool = EditFileTool;
        let result = tool
            .execute(
                json!({"path": "both.txt", "search": "a", "replace": "X", "replace_all": true, "occurrence": 1}),
                &ctx,
            )
            .await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("not both"));

        // Non-positive and non-integer occurrence values are rejected up front.
        for bad in [json!(0), json!(-1), json!("two")] {
            let result = tool
                .execute(
                    json!({"path": "both.txt", "search": "a", "replace": "X", "occurrence": bad}),
                    &ctx,
                )
                .await;
            assert!(result.is_err(), "occurrence={bad} must be rejected");
        }
    }

    #[tokio::test]
    async fn test_edit_file_accepts_omitted_and_explicit_fuzz() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let tool = EditFileTool;

        for (file_name, fuzz) in [
            ("fuzz_omitted.txt", None),
            ("fuzz_false.txt", Some(false)),
            ("fuzz_true.txt", Some(true)),
        ] {
            let test_file = tmp.path().join(file_name);
            fs::write(&test_file, "hello world").expect("write");

            let mut input = serde_json::Map::from_iter([
                ("path".to_string(), json!(file_name)),
                ("search".to_string(), json!("hello")),
                ("replace".to_string(), json!("hi")),
            ]);
            if let Some(fuzz) = fuzz {
                input.insert("fuzz".to_string(), json!(fuzz));
            }

            let result = tool
                .execute(Value::Object(input), &ctx)
                .await
                .expect("execute");

            assert!(result.success, "{file_name}: {}", result.content);
            assert!(result.content.contains("Replaced 1 occurrence"));
            let edited = fs::read_to_string(&test_file).expect("read");
            assert_eq!(edited, "hi world");
        }
    }

    #[tokio::test]
    async fn test_edit_file_single_match_has_no_multi_match_warning() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        let test_file = tmp.path().join("single.txt");
        fs::write(&test_file, "hello world").expect("write");

        let tool = EditFileTool;
        let result = tool
            .execute(
                json!({"path": "single.txt", "search": "hello", "replace": "hi"}),
                &ctx,
            )
            .await
            .expect("execute");

        assert!(result.success);
        assert!(result.content.contains("Replaced 1 occurrence"));
        assert!(!result.content.contains("multiple matches were replaced"));
    }

    /// A fuzzy `search` whose last line ends in a newline used to swallow
    /// the next line's indentation: the span ended at the next kept
    /// character instead of right after the matched text. The search is
    /// indented deeper than the file: a shallower spelling is still an
    /// exact substring match and never takes the fuzzy path.
    #[tokio::test]
    async fn test_edit_file_fuzzy_trailing_newline_keeps_the_next_line_indent() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let test_file = tmp.path().join("trail.txt");
        fs::write(
            &test_file,
            "fn main() {\n    if x {\n        foo();\n    }\n}\n",
        )
        .expect("write");

        let result = EditFileTool
            .execute(
                json!({
                    "path": "trail.txt",
                    "search": "          foo();\n",
                    "replace": "          baz();\n",
                    "fuzz": true
                }),
                &ctx,
            )
            .await
            .expect("execute");

        assert!(result.success);
        // The replaced line keeps the file's indentation and the closing
        // brace keeps its own.
        assert_eq!(
            fs::read_to_string(&test_file).expect("read"),
            "fn main() {\n    if x {\n        baz();\n    }\n}\n"
        );
    }

    #[tokio::test]
    async fn test_edit_file_fuzz_tolerates_leading_whitespace() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        let test_file = tmp.path().join("fuzzy.txt");
        fs::write(
            &test_file,
            "fn main() {\n    if true {\n        let value = 1;\n    }\n}\n",
        )
        .expect("write");

        let tool = EditFileTool;
        let result = tool
            .execute(
                json!({
                    "path": "fuzzy.txt",
                    "search": "if true {\n    let value = 1;\n}",
                    "replace": "    if true {\n        let value = 2;\n    }",
                    "fuzz": true
                }),
                &ctx,
            )
            .await
            .expect("execute");

        assert!(result.success);
        assert!(result.content.contains("fuzzy indentation match"));
        let edited = fs::read_to_string(&test_file).expect("read");
        assert_eq!(
            edited,
            "fn main() {\n    if true {\n        let value = 2;\n    }\n}\n"
        );
    }

    /// A whitespace-tolerant match must only fix the hit rate — untouched
    /// lines keep the file's own indentation. Before the fix, the whole
    /// located span was replaced with the model's `replace` text, so a
    /// snippet written one space off spread that drift onto every line it
    /// covered (case1's 8→9/10-space template churn).
    #[tokio::test]
    async fn test_edit_file_fuzzy_indent_preserves_untouched_lines() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        let test_file = tmp.path().join("template.vue");
        fs::write(
            &test_file,
            "<template>\n        <el-table-column\n          prop=\"a\"\n          label=\"A\">\n        </el-table-column>\n</template>\n",
        )
        .expect("write");

        let tool = EditFileTool;
        let result = tool
            .execute(
                json!({
                    "path": "template.vue",
                    "search": "         <el-table-column\n          prop=\"a\"\n          label=\"A\">\n         </el-table-column>",
                    "replace": "         <el-table-column\n          prop=\"a\"\n          label=\"B\">\n         </el-table-column>"
                }),
                &ctx,
            )
            .await
            .expect("execute");

        assert!(result.success);
        assert!(result.content.contains("fuzzy indentation match"));
        let edited = fs::read_to_string(&test_file).expect("read");
        assert_eq!(
            edited,
            "<template>\n        <el-table-column\n          prop=\"a\"\n          label=\"B\">\n        </el-table-column>\n</template>\n",
            "only the edited line may change; fuzzy matching must not re-indent the rest"
        );
    }

    #[tokio::test]
    async fn test_edit_file_fuzz_tolerates_smart_quote_substitution() {
        // The file on disk has ASCII quotes. The search comes from a
        // browser paste with curly quotes. Exact match fails; the
        // punctuation-normalized fallback should still land the edit.
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        let test_file = tmp.path().join("smart.rs");
        fs::write(&test_file, "let s = \"hello world\";\n").expect("write");

        let tool = EditFileTool;
        let result = tool
            .execute(
                json!({
                    "path": "smart.rs",
                    // \u{201C} \u{201D} are the curly double-quote pair.
                    "search": "let s = \u{201C}hello world\u{201D};",
                    "replace": "let s = \"hello universe\";",
                    "fuzz": true
                }),
                &ctx,
            )
            .await
            .expect("execute");

        assert!(result.success, "fuzzy punctuation edit should succeed");
        assert!(
            result.content.contains("fuzzy punctuation match"),
            "expected punctuation-fuzz note, got: {}",
            result.content
        );
        let edited = fs::read_to_string(&test_file).expect("read");
        assert_eq!(edited, "let s = \"hello universe\";\n");
    }

    #[tokio::test]
    async fn test_edit_file_fuzz_tolerates_em_dash_and_nbsp() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        let test_file = tmp.path().join("dash.md");
        // File has an ASCII hyphen and ASCII space.
        fs::write(&test_file, "alpha - beta\n").expect("write");

        let tool = EditFileTool;
        let result = tool
            .execute(
                json!({
                    "path": "dash.md",
                    // Search uses em-dash + NBSP, common after a copy-paste
                    // from a styled document.
                    "search": "alpha\u{00A0}\u{2014}\u{00A0}beta",
                    "replace": "alpha - gamma",
                    "fuzz": true
                }),
                &ctx,
            )
            .await
            .expect("execute");

        assert!(result.success);
        let edited = fs::read_to_string(&test_file).expect("read");
        assert_eq!(edited, "alpha - gamma\n");
    }

    #[tokio::test]
    async fn test_edit_file_not_found() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        // Create a file without the search string
        let test_file = tmp.path().join("no_match.txt");
        fs::write(&test_file, "foo bar baz").expect("write");

        let tool = EditFileTool;
        let result = tool
            .execute(
                json!({"path": "no_match.txt", "search": "hello", "replace": "hi"}),
                &ctx,
            )
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    /// An empty `search` matches at every boundary: `replace_all` spliced
    /// `replace` between every character of the file.
    #[tokio::test]
    async fn test_edit_file_rejects_empty_search() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let test_file = tmp.path().join("empty.txt");
        fs::write(&test_file, "a b c\n").expect("write");

        let result = EditFileTool
            .execute(
                json!({"path": "empty.txt", "search": "", "replace": "X", "replace_all": true}),
                &ctx,
            )
            .await;

        let err = result.expect_err("an empty search is refused").to_string();
        assert!(err.contains("search must not be empty"), "{err}");
        assert_eq!(fs::read_to_string(&test_file).expect("read"), "a b c\n");
    }

    #[tokio::test]
    async fn test_edit_file_rejects_identical_search_and_replace() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        let test_file = tmp.path().join("same.txt");
        fs::write(&test_file, "a := \"foo\"").expect("write");

        let tool = EditFileTool;
        let result = tool
            .execute(
                json!({
                    "path": "same.txt",
                    "search": "a := \"foo\"",
                    "replace": "a := \"foo\""
                }),
                &ctx,
            )
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("search and replace are identical"),
            "error must explain the no-op input: {err}"
        );
        let unchanged = fs::read_to_string(&test_file).expect("read");
        assert_eq!(unchanged, "a := \"foo\"");
    }

    /// #157 — When the model uses `replacement` instead of `replace`,
    /// the error should name the provided fields so the model can
    /// self-correct without a second round-trip.
    #[tokio::test]
    async fn test_edit_file_wrong_param_name_shows_provided_fields() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        let test_file = tmp.path().join("test.txt");
        fs::write(&test_file, "hello world").expect("write");

        let tool = EditFileTool;
        // Model uses `replacement` instead of `replace`.
        let result = tool
            .execute(
                json!({"path": "test.txt", "search": "hello", "replacement": "hi"}),
                &ctx,
            )
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        // The error must name both the missing field AND the provided ones.
        assert!(
            err.contains("missing required field 'replace'"),
            "error must name the missing field: {err}"
        );
        assert!(
            err.contains("Input provided:") || err.contains("provided:"),
            "error must list the fields the model did supply: {err}"
        );
    }

    #[tokio::test]
    async fn test_list_dir_tool() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        // Create some files and directories
        fs::write(tmp.path().join("file1.txt"), "").expect("write");
        fs::write(tmp.path().join("file2.txt"), "").expect("write");
        fs::create_dir(tmp.path().join("subdir")).expect("mkdir");

        let tool = ListDirTool;
        let result = tool.execute(json!({}), &ctx).await.expect("execute");

        assert!(result.success);
        assert!(result.content.contains("file1.txt"));
        assert!(result.content.contains("file2.txt"));
        assert!(result.content.contains("subdir"));
        assert!(result.content.contains("\"is_dir\": true"));
    }

    #[tokio::test]
    async fn test_list_dir_with_path() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());

        // Create a subdirectory with files
        let subdir = tmp.path().join("mydir");
        fs::create_dir(&subdir).expect("mkdir");
        fs::write(subdir.join("nested.txt"), "").expect("write");

        let tool = ListDirTool;
        let result = tool
            .execute(json!({"path": "mydir"}), &ctx)
            .await
            .expect("execute");

        assert!(result.success);
        assert!(result.content.contains("nested.txt"));
    }

    #[tokio::test]
    async fn test_list_dir_respects_cancel_token() {
        let tmp = tempdir().expect("tempdir");
        fs::write(tmp.path().join("file.txt"), "").expect("write");
        let cancel_token = CancellationToken::new();
        cancel_token.cancel();
        let ctx = ToolContext::new(tmp.path().to_path_buf()).with_cancel_token(cancel_token);

        let tool = ListDirTool;
        let err = tool
            .execute(json!({}), &ctx)
            .await
            .expect_err("cancelled list_dir should return an error");

        assert!(
            format!("{err:?}").contains("cancelled"),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_list_dir_blocking_wrapper_reports_timeout() {
        let err = run_blocking_list_dir(Duration::from_millis(1), None, || {
            std::thread::sleep(Duration::from_millis(50));
            Ok(Vec::new())
        })
        .await
        .expect_err("slow list_dir worker should time out");

        assert!(
            matches!(err, ToolError::Timeout { seconds: 1 }),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn test_read_file_tool_properties() {
        let tool = ReadFileTool;
        assert_eq!(tool.name(), "read_file");
        assert!(tool.is_read_only());
        assert!(tool.is_sandboxable());
        assert_eq!(tool.approval_requirement(), ApprovalRequirement::Auto);
    }

    #[test]
    fn test_write_file_tool_properties() {
        let tool = WriteFileTool;
        assert_eq!(tool.name(), "write_file");
        assert!(!tool.is_read_only());
        assert!(tool.is_sandboxable());
        assert_eq!(tool.approval_requirement(), ApprovalRequirement::Suggest);
    }

    #[test]
    fn test_edit_file_tool_properties() {
        let tool = EditFileTool;
        assert_eq!(tool.name(), "edit_file");
        assert!(!tool.is_read_only());
        assert!(tool.is_sandboxable());
        assert_eq!(tool.approval_requirement(), ApprovalRequirement::Suggest);
        assert!(tool.description().contains("exact search/replace"));
        assert!(tool.description().contains("structural"));
    }

    #[test]
    fn test_list_dir_tool_properties() {
        let tool = ListDirTool;
        assert_eq!(tool.name(), "list_dir");
        assert!(tool.is_read_only());
        assert!(tool.is_sandboxable());
        assert_eq!(tool.approval_requirement(), ApprovalRequirement::Auto);
    }

    #[test]
    fn test_parallel_support_flags() {
        let read_tool = ReadFileTool;
        let list_tool = ListDirTool;
        let write_tool = WriteFileTool;

        assert!(read_tool.supports_parallel());
        assert!(list_tool.supports_parallel());
        assert!(!write_tool.supports_parallel());
    }

    #[test]
    fn test_input_schemas() {
        // Verify all tools have valid JSON schemas
        let read_schema = ReadFileTool.input_schema();
        assert!(read_schema.get("type").is_some());
        assert!(read_schema.get("properties").is_some());

        let write_schema = WriteFileTool.input_schema();
        let required = write_schema
            .get("required")
            .and_then(|value| value.as_array())
            .expect("write schema should include required array");
        assert!(required.iter().any(|v| v.as_str() == Some("path")));
        assert!(required.iter().any(|v| v.as_str() == Some("content")));

        let edit_schema = EditFileTool.input_schema();
        let required = edit_schema
            .get("required")
            .and_then(|value| value.as_array())
            .expect("edit schema should include required array");
        let required_fields: Vec<_> = required.iter().filter_map(|value| value.as_str()).collect();
        // P2-7: `search` left out of `required` — anchor mode satisfies the
        // edit with search_start + search_end instead; execute() enforces
        // exactly-one-of.
        assert_eq!(required_fields, vec!["path", "replace"]);
        assert!(!required_fields.contains(&"fuzz"));
        assert_eq!(
            edit_schema["properties"]["search_start"]["type"].as_str(),
            Some("string")
        );
        assert_eq!(
            edit_schema["properties"]["search_end"]["type"].as_str(),
            Some("string")
        );
        assert_eq!(
            edit_schema["properties"]["fuzz"]["type"].as_str(),
            Some("boolean")
        );
        let search_desc = edit_schema["properties"]["search"]["description"]
            .as_str()
            .expect("search description");
        assert!(search_desc.contains("Exact text"));
        assert!(search_desc.contains("whitespace"));

        let list_schema = ListDirTool.input_schema();
        let required = list_schema
            .get("required")
            .and_then(|value| value.as_array())
            .expect("list schema should include required array");
        assert!(required.is_empty()); // path is optional
    }

    // === P2-7: anchor-mode matching =======================================

    // === P1-3: line-number-prefix stripping (fourth fallback) =============

    #[test]
    fn split_line_number_prefix_accepts_known_formats() {
        // read_file windows: `{n:>6}│ ` (U+2502, right-aligned width 6).
        assert_eq!(
            split_line_number_prefix("     2│ let timeout = 30;"),
            Some(("let timeout = 30;", 2))
        );
        // cat -n: `{n}\t`.
        assert_eq!(
            split_line_number_prefix("     2\tlet timeout = 30;"),
            Some(("let timeout = 30;", 2))
        );
        // grep -n / ripgrep: `{n}:`.
        assert_eq!(
            split_line_number_prefix("2:let timeout = 30;"),
            Some(("let timeout = 30;", 2))
        );
        // No digits at all, or digits without a separator.
        assert_eq!(split_line_number_prefix("plain line"), None);
        assert_eq!(split_line_number_prefix("42 let x"), None);
    }

    #[test]
    fn strip_line_number_prefixes_rejects_non_monotonic_and_partial() {
        // Real line numbers increase down a file; text that merely starts
        // with digits usually doesn't hold that shape. Both lines carry
        // cat -n separators so the monotonic guard itself fires (not the
        // missing-prefix check).
        assert_eq!(strip_line_number_prefixes("5\tfirst\n3\tsecond\n"), None);
        // Every non-empty line must carry a prefix.
        assert_eq!(
            strip_line_number_prefixes("     2│ let x\nplain line\n"),
            None
        );
        // No prefixes at all.
        assert_eq!(strip_line_number_prefixes("just text\nmore text\n"), None);
    }

    #[test]
    fn strip_line_number_prefixes_returns_first_gutter_number() {
        // Two-line cat -n excerpt: monotonic numbers, first is 2.
        assert_eq!(
            strip_line_number_prefixes("     2\tbeta = 1\n     3\tgamma\n"),
            Some(("beta = 1\ngamma\n".to_string(), 2))
        );
        // A single line of digit-leading prose still strips — the
        // line-alignment check in `line_number_prefix_matches` is what
        // rejects it downstream.
        assert_eq!(
            strip_line_number_prefixes("12:30:00"),
            Some(("30:00".to_string(), 12))
        );
    }

    #[test]
    fn line_number_prefix_matches_scans_multibyte_safely() {
        // A match beginning with a multi-byte character must not panic
        // when the cursor advances (regression: the loop used to advance
        // one byte and re-slice mid-character even with a single match).
        let contents = "fn a() {}\nfn 生成() {}\nfn 生成() {}\n";
        // Line 2 copied from a read_file window, gutter included.
        let matches = line_number_prefix_matches(contents, "     2│ fn 生成() {}");
        assert_eq!(matches.len(), 1);
        let (start, end) = matches[0];
        assert_eq!(&contents[start..end], "fn 生成() {}");
        // The gutter pointed at line 2, not the line-3 duplicate.
        assert_eq!(contents[..start].matches('\n').count() + 1, 2);
    }

    #[test]
    fn line_number_prefix_matches_count_is_non_overlapping() {
        // Same left-to-right non-overlapping numbering as `str::matches`
        // and `nth_match_range`: "aa" occurs once inside "aaa", not twice.
        let contents = "aaa\n";
        // Gutter points at line 1 so the match survives the alignment
        // filter.
        let matches = line_number_prefix_matches(contents, "1\taa");
        assert_eq!(matches.len(), 1);
    }

    #[test]
    fn line_number_prefix_matches_rejects_digit_leading_prose() {
        // "12:30:00" is a timestamp, not line 12 — after stripping it
        // becomes "30:00", which *is* found inside the file's 09:30:00,
        // but on the wrong line: the alignment check must reject it
        // instead of silently mangling the line.
        let contents = "name = \"alarm\"\nwake_at = \"09:30:00\"\n";
        assert!(line_number_prefix_matches(contents, "12:30:00").is_empty());
        // The same stripped text with a gutter that points where it
        // actually sits (line 2, grep -n style) still matches.
        let matches = line_number_prefix_matches(contents, "2:30:00");
        assert_eq!(matches.len(), 1);
        let (start, end) = matches[0];
        assert_eq!(&contents[start..end], "30:00");
    }

    #[test]
    fn fuzzy_matchers_scan_multibyte_match_starts_safely() {
        // Both fallbacks used to advance the cursor one byte past the
        // match start; a multi-byte first character made the next
        // `normalized_contents[cursor..]` slice panic.
        let contents = "    中文一行\n    plain line\n";
        assert_eq!(
            leading_whitespace_fuzzy_matches(contents, "中文一行").len(),
            1
        );

        let contents = "let a = \"中文”;\nlet b = 1;\n";
        assert_eq!(punctuation_normalized_matches(contents, "中文”").len(), 1);
    }

    #[tokio::test]
    async fn edit_file_strips_read_file_line_number_prefixes() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let test_file = tmp.path().join("cfg.rs");
        fs::write(
            &test_file,
            "fn head() {}\nlet timeout = 30;\nfn tail() {}\n",
        )
        .expect("write");

        // The model copied line 2 of a read_file window verbatim, prefix
        // and all: `     2│ let timeout = 30;`.
        let tool = EditFileTool;
        let result = tool
            .execute(
                json!({
                    "path": "cfg.rs",
                    "search": "     2│ let timeout = 30;",
                    "replace": "let timeout = 60;"
                }),
                &ctx,
            )
            .await
            .expect("execute");
        assert!(result.success, "{}", result.content);
        assert!(
            result.content.contains("(fuzzy line-number match"),
            "{}",
            result.content
        );
        assert_eq!(
            fs::read_to_string(&test_file).unwrap(),
            "fn head() {}\nlet timeout = 60;\nfn tail() {}\n"
        );
    }

    #[tokio::test]
    async fn edit_file_strips_cat_n_style_line_numbers() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let test_file = tmp.path().join("cfg.txt");
        fs::write(&test_file, "alpha\nbeta = 1\ngamma\n").expect("write");

        let tool = EditFileTool;
        let result = tool
            .execute(
                json!({
                    "path": "cfg.txt",
                    // Both lines carry the cat -n prefix — the all-lines
                    // guard requires a consistently numbered excerpt.
                    "search": "     2\tbeta = 1\n     3\tgamma",
                    "replace": "beta = 2\ngamma"
                }),
                &ctx,
            )
            .await
            .expect("execute");
        assert!(result.success, "{}", result.content);
        assert_eq!(
            fs::read_to_string(&test_file).unwrap(),
            "alpha\nbeta = 2\ngamma\n"
        );
    }

    #[tokio::test]
    async fn edit_file_line_number_stage_refuses_misaligned_digit_prose() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let test_file = tmp.path().join("cfg.toml");
        fs::write(&test_file, "name = \"alarm\"\nwake_at = \"09:30:00\"\n").expect("write");

        // The model misremembered a timestamp as "12:30:00". Stripping
        // its digit prefix yields "30:00" — present in the file, but on
        // the wrong line — so the edit must fail rather than silently
        // corrupt 09:30:00.
        let tool = EditFileTool;
        let err = tool
            .execute(
                json!({
                    "path": "cfg.toml",
                    "search": "12:30:00",
                    "replace": "13:45:00"
                }),
                &ctx,
            )
            .await
            .expect_err("misaligned digit prose must not edit");
        assert!(err.to_string().contains("Search string not found"), "{err}");
        assert_eq!(
            fs::read_to_string(&test_file).unwrap(),
            "name = \"alarm\"\nwake_at = \"09:30:00\"\n"
        );
    }

    #[tokio::test]
    async fn edit_file_anchor_mode_replaces_span_without_quoting_middle() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let test_file = tmp.path().join("gen.rs");

        // A 50-line generated block: quoting it in full would be the exact
        // cost anchor mode exists to avoid.
        let mut original = String::from("fn head() {}\n\nfn generated_table() {\n");
        for i in 0..50 {
            original.push_str(&format!("    // row {i} of generated content\n"));
        }
        original.push_str("}\n// END generated_table\n\nfn tail() {}\n");
        fs::write(&test_file, &original).expect("write");

        let tool = EditFileTool;
        let result = tool
            .execute(
                json!({
                    "path": "gen.rs",
                    "search_start": "fn generated_table() {",
                    "search_end": "// END generated_table",
                    "replace": "fn generated_table() {\n    // regenerated\n}\n// END generated_table"
                }),
                &ctx,
            )
            .await
            .expect("execute");

        assert!(result.success, "{}", result.content);
        assert!(
            result.content.contains("(start/end anchor match)"),
            "{}",
            result.content
        );
        let edited = fs::read_to_string(&test_file).expect("read");
        assert_eq!(
            edited,
            "fn head() {}\n\nfn generated_table() {\n    // regenerated\n}\n// END generated_table\n\nfn tail() {}\n"
        );
    }

    #[tokio::test]
    async fn edit_file_anchor_mode_ambiguous_start_fails_with_count() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let test_file = tmp.path().join("dup.txt");
        fs::write(
            &test_file,
            "begin\nmiddle one\nend\nbegin\nmiddle two\nend\n",
        )
        .expect("write");

        let tool = EditFileTool;
        let err = tool
            .execute(
                json!({
                    "path": "dup.txt",
                    "search_start": "begin",
                    "search_end": "end",
                    "replace": "x"
                }),
                &ctx,
            )
            .await
            .expect_err("ambiguous anchor must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("matched 2 locations") && msg.contains("unique"),
            "{msg}"
        );
        // File untouched.
        assert_eq!(
            fs::read_to_string(&test_file).unwrap(),
            "begin\nmiddle one\nend\nbegin\nmiddle two\nend\n"
        );
    }

    #[tokio::test]
    async fn edit_file_anchor_mode_missing_end_anchor_fails() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let test_file = tmp.path().join("miss.txt");
        fs::write(&test_file, "start\ncontent\n").expect("write");

        let tool = EditFileTool;
        let err = tool
            .execute(
                json!({
                    "path": "miss.txt",
                    "search_start": "start",
                    "search_end": "nope",
                    "replace": "x"
                }),
                &ctx,
            )
            .await
            .expect_err("missing end anchor must fail");
        assert!(err.to_string().contains("search_end not found"), "{}", err);
    }

    #[tokio::test]
    async fn edit_file_anchor_mode_rejects_mode_mixing() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let test_file = tmp.path().join("mix.txt");
        fs::write(&test_file, "abc\n").expect("write");

        let tool = EditFileTool;
        // search + anchors together.
        let err = tool
            .execute(
                json!({
                    "path": "mix.txt",
                    "search": "abc",
                    "search_start": "a",
                    "search_end": "c",
                    "replace": "x"
                }),
                &ctx,
            )
            .await
            .expect_err("mode mixing must fail");
        assert!(err.to_string().contains("not both"), "{}", err);

        // Only one anchor.
        let err = tool
            .execute(
                json!({"path": "mix.txt", "search_start": "a", "replace": "x"}),
                &ctx,
            )
            .await
            .expect_err("half an anchor pair must fail");
        assert!(err.to_string().contains("together"), "{}", err);

        // Anchor + replace_all.
        let err = tool
            .execute(
                json!({
                    "path": "mix.txt",
                    "search_start": "a",
                    "search_end": "c",
                    "replace": "x",
                    "replace_all": true
                }),
                &ctx,
            )
            .await
            .expect_err("anchor + replace_all must fail");
        assert!(err.to_string().contains("anchor mode"), "{}", err);
    }

    #[tokio::test]
    async fn edit_file_anchor_mode_first_end_after_start_closes_span() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let test_file = tmp.path().join("first.txt");
        fs::write(&test_file, "AAA\npayload-1\nBBB\njunk-after\nBBB\n").expect("write");

        let tool = EditFileTool;
        let result = tool
            .execute(
                json!({
                    "path": "first.txt",
                    "search_start": "AAA",
                    "search_end": "BBB",
                    "replace": "[replaced]"
                }),
                &ctx,
            )
            .await
            .expect("execute");
        assert!(result.success, "{}", result.content);
        // The FIRST BBB after AAA closes the span — the trailing one stays.
        assert_eq!(
            fs::read_to_string(&test_file).unwrap(),
            "[replaced]\njunk-after\nBBB\n"
        );
    }
}
