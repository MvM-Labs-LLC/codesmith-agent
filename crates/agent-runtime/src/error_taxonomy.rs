//! Shared error taxonomy across client, tools, runtime, and UI.
use std::fmt;

use crate::llm_client::LlmError;
use codesmith_tools::ToolError;

/// Broad category for typed error handling and policy decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCategory {
    Network,
    Authentication,
    Authorization,
    RateLimit,
    Timeout,
    InvalidInput,
    Parse,
    Tool,
    State,
    Internal,
}

/// Severity hint for UI and logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorSeverity {
    Info,
    Warning,
    Error,
    Critical,
}

/// Unified envelope used when crossing subsystem boundaries.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ErrorEnvelope {
    pub category: ErrorCategory,
    pub severity: ErrorSeverity,
    pub recoverable: bool,
    pub code: String,
    pub message: String,
}

impl fmt::Display for ErrorCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Network => "network",
            Self::Authentication => "authentication",
            Self::Authorization => "authorization",
            Self::RateLimit => "rate_limit",
            Self::Timeout => "timeout",
            Self::InvalidInput => "invalid_input",
            Self::Parse => "parse",
            Self::Tool => "tool",
            Self::State => "state",
            Self::Internal => "internal",
        };
        f.write_str(label)
    }
}

impl fmt::Display for ErrorSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Critical => "critical",
        };
        f.write_str(label)
    }
}

impl fmt::Display for ErrorEnvelope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}: {}", self.severity, self.code, self.message)
    }
}

impl std::error::Error for ErrorEnvelope {}

impl ErrorEnvelope {
    #[must_use]
    pub fn new(
        category: ErrorCategory,
        severity: ErrorSeverity,
        recoverable: bool,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            category,
            severity,
            recoverable,
            code: code.into(),
            message: message.into(),
        }
    }

    /// Recoverable internal error — stream stalls, transient retries, generic
    /// engine errors that the user can resolve by retrying. Severity is
    /// `Warning` so the UI surfaces it in amber rather than red.
    #[must_use]
    pub fn transient(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCategory::Internal,
            ErrorSeverity::Warning,
            true,
            "transient",
            message,
        )
    }

    /// Non-recoverable internal error — missing client, spawn failure, etc.
    /// Flips the session into offline mode.
    #[must_use]
    pub fn fatal(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCategory::Internal,
            ErrorSeverity::Error,
            false,
            "fatal",
            message,
        )
    }

    /// Authentication failure — fatal and blocks the session.
    #[must_use]
    pub fn fatal_auth(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCategory::Authentication,
            ErrorSeverity::Critical,
            false,
            "auth_fatal",
            message,
        )
    }

    /// Context length / overflow — invalid input, recoverable via /compact.
    #[must_use]
    pub fn context_overflow(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCategory::InvalidInput,
            ErrorSeverity::Error,
            true,
            "context_overflow",
            message,
        )
    }

    /// Recoverable network / transport hiccup.
    #[must_use]
    pub fn network(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCategory::Network,
            ErrorSeverity::Warning,
            true,
            "network_transient",
            message,
        )
    }

    /// Tool execution failure.
    #[must_use]
    pub fn tool(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCategory::Tool,
            ErrorSeverity::Error,
            true,
            "tool_failed",
            message,
        )
    }

    /// Build an envelope by classifying a raw error message string. Used at
    /// boundaries where the underlying error type was already stringified.
    ///
    /// The `code` field is the category label (e.g. `"authentication"`), not
    /// a stable identifier — consumers that key on stable codes should use
    /// the typed constructors (`auth_fatal`, `llm_auth_error`, …) instead.
    #[must_use]
    pub fn classify(message: impl Into<String>, recoverable: bool) -> Self {
        let message = message.into();
        let category = classify_error_message(&message);
        let severity = match category {
            ErrorCategory::Authentication => {
                if recoverable {
                    ErrorSeverity::Warning
                } else {
                    ErrorSeverity::Critical
                }
            }
            ErrorCategory::RateLimit | ErrorCategory::Timeout | ErrorCategory::Network => {
                ErrorSeverity::Warning
            }
            ErrorCategory::InvalidInput | ErrorCategory::Authorization | ErrorCategory::Parse => {
                ErrorSeverity::Error
            }
            ErrorCategory::Tool | ErrorCategory::State | ErrorCategory::Internal => {
                if recoverable {
                    ErrorSeverity::Warning
                } else {
                    ErrorSeverity::Error
                }
            }
        };
        Self::new(
            category,
            severity,
            recoverable,
            category.to_string(),
            message,
        )
    }
}

impl From<LlmError> for ErrorEnvelope {
    fn from(value: LlmError) -> Self {
        match value {
            LlmError::RateLimited {
                message,
                retry_after,
            } => Self::new(
                ErrorCategory::RateLimit,
                ErrorSeverity::Warning,
                true,
                "llm_rate_limited",
                match retry_after {
                    Some(duration) => {
                        format!("{message} (retry after {duration:?})")
                    }
                    None => message,
                },
            ),
            // ServerError/NetworkError follow the same conventions the
            // `network()` constructor and `classify()` derive for the same
            // conditions: Network-family failures are recoverable
            // Warnings (retryable transport hiccups, rendered amber), and
            // the code is a STABLE identifier — `llm_server_{status}`
            // defeated consumers that key on code strings.
            LlmError::ServerError { status, message } => Self::new(
                ErrorCategory::Network,
                ErrorSeverity::Warning,
                true,
                "llm_server_error",
                format!("Server error {status}: {message}"),
            ),
            LlmError::NetworkError(message) => Self::new(
                ErrorCategory::Network,
                ErrorSeverity::Warning,
                true,
                "llm_network_error",
                message,
            ),
            LlmError::Timeout(duration) => Self::new(
                ErrorCategory::Timeout,
                ErrorSeverity::Warning,
                true,
                "llm_timeout",
                format!("Request timed out after {duration:?}"),
            ),
            LlmError::AuthenticationError(message) => Self::new(
                ErrorCategory::Authentication,
                ErrorSeverity::Critical,
                false,
                "llm_auth_error",
                message,
            ),
            LlmError::InvalidRequest { message, .. } => Self::new(
                ErrorCategory::InvalidInput,
                ErrorSeverity::Error,
                false,
                "llm_invalid_request",
                message,
            ),
            LlmError::ModelError(message) => Self::new(
                ErrorCategory::InvalidInput,
                ErrorSeverity::Error,
                false,
                "llm_model_error",
                message,
            ),
            LlmError::ContentPolicyError(message) => Self::new(
                ErrorCategory::Authorization,
                ErrorSeverity::Error,
                false,
                "llm_content_policy",
                message,
            ),
            LlmError::ParseError(message) => Self::new(
                ErrorCategory::Parse,
                ErrorSeverity::Error,
                false,
                "llm_parse_error",
                message,
            ),
            LlmError::ContextLengthError(message) => {
                // Route through the dedicated constructor so the typed path
                // agrees with the string classifier and the `/compact`
                // recovery doc: `recoverable: false` here would disagree
                // with both and could flip the session offline on an
                // overflow. Auto-retry stays keyed off
                // `LlmError::is_retryable()`, which overflow is not.
                Self::context_overflow(message)
            }
            LlmError::Other(message) => Self::new(
                ErrorCategory::Internal,
                ErrorSeverity::Error,
                true,
                "llm_other",
                message,
            ),
        }
    }
}

/// Word-boundary status-code match: `contains_status_code(lower, "429")`
/// matches "HTTP 429" and "429." but not "1429 tokens" — the substring
/// form misrouted every message containing a 4-digit token count.
fn contains_status_code(lower: &str, code: &str) -> bool {
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| token == code)
}

/// Token-level authentication keywords. Substring `contains("auth")`
/// matched "author"/"authoring"; plain "authorization" and bare "authorized"
/// stay on the Authorization branch below (401 identity failures keep the
/// "unauthorized"/"unauthenticated" spellings).
fn contains_auth_keyword(lower: &str) -> bool {
    if lower.contains("api key") || lower.contains("api-key") || lower.contains("api_key") {
        return true;
    }
    lower
        // Same split as `contains_status_code`: '-' and '_' are separators,
        // so "auth_token" / "auth-failure" still yield the "auth" token
        // while "author" remains a non-matching whole token.
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| {
            matches!(
                token,
                "auth"
                    | "oauth"
                    | "apikey"
                    | "authenticate"
                    | "authentication"
                    | "unauthorized"
                    | "unauthenticated"
            )
        })
}

/// Whole-token match sharing `contains_status_code`'s split, so
/// "not authorized to perform" matches "authorized" while "unauthorized"
/// (a different token) and "preauthorized" do not.
fn contains_whole_token(lower: &str, token: &str) -> bool {
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| part == token)
}

/// Disk/storage quota failures are deterministic — the same request hits
/// the same wall on retry — so they must not inherit RateLimit's
/// auto-retry semantics (turn/stream.rs retries anything RateLimit).
fn disk_quota_context(lower: &str) -> bool {
    lower.contains("disk")
        || lower.contains("storage")
        || lower.contains("filesystem")
        || lower.contains("inode")
}

/// Transport-failure phrases reqwest/hyper/rig actually emit. Bare
/// `contains("connection")` also matched deterministic prose ("invalid
/// connection string", "connection pool exhausted", "missing connection
/// header") and granted it transport-retry semantics it does not deserve.
const TRANSPORT_FAILURE_PHRASES: &[&str] = &[
    "connection refused",
    "connection reset",
    "connection closed",
    "connection aborted",
    "connection denied",
    "connection error",
    "connection failed",
    "connection failure",
    "connection lost",
    "connection dropped",
    // The engine's own termination-proof wording ("treating as interrupted
    // connection") must stay retryable-Network.
    "interrupted connection",
    "failed to connect",
    "unable to connect",
    "couldn't connect",
    "could not connect",
    "cannot connect",
    "can't connect",
    "error sending request",
    "error trying to connect",
];

/// Classify an error message string into an ErrorCategory.
///
/// Uses heuristic keyword matching on the lowercased message.
/// This is a replacement for ad-hoc string matching in callers.
#[must_use]
pub fn classify_error_message(message: &str) -> ErrorCategory {
    let lower = message.to_lowercase();

    if lower.contains("maximum context length")
        || lower.contains("context length")
        || lower.contains("context_length")
        || lower.contains("prompt is too long")
        || (lower.contains("requested") && lower.contains("tokens") && lower.contains("maximum"))
        || lower.contains("context window")
    {
        return ErrorCategory::InvalidInput;
    }
    if lower.contains("rate limit")
        || lower.contains("too many requests")
        || contains_status_code(&lower, "429")
        // "quota" alone also fires on disk/storage quota errors
        // ("disk quota exceeded"), which would auto-retry a deterministic
        // failure — exclude the disk-context spellings.
        || (lower.contains("quota") && !disk_quota_context(&lower))
    {
        return ErrorCategory::RateLimit;
    }
    if lower.contains("timeout") || lower.contains("timed out") {
        return ErrorCategory::Timeout;
    }
    if contains_auth_keyword(&lower) {
        return ErrorCategory::Authentication;
    }
    // Network runs before Authorization: substring words like "denied"
    // also appear in network failures ("connection denied by firewall"),
    // and the Network category carries the retry/amber semantics those
    // need. Pure permission rejections ("Tool 'edit_file' denied by user")
    // carry no network keywords, so they still land in Authorization.
    if lower.contains("network")
        || lower.contains("dns")
        || lower.contains("temporarily unavailable")
        || TRANSPORT_FAILURE_PHRASES
            .iter()
            .any(|phrase| lower.contains(phrase))
        // Word-boundary matching (like the 429 check above): the padded
        // starts_with/ends_with/equality forms missed punctuation-adjacent
        // occurrences such as "HTTP 502:", "status=502", "(502)", or
        // "upstream:503", which then fell through to Internal and lost
        // the Network retry semantics.
        || contains_status_code(&lower, "502")
        || contains_status_code(&lower, "503")
        || contains_status_code(&lower, "504")
    {
        return ErrorCategory::Network;
    }
    if lower.contains("permission")
        || lower.contains("forbidden")
        || lower.contains("denied")
        || lower.contains("authorization")
        // Bare "authorized" as a whole token: IAM-style "user is not
        // authorized to perform" is a 403-class permission failure —
        // routing it to Authentication paired it with Critical +
        // fatal_auth and an API-key recovery hint for a permissions
        // problem.
        || contains_whole_token(&lower, "authorized")
    {
        return ErrorCategory::Authorization;
    }
    if lower.contains("parse") || lower.contains("syntax") || lower.contains("malformed") {
        return ErrorCategory::Parse;
    }
    if lower.contains("not found")
        || lower.contains("unavailable")
        || lower.contains("not available")
    {
        return ErrorCategory::State;
    }
    if lower.contains("tool") {
        return ErrorCategory::Tool;
    }

    ErrorCategory::Internal
}

impl From<ToolError> for ErrorEnvelope {
    fn from(value: ToolError) -> Self {
        match value {
            ToolError::InvalidInput { message } => Self::new(
                ErrorCategory::InvalidInput,
                ErrorSeverity::Error,
                false,
                "tool_invalid_input",
                message,
            ),
            ToolError::MissingField { field } => Self::new(
                ErrorCategory::InvalidInput,
                ErrorSeverity::Error,
                false,
                "tool_missing_field",
                format!("Missing required field: {field}"),
            ),
            ToolError::PathEscape { path } => Self::new(
                ErrorCategory::Authorization,
                ErrorSeverity::Error,
                false,
                "tool_path_escape",
                format!("Path escapes workspace: {}", path.display()),
            ),
            ToolError::ExecutionFailed { message } => Self::new(
                ErrorCategory::Tool,
                ErrorSeverity::Error,
                true,
                "tool_execution_failed",
                message,
            ),
            ToolError::Timeout { seconds } => Self::new(
                ErrorCategory::Timeout,
                ErrorSeverity::Warning,
                true,
                "tool_timeout",
                format!("Tool timed out after {seconds}s"),
            ),
            ToolError::NotAvailable { message } => Self::new(
                ErrorCategory::State,
                ErrorSeverity::Error,
                false,
                "tool_not_available",
                message,
            ),
            ToolError::PermissionDenied { message } => Self::new(
                ErrorCategory::Authorization,
                ErrorSeverity::Error,
                false,
                "tool_permission_denied",
                message,
            ),
            ToolError::Rejected { message } => Self::new(
                ErrorCategory::InvalidInput,
                ErrorSeverity::Warning,
                true,
                "tool_rejected",
                message,
            ),
        }
    }
}

/// Stream‑level error discriminated by origin.
///
/// Each variant maps to an `ErrorCategory` so the UI can render
/// stream‑specific icons or formatting. Not constructed anywhere today:
/// the turn loop's stream guards report these limits on their own path.
#[derive(Debug, Clone)]
pub enum StreamError {
    /// Stream stalled — no chunk received within the idle timeout.
    Stall { timeout_secs: u64 },
    /// Stream exceeded content size limit.
    Overflow { limit_bytes: usize },
    /// Stream exceeded wall‑clock duration limit.
    DurationLimit { limit_secs: u64 },
}

impl StreamError {
    /// Convert directly into an `ErrorEnvelope` for emission on the engine
    /// event channel. Stalls are warning-severity and recoverable; size and
    /// duration limits are errors (the user must restart the turn).
    #[must_use]
    pub fn into_envelope(self) -> ErrorEnvelope {
        match self {
            Self::Stall { timeout_secs } => ErrorEnvelope::new(
                ErrorCategory::Timeout,
                ErrorSeverity::Warning,
                true,
                "stream_stall",
                format!("Stream stalled: no data received for {timeout_secs}s, closing stream"),
            ),
            Self::Overflow { limit_bytes } => ErrorEnvelope::new(
                ErrorCategory::Internal,
                ErrorSeverity::Error,
                true,
                "stream_overflow",
                format!("Stream exceeded maximum content size of {limit_bytes} bytes, closing"),
            ),
            Self::DurationLimit { limit_secs } => ErrorEnvelope::new(
                ErrorCategory::Timeout,
                ErrorSeverity::Error,
                true,
                "stream_duration_limit",
                format!("Stream exceeded maximum duration of {limit_secs}s, closing"),
            ),
        }
    }
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stall { timeout_secs } => {
                write!(f, "Stream stalled after {timeout_secs}s idle")
            }
            Self::Overflow { limit_bytes } => {
                write!(f, "Stream exceeded {limit_bytes} bytes limit")
            }
            Self::DurationLimit { limit_secs } => {
                write!(f, "Stream exceeded {limit_secs}s duration limit")
            }
        }
    }
}

impl std::error::Error for StreamError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn classify(msg: &str) -> ErrorCategory {
        classify_error_message(msg)
    }

    #[test]
    fn invalid_input_catches_context_overflow_phrasings() {
        // Provider phrasing varies: DeepSeek/OpenAI/Anthropic/etc each
        // surface context-overflow as a slightly different string.
        // The classifier needs all of them on the same branch.
        for msg in [
            "This model's maximum context length is 1000000 tokens",
            "Error: context_length_exceeded",
            "Your prompt is too long for the current model",
            "You requested 100 tokens but the maximum is 65536",
            "request exceeds context window",
        ] {
            assert_eq!(
                classify(msg),
                ErrorCategory::InvalidInput,
                "expected InvalidInput for `{msg}`",
            );
        }
    }

    #[test]
    fn rate_limit_catches_429_and_quota_phrasings() {
        for msg in [
            "Rate limit reached for gpt-4",
            "Too Many Requests",
            "HTTP 429 from upstream",
            "429.",
            "Your quota has been exceeded",
        ] {
            assert_eq!(
                classify(msg),
                ErrorCategory::RateLimit,
                "expected RateLimit for `{msg}`",
            );
        }
        // Substring false positive: "1429" is a token count, not a status.
        assert_eq!(
            classify("response truncated to 1429 tokens"),
            ErrorCategory::Internal
        );
    }

    #[test]
    fn disk_quota_phrasings_are_not_rate_limited() {
        // Deterministic disk/storage quota failures must not get
        // RateLimit's auto-retry in the stream loop.
        for msg in [
            "disk quota exceeded",
            "quota limit reached on workspace storage",
            "write failed: filesystem quota exceeded",
        ] {
            assert_eq!(
                classify(msg),
                ErrorCategory::Internal,
                "expected Internal (not RateLimit) for `{msg}`",
            );
        }
    }

    #[test]
    fn timeout_catches_both_spellings() {
        assert_eq!(classify("connection timeout"), ErrorCategory::Timeout);
        assert_eq!(
            classify("request timed out after 30s"),
            ErrorCategory::Timeout
        );
    }

    #[test]
    fn authentication_beats_authorization_when_api_key_phrasing_is_used() {
        // "api key" landing on Authentication (not Authorization) keeps
        // the operator-facing message correct: the user needs to fix
        // their key, not their permissions.
        for msg in [
            "Invalid API key provided",
            "Authentication failed",
            "401 Unauthorized",
        ] {
            assert_eq!(
                classify(msg),
                ErrorCategory::Authentication,
                "expected Authentication for `{msg}`",
            );
        }
        // Hyphen/underscore compounds: '-' and '_' are separators (same
        // split as `contains_status_code`), so these still yield the
        // "auth"/"api key" tokens instead of one unmatchable compound.
        for msg in [
            "invalid auth_token",
            "auth-failure: token expired",
            "invalid api_key",
        ] {
            assert_eq!(
                classify(msg),
                ErrorCategory::Authentication,
                "expected Authentication for `{msg}`",
            );
        }
    }

    #[test]
    fn not_authorized_phrasing_classifies_as_authorization() {
        // "authorized" as a whole token: gateway/IAM-style "user is not
        // authorized to perform: …" is a 403-class permission failure and
        // lands on Authorization (Error severity, no API-key hint) — not
        // Authentication, whose Critical + fatal_auth pairing would block
        // the session over a permissions problem.
        for msg in [
            "user is not authorized to perform: dynamodb:GetItem",
            "caller is not authorized to execute this operation",
        ] {
            assert_eq!(
                classify(msg),
                ErrorCategory::Authorization,
                "expected Authorization for `{msg}`",
            );
        }
    }

    #[test]
    fn connection_phrasing_requires_transport_failure_shape() {
        // Deterministic misconfigurations must not get Network's retry
        // semantics just because they contain "connection".
        for msg in [
            "invalid connection string",
            "connection pool exhausted",
            "missing connection header",
        ] {
            assert_ne!(
                classify(msg),
                ErrorCategory::Network,
                "expected non-Network for `{msg}`",
            );
        }
        for msg in [
            "connection refused",
            "connection reset by peer",
            "failed to connect to upstream",
        ] {
            assert_eq!(
                classify(msg),
                ErrorCategory::Network,
                "expected Network for `{msg}`",
            );
        }
    }

    #[test]
    fn network_denied_phrasing_beats_authorization_substrings() {
        // Network runs before Authorization: "denied" also appears in
        // network failures, which need the Network retry semantics.
        // Pure permission rejections keep landing in Authorization (see
        // `authorization_catches_forbidden_and_denied`).
        for msg in [
            "connection denied by firewall",
            "network access to host denied",
        ] {
            assert_eq!(
                classify(msg),
                ErrorCategory::Network,
                "expected Network for `{msg}`",
            );
        }
    }

    #[test]
    fn authorization_catches_forbidden_and_denied() {
        for msg in [
            "403 Forbidden",
            "Permission denied for resource",
            "Tool 'edit_file' denied by user",
            "authorization failed for scope read:org",
        ] {
            assert_eq!(
                classify(msg),
                ErrorCategory::Authorization,
                "expected Authorization for `{msg}`",
            );
        }
        // Substring false positive: "author"/"authoring" is not an auth error.
        assert_eq!(
            classify("file author mismatch after rewrite"),
            ErrorCategory::Internal
        );
    }

    #[test]
    fn network_catches_dns_connection_5xx() {
        for msg in [
            "Network is unreachable",
            "Connection reset by peer",
            "DNS resolution failed for api.deepseek.com",
            "503 Service Unavailable",
            "Upstream returned 502 Bad Gateway",
            "Service temporarily unavailable",
        ] {
            assert_eq!(
                classify(msg),
                ErrorCategory::Network,
                "expected Network for `{msg}`",
            );
        }
        // Edge-case precedence: "504 Gateway Timeout" mentions both
        // a 504 status code AND the word "timeout". The classifier
        // picks Timeout, which is correct — the operator-actionable
        // category for a 504 is "wait and retry" (Timeout semantics)
        // rather than "DNS / connection broken" (Network semantics).
        assert_eq!(
            classify("504 Gateway Timeout"),
            ErrorCategory::Timeout,
            "504 with the literal word `timeout` resolves as Timeout, not Network"
        );
    }

    #[test]
    fn parse_catches_syntax_and_malformed_json() {
        for msg in [
            "Failed to parse response JSON",
            "Syntax error in tool arguments",
            "Malformed event from stream",
        ] {
            assert_eq!(
                classify(msg),
                ErrorCategory::Parse,
                "expected Parse for `{msg}`",
            );
        }
    }

    #[test]
    fn state_catches_not_found_and_unavailable() {
        for msg in [
            "Session not found",
            "Model is unavailable for this provider",
            "Endpoint not available in this region",
        ] {
            assert_eq!(
                classify(msg),
                ErrorCategory::State,
                "expected State for `{msg}`",
            );
        }
    }

    #[test]
    fn tool_is_a_low_priority_catchall_for_tool_keyword() {
        // The Tool branch is the last keyword check before falling
        // through to Internal. Anything mentioning "tool" that didn't
        // match an earlier category should land here.
        assert_eq!(
            classify("Tool returned non-zero exit status"),
            ErrorCategory::Tool,
        );
    }

    #[test]
    fn unknown_messages_fall_through_to_internal() {
        for msg in [
            "Something exploded",
            "panic at the disco",
            "u-200 something happened",
            "",
        ] {
            assert_eq!(
                classify(msg),
                ErrorCategory::Internal,
                "expected Internal for `{msg}`",
            );
        }
    }

    #[test]
    fn classifier_is_case_insensitive() {
        // The function lowercases internally — every category must
        // match regardless of input casing.
        assert_eq!(classify("RATE LIMIT EXCEEDED"), ErrorCategory::RateLimit);
        assert_eq!(classify("TimeOut"), ErrorCategory::Timeout);
        assert_eq!(classify("UNAUTHORIZED"), ErrorCategory::Authentication);
    }

    #[test]
    fn precedence_invalid_input_beats_tool() {
        // A "context length" tool error should classify as
        // InvalidInput, not Tool — InvalidInput is the more actionable
        // category (the user needs to shorten their prompt; "tool
        // failure" wouldn't tell them that).
        assert_eq!(
            classify("tool returned: maximum context length is 1000000"),
            ErrorCategory::InvalidInput,
        );
    }

    #[test]
    fn precedence_timeout_beats_network() {
        // A timeout that mentions a network call should still classify
        // as Timeout — the retry policy for timeouts is gentler than
        // for outright network failures.
        assert_eq!(
            classify("network call timed out after 30s"),
            ErrorCategory::Timeout,
        );
    }

    #[test]
    fn precedence_rate_limit_beats_authentication() {
        // A 429 can name the key or an auth token, so it matches both
        // branches: RateLimit's retry semantics (back off + retry) are what
        // the operator actually wants, not an auth failure.
        for msg in [
            "Rate limit reached for API key tier 1",
            "429 Too Many Requests for oauth client",
        ] {
            assert_eq!(
                classify(msg),
                ErrorCategory::RateLimit,
                "expected RateLimit for `{msg}`",
            );
        }
    }

    #[test]
    fn classifier_handles_unicode_safely() {
        // Unicode shouldn't trip the lowercase step or the keyword
        // scan — Chinese/Japanese error messages from
        // OpenAI-compatible providers go through the same path.
        assert_eq!(
            classify("\u{8d85}\u{51fa}\u{6700}\u{5927}\u{4e0a}\u{4e0b}\u{6587} context length"),
            ErrorCategory::InvalidInput,
        );
        // Pure-Chinese messages with no keyword match land on Internal.
        assert_eq!(
            classify("\u{4e0d}\u{77e5}\u{9053}\u{600e}\u{4e48}\u{56de}\u{4e8b}"),
            ErrorCategory::Internal,
        );
    }

    #[test]
    fn error_envelope_display_includes_severity_code_message() {
        let env = ErrorEnvelope::new(
            ErrorCategory::Network,
            ErrorSeverity::Warning,
            true,
            "net_transient",
            "DNS resolution failed",
        );
        assert_eq!(
            format!("{env}"),
            "[warning] net_transient: DNS resolution failed"
        );
    }

    #[test]
    fn error_category_display_round_trips_via_snake_case() {
        // The snake_case labels are what crosses the wire / hits logs;
        // pin them so a future rename doesn't silently shift consumer
        // contracts.
        assert_eq!(format!("{}", ErrorCategory::Network), "network");
        assert_eq!(format!("{}", ErrorCategory::RateLimit), "rate_limit");
        assert_eq!(format!("{}", ErrorCategory::InvalidInput), "invalid_input");
        assert_eq!(format!("{}", ErrorSeverity::Critical), "critical");
    }

    #[test]
    fn classify_never_pairs_critical_with_recoverable() {
        // Every Critical envelope must be non-recoverable — same pairing
        // the typed constructors (`fatal_auth`, the `From<LlmError>` auth
        // arm) enforce.
        for recoverable in [true, false] {
            let envelope = ErrorEnvelope::classify("Invalid API key provided", recoverable);
            assert_eq!(envelope.category, ErrorCategory::Authentication);
            if recoverable {
                assert_ne!(envelope.severity, ErrorSeverity::Critical);
            } else {
                assert_eq!(envelope.severity, ErrorSeverity::Critical);
            }
            // `classify` codes are category labels, not stable identifiers.
            assert_eq!(envelope.code, "authentication");
        }
    }

    #[test]
    fn rate_limited_envelope_keeps_retry_after_hint() {
        let envelope = ErrorEnvelope::from(LlmError::RateLimited {
            message: "Too many requests".to_string(),
            retry_after: Some(std::time::Duration::from_secs(7)),
        });
        assert_eq!(envelope.code, "llm_rate_limited");
        assert!(envelope.message.contains("retry after"));

        let no_hint = ErrorEnvelope::from(LlmError::RateLimited {
            message: "Too many requests".to_string(),
            retry_after: None,
        });
        assert_eq!(no_hint.message, "Too many requests");
    }
}
