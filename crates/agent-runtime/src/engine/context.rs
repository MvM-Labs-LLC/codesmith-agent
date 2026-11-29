//! Context budgeting and prompt-shaping helpers for the engine.
//!
//! These functions are shared by the streaming turn loop, capacity flow, and
//! engine session maintenance code. Keeping them here prevents the top-level
//! engine module from accumulating unrelated context-policy details.

use crate::config_types::{ApiProvider, provider_capability};
use crate::error_taxonomy::ErrorCategory;
// The input budget itself (`window − reserved output − headroom`) lives in
// the agent crate next to the automatic-compaction trigger, which is bounded
// by it; this module keeps the provider-aware output reservation and the
// three entry points over it.
pub use crate::models::TURN_MAX_OUTPUT_TOKENS;
use crate::models::{
    API_MAX_OUTPUT_TOKENS, SystemPrompt, context_input_budget_from_request_output,
    context_window_for_model, max_output_tokens_for_model,
};
use crate::tools::spec::ToolResult;

fn parse_env_max_output_tokens(var: &str) -> Option<u32> {
    std::env::var(var)
        .ok()
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .filter(|&n| n > 0)
}

fn env_max_output_tokens() -> Option<u32> {
    parse_env_max_output_tokens("CODESMITH_MAX_OUTPUT_TOKENS")
        .or_else(|| parse_env_max_output_tokens("DEEPSEEK_MAX_OUTPUT_TOKENS"))
}

fn heuristic_max_output_tokens(model: &str, window_tokens: u32) -> u32 {
    if let Some(model_cap) = max_output_tokens_for_model(model) {
        return model_cap.min(API_MAX_OUTPUT_TOKENS);
    }
    if window_tokens >= 500_000 {
        API_MAX_OUTPUT_TOKENS
    } else {
        let capped = window_tokens / 2;
        capped.min(API_MAX_OUTPUT_TOKENS)
    }
}

/// Compute the effective `max_tokens` to send in the API request for a given
/// model when the provider is not known. Kept for tests and legacy callers;
/// turn construction should use [`effective_max_output_tokens_for_window`]
/// with the engine's resolved context window.
pub fn effective_max_output_tokens(model: &str) -> u32 {
    env_max_output_tokens().unwrap_or_else(|| {
        let window = context_window_for_model(model)
            .unwrap_or(crate::models::LEGACY_MODEL_CONTEXT_WINDOW_TOKENS);
        heuristic_max_output_tokens(model, window)
    })
}

/// Compute provider-aware `max_tokens` for normal agent turns.
///
/// Priority:
/// 1. `CODESMITH_MAX_OUTPUT_TOKENS` (or legacy `DEEPSEEK_MAX_OUTPUT_TOKENS`),
/// 2. provider capability matrix,
/// 3. model table / context-window heuristic.
///
/// Host/test compatibility: it cannot see the engine's `context_window`
/// override. Engine paths must use
/// [`effective_max_output_tokens_for_window`] with the resolved window.
pub fn effective_max_output_tokens_for_provider(provider: ApiProvider, model: &str) -> u32 {
    let window = crate::config_types::effective_context_window(provider, model, None);
    effective_max_output_tokens_for_window(provider, model, window)
}

/// Provider-aware `max_tokens` against an already-resolved context window.
/// The engine passes its effective window so the output heuristic and the
/// input budget derive from the same denominator.
pub fn effective_max_output_tokens_for_window(
    provider: ApiProvider,
    model: &str,
    window_tokens: u32,
) -> u32 {
    if let Some(override_tokens) = env_max_output_tokens() {
        return override_tokens;
    }
    let capability = provider_capability(provider, model);
    if capability.max_output > 0 {
        return capability.max_output.min(API_MAX_OUTPUT_TOKENS);
    }
    heuristic_max_output_tokens(model, window_tokens)
}
/// Keep this many most recent messages when emergency trimming is required.
pub const MIN_RECENT_MESSAGES_TO_KEEP: usize = 4;
/// Allow a few emergency recovery attempts before failing the turn.
pub const MAX_CONTEXT_RECOVERY_ATTEMPTS: u8 = 2;
/// Hard cap for any tool output inserted into model context.
const TOOL_RESULT_CONTEXT_HARD_LIMIT_CHARS: usize = 12_000;
/// Soft cap for known noisy tools inserted into model context.
const TOOL_RESULT_CONTEXT_SOFT_LIMIT_CHARS: usize = 2_000;
/// Snippet length kept when compacting tool output for model context.
const TOOL_RESULT_CONTEXT_SNIPPET_CHARS: usize = 900;
/// Hard cap for tool output inserted into a large-context model.
const LARGE_CONTEXT_TOOL_RESULT_HARD_LIMIT_CHARS: usize = 180_000;
/// Soft cap for known noisy tools inserted into a large-context model.
const LARGE_CONTEXT_TOOL_RESULT_SOFT_LIMIT_CHARS: usize = 60_000;
/// Snippet length kept when compacting large-context tool output.
const LARGE_CONTEXT_TOOL_RESULT_SNIPPET_CHARS: usize = 40_000;
/// Context window size at which tool output limits can be relaxed.
const LARGE_CONTEXT_WINDOW_TOKENS: u32 = 500_000;
/// Max chars to keep from metadata-provided output summaries.
const TOOL_RESULT_METADATA_SUMMARY_CHARS: usize = 320;

pub const COMPACTION_SUMMARY_MARKER: &str = "Conversation Summary (Auto-Generated)";

#[derive(Debug, Clone, Copy)]
struct ToolResultContextLimits {
    hard_limit_chars: usize,
    noisy_soft_limit_chars: usize,
    snippet_chars: usize,
}

/// Truncate `text` to `limit` chars (appending `...` when truncated).
/// Delegates to the single implementation in
/// [`crate::tools::task_types::summarize_text`], so control characters
/// other than newline/tab are now stripped here too, matching task
/// summaries (the two copies had drifted apart).
pub fn summarize_text(text: &str, limit: usize) -> String {
    crate::tools::task_types::summarize_text(text, limit)
}

fn summarize_text_head_tail(text: &str, limit: usize) -> String {
    let total = text.chars().count();
    if total <= limit {
        return text.to_string();
    }
    if limit <= 20 {
        return summarize_text(text, limit);
    }

    let marker = "\n\n[... output truncated for context ...]\n\n";
    let marker_len = marker.chars().count();
    if limit <= marker_len + 20 {
        return summarize_text(text, limit);
    }

    let remaining = limit - marker_len;
    let head_len = remaining.saturating_mul(2) / 3;
    let tail_len = remaining.saturating_sub(head_len);
    let head: String = text.chars().take(head_len).collect();
    let tail_vec: Vec<char> = text.chars().rev().take(tail_len).collect();
    let tail: String = tail_vec.into_iter().rev().collect();
    format!("{head}{marker}{tail}")
}

fn tool_result_is_noisy(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "exec_shell"
            | "exec_shell_wait"
            | "exec_shell_interact"
            | "multi_tool_use.parallel"
            | "web_search"
    )
}

fn tool_result_metadata_summary(metadata: Option<&serde_json::Value>) -> Option<String> {
    let obj = metadata?.as_object()?;
    for key in ["summary", "stdout_summary", "stderr_summary", "message"] {
        if let Some(text) = obj.get(key).and_then(serde_json::Value::as_str) {
            // Metadata is attacker-influenceable input (command output
            // echoed into `stdout_summary`): it must go through the same
            // hidden-character scrub (HackerOne #3086545) as
            // `output.content` — `summarize_text` only strips control
            // characters, not zero-width/format characters.
            let sanitized =
                codesmith_sandbox::sanitization::partially_sanitize_unicode(text.trim());
            if !sanitized.is_empty() {
                return Some(summarize_text(
                    &sanitized,
                    TOOL_RESULT_METADATA_SUMMARY_CHARS,
                ));
            }
        }
    }
    None
}

fn summarize_subagent_status(status: &serde_json::Value) -> String {
    if let Some(raw) = status.as_str() {
        return raw.to_string();
    }
    if let Some(obj) = status.as_object()
        && let Some((kind, value)) = obj.iter().next()
    {
        if let Some(reason) = value.as_str().filter(|s| !s.trim().is_empty()) {
            return format!("{kind}({})", summarize_text(reason.trim(), 120));
        }
        return kind.to_string();
    }
    status.to_string()
}

fn summarize_subagent_snapshot(snapshot: &serde_json::Value, index: usize) -> String {
    if let Some(inner) = snapshot.get("snapshot") {
        return summarize_subagent_snapshot(inner, index);
    }

    let Some(obj) = snapshot.as_object() else {
        return format!(
            "- item {index}: {}",
            summarize_text(&snapshot.to_string(), 240)
        );
    };

    let agent_id = obj
        .get("agent_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    let agent_type = obj
        .get("agent_type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("agent");
    let status = obj
        .get("status")
        .map(summarize_subagent_status)
        .unwrap_or_else(|| "unknown".to_string());
    let objective = obj
        .get("assignment")
        .and_then(|assignment| assignment.get("objective"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| summarize_text(s, 220));
    let result = obj
        .get("result")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| summarize_text(s, 1_600));
    let steps = obj.get("steps_taken").and_then(serde_json::Value::as_u64);
    let duration_ms = obj.get("duration_ms").and_then(serde_json::Value::as_u64);

    let mut lines = vec![format!("- {agent_id} ({agent_type}) status={status}")];
    if let Some(objective) = objective {
        lines.push(format!("  objective: {objective}"));
    }
    match result {
        Some(result) => lines.push(format!("  result: {result}")),
        None => lines.push("  result: not available yet".to_string()),
    }
    if steps.is_some() || duration_ms.is_some() {
        let steps = steps
            .map(|n| n.to_string())
            .unwrap_or_else(|| "?".to_string());
        let duration_ms = duration_ms
            .map(|n| n.to_string())
            .unwrap_or_else(|| "?".to_string());
        lines.push(format!("  stats: steps={steps}, duration_ms={duration_ms}"));
    }
    lines.join("\n")
}

fn compact_subagent_tool_result_for_context(
    tool_name: &str,
    raw: &str,
    canonical: Option<&serde_json::Value>,
) -> Option<String> {
    if !matches!(
        tool_name,
        "agent_open"
            | "agent_eval"
            | "agent_close"
            | "agent_result"
            | "agent_wait"
            | "tool_agent"
            | "wait"
    ) {
        return None;
    }

    // Program caller: prefer the canonical structured value; fall back to
    // parsing the sanitized rendering for results produced before the
    // canonical channel existed.
    let parsed: serde_json::Value = match canonical {
        Some(value) => value.clone(),
        None => serde_json::from_str(raw).ok()?,
    };
    let snapshots: Vec<&serde_json::Value> = match &parsed {
        serde_json::Value::Array(items) => items.iter().collect(),
        serde_json::Value::Object(_) => vec![&parsed],
        _ => return None,
    };

    let mut out = String::from("[sub-agent result summarized for parent context]\n");
    out.push_str(
        "Child results are self-reports; verify side effects with tools like read_file or list_dir before claiming success.\n",
    );
    out.push_str("Use `agent_eval` for a fresh projection or `handle_read` on `transcript_handle` for bounded transcript slices.\n");
    for (idx, snapshot) in snapshots.iter().enumerate() {
        if idx >= 8 {
            out.push_str(&format!(
                "- ... {} more sub-agent result(s) omitted from context summary\n",
                snapshots.len().saturating_sub(idx)
            ));
            break;
        }
        out.push_str(&summarize_subagent_snapshot(snapshot, idx + 1));
        out.push('\n');
    }
    // The canonical path skips the rendering-side Unicode sanitization, so
    // re-sanitize here; for the fallback path this is an identity pass.
    Some(codesmith_sandbox::sanitization::partially_sanitize_unicode(
        out.trim_end(),
    ))
}

fn tool_result_context_limits_for_model(model: &str) -> ToolResultContextLimits {
    let is_large_context =
        context_window_for_model(model).is_some_and(|window| window >= LARGE_CONTEXT_WINDOW_TOKENS);

    if is_large_context {
        ToolResultContextLimits {
            hard_limit_chars: LARGE_CONTEXT_TOOL_RESULT_HARD_LIMIT_CHARS,
            noisy_soft_limit_chars: LARGE_CONTEXT_TOOL_RESULT_SOFT_LIMIT_CHARS,
            snippet_chars: LARGE_CONTEXT_TOOL_RESULT_SNIPPET_CHARS,
        }
    } else {
        ToolResultContextLimits {
            hard_limit_chars: TOOL_RESULT_CONTEXT_HARD_LIMIT_CHARS,
            noisy_soft_limit_chars: TOOL_RESULT_CONTEXT_SOFT_LIMIT_CHARS,
            snippet_chars: TOOL_RESULT_CONTEXT_SNIPPET_CHARS,
        }
    }
}

pub fn compact_tool_result_for_context(
    model: &str,
    tool_name: &str,
    output: &ToolResult,
) -> String {
    // Sanitize the tool output against Unicode hidden-character attacks
    // (HackerOne #3086545) before it enters the model context / transcript.
    let raw = codesmith_sandbox::sanitization::partially_sanitize_unicode(output.content.trim());
    if raw.is_empty() {
        return String::new();
    }

    if let Some(summary) =
        compact_subagent_tool_result_for_context(tool_name, &raw, output.canonical.as_deref())
    {
        return summary;
    }

    let limits = tool_result_context_limits_for_model(model);
    let raw_chars = raw.chars().count();
    let should_compact = raw_chars > limits.hard_limit_chars
        || (tool_result_is_noisy(tool_name) && raw_chars > limits.noisy_soft_limit_chars);
    if !should_compact {
        return raw;
    }

    let snippet = summarize_text_head_tail(&raw, limits.snippet_chars);
    let omitted = raw_chars.saturating_sub(snippet.chars().count());
    let summary = tool_result_metadata_summary(output.metadata.as_ref());

    if let Some(summary) = summary {
        format!(
            "[{tool_name} output compacted to protect context]\nSummary: {summary}\nSnippet: {snippet}\n(Original: {raw_chars} chars, omitted: {omitted} chars.)"
        )
    } else {
        format!(
            "[{tool_name} output compacted to protect context]\nSnippet: {snippet}\n(Original: {raw_chars} chars, omitted: {omitted} chars.)"
        )
    }
}

pub fn extract_compaction_summary_prompt(prompt: Option<SystemPrompt>) -> Option<SystemPrompt> {
    match prompt {
        Some(SystemPrompt::Blocks(blocks)) => {
            let summary_blocks: Vec<_> = blocks
                .into_iter()
                .filter(|block| block.text.contains(COMPACTION_SUMMARY_MARKER))
                .collect();
            if summary_blocks.is_empty() {
                None
            } else {
                Some(SystemPrompt::Blocks(summary_blocks))
            }
        }
        Some(SystemPrompt::Text(text)) => {
            if text.contains(COMPACTION_SUMMARY_MARKER) {
                Some(SystemPrompt::Text(text))
            } else {
                None
            }
        }
        None => None,
    }
}

pub use crate::compaction::estimate_input_tokens_anchored;
/// Conservative input-token estimate (messages + system + framing) shared
/// with the compaction pipeline.
///
/// Re-exported from [`crate::compaction`] so every engine budget check
/// (capacity preflight, emergency recovery, capacity observation) counts
/// through the process-wide [`crate::tokenizer::TokenCounter`]. The historical
/// local copy hardcoded chars/3 for the system prompt and drifted from the
/// tokenizer-backed message estimate; numbers are identical under the default
/// Heuristic counter, and installing a tokenizer.json via
/// `[context].tokenizer_path` sharpens both parts equally.
pub use crate::compaction::estimate_input_tokens_conservative;

/// Static-table-only input budget. Host/test compatibility: it cannot see the
/// engine's `context_window` override and returns `None` for unknown models.
/// Engine paths must use [`context_input_budget_for_window`].
pub fn context_input_budget(model: &str) -> Option<usize> {
    let window_tokens = context_window_for_model(model)?;
    context_input_budget_from_request_output(window_tokens, effective_max_output_tokens(model))
}

/// Provider-aware input budget without an explicit override. Host/test
/// compatibility: engine paths must pass their resolved window to
/// [`context_input_budget_for_window`].
pub fn context_input_budget_for_provider(provider: ApiProvider, model: &str) -> Option<usize> {
    let window = crate::config_types::effective_context_window(provider, model, None);
    context_input_budget_for_window(window, provider, model)
}

/// Input-side token budget against an already-resolved context window. The
/// engine passes its one effective window (config override → provider
/// capability → static table → 128K) so preflight, emergency recovery and
/// capacity trimming all trip at the same threshold. The reservation rules
/// (the full 262K turn output from 500K windows, the headroom) are
/// [`context_input_budget_from_request_output`]'s, shared with the
/// automatic-compaction trigger.
pub fn context_input_budget_for_window(
    window_tokens: u32,
    provider: ApiProvider,
    model: &str,
) -> Option<usize> {
    context_input_budget_from_request_output(
        window_tokens,
        effective_max_output_tokens_for_window(provider, model, window_tokens),
    )
}

pub fn is_context_length_error_message(message: &str) -> bool {
    crate::error_taxonomy::classify_error_message(message) == ErrorCategory::InvalidInput
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::SystemBlock;

    #[test]
    fn summarize_text_short_text_unchanged() {
        assert_eq!(summarize_text("hello", 100), "hello");
        assert_eq!(summarize_text("", 100), "");
    }

    #[test]
    fn summarize_text_long_text_truncated() {
        let long = "x".repeat(200);
        let result = summarize_text(&long, 50);
        assert_eq!(result.chars().count(), 50); // 47 chars + "..."
        assert!(result.ends_with("..."));
    }

    #[test]
    fn context_input_budget_returns_some_for_known_models() {
        // deepseek-chat is known, has 128K context window
        let budget = context_input_budget("deepseek-chat");
        assert!(budget.is_some());
        assert!(budget.unwrap() > 0);
    }

    #[test]
    fn context_input_budget_returns_none_for_unknown_model() {
        let budget = context_input_budget("totally-unknown-model-xyz");
        assert!(budget.is_none());
    }

    #[test]
    fn is_context_length_error_message_matches_known_patterns() {
        assert!(is_context_length_error_message(
            "This model's maximum context length is 128000 tokens"
        ));
        assert!(is_context_length_error_message("context_length_exceeded"));
    }

    #[test]
    fn is_context_length_error_message_rejects_normal_errors() {
        assert!(!is_context_length_error_message("Connection timed out"));
        assert!(!is_context_length_error_message("Internal server error"));
    }

    #[test]
    fn input_estimator_is_the_tokenizer_backed_compaction_estimator() {
        // Engine budget checks (preflight, emergency recovery, capacity
        // observation) must share the compaction pipeline's estimator — the
        // token-counter-backed one — never a local chars/3 copy.
        let messages = vec![crate::models::Message {
            role: "user".to_string(),
            content: vec![crate::models::ContentBlock::Text {
                text: "hello world".to_string(),
                cache_control: None,
            }],
        }];
        let system = Some(SystemPrompt::Text("system prompt".to_string()));
        assert_eq!(
            estimate_input_tokens_conservative(&messages, system.as_ref()),
            crate::compaction::estimate_input_tokens_conservative(&messages, system.as_ref()),
        );
        // Heuristic-counter regression: CJK-aware heuristic (ASCII counts
        // chars.div_ceil(4)) + 3/2 scale + framing for one message
        // ("hello world" = 11 chars → 3 tokens → 5 after scale; system 13
        // chars → 4 tokens; framing 12 + 48).
        assert_eq!(
            estimate_input_tokens_conservative(&messages, system.as_ref()),
            5 + 4 + 12 + 48
        );
    }

    #[test]
    fn extract_compaction_summary_prompt_finds_marker_in_blocks() {
        let blocks = vec![
            SystemBlock {
                block_type: "text".to_string(),
                text: "Normal prompt text".to_string(),
                cache_control: None,
            },
            SystemBlock {
                block_type: "text".to_string(),
                text: format!("{}\nSummary content", COMPACTION_SUMMARY_MARKER),
                cache_control: None,
            },
        ];
        let prompt = Some(SystemPrompt::Blocks(blocks));
        let extracted = extract_compaction_summary_prompt(prompt);
        assert!(extracted.is_some());
        if let Some(SystemPrompt::Blocks(blocks)) = extracted {
            assert!(blocks[0].text.contains(COMPACTION_SUMMARY_MARKER));
        }
    }

    #[test]
    fn extract_compaction_summary_prompt_returns_none_when_no_marker() {
        let blocks = vec![SystemBlock {
            block_type: "text".to_string(),
            text: "Normal prompt text".to_string(),
            cache_control: None,
        }];
        let prompt = Some(SystemPrompt::Blocks(blocks));
        assert!(extract_compaction_summary_prompt(prompt).is_none());
    }

    #[test]
    fn extract_compaction_summary_prompt_returns_none_for_none_prompt() {
        assert!(extract_compaction_summary_prompt(None).is_none());
    }

    #[test]
    fn compact_tool_result_strips_unicode_hidden_chars() {
        // U+200B zero-width space + U+E0001 Tag char (#3086545 vector) must be
        // stripped before the result enters the transcript.
        let output = ToolResult::success("hello\u{200B}world\u{E0001}!");
        let result = compact_tool_result_for_context("deepseek-chat", "read_file", &output);
        assert_eq!(result, "helloworld!");
    }

    #[test]
    fn compact_tool_result_preserves_clean_output() {
        let output = ToolResult::success("plain output\nline two");
        let result = compact_tool_result_for_context("deepseek-chat", "read_file", &output);
        assert_eq!(result, "plain output\nline two");
    }

    #[test]
    fn compact_tool_result_still_compacts_large_output_after_sanitization() {
        // Sanitization runs first (strips the leading zero-width char), then the
        // head/tail compaction path still applies for large outputs.
        let body = "x".repeat(1_000_000);
        let output = ToolResult::success(format!("\u{200B}{body}"));
        let result = compact_tool_result_for_context("deepseek-chat", "read_file", &output);
        assert!(
            result.contains("output compacted to protect context"),
            "expected compaction marker, got leading: {}",
            result.chars().take(80).collect::<String>()
        );
        assert!(result.chars().count() < body.chars().count());
        assert!(!result.contains('\u{200B}'));
    }

    /// The sub-agent summary prefers the canonical structured value over the
    /// rendering, and the canonical path is re-sanitized — a hidden-character
    /// payload in the machine value must not reach the model context even
    /// though it never passed through the rendering-side sanitizer.
    #[test]
    fn compact_subagent_summary_prefers_canonical_and_sanitizes_it() {
        let snapshot = serde_json::json!({
            "agent_id": "agent_deadbeef",
            "agent_type": "general",
            "status": "Completed",
            "assignment": {"objective": "do\u{200B}work"},
            "result": "finished",
            "steps_taken": 3,
        });
        let mut output = ToolResult::success("rendering that disagrees");
        output.canonical = Some(std::sync::Arc::new(snapshot));
        let summary = compact_tool_result_for_context("deepseek-chat", "agent_open", &output);
        assert!(summary.contains("agent_deadbeef"));
        assert!(summary.contains("status=Completed"));
        assert!(summary.contains("result: finished"));
        assert!(
            !summary.contains('\u{200B}'),
            "canonical path must be sanitized"
        );
        // Canonical wins over the rendering.
        assert!(!summary.contains("rendering that disagrees"));

        // Legacy shape (no canonical): the sanitized rendering is parsed.
        let legacy = ToolResult::success(
            serde_json::to_string_pretty(&serde_json::json!({
                "agent_id": "agent_old", "status": "Running",
            }))
            .expect("pretty"),
        );
        let summary = compact_tool_result_for_context("deepseek-chat", "agent_open", &legacy);
        assert!(summary.contains("agent_old"));
    }
}
