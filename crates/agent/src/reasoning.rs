//! DeepSeek thinking-mode reasoning predicates — the single source of truth.
//!
//! These model-name heuristics decide whether a model belongs to the
//! DeepSeek thinking-mode family (and thus requires `reasoning_content`
//! replay on tool-call turns, or the API returns 400 — #1739 / #1694).
//!
//! Historically the same three predicates were duplicated across the rig
//! adapter (`codesmith-providers` `rig_adapter/reasoning`) and the
//! inspect/warmup path (`prompt_inspect`, since deleted with its last
//! caller).
//! They were lifted here (ROADMAP §A slice 42) so consumers share one
//! definition. The provider-aware wrapper
//! (`should_replay_reasoning_content_for_provider`) and the per-provider
//! `reasoning_effort` translation (`apply_reasoning_effort`) stay in
//! `codesmith-providers` — they are provider-shaping concerns, not model-name
//! heuristics.
//!
//! All three functions are pure `&str`/`Option<&str>` predicates with no
//! crate dependencies, so this module introduces no new dep edge for the
//! framework core.

/// Model-name heuristic: does this model id belong to the DeepSeek thinking-mode
/// family (and thus require `reasoning_content` replay on tool-call turns, or the
/// API returns 400 — #1739 / #1694)?
///
/// Matches (case-insensitive): `deepseek-v4`, `*deepseek-chat*`, `*deepseek-reasoner*`,
/// `*reasoner*`, `*-reasoning`, `*-thinking`, and `deepseek-r<digit>` (r1, r1-distill,
/// …). Does **not** match `deepseek-v3` / plain `deepseek` — those are non-reasoning
/// in their default (non-hybrid-thinking) deployments; a hybrid-thinking v3.x
/// release would be missed here and needs this heuristic updated (the only
/// override today is the `reasoning_effort = off` opt-out — there is no
/// positive override to force replay on).
///
/// The three generic markers (`*reasoner*`, `*-reasoning`, `*-thinking`)
/// deliberately reach third-party reasoning models (`qwen3-reasoner`,
/// `kimi-thinking`, …) used through custom/proxied deployments, so this
/// predicate answers "requires `reasoning_content` replay", not "is a
/// DeepSeek-hosted id". Callers using it for request shaping must layer
/// their own provider allowlist on top (see the provider gate in
/// `codesmith-providers` `rig_adapter/reasoning`) rather than assume
/// DeepSeek-scoped semantics here.
pub fn requires_reasoning_content(model: &str) -> bool {
    reasoning_scope(model) != ReasoningScope::None
}

/// Which arm of [`requires_reasoning_content`] a model id matched. Exposed
/// so provider adapters can gate DeepSeek-specific shaping on the scope
/// upstream actually matched instead of re-deriving it by substring —
/// `model.contains("deepseek")` is broader than the DeepSeek arms and let
/// e.g. `acme-deepseek-turbo-reasoner` (a generic-glob match) escape
/// `reasoning_content` stripping on providers confirmed to reject the field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningScope {
    /// A DeepSeek-scoped arm matched (`deepseek-v4`, `deepseek-chat`,
    /// `deepseek-reasoner`, `deepseek-r<digit>`).
    DeepSeek,
    /// Only the generic `*reasoner*` / `*-reasoning` / `*-thinking` globs
    /// matched (third-party/custom reasoning deployments).
    Generic,
    /// No reasoning arm matched.
    None,
}

/// Resolve the [`ReasoningScope`] for a model id; the single definition both
/// [`requires_reasoning_content`] and the provider-side DeepSeek gating use.
pub fn reasoning_scope(model: &str) -> ReasoningScope {
    let lower = model.to_lowercase();
    // V4-family direct model IDs.
    let deepseek = lower.contains("deepseek-v4")
        // Public DeepSeek API aliases routed server-side to the V4 family.
        // `deepseek-chat` resolves to `deepseek-v4-flash` and `deepseek-reasoner`
        // resolves to `deepseek-v4-pro`; both have thinking mode enabled by
        // default, so any assistant message carrying tool_calls must replay
        // `reasoning_content` on subsequent turns or the API returns 400.
        || lower.contains("deepseek-chat")
        || lower.contains("deepseek-reasoner")
        || has_deepseek_r_series_marker(&lower);
    if deepseek {
        return ReasoningScope::DeepSeek;
    }
    // Generic reasoning markers used by custom/proxied deployments.
    if lower.contains("reasoner") || lower.contains("-reasoning") || lower.contains("-thinking") {
        return ReasoningScope::Generic;
    }
    ReasoningScope::None
}

fn has_deepseek_r_series_marker(model_lower: &str) -> bool {
    const PREFIX: &str = "deepseek-r";
    model_lower.match_indices(PREFIX).any(|(idx, _)| {
        model_lower[idx + PREFIX.len()..]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_digit())
    })
}

/// Shared predicate: is this `reasoning_effort` value an explicit
/// "reasoning off" override? This is the canonical synonym list — the
/// provider-side effort translation (`codesmith-providers`
/// `apply_reasoning_effort`) and the runtime/CLI effort parsers must stay
/// in agreement with it (ideally by calling this function), or request
/// shaping and replay gating diverge silently.
pub fn is_reasoning_effort_off(effort: &str) -> bool {
    matches!(
        effort.trim().to_ascii_lowercase().as_str(),
        "off" | "disabled" | "none" | "false"
    )
}

/// Should the outgoing request re-attach `reasoning_content` to assistant
/// tool-call turns for this model + effort? Honours the `off`/`disabled`/
/// `none`/`false` effort override. Model-only (ignores provider).
pub fn should_replay_reasoning_content(model: &str, effort: Option<&str>) -> bool {
    if effort.is_some_and(is_reasoning_effort_off) {
        return false;
    }

    requires_reasoning_content(model)
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- requires_reasoning_content: positives ------------------------------

    #[test]
    fn requires_reasoning_content_matches_deepseek_family() {
        assert!(requires_reasoning_content("deepseek-v4-flash"));
        assert!(requires_reasoning_content("deepseek-v4-pro"));
        assert!(requires_reasoning_content("deepseek-chat"));
        assert!(requires_reasoning_content("DeepSeek-Chat"));
        assert!(requires_reasoning_content("DEEPSEEK-REASONER"));
        assert!(requires_reasoning_content("deepseek-reasoner"));
        assert!(requires_reasoning_content("deepseek-r1"));
        assert!(requires_reasoning_content("deepseek-r1-distill-qwen-32b"));
        assert!(requires_reasoning_content("qwen3-reasoner"));
        assert!(requires_reasoning_content("gpt-5-reasoning"));
        assert!(requires_reasoning_content("kimi-thinking"));
    }

    #[test]
    fn explicit_v4_ids_still_require_reasoning_content() {
        // Direct V4 IDs continue to match (regression guard for the existing
        // `lower.contains("deepseek-v4")` branch).
        assert!(requires_reasoning_content("deepseek-v4-flash"));
        assert!(requires_reasoning_content("deepseek-v4-pro"));
    }

    #[test]
    fn alias_prefix_handles_suffixed_variants() {
        // OpenRouter / proxy deployments occasionally suffix the canonical
        // alias (e.g. `deepseek-chat:free`). Those routes still hit V4
        // server-side, so they must continue to require reasoning_content.
        assert!(requires_reasoning_content("deepseek-chat:free"));
        assert!(requires_reasoning_content("deepseek-reasoner-2025-05"));
        // Vendor/org-prefixed routed ids — OpenRouter's canonical
        // `deepseek/deepseek-chat`, vLLM/HuggingFace-style
        // `deepseek-ai/deepseek-chat` — hit the same alias server-side.
        assert!(requires_reasoning_content("deepseek/deepseek-chat"));
        assert!(requires_reasoning_content("deepseek-ai/deepseek-chat"));
        assert!(requires_reasoning_content("deepseek/deepseek-reasoner"));
    }

    #[test]
    fn reasoning_alias_remains_reasoning_when_suffixed() {
        // `deepseek-reasoner-v2` still matches (starts_with "deepseek-reasoner")
        // — it's a reasoning model. Documented here to pin the heuristic.
        assert!(requires_reasoning_content("deepseek-reasoner-v2"));
    }

    // --- requires_reasoning_content: negatives ------------------------------

    #[test]
    fn requires_reasoning_content_rejects_non_reasoning() {
        assert!(!requires_reasoning_content("deepseek-v3"));
        assert!(!requires_reasoning_content("deepseek-v3.1"));
        assert!(!requires_reasoning_content("deepseek"));
        assert!(!requires_reasoning_content("qwen3-235b"));
        assert!(!requires_reasoning_content("gpt-4o"));
    }

    #[test]
    fn non_thinking_aliases_remain_excluded() {
        // Legacy non-thinking IDs and unrelated provider models must not be
        // misclassified, otherwise we would force a placeholder
        // `reasoning_content` on providers that reject the field.
        assert!(!requires_reasoning_content("deepseek-coder"));
        assert!(!requires_reasoning_content("qwen3-coder"));
        assert!(!requires_reasoning_content("claude-sonnet-4-6"));
    }

    // --- has_deepseek_r_series_marker ---------------------------------------

    #[test]
    fn r_series_marker_requires_trailing_digit() {
        // `deepseek-r` alone (no digit) must not match — it's a prefix of
        // `deepseek-reasoner`, already caught by the starts_with arm.
        assert!(!has_deepseek_r_series_marker("deepseek-r"));
        assert!(has_deepseek_r_series_marker("deepseek-r1"));
        assert!(has_deepseek_r_series_marker("deepseek-r1-distill"));
    }

    // --- should_replay_reasoning_content ------------------------------------

    #[test]
    fn explicit_reasoning_off_overrides_alias_detection() {
        // `reasoning_effort = "off"` is the documented escape hatch: even when
        // the model is in the thinking family, the user can opt out and the
        // sanitizer must respect that choice.
        assert!(!should_replay_reasoning_content(
            "deepseek-chat",
            Some("off")
        ));
        assert!(!should_replay_reasoning_content(
            "deepseek-reasoner",
            Some("disabled")
        ));
        assert!(!should_replay_reasoning_content(
            "deepseek-chat",
            Some("none")
        ));
        assert!(!should_replay_reasoning_content(
            "deepseek-chat",
            Some("false")
        ));
        // Without an explicit override, alias models still trigger replay.
        assert!(should_replay_reasoning_content("deepseek-chat", None));
        assert!(should_replay_reasoning_content(
            "deepseek-reasoner",
            Some("medium")
        ));
    }

    #[test]
    fn replay_is_model_driven_when_effort_unset() {
        assert!(should_replay_reasoning_content("deepseek-v4-pro", None));
        assert!(!should_replay_reasoning_content("gpt-4o", None));
    }

    #[test]
    fn is_reasoning_effort_off_matches_synonyms_case_insensitively() {
        assert!(is_reasoning_effort_off("off"));
        assert!(is_reasoning_effort_off(" OFF "));
        assert!(is_reasoning_effort_off("Disabled"));
        assert!(is_reasoning_effort_off("none"));
        assert!(is_reasoning_effort_off("false"));
        assert!(!is_reasoning_effort_off("low"));
        assert!(!is_reasoning_effort_off("medium"));
        assert!(!is_reasoning_effort_off(""));
    }
}
