//! API request/response models for `DeepSeek` and OpenAI-compatible endpoints.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Context window used only for legacy model IDs that do not name a
/// newer V4 alias and do not carry an explicit `*k` suffix.
pub const LEGACY_MODEL_CONTEXT_WINDOW_TOKENS: u32 = 128_000;
pub const DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS: u32 = 1_000_000;
/// Last-resort compaction trigger when [`context_window_for_model`] returns
/// `None` (an unrecognised model id). Keep this provider-neutral and sized for
/// common 128K deployments rather than DeepSeek V4 cache economics.
pub const DEFAULT_COMPACTION_TOKEN_THRESHOLD: usize = 95_000;
const AUTO_COMPACT_SUMMARY_RESERVE_TOKENS: u32 = 20_000;
const AUTO_COMPACT_BUFFER_TOKENS: u32 = 13_000;
/// Context windows below this size run with a tightened automatic-compaction
/// trigger. On small windows the distance between the trigger and the
/// provider's hard context limit is only a few tens of thousands of tokens,
/// which estimator drift or one large tool result can jump in a single turn —
/// without the tightening, sessions fall into emergency recovery or the
/// provider's prompt-too-long rejection before clean auto-compaction fires.
pub const SMALL_CONTEXT_WINDOW_TOKENS: u32 = 200_000;
/// Conservative input estimators scale raw token-counter sums by
/// numerator/denominator (3/2) to absorb undercounting. The compaction
/// trigger is divided by the same factor against the preflight input budget
/// (see [`compaction_threshold_for_window`]) so it fires while the
/// conservative estimate still fits that budget. Agent-runtime's estimators
/// share these constants so the two directions cannot drift apart.
pub const CONSERVATIVE_ESTIMATE_NUMERATOR: usize = 3;
pub const CONSERVATIVE_ESTIMATE_DENOMINATOR: usize = 2;

// === Core Message Types ===

/// Request payload for sending a message to the API.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct MessageRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<SystemPrompt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Tool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<serde_json::Value>,
    /// DeepSeek reasoning-effort tier: "off" | "low" | "medium" | "high" | "max".
    /// Translated by the client into DeepSeek's `reasoning_effort` + `thinking` fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
}

/// System prompt representation (plain text or structured blocks).
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(untagged)]
pub enum SystemPrompt {
    Text(String),
    Blocks(Vec<SystemBlock>),
}

/// A structured system prompt block.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct SystemBlock {
    #[serde(rename = "type")]
    pub block_type: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

/// A chat message with role and content blocks.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct Message {
    pub role: String,
    pub content: Vec<ContentBlock>,
}

/// Payload of an [`ContentBlock::Image`] block.
///
/// `File` is the primary shape on the CodeSmith side: clipboard pastes are
/// already materialized under `~/.codesmith/clipboard-images/`, and keeping
/// sessions path-based keeps persisted session JSON small. `Base64` exists so
/// embedders that only have in-memory bytes can still attach an image. The
/// rig adapter resolves both into the OpenAI-compatible `image_url` data URI
/// at request time.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(tag = "type")]
pub enum ImageSource {
    #[serde(rename = "base64")]
    Base64 { media_type: String, data: String },
    #[serde(rename = "file")]
    File {
        path: PathBuf,
        #[serde(skip_serializing_if = "Option::is_none")]
        media_type: Option<String>,
    },
}

impl ImageSource {
    /// One-line description used when compaction / inspection layers flatten
    /// an image block to text (summarizer input, RLM session digests, purge
    /// listings). Never reads file contents.
    #[must_use]
    pub fn summary(&self) -> String {
        match self {
            ImageSource::Base64 { media_type, .. } => format!("image ({media_type})"),
            ImageSource::File { path, .. } => format!("image at {}", path.display()),
        }
    }
}

/// Rough token cost of one inline image content block for context
/// estimators. Vision providers tile images into fixed-size patches, so the
/// cost is roughly size-independent; ~1.2K tokens covers a typical screenshot
/// without reading pixel data.
pub const IMAGE_BLOCK_ESTIMATED_TOKENS: usize = 1_200;

/// File extensions the provider layer can serialize into the wire
/// `image_url` form. Anything else (tif, ppm, video containers, …) has no
/// wire representation and is dropped at request-build time, so user-facing
/// intake (`/attach`, `@path`) must reject those up front — a pinned test in
/// the providers adapter keeps this list and the encoder in lockstep.
pub const WIRE_IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp"];

/// A single content block inside a message.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(tag = "type")]
pub enum ContentBlock {
    #[serde(rename = "text")]
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    /// Inline image attached to a user message (product-polish §1). Only the
    /// user role carries this variant; assistant image output is not produced
    /// by the providers CodeSmith targets.
    #[serde(rename = "image")]
    Image { source: ImageSource },
    #[serde(rename = "thinking")]
    Thinking { thinking: String },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        caller: Option<ToolCaller>,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        content_blocks: Option<Vec<serde_json::Value>>,
    },
    #[serde(rename = "server_tool_use")]
    ServerToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    #[serde(rename = "tool_search_tool_result")]
    ToolSearchToolResult {
        tool_use_id: String,
        content: serde_json::Value,
    },
    #[serde(rename = "code_execution_tool_result")]
    CodeExecutionToolResult {
        tool_use_id: String,
        content: serde_json::Value,
    },
}

/// Cache control metadata for tool definitions and blocks.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct CacheControl {
    #[serde(rename = "type")]
    pub cache_type: String,
}

/// Metadata describing who invoked a tool call.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct ToolCaller {
    #[serde(rename = "type")]
    pub caller_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_id: Option<String>,
}

/// Tool definition exposed to the model.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct Tool {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub tool_type: Option<String>,
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_callers: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defer_loading: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_examples: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

/// Container metadata for code-execution style server tools.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ContainerInfo {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

/// Server-side tool usage counters.
#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq, Eq)]
pub struct ServerToolUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_execution_requests: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_search_requests: Option<u32>,
}

/// Response payload for a message request.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MessageResponse {
    pub id: String,
    pub r#type: String,
    pub role: String,
    pub content: Vec<ContentBlock>,
    pub model: String,
    pub stop_reason: Option<String>,
    pub stop_sequence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<ContainerInfo>,
    pub usage: Usage,
}

/// Token usage metadata for a response.
#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u32,
    pub output_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_hit_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_miss_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u32>,
    /// Approximate input tokens spent re-sending prior `reasoning_content`
    /// across user-message boundaries in DeepSeek V4 thinking-mode tool-calling
    /// turns (V4 §5.1.1 "Interleaved Thinking"). Estimated client-side at
    /// ~4 chars/token from the outgoing request body, before the model sees it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_replay_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_tool_use: Option<ServerToolUsage>,
}

/// Map known models to their approximate context window sizes.
///
/// Lookup order:
/// 1. An explicit `_Nk` suffix in the model name, for **any** vendor. This
///    lets self-hosted deployments advertise their window through the served
///    model name (e.g. a vLLM `--served-model-name qwen3-32b-256k`), which is
///    the only signal we have for non-DeepSeek/Claude models. The 1000-token
///    approximation is fine for compaction-threshold math.
/// 2. DeepSeek vendor heuristics (V4 family -> 1M, legacy -> 128K).
/// 3. Claude -> 200K.
#[must_use]
pub fn context_window_for_model(model: &str) -> Option<u32> {
    let lower = model.to_lowercase();
    if let Some(explicit_window) = explicit_context_window_hint(&lower) {
        return Some(explicit_window);
    }
    if lower.contains("deepseek") {
        if lower.contains("v4") {
            return Some(DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS);
        }
        return Some(LEGACY_MODEL_CONTEXT_WINDOW_TOKENS);
    }
    if let Some(window) = known_context_window_for_model(&lower) {
        return Some(window);
    }
    if lower.contains("claude") {
        return Some(200_000);
    }
    None
}

fn known_context_window_for_model(model_lower: &str) -> Option<u32> {
    match model_lower {
        "arcee-ai/trinity-large-thinking" => Some(262_144),
        "google/gemma-4-31b-it"
        | "google/gemma-4-31b-it:free"
        | "google/gemma-4-26b-a4b-it"
        | "google/gemma-4-26b-a4b-it:free"
        | "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning:free"
        | "qwen/qwen3.6-35b-a3b"
        | "qwen/qwen3.6-27b"
        | "tencent/hy3-preview"
        | "moonshotai/kimi-k2.6"
        | "moonshotai/kimi-k2.6:free" => Some(262_144),
        "z-ai/glm-5.1" | "z-ai/glm-5.3" | "z-ai/glm-5.3:free" | "glm-5.3" | "glm-5.3:free"
        | "z-ai/glm-5v-turbo" => Some(202_752),
        "qwen/qwen3.7-max" | "xiaomi/mimo-v2.5-pro" | "xiaomi/mimo-v2.5" | "qwen/qwen3.6-plus" => {
            Some(1_000_000)
        }
        _ => None,
    }
}

#[must_use]
pub fn max_output_tokens_for_model(model: &str) -> Option<u32> {
    let lower = model.to_lowercase();
    if lower.contains("deepseek") && lower.contains("v4") {
        return Some(384_000);
    }
    match lower.as_str() {
        "arcee-ai/trinity-large-thinking" | "moonshotai/kimi-k2.6" => Some(262_144),
        "qwen/qwen3.6-35b-a3b" | "qwen/qwen3.6-27b" => Some(262_140),
        "xiaomi/mimo-v2.5-pro" | "xiaomi/mimo-v2.5" => Some(131_072),
        "qwen/qwen3.7-max" | "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning:free" => Some(65_536),
        "google/gemma-4-31b-it" => Some(16_384),
        "google/gemma-4-31b-it:free" | "google/gemma-4-26b-a4b-it:free" => Some(32_768),
        _ => None,
    }
}

#[must_use]
pub fn model_supports_reasoning(model: &str) -> bool {
    let lower = model.to_lowercase();
    if lower.contains("deepseek") && lower.contains("v4") {
        return true;
    }
    matches!(
        lower.as_str(),
        "arcee-ai/trinity-large-thinking"
            | "google/gemma-4-31b-it"
            | "google/gemma-4-31b-it:free"
            | "google/gemma-4-26b-a4b-it"
            | "google/gemma-4-26b-a4b-it:free"
            | "moonshotai/kimi-k2.6"
            | "moonshotai/kimi-k2.6:free"
            | "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning:free"
            | "qwen/qwen3.7-max"
            | "qwen/qwen3.6-35b-a3b"
            | "qwen/qwen3.6-27b"
            | "tencent/hy3-preview"
            | "xiaomi/mimo-v2.5-pro"
            | "xiaomi/mimo-v2.5"
            | "z-ai/glm-5.1"
    )
}

/// Parse an explicit `_Nk` context-window hint from a model name (vendor
/// agnostic). Returns the window in tokens for `N` in `8..=1024`.
fn explicit_context_window_hint(model_lower: &str) -> Option<u32> {
    let bytes = model_lower.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i >= bytes.len() || bytes[i] != b'k' {
                continue;
            }

            let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
            let after_ok = i + 1 >= bytes.len() || !bytes[i + 1].is_ascii_alphanumeric();
            if !before_ok || !after_ok {
                continue;
            }

            if let Ok(kilo_tokens) = model_lower[start..i].parse::<u32>()
                && (8..=1024).contains(&kilo_tokens)
            {
                return Some(kilo_tokens.saturating_mul(1000));
            }
        } else {
            i += 1;
        }
    }
    None
}

/// Effective input window used by automatic compaction.
///
/// Automatic compaction needs room for the summary response itself. Claude Code
/// reserves at most 20K output tokens for that summary; using the same policy
/// here keeps the trigger provider-neutral instead of tuning around one large
/// DeepSeek V4 window.
#[must_use]
pub fn auto_compact_effective_window_for_model(model: &str) -> Option<u32> {
    let window = context_window_for_model(model)?;
    Some(auto_compact_effective_window(window, model))
}

fn auto_compact_effective_window(window: u32, model: &str) -> u32 {
    let reserve = max_output_tokens_for_model(model)
        .unwrap_or(AUTO_COMPACT_SUMMARY_RESERVE_TOKENS)
        .min(AUTO_COMPACT_SUMMARY_RESERVE_TOKENS);
    window.saturating_sub(reserve)
}

// === Context input budget ===
//
// The one input-side budget of a turn. It lived in agent-runtime's
// `engine/context.rs` and moved here when the automatic-compaction trigger
// needed it as well (the trigger is derived in this crate, the
// provider-aware output reservation one crate downstream), so the trigger
// and the capacity preflight call one function instead of each keeping a
// copy of the reservations. `engine/context.rs` keeps the provider branch
// and re-exports [`TURN_MAX_OUTPUT_TOKENS`].

/// Max output tokens requested for normal agent turns. Generous on purpose:
/// V4 thinking models can produce tens of thousands of reasoning tokens on
/// hard prompts before the visible reply, and DeepSeek V4 ships with a 1M
/// context window. v0.7.5 keeps this cap fixed instead of silently lowering
/// `max_tokens` near pressure; hard-cycle/preflight checks reserve this budget
/// plus safety headroom before sending the next request.
pub const TURN_MAX_OUTPUT_TOKENS: u32 = 262_144;

/// Safe max output tokens sent in the API request. This must be low enough to
/// work with providers that have smaller context limits than the model's native
/// window (e.g., self-hosted vLLM/SGLang with `--max-model-len 131072`).
/// Large-output providers can opt into higher caps through provider capability
/// metadata or explicit user overrides.
pub const API_MAX_OUTPUT_TOKENS: u32 = 65_536;

/// Output reserved for a model whose ceiling neither the model table nor a
/// provider declares. Agent-runtime's provider matrix starts from the same
/// 4K (`config_types::provider_capability`).
pub const DEFAULT_MODEL_MAX_OUTPUT_TOKENS: u32 = 4_096;

/// Context windows at or above this size reserve the full
/// [`TURN_MAX_OUTPUT_TOKENS`] (262K) when computing the internal input budget,
/// leaving room for V4-class interleaved thinking. Below it, the reservation
/// falls back to what the request actually asks for, so a smaller
/// self-hosted window does not underflow to a negative budget.
const INTERNAL_BUDGET_LARGE_WINDOW_THRESHOLD: u32 = 500_000;

/// Reserve additional headroom to avoid hitting provider hard limits.
const CONTEXT_HEADROOM_TOKENS: usize = 1024;

/// Extra preflight headroom for sub-[`SMALL_CONTEXT_WINDOW_TOKENS`]
/// windows: 1% of the window. Small-window providers hard-reject on context
/// length and the default Heuristic token counter can undercount dense
/// (e.g. CJK) content, so the preflight should trip slightly before the
/// provider does; scaling with the window keeps the margin meaningful at
/// 128K (≈1,280 tokens) without swallowing a meaningful slice of a tiny
/// (e.g. 8K self-hosted) window. Windows at or above the cutoff keep the
/// plain headroom, so the default deepseek (1M) budget is unchanged.
const SMALL_WINDOW_EXTRA_HEADROOM_PERCENT: usize = 100;

fn small_window_extra_headroom_tokens(window_tokens: u32) -> usize {
    usize::try_from(window_tokens).unwrap_or(0) / SMALL_WINDOW_EXTRA_HEADROOM_PERCENT
}

fn context_headroom_for_window(window_tokens: u32) -> usize {
    if window_tokens < SMALL_CONTEXT_WINDOW_TOKENS {
        CONTEXT_HEADROOM_TOKENS + small_window_extra_headroom_tokens(window_tokens)
    } else {
        CONTEXT_HEADROOM_TOKENS
    }
}

/// `window − reserved_output − headroom`. Windows below
/// [`SMALL_CONTEXT_WINDOW_TOKENS`] additionally reserve
/// [`small_window_extra_headroom_tokens`] (see there for why).
fn input_budget_from_window_and_output(window_tokens: u32, reserved_output: u32) -> Option<usize> {
    let window = usize::try_from(window_tokens).ok()?;
    let output = usize::try_from(reserved_output).ok()?;
    window
        .checked_sub(output)
        .and_then(|v| v.checked_sub(context_headroom_for_window(window_tokens)))
}

fn reserved_output_for_input_budget(window_tokens: u32, fallback_output: u32) -> u32 {
    let reserved = if window_tokens >= INTERNAL_BUDGET_LARGE_WINDOW_THRESHOLD {
        TURN_MAX_OUTPUT_TOKENS
    } else {
        fallback_output
    };
    // An env override (`CODESMITH_MAX_OUTPUT_TOKENS=65536` against an 8K
    // Ollama window) larger than the window makes the input budget
    // `checked_sub` to `None` — silently disabling every preflight and
    // emergency-recovery path. Degrade the budget instead: reserve at most
    // window-minus-headroom.
    let headroom = u32::try_from(context_headroom_for_window(window_tokens)).unwrap_or(0);
    let ceiling = window_tokens.saturating_sub(headroom);
    reserved.min(ceiling)
}

/// Input-side token budget against a resolved context window: the window
/// minus the reserved turn output and headroom
/// ([`reserved_output_for_input_budget`] picks the reservation). The engine's
/// capacity preflight, emergency recovery and capacity trimming trip against
/// it, and [`compaction_threshold_for_window`] keeps the clean trigger under
/// it — one budget for both.
///
/// `request_output_cap` is what a request may ask the API to emit
/// (`effective_max_output_tokens_for_window` in agent-runtime): the only
/// provider-dependent input the budget takes.
#[must_use]
pub fn context_input_budget_from_request_output(
    window_tokens: u32,
    request_output_cap: u32,
) -> Option<usize> {
    input_budget_from_window_and_output(
        window_tokens,
        reserved_output_for_input_budget(window_tokens, request_output_cap),
    )
}

/// Derive the automatic compaction trigger for `model` from its table window.
///
/// Table-only: with no provider in sight the output reservation is the
/// table's own cap ([`table_request_output_cap`]). A host that knows the
/// provider and the endpoint's real window goes through
/// [`compaction_threshold_for_window`] with the request's real output cap
/// instead; that is the production path. Unknown models use a conservative
/// 128K-class fallback.
#[must_use]
pub fn compaction_threshold_for_model(model: &str) -> usize {
    let Some(window) = context_window_for_model(model) else {
        return DEFAULT_COMPACTION_TOKEN_THRESHOLD;
    };
    compaction_threshold_for_window(window, model, table_request_output_cap(model))
}

/// The output the model table says a request may ask for: the id's own cap,
/// else the shared 4K default, under [`API_MAX_OUTPUT_TOKENS`].
fn table_request_output_cap(model: &str) -> u32 {
    max_output_tokens_for_model(model)
        .unwrap_or(DEFAULT_MODEL_MAX_OUTPUT_TOKENS)
        .min(API_MAX_OUTPUT_TOKENS)
}

/// The automatic compaction trigger for a resolved `window`, in raw
/// token-counter units: the unscaled sum the compaction estimators take
/// before the conservative 3/2 factor.
///
/// For deployments that know the endpoint's real window — a gateway alias
/// whose backend model the name heuristics cannot see — so the override drives
/// the trigger instead of [`context_window_for_model`]'s guess. `model` still
/// feeds [`max_output_tokens_for_model`] (the summary reserve) and nothing else.
///
/// Two terms bound the trigger and the smaller one wins:
///
/// * the table formula: `window − summary reserve − 13K buffer`, divided by
///   the conservative 3/2 below [`SMALL_CONTEXT_WINDOW_TOKENS`]. It leaves
///   room for the summary response and for estimator drift.
/// * the capacity preflight's budget. When the conservative estimate
///   `raw × 3/2` exceeds `window − reserved output − headroom`
///   ([`context_input_budget_from_request_output`]) the engine compacts by
///   force — no working-set pins, no `SessionBeforeCompact`, no pluggable
///   strategy, and it spends one of the turn's two recovery attempts. On
///   windows of 200K and up the table formula alone sat above that budget,
///   so the forced path always got there first. The trigger is therefore
///   capped at `(budget − 13K) × 2/3`: the largest raw-unit value whose
///   conservative estimate fits with 13K to spare.
///
/// `request_output_cap` is what a request may ask the API to emit
/// (`effective_max_output_tokens_for_window` in agent-runtime) — the only
/// provider-dependent input the budget takes. Windows at or above 500K
/// reserve [`TURN_MAX_OUTPUT_TOKENS`] instead of it.
///
/// The 13K is [`AUTO_COMPACT_BUFFER_TOKENS`], the buffer the table formula
/// subtracts from the window. At the first step of a turn — no usage anchor,
/// the pure estimate — the preflight also counts the system prompt and the
/// per-message framing (both unscaled) and the thinking blocks of tool-call
/// messages, none of which the trigger measures; with no margin it tripped
/// first from a few thousand raw tokens below the trigger.
///
/// Known limitation: the spare 13K is fixed. It covers the base prompt and
/// the framing of a transcript of a few hundred messages; a longer system
/// prompt, a transcript of many short messages (12 tokens of framing each)
/// or a thinking tail next to the kept-recent messages can still trip the
/// preflight first. A budget no larger than the buffer — a window whose
/// request output cap leaves it under 13K of input — keeps no margin: the
/// cap is the budget itself, as it was before the margin existed.
#[must_use]
pub fn compaction_threshold_for_window(window: u32, model: &str, request_output_cap: u32) -> usize {
    let effective_window = auto_compact_effective_window(window, model);
    let base = usize::try_from(effective_window.saturating_sub(AUTO_COMPACT_BUFFER_TOKENS))
        .unwrap_or(DEFAULT_COMPACTION_TOKEN_THRESHOLD);
    let threshold = if window < SMALL_CONTEXT_WINDOW_TOKENS {
        base * CONSERVATIVE_ESTIMATE_DENOMINATOR / CONSERVATIVE_ESTIMATE_NUMERATOR
    } else {
        base
    };
    match context_input_budget_from_request_output(window, request_output_cap) {
        Some(budget) => {
            let buffer = usize::try_from(AUTO_COMPACT_BUFFER_TOKENS).unwrap_or(0);
            // A budget that cannot hold the buffer keeps no margin rather than
            // capping the trigger at zero: at zero the session would compact on
            // every step, and the budget alone still bounds the trigger.
            let cap = if budget > buffer {
                (budget - buffer) * CONSERVATIVE_ESTIMATE_DENOMINATOR
                    / CONSERVATIVE_ESTIMATE_NUMERATOR
            } else {
                budget * CONSERVATIVE_ESTIMATE_DENOMINATOR / CONSERVATIVE_ESTIMATE_NUMERATOR
            };
            threshold.min(cap)
        }
        None => threshold,
    }
}

/// Compaction threshold keyed by model and caller-supplied effort tier.
///
/// Replacement-style compaction is no longer tuned only around DeepSeek V4
/// prefix-cache economics. All providers use the same effective-window policy;
/// explicit user settings remain the way to disable automatic compaction.
#[must_use]
pub fn compaction_threshold_for_model_and_effort(
    model: &str,
    _reasoning_effort: Option<&str>,
) -> usize {
    compaction_threshold_for_model(model)
}

// === Streaming Structures ===

#[allow(dead_code)]
#[derive(Debug, serde::Serialize, Deserialize, Clone)]
#[serde(tag = "type")]
/// Streaming event types for SSE responses.
pub enum StreamEvent {
    #[serde(rename = "message_start")]
    MessageStart { message: MessageResponse },
    #[serde(rename = "content_block_start")]
    ContentBlockStart {
        index: u32,
        content_block: ContentBlockStart,
    },
    #[serde(rename = "content_block_delta")]
    ContentBlockDelta { index: u32, delta: Delta },
    #[serde(rename = "content_block_stop")]
    ContentBlockStop { index: u32 },
    #[serde(rename = "message_delta")]
    MessageDelta {
        delta: MessageDelta,
        usage: Option<Usage>,
    },
    #[serde(rename = "message_stop")]
    MessageStop,
    #[serde(rename = "ping")]
    Ping,
}

#[allow(dead_code)]
#[derive(Debug, serde::Serialize, Deserialize, Clone)]
#[serde(tag = "type")]
/// Content block types used in streaming starts.
pub enum ContentBlockStart {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "thinking")]
    Thinking { thinking: String },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value, // usually empty or partial
        #[serde(skip_serializing_if = "Option::is_none")]
        caller: Option<ToolCaller>,
    },
    #[serde(rename = "server_tool_use")]
    ServerToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
}

// Variant names match legacy streaming spec, suppressing style warning
#[allow(clippy::enum_variant_names)]
#[derive(Debug, serde::Serialize, Deserialize, Clone)]
#[serde(tag = "type")]
/// Delta events emitted during streaming responses.
pub enum Delta {
    #[serde(rename = "text_delta")]
    TextDelta { text: String },
    #[serde(rename = "thinking_delta")]
    ThinkingDelta { thinking: String },
    #[serde(rename = "input_json_delta")]
    InputJsonDelta { partial_json: String },
}

#[allow(dead_code)]
#[derive(Debug, serde::Serialize, Deserialize, Clone)]
/// Delta payload for message-level updates.
pub struct MessageDelta {
    pub stop_reason: Option<String>,
    pub stop_sequence: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v4_snapshots_preserve_context_window() {
        // v-series snapshots get 1M context since they contain "v4"
        assert_eq!(
            context_window_for_model("deepseek-v4-flash-20260423"),
            Some(DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS)
        );
        assert_eq!(
            context_window_for_model("deepseek-v4-pro-20260423"),
            Some(DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS)
        );
    }

    #[test]
    fn unknown_legacy_deepseek_models_map_to_128k_context_window() {
        assert_eq!(
            context_window_for_model("deepseek-coder"),
            Some(LEGACY_MODEL_CONTEXT_WINDOW_TOKENS)
        );
        assert_eq!(
            context_window_for_model("deepseek-v3.2-0324"),
            Some(LEGACY_MODEL_CONTEXT_WINDOW_TOKENS)
        );
    }

    #[test]
    fn deepseek_v4_models_map_to_1m_context_window() {
        assert_eq!(
            context_window_for_model("deepseek-v4-pro"),
            Some(DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS)
        );
        assert_eq!(
            context_window_for_model("deepseek-v4-flash"),
            Some(DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS)
        );
        assert_eq!(
            context_window_for_model("deepseek-ai/deepseek-v4-pro"),
            Some(DEEPSEEK_V4_CONTEXT_WINDOW_TOKENS)
        );
    }

    #[test]
    fn recent_openrouter_large_models_have_static_windows() {
        for (model, expected_window) in [
            ("arcee-ai/trinity-large-thinking", 262_144),
            (concat!("qwen/", "qwen3.7-max"), 1_000_000),
            (concat!("qwen/", "qwen3.6-35b-a3b"), 262_144),
            (concat!("xiaomi/", "mimo-v2.5-pro"), 1_000_000),
            ("moonshotai/kimi-k2.6", 262_144),
            ("google/gemma-4-31b-it", 262_144),
            ("z-ai/glm-5.1", 202_752),
        ] {
            assert_eq!(context_window_for_model(model), Some(expected_window));
            assert!(model_supports_reasoning(model));
        }
    }

    #[test]
    fn glm_5_3_matches_glm_5_1_window() {
        for model in [
            "glm-5.3",
            "glm-5.3:free",
            "z-ai/glm-5.3",
            "z-ai/glm-5.3:free",
            "z-ai/glm-5.1",
        ] {
            assert_eq!(context_window_for_model(model), Some(202_752), "{model}");
        }
    }

    #[test]
    fn recent_openrouter_large_models_have_known_output_caps() {
        assert_eq!(
            max_output_tokens_for_model("arcee-ai/trinity-large-thinking"),
            Some(262_144)
        );
        assert_eq!(
            max_output_tokens_for_model(concat!("qwen/", "qwen3.7-max")),
            Some(65_536)
        );
        assert_eq!(
            max_output_tokens_for_model(concat!("xiaomi/", "mimo-v2.5-pro")),
            Some(131_072)
        );
    }

    #[test]
    fn deepseek_models_with_k_suffix_use_hint() {
        assert_eq!(context_window_for_model("deepseek-v3.2-32k"), Some(32_000));
        assert_eq!(
            context_window_for_model("deepseek-v3.2-256k-preview"),
            Some(256_000)
        );
        assert_eq!(
            context_window_for_model("deepseek-v3.2-2k-preview"),
            Some(LEGACY_MODEL_CONTEXT_WINDOW_TOKENS)
        );
    }

    #[test]
    fn compaction_threshold_reserves_summary_and_buffer() {
        assert_eq!(
            auto_compact_effective_window_for_model("deepseek-v3.2-128k"),
            Some(108_000)
        );
        assert_eq!(compaction_threshold_for_model("deepseek-v3.2-128k"), 63_333);
        assert_eq!(compaction_threshold_for_model("unknown-model"), 95_000);
    }

    #[test]
    fn small_window_models_tighten_compaction_threshold() {
        // (108K effective − 13K buffer) × 2/3 = 63,333, already under the
        // preflight bound ((121,600 − 13,000) ÷ 1.5 = 72,400 raw), so the
        // budget bound leaves it alone.
        assert_eq!(compaction_threshold_for_model("deepseek-v3.2-128k"), 63_333);
        assert_eq!(compaction_threshold_for_model("deepseek-chat"), 63_333);
        assert_eq!(compaction_threshold_for_model("test-128k"), 63_333);
    }

    /// The regression: on windows of 200K and up the table formula (window −
    /// 33K) sat above what the capacity preflight lets through, so the forced
    /// emergency compaction always fired before the clean trigger. For every
    /// window and every request output cap, the trigger's conservative
    /// estimate fits the preflight budget — and wherever the budget is what
    /// bounds the trigger, with the 13K buffer to spare, because the
    /// preflight also counts the system prompt and framing that the trigger
    /// does not.
    #[test]
    fn compaction_trigger_never_exceeds_the_preflight_budget() {
        let buffer = usize::try_from(AUTO_COMPACT_BUFFER_TOKENS).unwrap_or(0);
        for window in [
            1_000_000u32,
            500_000,
            400_000,
            262_144,
            202_752,
            200_000,
            131_072,
            128_000,
            64_000,
            8_000,
        ] {
            for request_output_cap in [4_096u32, 8_192, 65_536, 262_144] {
                for model in [
                    "deepseek-v4-pro",
                    "claude-sonnet-4-5",
                    "totally-unknown-model-xyz",
                ] {
                    let threshold =
                        compaction_threshold_for_window(window, model, request_output_cap);
                    let budget =
                        context_input_budget_from_request_output(window, request_output_cap)
                            .expect("a u32 window always has a budget");
                    let estimate = threshold * CONSERVATIVE_ESTIMATE_NUMERATOR
                        / CONSERVATIVE_ESTIMATE_DENOMINATOR;
                    assert!(
                        estimate <= budget,
                        "{model} @ {window} (request cap {request_output_cap}): trigger \
                         {threshold} × 3/2 exceeds the preflight budget {budget}"
                    );
                    // A budget that holds the buffer leaves all of it spare; one
                    // that cannot holds none and only has to stay within budget.
                    let spare_needed = if budget > buffer { buffer } else { 0 };
                    assert!(
                        budget.saturating_sub(estimate) >= spare_needed,
                        "{model} @ {window} (request cap {request_output_cap}): trigger \
                         {threshold} leaves {} under the preflight budget {budget}, less than \
                         the {spare_needed} the preflight's uncounted overhead needs",
                        budget.saturating_sub(estimate)
                    );
                }
            }
        }
    }

    #[test]
    fn compaction_trigger_stays_positive_when_the_budget_cannot_hold_the_buffer() {
        // A 64K window whose request output cap leaves it under 13K of input
        // budget cannot spare the buffer. The cap is then the budget itself,
        // so the trigger is budget × 2/3 — not the 0 a saturated subtraction
        // gives, at which the session would compact on every step.
        let budget = context_input_budget_from_request_output(64_000, 50_000)
            .expect("a u32 window always has a budget");
        assert!(
            budget <= usize::try_from(AUTO_COMPACT_BUFFER_TOKENS).unwrap(),
            "the case needs a budget the buffer does not fit in, got {budget}"
        );
        let threshold = compaction_threshold_for_window(64_000, "claude-sonnet-4-5", 50_000);
        assert_eq!(
            threshold,
            budget * CONSERVATIVE_ESTIMATE_DENOMINATOR / CONSERVATIVE_ESTIMATE_NUMERATOR
        );
        assert!(threshold > 0, "a zero trigger compacts on every step");
    }

    #[test]
    fn compaction_trigger_tracks_the_preflight_budget_on_mid_and_large_windows() {
        // 500K and up reserve the full 262K turn output whatever the request
        // asks for, and the cap keeps the 13K buffer under the budget:
        // (1,000,000 − 262,144 − 1,024 − 13,000) × 2/3 and
        // (500,000 − 262,144 − 1,024 − 13,000) × 2/3.
        assert_eq!(compaction_threshold_for_model("deepseek-v4-pro"), 482_554);
        assert_eq!(
            compaction_threshold_for_window(1_000_000, "deepseek-v4-pro", 8_192),
            482_554
        );
        assert_eq!(
            compaction_threshold_for_window(500_000, "claude-sonnet-4-5", 8_192),
            149_221
        );
        // Below 500K the preflight reserves the request's own output cap:
        // a 200K window gives (200,000 − 8,192 − 1,024 − 13,000) × 2/3 at
        // 8,192 and 121,253 at 4,096. The table formula (167,000) no longer
        // decides.
        assert_eq!(
            compaction_threshold_for_window(200_000, "glm-5.3", 8_192),
            118_522
        );
        assert_eq!(
            compaction_threshold_for_window(200_000, "glm-5.3", 4_096),
            121_253
        );
        assert_eq!(
            compaction_threshold_for_window(400_000, "claude-sonnet-4-5", 8_192),
            251_856
        );
        // The table-only entry reserves the table's own cap (4K when it has
        // none) and reads the same.
        assert_eq!(
            compaction_threshold_for_model("claude-sonnet-4-20250514"),
            121_253
        );
        assert_eq!(compaction_threshold_for_model("z-ai/glm-5.1"), 123_088);
        // 128K is not regressed: its table trigger (63,333) already sat under
        // the cap ((121,600 − 13,000) × 2/3 = 72,400) and stays the binding
        // term — until the request cap is large enough that the cap binds
        // ((60,160 − 13,000) × 2/3 = 31,440 at 65,536).
        assert_eq!(
            compaction_threshold_for_window(128_000, "deepseek-chat", 4_096),
            63_333
        );
        assert_eq!(
            compaction_threshold_for_window(128_000, "deepseek-chat", 65_536),
            31_440
        );
    }

    #[test]
    fn degenerate_tiny_window_threshold_stays_zero() {
        // 8K window underflows the 20K summary reserve — same zero trigger as
        // before the small-window branch existed.
        assert_eq!(compaction_threshold_for_model("tiny-8k"), 0);
    }

    #[test]
    fn an_overridden_window_moves_the_trigger() {
        // 64K on a claude id that would otherwise resolve to 200K
        // (64_000 − 20_000 reserve − 13_000 buffer, then the small-window 2/3
        // tightening; the budget bound sits above it either way).
        assert_eq!(
            compaction_threshold_for_window(64_000, "claude-sonnet-4-5", 4_096),
            20_666
        );
        assert_eq!(
            compaction_threshold_for_window(64_000, "claude-sonnet-4-5", 8_192),
            20_666
        );
    }

    #[test]
    fn compaction_scales_for_deepseek_v4_1m_context() {
        assert_eq!(
            auto_compact_effective_window_for_model("deepseek-v4-pro"),
            Some(980_000)
        );
        assert_eq!(compaction_threshold_for_model("deepseek-v4-pro"), 482_554);
    }

    #[test]
    fn replacement_compaction_uses_provider_neutral_threshold_for_effort() {
        assert_eq!(
            compaction_threshold_for_model_and_effort("deepseek-v4-pro", Some("off")),
            482_554
        );
        assert_eq!(
            compaction_threshold_for_model_and_effort("deepseek-v4-pro", Some("high")),
            482_554
        );
        assert_eq!(
            compaction_threshold_for_model_and_effort("deepseek-v4-pro", Some("max")),
            482_554
        );
    }

    #[test]
    fn provider_neutral_thresholds_apply_to_non_v4_models() {
        assert_eq!(
            compaction_threshold_for_model_and_effort("deepseek-v3.2-128k", Some("max")),
            63_333
        );
        assert_eq!(
            compaction_threshold_for_model_and_effort("claude-sonnet-4-20250514", Some("max")),
            121_253
        );
        assert_eq!(
            compaction_threshold_for_model_and_effort("unknown-model", Some("max")),
            95_000
        );
    }

    #[test]
    fn replacement_compaction_defaults_to_effective_window_when_effort_unknown() {
        assert_eq!(
            compaction_threshold_for_model_and_effort("deepseek-v4-pro", None),
            482_554
        );
        assert_eq!(
            compaction_threshold_for_model_and_effort("deepseek-v4-pro", Some("unknown")),
            482_554
        );
    }

    #[test]
    fn small_window_budget_adds_extra_preflight_headroom() {
        // Sub-200K windows reserve 1% of the window as extra headroom so the
        // preflight trips before the provider hard-rejects (the Heuristic
        // counter can undercount dense content).
        assert_eq!(
            input_budget_from_window_and_output(128_000, 4_096),
            Some(128_000 - 4_096 - CONTEXT_HEADROOM_TOKENS - 1_280)
        );
        // Windows at or above the cutoff keep the plain headroom: the
        // boundary window itself (200K) and the default deepseek 1M budget
        // are unchanged.
        assert_eq!(
            input_budget_from_window_and_output(200_000, 8_192),
            Some(200_000 - 8_192 - CONTEXT_HEADROOM_TOKENS)
        );
        assert_eq!(
            input_budget_from_window_and_output(1_000_000, TURN_MAX_OUTPUT_TOKENS),
            Some(1_000_000 - 262_144 - CONTEXT_HEADROOM_TOKENS)
        );
        // Against a request's output cap: windows from 500K reserve the full
        // turn output whatever the request asks for, and a cap larger than
        // the window degrades to an empty budget instead of `None`.
        assert_eq!(
            context_input_budget_from_request_output(1_000_000, 8_192),
            Some(1_000_000 - 262_144 - CONTEXT_HEADROOM_TOKENS)
        );
        assert_eq!(
            context_input_budget_from_request_output(200_000, 8_192),
            Some(200_000 - 8_192 - CONTEXT_HEADROOM_TOKENS)
        );
        assert_eq!(
            context_input_budget_from_request_output(8_000, 262_144),
            Some(0)
        );
    }

    #[test]
    fn image_block_file_source_round_trips() {
        let block = ContentBlock::Image {
            source: ImageSource::File {
                path: PathBuf::from("/tmp/clipboard-123.png"),
                media_type: Some("image/png".to_string()),
            },
        };
        let json = serde_json::to_value(&block).expect("serialize");
        assert_eq!(
            json,
            serde_json::json!({
                "type": "image",
                "source": {
                    "type": "file",
                    "path": "/tmp/clipboard-123.png",
                    "media_type": "image/png"
                }
            })
        );
        let back: ContentBlock = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back, block);
    }

    #[test]
    fn image_block_base64_source_round_trips() {
        let block = ContentBlock::Image {
            source: ImageSource::Base64 {
                media_type: "image/jpeg".to_string(),
                data: "aGVsbG8=".to_string(),
            },
        };
        let json = serde_json::to_value(&block).expect("serialize");
        assert_eq!(
            json,
            serde_json::json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/jpeg",
                    "data": "aGVsbG8="
                }
            })
        );
        let back: ContentBlock = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back, block);
    }

    #[test]
    fn image_block_file_source_omits_absent_media_type() {
        let json = serde_json::to_value(ContentBlock::Image {
            source: ImageSource::File {
                path: PathBuf::from("shot.png"),
                media_type: None,
            },
        })
        .expect("serialize");
        assert!(json["source"].get("media_type").is_none());
    }
}
