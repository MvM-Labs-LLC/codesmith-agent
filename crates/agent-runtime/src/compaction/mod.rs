//! Configuration types and token-estimation helpers for conversation compaction.
//!
//! [`CompactionConfig`] and its supporting constants ([`DEFAULT_TEXT_MODEL`],
//! [`MINIMUM_AUTO_COMPACTION_TOKENS`]) are shared between the engine and the
//! CLI's compaction pipeline, so they live here in the terminal-agnostic
//! runtime. The CLI re-exports them at the historical `crate::compaction` and
//! `crate::config` paths for backwards compatibility.
//!
//! The compaction *state* submodules (`circuit_breaker`, `micro_compact`,
//! `responsive_compact`, `session_memory_compact`), the
//! [`post_compact_cleanup`] helper, the pure token-estimation helpers
//! ([`estimate_tokens`] et al.), and the heavy compaction *implementation*
//! ([`compact`] — summary building, `should_compact`, `compact_messages_safe`,
//! `plan_compaction`, `merge_system_prompts`, etc.) all live here. The CLI
//! re-exports these at the historical `crate::compaction` path for backwards
//! compatibility and keeps the compaction test module, which depends on
//! CLI-local `MockLlmClient` / `HookExecutor`.

use crate::models::{
    CONSERVATIVE_ESTIMATE_DENOMINATOR, CONSERVATIVE_ESTIMATE_NUMERATOR, ContentBlock, Message,
    SystemPrompt,
};

pub mod attachment_reinject;
pub mod circuit_breaker;
pub mod compact;
pub mod micro_compact;
pub mod partial_compact;
pub mod post_compact_cleanup;
pub mod responsive_compact;
pub mod session_memory_compact;
pub mod strategy;

// Flatten the heavy compaction engine's public surface into the `compaction`
// namespace so callers (and the CLI re-export shim) can reach
// `compact_messages_safe` / `should_compact` / `plan_compaction` / etc.
// unqualified, matching the historical `crate::compaction::<fn>` paths.
pub use compact::*;

/// Default text model used as a fallback when a caller does not supply one.
///
/// Centralised here so that both the runtime and the CLI reference the same
/// value; the CLI re-exports it from `crate::config` for backwards
/// compatibility.
pub const DEFAULT_TEXT_MODEL: &str = "deepseek-v4-pro";

/// Configuration for conversation compaction behavior.
///
/// v0.8.11 simplified this from the prior token-OR-message-count trigger
/// to a token-only trigger gated by an absolute floor. The
/// `message_threshold` field was removed: its only purpose was to fire
/// compaction on long sessions of small messages, which is exactly the
/// case where rewriting the V4 prefix cache is least valuable. Token
/// budget is the right signal; message count was a 128K-era heuristic.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionConfig {
    pub enabled: bool,
    pub token_threshold: usize,
    pub model: String,
    /// Optional model id for the compaction summary LLM call (dsh's
    /// `summarizationModel` posture): a cheaper model may write the
    /// summary while the session model drives the conversation. `None`
    /// (the default) — the session model summarizes. Set via
    /// `[compaction] summary_model`.
    pub summary_model: Option<String>,
    /// The resolved context window for `model` (override → provider
    /// capability → static table → 128K), filled by the engine at
    /// construction and refreshed when the model changes. Compaction's
    /// large-window decisions (summary input limits, cache-aligned summary)
    /// read this instead of re-deriving the window from the model name.
    /// `None` (embedders, tests) falls back to the static table.
    pub context_window: Option<u32>,
    /// The resolved per-model output ceiling
    /// (`models::max_output_tokens_for_model`), filled alongside
    /// `context_window`. Compaction strategies read it from the strategy
    /// snapshot as `output_cap` (0 when unknown): an output reserve or
    /// summary budget larger than what the model can emit back is wasted
    /// window or an unfulfillable request. `None` = unknown (embedders,
    /// tests, off-table models).
    pub output_cap: Option<u32>,
    pub cache_summary: bool,
    /// Hard floor — `should_compact` returns `false` when total session
    /// tokens fall below this number, regardless of `enabled` or
    /// `token_threshold`. Defaults to [`MINIMUM_AUTO_COMPACTION_TOKENS`]
    /// (0) so sub-500K providers can compact before provider rejection.
    /// Tests or explicit callers can set this when they need a later floor.
    pub auto_floor_tokens: usize,
    /// Which compaction *strategy* drives the auto-compaction decisions:
    /// [`strategy::BUILTIN_COMPACTION_STRATEGY`] (`"builtin"`, the
    /// default — the compiled algorithm) or the name a mod registered via
    /// `register_compaction_strategy` (config `[compaction] strategy`).
    /// The name resolves against the loaded mods at compaction time; an
    /// unregistered name is a loud error that falls back to builtin (see
    /// `strategy::resolve_configured`).
    pub strategy: String,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            // ON BY DEFAULT since v0.8.6 (#402 P0 survivability) — but the
            // engine-level `auto_compact` setting was flipped OFF in v0.8.11
            // (#665) so this default is mostly a fallback for code paths
            // that build a `CompactionConfig` without going through
            // `compaction_threshold_for_model_and_effort`. Real per-model
            // values are still derived through that helper.
            enabled: true,
            // Provider-neutral default: near the effective context window after
            // reserving summary output and a safety buffer. Real call sites
            // override this via `compaction_threshold_for_model_and_effort`,
            // which caps windows >=400K at 4/5 of the window.
            token_threshold: 967_000,
            model: DEFAULT_TEXT_MODEL.to_string(),
            summary_model: None,
            context_window: None,
            output_cap: None,
            cache_summary: true,
            auto_floor_tokens: MINIMUM_AUTO_COMPACTION_TOKENS,
            strategy: strategy::BUILTIN_COMPACTION_STRATEGY.to_string(),
        }
    }
}

/// Hard floor for automatic compaction in provider-neutral mode.
///
/// Automatic compaction now follows the model's effective context window instead
/// of a DeepSeek V4-specific cache floor. Keeping the default at zero ensures
/// 128K/200K providers can compact before they hit provider hard limits. Users
/// and tests can still set `auto_floor_tokens` when they intentionally want a
/// later trigger.
pub const MINIMUM_AUTO_COMPACTION_TOKENS: usize = 0;

// === Token-estimation helpers (moved from tui compaction/mod.rs) ===
//
// Pure functions over API message types. Kept `pub` so the CLI's compaction
// module can re-export and call them unqualified. All counting
// routes through [`crate::tokenizer`] — the CJK-aware heuristic by
// default, exact counts when a tokenizer.json was installed at startup.

pub fn estimate_tokens_for_message(message: &Message, include_thinking: bool) -> usize {
    let counter = crate::tokenizer::default_counter();
    // Reused serialization buffer: the budget check walks the full history
    // on every pass, and a fresh `to_string` per block churned one String
    // allocation per ToolUse/result block on every estimate.
    let mut buf = String::new();
    message
        .content
        .iter()
        .map(|c| match c {
            ContentBlock::Text { text, .. } => counter.count_text(text),
            // Historical reasoning blocks are UI/session metadata for DeepSeek.
            // Only current-turn tool-call reasoning is sent back to the API.
            ContentBlock::Thinking { thinking } if include_thinking => counter.count_text(thinking),
            ContentBlock::Thinking { .. } => 0,
            ContentBlock::ToolUse { input, .. } => count_json_tokens(&counter, input, &mut buf),
            ContentBlock::ToolResult {
                content,
                content_blocks,
                ..
            } => {
                // Structured result blocks occupy context just like the
                // fallback string — counting only `content` under-counted
                // tool-result-heavy history and let compaction/pivot
                // decisions trust a budget that was already overshot.
                // Image blocks cost the fixed vision estimate, not their
                // (tiny) JSON serialization.
                let mut tokens = counter.count_text(content);
                if let Some(blocks) = content_blocks {
                    for block in blocks {
                        tokens += if block.get("type").and_then(serde_json::Value::as_str)
                            == Some("image")
                        {
                            crate::models::IMAGE_BLOCK_ESTIMATED_TOKENS
                        } else {
                            count_json_tokens(&counter, block, &mut buf)
                        };
                    }
                }
                tokens
            }
            // Vision providers tile images into fixed-size patches, so the
            // token cost is roughly size-independent (see
            // `IMAGE_BLOCK_ESTIMATED_TOKENS`).
            ContentBlock::Image { .. } => crate::models::IMAGE_BLOCK_ESTIMATED_TOKENS,
            // Provider-side tool use/results consume real context window
            // (the rig adapter restores these blocks for providers that
            // support them) — count their payloads instead of 0.
            ContentBlock::ServerToolUse { input, .. } => {
                count_json_tokens(&counter, input, &mut buf)
            }
            ContentBlock::ToolSearchToolResult { content, .. }
            | ContentBlock::CodeExecutionToolResult { content, .. } => {
                count_json_tokens(&counter, content, &mut buf)
            }
        })
        .sum::<usize>()
}

/// Count a JSON block's serialized size through a reused buffer.
/// `serde_json::Value`'s `Display` emits the same compact JSON as
/// `to_string` and writing into a `String` cannot fail, so there is no
/// fallback branch — the retired `unwrap_or(100)` silently miscounted
/// exactly the payloads that failed to serialize.
fn count_json_tokens(
    counter: &crate::tokenizer::TokenCounter,
    value: &serde_json::Value,
    buf: &mut String,
) -> usize {
    use std::fmt::Write as _;
    buf.clear();
    let _ = write!(buf, "{value}");
    counter.count_text(buf)
}

pub fn estimate_tokens(messages: &[Message]) -> usize {
    // DeepSeek thinking-mode rule: any assistant message with tool_calls
    // keeps its reasoning_content forever (replayed in all subsequent
    // requests). Final text-only answers drop it.
    messages
        .iter()
        .map(|message| estimate_tokens_for_message(message, message_has_tool_use(message)))
        .sum()
}

pub fn message_has_tool_use(message: &Message) -> bool {
    message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
}

pub fn estimate_text_tokens_conservative(text: &str) -> usize {
    crate::tokenizer::default_counter().count_text(text)
}

pub fn estimate_system_tokens_conservative(system: Option<&SystemPrompt>) -> usize {
    match system {
        Some(SystemPrompt::Text(text)) => estimate_text_tokens_conservative(text),
        Some(SystemPrompt::Blocks(blocks)) => blocks
            .iter()
            .map(|block| estimate_text_tokens_conservative(&block.text))
            .sum(),
        None => 0,
    }
}

/// Conservative estimate for full request input tokens (messages + system + framing).
///
/// The message portion is scaled by the shared
/// [`CONSERVATIVE_ESTIMATE_NUMERATOR`]/[`CONSERVATIVE_ESTIMATE_DENOMINATOR`]
/// (3/2) factor; the small-window compaction trigger in
/// `compaction_threshold_for_model` divides by the same factor, so the two
/// cannot drift apart.
#[must_use]
pub fn estimate_input_tokens_conservative(
    messages: &[Message],
    system: Option<&SystemPrompt>,
) -> usize {
    let message_tokens = estimate_tokens(messages)
        .saturating_mul(CONSERVATIVE_ESTIMATE_NUMERATOR)
        .div_ceil(CONSERVATIVE_ESTIMATE_DENOMINATOR);
    let system_tokens = estimate_system_tokens_conservative(system);
    let framing_overhead = messages.len().saturating_mul(12).saturating_add(48);
    message_tokens
        .saturating_add(system_tokens)
        .saturating_add(framing_overhead)
}

/// A real provider usage reading used to anchor token estimates (P2-5):
/// real numbers beat estimates, so the absolute level is pinned to what
/// the provider actually counted and only messages added since are
/// estimated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenUsageAnchor {
    /// History length (messages) at the time the usage was recorded.
    pub messages_len: usize,
    /// The request's real `input_tokens`: a full-context reading (system,
    /// tools, history), so the anchor implicitly absorbs every constant
    /// the message-only estimator never sees.
    pub input_tokens: u64,
    /// Digest of the LAST message of the anchored prefix (0 when the
    /// prefix is empty). The rewrite guard below compares it against the
    /// current message at the same index — a history rewritten past the
    /// anchor WITHOUT shrinking (rewind-and-regrow, splices) keeps the
    /// length check blind, and the anchor would pin its absolute level to
    /// messages that no longer exist.
    pub boundary_digest: u64,
}

impl TokenUsageAnchor {
    /// Digest of `anchored_prefix`'s last message (0 for an empty prefix).
    /// Construction helper: build the anchor with
    /// `boundary_digest: TokenUsageAnchor::digest_boundary(&messages[..len])`.
    #[must_use]
    pub fn digest_boundary(anchored_prefix: &[Message]) -> u64 {
        let Some(boundary) = anchored_prefix.last() else {
            return 0;
        };
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        boundary.role.hash(&mut hasher);
        // The block-level JSON carries the content; fall back to a length
        // mix when a block fails to serialize (never in practice — the
        // wire types are all serializable).
        for block in &boundary.content {
            match serde_json::to_string(block) {
                Ok(json) => json.hash(&mut hasher),
                // Never in practice (the wire types are serializable); hash
                // a stable discriminant instead of failing to hash at all.
                Err(_) => std::mem::discriminant(block).hash(&mut hasher),
            }
        }
        hasher.finish()
    }
}

/// [`estimate_input_tokens_conservative`], anchored to a real usage reading
/// when one is available: the anchor fixes the absolute level and only the
/// messages appended since are estimated (same conservative factor and
/// framing). Falls back to the pure estimate when no anchor exists or the
/// history was rewritten at or past the anchor (compaction / rewind shrank
/// it, or its boundary message changed). At equal length the reading is the
/// whole answer: the anchored request covered exactly these messages, so
/// the incremental term is empty.
#[must_use]
pub fn estimate_input_tokens_anchored(
    messages: &[Message],
    system: Option<&SystemPrompt>,
    anchor: Option<&TokenUsageAnchor>,
) -> usize {
    let Some(anchor) = anchor else {
        return estimate_input_tokens_conservative(messages, system);
    };
    if anchor.messages_len > messages.len() {
        return estimate_input_tokens_conservative(messages, system);
    }
    // Rewrite guard: the length check above only sees shrinkage. Compare
    // the anchor's boundary digest against the message now sitting at the
    // same index — a same-length-or-longer history whose boundary differs
    // was rewritten past the anchor (rewind-and-regrow, splice), and the
    // anchor's absolute level describes messages that no longer exist.
    // Only the boundary message is hashed: a rewrite that leaves it
    // byte-identical while changing an earlier message is not caught, here
    // or in the longer-than-anchor case.
    if anchor.messages_len > 0
        && TokenUsageAnchor::digest_boundary(&messages[..anchor.messages_len])
            != anchor.boundary_digest
    {
        return estimate_input_tokens_conservative(messages, system);
    }
    let new_messages = messages.len() - anchor.messages_len;
    let incremental = estimate_tokens(&messages[anchor.messages_len..])
        .saturating_mul(CONSERVATIVE_ESTIMATE_NUMERATOR)
        .div_ceil(CONSERVATIVE_ESTIMATE_DENOMINATOR)
        .saturating_add(new_messages.saturating_mul(12));
    (anchor.input_tokens as usize).saturating_add(incremental)
}
