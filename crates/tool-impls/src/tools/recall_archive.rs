//! `recall_archive` tool — search prior cycle archives (issue #127).
//!
//! Companion to the checkpoint-restart cycle architecture (#124). When the
//! agent's `<carry_forward>` briefing missed something, this tool scans the
//! on-disk JSONL archives under the resolved sessions dir
//! (`resolve_state_dir("sessions")`, typically `~/.codesmith/sessions`,
//! with a fallback to `~/.deepseek/sessions`) at `<id>/cycles/*.jsonl` and
//! returns the top-N matching messages.
//!
//! ## Scoring
//!
//! v1: a simplified BM25 over tokenized message text. No external embedding
//! model, no cache — every call walks the archives. Acceptable because the
//! per-cycle archive is bounded by the 110K cycle threshold and most sessions
//! cross at most a handful of cycles. v2 (later) can add an
//! `~/.deepseek/embeddings/` cache built on archive write.

use std::collections::HashMap;
use std::fs::read_dir;
use std::path::PathBuf;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Value, json};

use codesmith_agent_runtime::cycle_manager::open_archive;
use codesmith_agent_runtime::models::{ContentBlock, Message};
use codesmith_agent_runtime::tools::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec, required_str,
};

const DEFAULT_MAX_RESULTS: usize = 3;
const HARD_MAX_RESULTS: usize = 10;
/// Excerpt window shared with the cross-session search tool (round-3
/// TODO-43) — both tools quote the same shape of hit context.
pub(crate) const CONTEXT_WINDOW_CHARS: usize = 240;

/// BM25 hyper-parameters. Standard defaults from the literature.
const K1: f64 = 1.5;
const B: f64 = 0.75;

pub struct RecallArchiveTool;

#[derive(Debug, Clone, Serialize)]
struct RecallHit {
    cycle: u32,
    /// 0-based message index within the cycle.
    message_index: usize,
    role: String,
    score: f64,
    /// Short window around the best match, with `…` markers when truncated.
    excerpt: String,
}

#[async_trait]
impl ToolSpec for RecallArchiveTool {
    fn name(&self) -> &'static str {
        "recall_archive"
    }

    fn description(&self) -> &'static str {
        "Search prior context cycles for content not in your briefing. Use sparingly — \
         frequent recalls mean your briefing was too sparse; refine your next briefing."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search query. Tokenized and BM25-scored against archived messages."
                },
                "cycle": {
                    "type": "integer",
                    "description": "Optional: limit to a specific prior cycle number."
                },
                "max_results": {
                    "type": "integer",
                    "description": "Maximum hits to return (default 3, hard-capped at 10)."
                }
            },
            "required": ["query"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let query = required_str(&input, "query")?.trim().to_string();
        if query.is_empty() {
            return Err(ToolError::invalid_input("query cannot be empty"));
        }

        let max_results = match input.get("max_results") {
            None | Some(Value::Null) => DEFAULT_MAX_RESULTS,
            Some(v) => match v.as_u64() {
                Some(n) => usize::try_from(n)
                    .unwrap_or(DEFAULT_MAX_RESULTS)
                    .clamp(1, HARD_MAX_RESULTS),
                None => {
                    return Err(ToolError::invalid_input(
                        "max_results must be a positive integer",
                    ));
                }
            },
        };
        // Reject wrong-typed/out-of-range values instead of silently
        // changing behavior: `Value::as_u64` returns None for `{"cycle": -1}`,
        // which the old `.unwrap_or`-style parse treated as *no filter*.
        let cycle_filter = match input.get("cycle") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_u64() {
                Some(n) if n <= u32::MAX as u64 => Some(n as u32),
                _ => {
                    return Err(ToolError::invalid_input(
                        "cycle must be a non-negative integer",
                    ));
                }
            },
        };

        let session_id = context.state_namespace.as_str().to_string();
        let scan = tokio::task::spawn_blocking(move || -> Result<ToolResult, ToolError> {
            let archives = list_archives(&session_id).map_err(|err| {
                ToolError::execution_failed(format!("Failed to enumerate cycle archives: {err}"))
            })?;

            if archives.is_empty() {
                return Ok(ToolResult::success(
                    json!({
                        "hits": [],
                        "note": "No prior cycle archives exist. The session has not crossed a cycle boundary yet."
                    })
                    .to_string(),
                ));
            }

            let (documents, skipped_records) =
                load_messages(&archives, cycle_filter).map_err(|err| {
                    ToolError::execution_failed(format!("Failed to read cycle archives: {err}"))
                })?;

            if documents.is_empty() {
                let note = match cycle_filter {
                    Some(c) => format!("Cycle {c} has no messages in its archive."),
                    None => "Cycle archives exist but contain no message text.".to_string(),
                };
                return Ok(ToolResult::success(
                    json!({"hits": [], "note": note}).to_string(),
                ));
            }

            let query_tokens = tokenize(&query);
            if query_tokens.is_empty() {
                return Err(ToolError::invalid_input(
                    "query has no scoring tokens after tokenization",
                ));
            }

            let hits = score_bm25(&documents, &query_tokens, max_results);

            let payload = json!({
                "query": query,
                "cycles_searched": archives.len(),
                "messages_scanned": documents.len(),
                "skipped_records": skipped_records,
                "hits": hits,
            });

            Ok(ToolResult::success(payload.to_string()))
        });

        scan.await.map_err(|err| {
            ToolError::execution_failed(format!("archive scan task failed: {err}"))
        })?
    }
}

/// One archived message + its provenance, ready to score.
struct ArchivedDoc {
    cycle: u32,
    message_index: usize,
    role: String,
    text: String,
    tokens: Vec<String>,
}

fn archive_root(session_id: &str) -> Result<PathBuf, std::io::Error> {
    // Mirror the writer-side guard (cycle_manager): a session id with
    // separators or `..` must never reach the path join.
    if !codesmith_agent_runtime::utils::is_safe_path_component(session_id) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid session id '{session_id}': must be a single safe path segment"),
        ));
    }
    let home = dirs::home_dir().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "Could not resolve home directory for cycle archive root",
        )
    })?;
    // Use resolved sessions dir (prefers ~/.codesmith/sessions)
    let sessions = codesmith_config::resolve_state_dir("sessions")
        .unwrap_or_else(|_| home.join(".deepseek").join("sessions"));
    Ok(sessions.join(session_id).join("cycles"))
}

/// Enumerate all archive files for a session, sorted by cycle number ascending.
fn list_archives(session_id: &str) -> Result<Vec<(u32, PathBuf)>, std::io::Error> {
    let root = archive_root(session_id)?;
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut archives: Vec<(u32, PathBuf)> = Vec::new();
    for entry in read_dir(&root)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        let stem = match path.file_stem().and_then(|s| s.to_str()) {
            Some(s) => s,
            None => continue,
        };
        let Ok(cycle_n) = stem.parse::<u32>() else {
            continue;
        };
        archives.push((cycle_n, path));
    }
    archives.sort_by_key(|(n, _)| *n);
    Ok(archives)
}

/// Read messages from each archive into a flat scoreable list. Returns the
/// documents plus the count of records skipped as corrupt/truncated — one
/// bad record must not make the whole tool permanently unusable for that
/// session, so it is skipped and surfaced instead of aborting the recall.
fn load_messages(
    archives: &[(u32, PathBuf)],
    cycle_filter: Option<u32>,
) -> Result<(Vec<ArchivedDoc>, usize), anyhow::Error> {
    let mut docs: Vec<ArchivedDoc> = Vec::new();
    let mut skipped = 0usize;
    for (cycle_n, path) in archives {
        if let Some(filter) = cycle_filter
            && *cycle_n != filter
        {
            continue;
        }
        // File-level failures (partial write from a crash mid-cycle,
        // unreadable header) skip THAT archive and keep the recall alive —
        // the module contract ("one bad record must not make the whole
        // tool permanently unusable") extends to whole files.
        let (header, reader) = match open_archive(path) {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!(
                    target: "codesmith::recall",
                    path = %path.display(),
                    error = %err,
                    "skipping unreadable archive file"
                );
                skipped += 1;
                continue;
            }
        };
        for (idx, message_result) in reader.enumerate() {
            let message = match message_result {
                Ok(message) => message,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            let text = message_text(&message);
            if text.trim().is_empty() {
                continue;
            }
            let tokens = tokenize(&text);
            if tokens.is_empty() {
                continue;
            }
            docs.push(ArchivedDoc {
                cycle: header.cycle,
                message_index: idx,
                role: message.role,
                text,
                tokens,
            });
        }
    }
    Ok((docs, skipped))
}

/// Concatenate all text-bearing content blocks of a message. Shared with
/// the cross-session search tool (round-3 TODO-43) — both scan `Message`
/// transcripts and must extract the same text.
pub(crate) fn message_text(message: &Message) -> String {
    let mut out = String::new();
    let mut push = |s: &str| {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(s);
    };
    for block in &message.content {
        match block {
            ContentBlock::Text { text, .. } => push(text),
            ContentBlock::ToolUse { name, input, .. } => {
                push(&format!("[tool_use {name}] {input}"));
            }
            ContentBlock::ToolResult { content, .. } => {
                push(&format!("[tool_result] {content}"));
            }
            ContentBlock::Thinking { thinking } => {
                push(&format!("[thinking] {thinking}"));
            }
            ContentBlock::Image { source } => {
                push(&format!("[image] {}", source.summary()));
            }
            ContentBlock::ServerToolUse { name, input, .. } => {
                push(&format!("[server_tool_use {name}] {input}"));
            }
            ContentBlock::ToolSearchToolResult { content, .. } => {
                push(&format!("[tool_search_result] {content}"));
            }
            ContentBlock::CodeExecutionToolResult { content, .. } => {
                push(&format!("[code_execution_result] {content}"));
            }
        }
    }
    out
}

/// Lower-case, split on non-alphanumerics, drop short tokens. Same recipe as
/// most lightweight BM25 implementations. Shared with the cross-session
/// search tool (round-3 TODO-43). Unicode-aware lowercasing (ASCII-only
/// would never match `Привет` against `привет`) and a char-count filter
/// (a byte filter dropped 1-byte letters but kept single 2-byte chars).
/// Known limitation: CJK text has no separator, so a sentence becomes one
/// long token — n-gram tokenization would be needed for real CJK recall.
pub(crate) fn tokenize(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.chars().count() >= 2)
        .map(str::to_string)
        .collect()
}

/// BM25-rank a corpus of pre-tokenized documents against a query. Returns
/// `(document index, score)` pairs, score-descending, zero-score documents
/// dropped, truncated to `max_results`. The generic ranking core shared by
/// `recall_archive` and the cross-session search tool (round-3 TODO-43) —
/// callers map indices to their own hit shapes and cut excerpts.
pub(crate) fn bm25_rank(
    docs: &[&[String]],
    query_tokens: &[String],
    max_results: usize,
) -> Vec<(usize, f64)> {
    if docs.is_empty() || query_tokens.is_empty() {
        return Vec::new();
    }

    // Deduplicate query terms once (order-preserving): a repeated term adds
    // the same IDF-weighted contribution to every score again, skewing BM25
    // ranking and inflating best_window's hit density.
    let mut seen = std::collections::HashSet::new();
    let query_tokens: Vec<String> = query_tokens
        .iter()
        .filter(|token| seen.insert(token.as_str()))
        .cloned()
        .collect();

    let n = docs.len() as f64;
    let avgdl: f64 = docs.iter().map(|d| d.len() as f64).sum::<f64>() / n.max(1.0);

    let term_counts: Vec<HashMap<&str, u32>> = docs
        .iter()
        .map(|tokens| {
            let mut counts: HashMap<&str, u32> = HashMap::new();
            for token in *tokens {
                *counts.entry(token.as_str()).or_insert(0) += 1;
            }
            counts
        })
        .collect();

    // Document frequency per query term.
    let mut df: HashMap<&str, u64> = HashMap::new();
    for token in &query_tokens {
        let count = term_counts
            .iter()
            .filter(|counts| counts.contains_key(token.as_str()))
            .count() as u64;
        df.insert(token.as_str(), count);
    }

    let mut scored: Vec<(f64, usize)> = docs
        .iter()
        .zip(&term_counts)
        .enumerate()
        .map(|(idx, (tokens, counts))| {
            (
                bm25_doc_score(counts, tokens.len(), &query_tokens, &df, n, avgdl),
                idx,
            )
        })
        .filter(|(score, _)| *score > 0.0)
        .collect();

    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    scored.truncate(max_results);

    scored
        .into_iter()
        .map(|(score, idx)| (idx, score))
        .collect()
}

/// Score documents against a query using BM25, return the top-N.
fn score_bm25(docs: &[ArchivedDoc], query_tokens: &[String], max_results: usize) -> Vec<RecallHit> {
    let token_sets: Vec<&[String]> = docs.iter().map(|d| d.tokens.as_slice()).collect();
    bm25_rank(&token_sets, query_tokens, max_results)
        .into_iter()
        .map(|(idx, score)| {
            let doc = &docs[idx];
            RecallHit {
                cycle: doc.cycle,
                message_index: doc.message_index,
                role: doc.role.clone(),
                score: round_score(score),
                excerpt: best_window(&doc.text, query_tokens, CONTEXT_WINDOW_CHARS),
            }
        })
        .collect()
}

fn bm25_doc_score(
    term_counts: &HashMap<&str, u32>,
    doc_len: usize,
    query_tokens: &[String],
    df: &HashMap<&str, u64>,
    n: f64,
    avgdl: f64,
) -> f64 {
    let dl = doc_len as f64;
    if dl == 0.0 {
        return 0.0;
    }
    let mut score = 0.0;
    for token in query_tokens {
        let tf = term_counts.get(token.as_str()).copied().unwrap_or(0) as f64;
        if tf == 0.0 {
            continue;
        }
        let df_t = df.get(token.as_str()).copied().unwrap_or(0) as f64;
        let idf = ((n - df_t + 0.5) / (df_t + 0.5) + 1.0).ln();
        let denom = tf + K1 * (1.0 - B + B * (dl / avgdl.max(1.0)));
        score += idf * (tf * (K1 + 1.0)) / denom.max(f64::EPSILON);
    }
    score
}

/// Round a BM25 score for presentation. Shared with the cross-session
/// search tool (round-3 TODO-43).
pub(crate) fn round_score(score: f64) -> f64 {
    (score * 1000.0).round() / 1000.0
}

/// Find the substring of `text` of at most `window_chars` characters that
/// contains the densest cluster of query tokens. Returns it with `…` markers
/// when truncated. Falls back to a head-of-text excerpt when no tokens hit.
/// Shared with the cross-session search tool (round-3 TODO-43).
pub(crate) fn best_window(text: &str, query_tokens: &[String], window_chars: usize) -> String {
    // Lowercase the way the tokenizer does: an ASCII-only fold never
    // finds `Привет` given `привет`.
    let lower = text.to_lowercase();
    let mut hit_positions: Vec<usize> = Vec::new();
    for token in query_tokens {
        let mut start = 0usize;
        while let Some(pos) = lower[start..].find(token.as_str()) {
            let abs = start + pos;
            let after = abs + token.len();
            let before_ok = !lower[..abs].ends_with(char::is_alphanumeric);
            let after_ok = !lower[after..].starts_with(char::is_alphanumeric);
            if before_ok && after_ok {
                hit_positions.push(abs);
            }
            start = after;
        }
    }
    if hit_positions.is_empty() {
        return head_excerpt(text, window_chars);
    }
    hit_positions.sort_unstable();

    // Greedy: slide a window of `window_chars` bytes over the sorted hit
    // positions and keep the start whose window covers the most hits.
    let mut best_start = hit_positions[0];
    let mut best_count = 0usize;
    let mut lo = 0usize;
    for hi in 0..hit_positions.len() {
        while hit_positions[hi].saturating_sub(hit_positions[lo]) >= window_chars {
            lo += 1;
        }
        if hi - lo + 1 > best_count {
            best_count = hi - lo + 1;
            best_start = hit_positions[lo];
        }
    }
    let start = best_start.saturating_sub(window_chars / 2);
    let end = (start + window_chars).min(text.len());
    let start = align_char_boundary(text, start, false);
    let end = align_char_boundary(text, end, true);
    let prefix = if start > 0 { "…" } else { "" };
    let suffix = if end < text.len() { "…" } else { "" };
    format!("{prefix}{}{suffix}", &text[start..end])
}

fn head_excerpt(text: &str, max_chars: usize) -> String {
    if text.len() <= max_chars {
        return text.to_string();
    }
    let cut = align_char_boundary(text, max_chars, true);
    format!("{}…", &text[..cut])
}

/// Walk left or right until `idx` lands on a UTF-8 char boundary.
fn align_char_boundary(text: &str, mut idx: usize, walk_right: bool) -> usize {
    if idx >= text.len() {
        return text.len();
    }
    while idx > 0 && idx < text.len() && !text.is_char_boundary(idx) {
        if walk_right {
            idx += 1;
        } else {
            idx -= 1;
        }
    }
    idx
}

#[cfg(test)]
mod tests {
    #![allow(unsafe_code)]
    use super::*;
    use chrono::Utc;
    use codesmith_agent_runtime::cycle_manager::archive_cycle;
    use codesmith_agent_runtime::models::{ContentBlock, Message};
    use tempfile::TempDir;

    fn user_msg(text: &str) -> Message {
        Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: text.to_string(),
                cache_control: None,
            }],
        }
    }

    fn asst_msg(text: &str) -> Message {
        Message {
            role: "assistant".to_string(),
            content: vec![ContentBlock::Text {
                text: text.to_string(),
                cache_control: None,
            }],
        }
    }

    /// Guard that points `dirs::home_dir()` at a tempdir for the test's
    /// lifetime and restores the original on drop. On Unix this means
    /// `HOME`; on Windows it means `USERPROFILE`. We set both so the same
    /// guard works portably. Holds process-wide lock to serialize.
    /// `CODESMITH_HOME` is scoped too: `archive_cycle` resolves the archive
    /// root through `codesmith_home()`, which reads it before the home
    /// directory — an exported `CODESMITH_HOME` used to take the archives
    /// written here into the real state tree.
    struct HomeGuard {
        _tmp: TempDir,
        original_codesmith_home: Option<String>,
        original_home: Option<String>,
        original_userprofile: Option<String>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }
    impl HomeGuard {
        fn new() -> Self {
            let lock = codesmith_agent_runtime::test_support::lock_test_env();
            let tmp = TempDir::new().expect("tempdir");
            let original_codesmith_home = std::env::var("CODESMITH_HOME").ok();
            let original_home = std::env::var("HOME").ok();
            let original_userprofile = std::env::var("USERPROFILE").ok();
            // SAFETY: serialized by process-wide lock; only this thread mutates the
            // env vars for the duration of the guard.
            unsafe {
                std::env::set_var("CODESMITH_HOME", tmp.path().join(".codesmith"));
                std::env::set_var("HOME", tmp.path());
                std::env::set_var("USERPROFILE", tmp.path());
            }
            Self {
                _tmp: tmp,
                original_codesmith_home,
                original_home,
                original_userprofile,
                _lock: lock,
            }
        }
    }
    impl Drop for HomeGuard {
        fn drop(&mut self) {
            // SAFETY: still holding HOME_LOCK.
            unsafe {
                match self.original_codesmith_home.take() {
                    Some(v) => std::env::set_var("CODESMITH_HOME", v),
                    None => std::env::remove_var("CODESMITH_HOME"),
                }
                match self.original_home.take() {
                    Some(v) => std::env::set_var("HOME", v),
                    None => std::env::remove_var("HOME"),
                }
                match self.original_userprofile.take() {
                    Some(v) => std::env::set_var("USERPROFILE", v),
                    None => std::env::remove_var("USERPROFILE"),
                }
            }
        }
    }

    fn fresh_session_id() -> String {
        format!("test-{}", uuid::Uuid::new_v4())
    }

    fn ctx_for_session(workspace: &std::path::Path, session_id: &str) -> ToolContext {
        ToolContext::new(workspace).with_state_namespace(session_id.to_string())
    }

    #[test]
    fn tokenize_lowers_splits_drops_short() {
        // Filter is `len >= 2`, so "a" and "0" drop; "42" stays.
        let toks = tokenize("Hello, World! a 42 OAuth-2.0");
        assert_eq!(toks, vec!["hello", "world", "42", "oauth"]);
    }

    #[test]
    fn message_text_concatenates_blocks() {
        let m = Message {
            role: "user".to_string(),
            content: vec![
                ContentBlock::Text {
                    text: "first".to_string(),
                    cache_control: None,
                },
                ContentBlock::Text {
                    text: "second".to_string(),
                    cache_control: None,
                },
            ],
        };
        assert_eq!(message_text(&m), "first\nsecond");
    }

    #[test]
    fn list_archives_handles_missing_dir() {
        let _home = HomeGuard::new();
        let sid = fresh_session_id();
        let archives = list_archives(&sid).expect("list_archives");
        assert!(archives.is_empty());
    }

    #[test]
    fn list_archives_sorts_by_cycle_number() {
        let _home = HomeGuard::new();
        let sid = fresh_session_id();
        let now = Utc::now();
        archive_cycle(&sid, 3, &[user_msg("c3")], "deepseek-v4-pro", now).unwrap();
        archive_cycle(&sid, 1, &[user_msg("c1")], "deepseek-v4-pro", now).unwrap();
        archive_cycle(&sid, 2, &[user_msg("c2")], "deepseek-v4-pro", now).unwrap();
        let archives = list_archives(&sid).unwrap();
        let cycles: Vec<u32> = archives.iter().map(|(n, _)| *n).collect();
        assert_eq!(cycles, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn execute_returns_empty_when_no_archives() {
        let _home = HomeGuard::new();
        let sid = fresh_session_id();
        let workspace = TempDir::new().unwrap();
        let ctx = ctx_for_session(workspace.path(), &sid);
        let tool = RecallArchiveTool;
        let result = tool
            .execute(json!({"query": "anything"}), &ctx)
            .await
            .unwrap();
        assert!(result.content.contains("No prior cycle archives"));
    }

    #[tokio::test]
    async fn execute_finds_matching_messages() {
        let _home = HomeGuard::new();
        let sid = fresh_session_id();
        let workspace = TempDir::new().unwrap();
        let ctx = ctx_for_session(workspace.path(), &sid);
        let now = Utc::now();
        let messages = vec![
            user_msg("How does the cycle restart strategy work?"),
            asst_msg("It archives messages to JSONL when crossing the 110K threshold."),
            user_msg("What happens if briefing is too short?"),
            asst_msg("Use recall_archive to retrieve specific past content from JSONL files."),
        ];
        archive_cycle(&sid, 1, &messages, "deepseek-v4-pro", now).unwrap();

        let tool = RecallArchiveTool;
        let result = tool
            .execute(
                json!({"query": "JSONL archive briefing", "max_results": 3}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            result.content.contains("\"cycle\":1"),
            "got: {}",
            result.content
        );
        assert!(
            result.content.contains("\"hits\""),
            "got: {}",
            result.content
        );
        assert!(result.content.contains("JSONL"), "got: {}", result.content);
    }

    #[tokio::test]
    async fn execute_filters_by_cycle() {
        let _home = HomeGuard::new();
        let sid = fresh_session_id();
        let workspace = TempDir::new().unwrap();
        let ctx = ctx_for_session(workspace.path(), &sid);
        let now = Utc::now();
        archive_cycle(
            &sid,
            1,
            &[user_msg("alpha pattern")],
            "deepseek-v4-pro",
            now,
        )
        .unwrap();
        archive_cycle(
            &sid,
            2,
            &[user_msg("alpha pattern")],
            "deepseek-v4-pro",
            now,
        )
        .unwrap();

        let tool = RecallArchiveTool;
        let result = tool
            .execute(
                json!({"query": "alpha", "cycle": 2, "max_results": 5}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            result.content.contains("\"cycle\":2"),
            "got: {}",
            result.content
        );
        assert!(
            !result.content.contains("\"cycle\":1"),
            "got: {}",
            result.content
        );
    }

    #[tokio::test]
    async fn execute_caps_max_results_at_hard_max() {
        let _home = HomeGuard::new();
        let sid = fresh_session_id();
        let workspace = TempDir::new().unwrap();
        let ctx = ctx_for_session(workspace.path(), &sid);
        let now = Utc::now();
        let mut messages: Vec<Message> = Vec::new();
        for i in 0..30 {
            messages.push(user_msg(&format!("alpha message number {i}")));
        }
        archive_cycle(&sid, 1, &messages, "deepseek-v4-pro", now).unwrap();

        let tool = RecallArchiveTool;
        let result = tool
            .execute(json!({"query": "alpha", "max_results": 999}), &ctx)
            .await
            .unwrap();
        let count = result.content.matches("\"message_index\":").count();
        assert!(count <= HARD_MAX_RESULTS, "got {count} hits");
    }

    #[tokio::test]
    async fn execute_rejects_empty_query() {
        let _home = HomeGuard::new();
        let sid = fresh_session_id();
        let workspace = TempDir::new().unwrap();
        let ctx = ctx_for_session(workspace.path(), &sid);
        let tool = RecallArchiveTool;
        let err = tool
            .execute(json!({"query": "   "}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput { .. }));
    }

    #[test]
    fn best_window_centers_on_first_hit() {
        let text = "lorem ipsum dolor sit amet, the quick brown fox jumps over the lazy dog";
        let win = best_window(text, &["fox".to_string()], 30);
        assert!(win.contains("fox"), "got: {win}");
    }

    /// The tokenizer lowercases Unicode-aware; the locator used to fold
    /// A-Z only and fell back to the head excerpt for every other capital.
    #[test]
    fn best_window_finds_a_non_ascii_capital() {
        let filler = "vanilla filler ".repeat(30);
        let text = format!("{filler}Привет, мир{filler}");
        let win = best_window(&text, &["привет".to_string()], 30);
        assert!(win.contains("Привет"), "the hit is located: {win}");
        assert!(win.starts_with('…'), "not the head excerpt: {win}");
    }

    #[test]
    fn best_window_ignores_substring_hits_inside_tokens() {
        let text = "we concatenate strings here, then a cat sits";
        let win = best_window(text, &["cat".to_string()], 16);
        assert!(win.contains("cat sits"), "got: {win}");
        assert!(!win.contains("concatenate"), "got: {win}");
    }

    #[test]
    fn best_window_prefers_densest_hit_cluster() {
        let filler = "0123456789".repeat(4);
        let text = format!("alpha {filler} alpha alpha");
        let win = best_window(&text, &["alpha".to_string()], 30);
        assert!(win.contains("alpha alpha"), "got: {win}");
    }

    #[test]
    fn best_window_falls_back_to_head_when_no_hits() {
        let text = "the quick brown fox jumps";
        let win = best_window(text, &["zzz".to_string()], 10);
        assert!(win.starts_with("the quick"), "got: {win}");
    }

    #[test]
    fn align_char_boundary_handles_multibyte() {
        let text = "héllo world";
        // Index 2 is mid-byte for `é` (UTF-8 encoded as 2 bytes).
        let aligned = align_char_boundary(text, 2, true);
        assert!(text.is_char_boundary(aligned), "boundary check");
    }

    #[test]
    fn bm25_returns_relevant_docs_drops_irrelevant() {
        // BM25 length normalization can let very short matching docs outrank
        // longer ones with higher term-frequency, so we only assert the
        // weak invariant: matching docs are returned, non-matching docs are
        // filtered out.
        let docs = vec![
            ArchivedDoc {
                cycle: 1,
                message_index: 0,
                role: "user".to_string(),
                text: "cat dog cat dog cat".to_string(),
                tokens: tokenize("cat dog cat dog cat"),
            },
            ArchivedDoc {
                cycle: 1,
                message_index: 1,
                role: "user".to_string(),
                text: "fish bird".to_string(),
                tokens: tokenize("fish bird"),
            },
            ArchivedDoc {
                cycle: 1,
                message_index: 2,
                role: "user".to_string(),
                text: "cat sleeps".to_string(),
                tokens: tokenize("cat sleeps"),
            },
        ];
        let hits = score_bm25(&docs, &["cat".to_string()], 3);
        let indices: Vec<usize> = hits.iter().map(|h| h.message_index).collect();
        assert!(indices.contains(&0), "doc 0 (3x cat) should appear");
        assert!(indices.contains(&2), "doc 2 (1x cat) should appear");
        assert!(!indices.contains(&1), "zero-score doc filtered");
        assert!(hits[0].score > 0.0, "top hit has positive score");
    }
}
