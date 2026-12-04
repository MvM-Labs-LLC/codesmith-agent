//! Events emitted by the core engine to the UI.
//!
//! These events flow from the engine to the frontend via a channel,
//! enabling non-blocking, real-time updates.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;

use crate::background_task::{BackgroundTaskNotification, BackgroundTaskType};
use crate::coherence::CoherenceState;
use crate::error_taxonomy::ErrorEnvelope;
use crate::models::{Message, SystemPrompt, Tool, Usage};
use crate::telemetry::{RedactedAnalyticsMetadata, VerifiedAnalyticsMetadata};
use crate::user_input::UserInputRequest;
use codesmith_tools::{ToolError, ToolResult};

/// Final status for a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOutcomeStatus {
    Completed,
    Interrupted,
    Failed,
}

/// Verdict of a result-claim verification re-run (P3-8). One typed
/// definition shared by the emitter (`engine::result_verifier`), this event,
/// and the evolution log — producers and consumers cannot drift apart on a
/// typo'd string. `as_str` is the wire vocabulary used by the injected
/// runtime-event message and the jsonl log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResultVerdict {
    VerifiedPass,
    VerifiedFail,
    /// The re-run itself did not complete (timeout / cancellation / sandbox
    /// denial / tool unavailable) — never reported as pass or fail.
    VerifyError,
    /// The claim had no verification-class command behind it.
    Unsubstantiated,
}

impl ResultVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            ResultVerdict::VerifiedPass => "verified-pass",
            ResultVerdict::VerifiedFail => "verified-fail",
            ResultVerdict::VerifyError => "verify-error",
            ResultVerdict::Unsubstantiated => "unsubstantiated",
        }
    }
}

/// Failure taxonomy attached to non-pass verdicts. Same sharing rationale as
/// [`ResultVerdict`]; `as_str` matches the injected-message vocabulary
/// (`test-failure` / `build-failure` / `verify-error` /
/// `unsubstantiated-claim`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResultFailureType {
    TestFailure,
    BuildFailure,
    VerifyError,
    UnsubstantiatedClaim,
}

impl ResultFailureType {
    pub fn as_str(self) -> &'static str {
        match self {
            ResultFailureType::TestFailure => "test-failure",
            ResultFailureType::BuildFailure => "build-failure",
            ResultFailureType::VerifyError => "verify-error",
            ResultFailureType::UnsubstantiatedClaim => "unsubstantiated-claim",
        }
    }
}

/// Compact per-request envelope summary (event-sourcing slice 5). Built
/// from the final `MessageRequest` at the `on_llm_start` seam — after every
/// extension transform — so any step's provider envelope is reconstructable
/// from the event log.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LlmRequestSummary {
    pub model: String,
    pub max_tokens: u32,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    /// DeepSeek reasoning-effort tier ("off" | "low" | "medium" | "high" | "max").
    pub reasoning_effort: Option<String>,
    /// How many transcript messages this request carried (the slicing fact).
    pub message_count: usize,
    /// How many tools the request advertised.
    pub tool_count: usize,
    pub stream: bool,
}

impl LlmRequestSummary {
    /// Build from the final outgoing request.
    #[must_use]
    pub fn from_request(request: &codesmith_agent::models::MessageRequest) -> Self {
        Self {
            model: request.model.clone(),
            max_tokens: request.max_tokens,
            temperature: request.temperature,
            top_p: request.top_p,
            reasoning_effort: request.reasoning_effort.clone(),
            message_count: request.messages.len(),
            tool_count: request.tools.as_ref().map_or(0, Vec::len),
            stream: request.stream.unwrap_or(false),
        }
    }
}

/// Events emitted by the engine to update the UI.
#[derive(Debug, Clone)]
pub enum Event {
    // === Streaming Events ===
    /// A new message block has started
    MessageStarted {
        #[allow(dead_code)]
        index: usize,
    },

    /// Incremental text content delta
    MessageDelta {
        #[allow(dead_code)]
        index: usize,
        content: String,
    },

    /// Message block completed
    MessageComplete {
        #[allow(dead_code)]
        index: usize,
    },

    /// Thinking block started
    ThinkingStarted {
        #[allow(dead_code)]
        index: usize,
    },

    /// Incremental thinking content delta
    ThinkingDelta {
        #[allow(dead_code)]
        index: usize,
        content: String,
    },

    /// Thinking block completed
    ThinkingComplete {
        #[allow(dead_code)]
        index: usize,
    },

    // === Tool Events ===
    /// Tool call initiated
    ToolCallStarted {
        id: String,
        name: String,
        input: Value,
    },

    /// Tool execution progress for long-running tools: a checkpoint of new
    /// output (`exec_shell` / `exec_shell_wait` while the command runs),
    /// produced by `callback_bridge::RunnerProgressSink`. `id` is the shell
    /// task id. Best-effort: a full UI channel drops it.
    ToolCallProgress { id: String, output: String },

    /// Tool call completed
    ToolCallComplete {
        id: String,
        name: String,
        result: Result<ToolResult, ToolError>,
    },

    // === Turn Lifecycle ===
    /// A new turn has started. `synthesized` is `true` when the engine
    /// started it on its own — an idle wake or a goal round — rather than
    /// for a host's `Op::SendMessage`; a host that pairs its own request
    /// with "the next turn" (ACP's prompt outcome) skips synthesized ones.
    TurnStarted { turn_id: String, synthesized: bool },

    /// Event-sourcing slice 5 — one per provider request (LLM step): the
    /// compact request-envelope facts the turn-level record does not carry
    /// (sampling parameters, message/tool counts, slicing). Messages live
    /// in the transcript and the tool catalog rides the turn record — the
    /// event log stays deduplicated. Emitted from the `on_llm_start`
    /// callback (once per step; transparent retries happen inside a step).
    LlmRequest { summary: LlmRequestSummary },

    /// The turn is complete (no more tool calls)
    TurnComplete {
        usage: Usage,
        status: TurnOutcomeStatus,
        error: Option<String>,
        /// Tool catalog sent with this turn's model request.
        tool_catalog: Option<Vec<Tool>>,
        /// API base URL used by this turn's client.
        base_url: Option<String>,
        /// Model name carried by this turn's stream `MessageStart` frame.
        /// `None` when the turn never got a response or the frame carries
        /// none. In practice it repeats the requested id; a gateway alias is
        /// labelled through `[providers.<id>] display_model`.
        reported_model: Option<String>,
        /// Failed-attempt records produced by this turn's model rounds
        /// (round-3 TODO-42) — log-only bookkeeping the REPL persists onto
        /// `SavedSession::failed_attempts`; never enters a model request.
        /// Empty for turn completions without a failing model round
        /// (compaction commands, early config failures, synthesized events).
        failed_attempts: Vec<codesmith_session::store::AttemptRecord>,
    },

    /// Context compaction started.
    CompactionStarted {
        id: String,
        auto: bool,
        message: String,
    },

    /// Context compaction completed.
    CompactionCompleted {
        id: String,
        auto: bool,
        message: String,
        /// Number of messages before compaction.
        #[allow(dead_code)]
        messages_before: Option<usize>,
        /// Number of messages after compaction.
        #[allow(dead_code)]
        messages_after: Option<usize>,
    },

    /// Context purge started.
    PurgeStarted {
        /// Status message for display.
        message: String,
    },

    /// Context purge completed.
    PurgeCompleted {
        /// Number of messages before purge.
        messages_before: usize,
        /// Number of messages after purge.
        messages_after: usize,
        /// How many messages were removed.
        removed_count: usize,
        /// How many replace operations were applied.
        replaced_count: usize,
        /// Summary message for display.
        message: String,
    },

    /// Context purge failed.
    PurgeFailed { message: String },

    /// Context compaction failed.
    CompactionFailed {
        id: String,
        auto: bool,
        message: String,
    },

    /// Checkpoint-restart cycle boundary advanced (issue #124). The previous
    /// cycle has already been archived to disk; the engine has swapped its
    /// in-memory message buffer for the seed messages of cycle `to`.
    /// Carries the full briefing record so the UI can populate
    /// `app.cycle_briefings` for `/cycle <n>`.
    CycleAdvanced {
        from: u32,
        to: u32,
        briefing: crate::cycle_manager::CycleBriefing,
    },

    /// Capacity decision telemetry.
    #[allow(dead_code)]
    CapacityDecision {
        session_id: VerifiedAnalyticsMetadata,
        turn_id: VerifiedAnalyticsMetadata,
        h_hat: f64,
        c_hat: f64,
        slack: f64,
        min_slack: f64,
        violation_ratio: f64,
        p_fail: f64,
        risk_band: VerifiedAnalyticsMetadata,
        action: VerifiedAnalyticsMetadata,
        cooldown_blocked: bool,
        reason: VerifiedAnalyticsMetadata,
    },

    /// Capacity intervention telemetry.
    #[allow(dead_code)]
    CapacityIntervention {
        session_id: VerifiedAnalyticsMetadata,
        turn_id: VerifiedAnalyticsMetadata,
        action: VerifiedAnalyticsMetadata,
        before_prompt_tokens: usize,
        after_prompt_tokens: usize,
        compaction_size_reduction: usize,
        // `replay_outcome` embeds summarized tool outputs (e.g.
        // "output_mismatch: original='...' replay='...'") which may carry
        // code or file content, so it CANNOT be honestly marked
        // `VerifiedAnalyticsMetadata`. It is run through
        // `RedactedAnalyticsMetadata::redact` at the construction site
        // (Plan 06 / 6.3) so only the sanitized value reaches the sink.
        replay_outcome: Option<RedactedAnalyticsMetadata>,
        replan_performed: bool,
    },

    /// Capacity memory persistence failure telemetry.
    #[allow(dead_code)]
    CapacityMemoryPersistFailed {
        session_id: VerifiedAnalyticsMetadata,
        turn_id: VerifiedAnalyticsMetadata,
        action: VerifiedAnalyticsMetadata,
        // `error` is a summarized IO-error string which may include path
        // fragments, so it CANNOT be honestly marked
        // `VerifiedAnalyticsMetadata`. It is run through
        // `RedactedAnalyticsMetadata::redact` at the construction site
        // (Plan 06 / 6.3) so only the sanitized value reaches the sink.
        error: RedactedAnalyticsMetadata,
    },

    /// Plain-language session coherence state.
    CoherenceState {
        state: CoherenceState,
        label: String,
        description: String,
        reason: String,
    },

    // === Sub-Agent Events ===
    /// A sub-agent has been spawned
    AgentSpawned { id: String, prompt: String },

    /// Sub-agent progress update
    AgentProgress { id: String, status: String },

    /// Sub-agent completed
    AgentComplete { id: String, result: String },

    /// Structured sub-agent mailbox envelope (issue #128). Carries the
    /// monotonic seq + the typed `MailboxMessage` so the UI can route each
    /// envelope to the correct in-transcript card.
    SubAgentMailbox {
        seq: u64,
        message: crate::mailbox::MailboxMessage,
    },

    // === System Events ===
    /// An error occurred
    Error {
        envelope: ErrorEnvelope,
        #[allow(dead_code)]
        recoverable: bool,
    },

    /// Status message for UI display
    Status { message: String },

    /// Request user approval for a tool call
    ApprovalRequired {
        id: String,
        tool_name: String,
        description: String,
        /// Tool parameters for approval display. Carried on the event so the
        /// frontend does not need to reconstruct them from `pending_tool_uses`.
        input: Value,
        /// Exact-argument fingerprint, used to scope *denials* (#1617).
        approval_key: String,
        /// Lossy / arity-aware fingerprint, used to scope *approvals* so an
        /// "approve for session" covers later flag variants (v0.8.37).
        approval_grouping_key: String,
        /// The model's explanation of intent before invoking write tools (#2381).
        /// Displayed in the approval view so users understand *why* the change
        /// is being made before reviewing *what* will change.
        intent_summary: Option<String>,
    },

    /// Request user input for a tool call
    UserInputRequired {
        id: String,
        request: UserInputRequest,
    },

    /// A tool call targets `path`, which lies outside the workspace and is not
    /// trusted: the host decides, instead of the engine refusing outright.
    /// Allowing it makes the engine grant the path for this turn (so the call
    /// runs); allowing it "always" additionally persists it to the workspace
    /// trust list — that write is the host's, since only it knows which answer
    /// the user gave. A refusal leaves the call refused. Answered through the
    /// approval channel by tool-call id, exactly like
    /// [`Event::ApprovalRequired`].
    PathAccessRequired {
        id: String,
        tool_name: String,
        path: PathBuf,
    },

    /// Authoritative API conversation state from the engine session.
    ///
    /// The UI receives granular display events, but those are not always a
    /// lossless representation of the API transcript. DeepSeek can emit
    /// reasoning directly followed by tool calls without a visible assistant
    /// text block, and that assistant message still has to be persisted for
    /// later `reasoning_content` replay.
    ///
    /// `messages` is an Arc-shared snapshot from the session's `AppendLog`:
    /// the engine emits this after every appended message, so an owned
    /// `Vec` deep-copied the whole transcript each time.
    SessionUpdated {
        session_id: String,
        messages: Arc<Vec<Message>>,
        system_prompt: Option<SystemPrompt>,
        model: String,
        workspace: PathBuf,
    },

    /// A call ran and came back sandbox-denied while the turn auto-approves:
    /// the engine parks it on the approval channel until the host answers —
    /// `deny_tool_call` leaves the call refused, `retry_tool_with_policy`
    /// re-runs it with the host's policy. In any other posture no such event
    /// exists: the sandbox's refusal is simply the tool result. The decision
    /// is the host's (the CLI strips catastrophic commands and widens the
    /// sandbox only under the trust / YOLO opt-in). `command` is the call's
    /// own `command` input for a shell tool, `None` for anything else;
    /// `denial_reason` is the tool's own denial line.
    ElevationRequired {
        tool_id: String,
        tool_name: String,
        command: Option<String>,
        denial_reason: String,
        blocked_network: bool,
        blocked_write: bool,
    },

    // === Prefix-Cache Stability Events ===
    /// The prefix (system prompt + tool specs) changed between turns,
    /// which invalidates DeepSeek's KV prefix cache. Carries diagnostics
    /// for the frontend to surface.
    PrefixCacheChange {
        /// Human-readable description of what changed.
        description: String,
        /// Whether the system prompt component changed.
        system_prompt_changed: bool,
        /// Whether the tool set component changed.
        tools_changed: bool,
        /// Overall prefix stability percentage (100 = fully stable).
        stability_pct: u32,
        /// True when the prefix actually changed (cache invalidated).
        /// False for routine stable-check heartbeats.
        changed: bool,
        /// Current pinned prefix combined hash (SHA-256, 64 hex chars).
        /// Carried so `/cache stats` can surface it without reaching
        /// into the engine's PrefixStabilityManager.
        pinned_combined_hash: String,
    },

    /// Result claim verification verdict (P3-8) — the post-turn checker
    /// re-ran a verification-class command the model executed during the
    /// finished turn (or found no such command behind the claim) and
    /// recorded the outcome. The verdict is also appended to the
    /// transcript as a synthetic runtime_event message before the next
    /// request; this event lets the UI surface it immediately as a toast.
    ResultVerification {
        verdict: ResultVerdict,
        /// The matched claim phrase (e.g. "测试通过").
        claim: String,
        /// The re-run command, when one was found.
        command: Option<String>,
        /// Exit code of the re-run, when it produced one.
        exit_code: Option<i64>,
        /// Failure taxonomy for non-pass verdicts; absent on a pass.
        failure_type: Option<ResultFailureType>,
    },

    /// A sanctioned wholesale transcript replacement landed in the session's
    /// `AppendLog` (#2264 Phase 2) — compaction, overflow recovery, `/edit`
    /// rollback, session restore, cycle reseeds. Each busts the KV prefix
    /// cache *by design*; this event names the culprit so `/cache zones`
    /// can show "why did my cache reset" instead of leaving it a mystery.
    TranscriptRebuilt {
        /// Human-readable rebuild reason (e.g. "manual compaction (/compact)",
        /// "runtime: micro-compact") — `RebuildReason`'s Display.
        reason: String,
        /// Transcript length before the rebuild.
        before: usize,
        /// Transcript length after the rebuild.
        after: usize,
    },

    // === Background Task Events ===
    /// A background task has been registered and started.
    #[allow(dead_code)]
    BackgroundTaskStarted {
        id: String,
        task_type: BackgroundTaskType,
        description: String,
    },

    /// Background task notification ready for injection into
    /// the conversation as a synthetic message.
    #[allow(dead_code)]
    BackgroundTaskNotification {
        notification: BackgroundTaskNotification,
    },
}

impl Event {
    /// Create an error event from a categorized envelope. The envelope's own
    /// `recoverable` flag controls whether the UI flips into offline mode.
    pub fn error(envelope: ErrorEnvelope) -> Self {
        let recoverable = envelope.recoverable;
        Event::Error {
            envelope,
            recoverable,
        }
    }

    /// Create a new status event
    pub fn status(message: impl Into<String>) -> Self {
        Event::Status {
            message: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hand-maintained `as_str` tables and the serde kebab-case wire
    /// form are two copies of the same vocabulary — pin their equivalence
    /// so they cannot drift apart and desync the jsonl log (serde form)
    /// from the injected runtime-event messages and stats histogram keys
    /// (`as_str` form).
    #[test]
    fn as_str_matches_serde_wire_form() {
        for verdict in [
            ResultVerdict::VerifiedPass,
            ResultVerdict::VerifiedFail,
            ResultVerdict::VerifyError,
            ResultVerdict::Unsubstantiated,
        ] {
            assert_eq!(
                serde_json::to_value(verdict).unwrap(),
                serde_json::json!(verdict.as_str()),
                "ResultVerdict::{verdict:?}: as_str and serde form diverged"
            );
        }
        for failure_type in [
            ResultFailureType::TestFailure,
            ResultFailureType::BuildFailure,
            ResultFailureType::VerifyError,
            ResultFailureType::UnsubstantiatedClaim,
        ] {
            assert_eq!(
                serde_json::to_value(failure_type).unwrap(),
                serde_json::json!(failure_type.as_str()),
                "ResultFailureType::{failure_type:?}: as_str and serde form diverged"
            );
        }
    }

    /// Finding 5a: the safe analytics fields of capacity events are
    /// `VerifiedAnalyticsMetadata` (ids + enum-derived labels + controlled
    /// `reason`), which forces conscious construction and still renders via
    /// `Display` for the frontend's `format!("{action}")` call sites.
    #[test]
    fn capacity_decision_safe_fields_render_via_display() {
        let ev = Event::CapacityDecision {
            session_id: VerifiedAnalyticsMetadata::verified("sess-ephemeral"),
            turn_id: VerifiedAnalyticsMetadata::verified("turn-1"),
            h_hat: 1.0,
            c_hat: 0.5,
            slack: 0.5,
            min_slack: 0.2,
            violation_ratio: 0.0,
            p_fail: 0.1,
            risk_band: VerifiedAnalyticsMetadata::verified("low"),
            action: VerifiedAnalyticsMetadata::verified("none"),
            cooldown_blocked: false,
            reason: VerifiedAnalyticsMetadata::verified("low_risk_no_intervention"),
        };
        match ev {
            Event::CapacityDecision {
                session_id,
                risk_band,
                action,
                reason,
                ..
            } => {
                assert_eq!(format!("{session_id}"), "sess-ephemeral");
                assert_eq!(format!("{risk_band}"), "low");
                assert_eq!(format!("{action}"), "none");
                assert_eq!(format!("{reason}"), "low_risk_no_intervention");
            }
            _ => unreachable!("constructed as CapacityDecision"),
        }
    }

    /// The path/code-bearing fields (`replay_outcome`, `error`) are typed as
    /// `RedactedAnalyticsMetadata`: they embed summarized tool output / IO
    /// errors that cannot be honestly marked `VerifiedAnalyticsMetadata`, so
    /// they are sanitized via `redact` at the construction site (Plan 06/6.3).
    #[test]
    fn capacity_intervention_replay_outcome_is_redacted() {
        let ev = Event::CapacityIntervention {
            session_id: VerifiedAnalyticsMetadata::verified("sess-ephemeral"),
            turn_id: VerifiedAnalyticsMetadata::verified("turn-1"),
            action: VerifiedAnalyticsMetadata::verified("replay"),
            before_prompt_tokens: 1000,
            after_prompt_tokens: 800,
            compaction_size_reduction: 200,
            replay_outcome: Some(RedactedAnalyticsMetadata::redact(
                "output_mismatch: original='fn main(){}'",
            )),
            replan_performed: false,
        };
        match ev {
            Event::CapacityIntervention { replay_outcome, .. } => {
                let outcome = replay_outcome.expect("replay_outcome present");
                let s = outcome.as_str();
                assert!(s.contains("output_mismatch"), "got: {s}");
                // the quoted code span must be scrubbed by `redact`.
                assert!(!s.contains("fn main()"), "code leaked through redact: {s}");
            }
            _ => unreachable!("constructed as CapacityIntervention"),
        }
    }
}
