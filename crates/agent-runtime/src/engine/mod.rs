//! Core engine for `DeepSeek` CLI.
//!
//! The engine handles all AI interactions in a background task,
//! communicating with the UI via channels. This enables:
//! - Non-blocking UI during API calls
//! - Real-time streaming updates
//! - Proper cancellation support
//! - Tool execution orchestration

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::SystemTime;

use anyhow::Result;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tokio::sync::{Mutex as AsyncMutex, Notify, RwLock, mpsc};
use tokio_util::sync::CancellationToken;

use crate::background_task::BackgroundTaskStatus;
use crate::compaction::session_memory_compact::{
    session_memory_compact, should_use_session_memory_compact,
};
use crate::compaction::{
    CompactionEnhancements, SessionMemorySidecar, compact_messages_safe, merge_system_prompts,
    should_compact,
};
use crate::config_types::ApiProvider;
use crate::cycle_manager::{
    CycleBriefing, archive_cycle, build_seed_messages, cycle_trigger_floor,
    estimate_briefing_tokens, produce_briefing, should_advance_cycle,
};
use crate::error_taxonomy::{ErrorCategory, ErrorEnvelope};
use crate::features::Feature;
use crate::hooks::HookContext;
use crate::llm_client::LlmClientHandle;
use crate::mcp::McpPool;
use crate::mode::AppMode;
use crate::models::{ContentBlock, ImageSource, Message, SystemPrompt, Tool, Usage};
use crate::prompts;
use crate::purge::{emit_purge_completed, emit_purge_failed, emit_purge_started, run_purge};
use crate::subagent::SubAgentCompletion;
use crate::tool_state::goal::SharedGoalState;
use crate::tools::spec::{ApprovalRequirement, ToolError, ToolResult};
use crate::utils::spawn_supervised;
use codesmith_session::zones::RebuildReason;

use self::idle_wake::rebind_posture;
use super::capacity::{
    CapacityController, CapacityDecision, CapacityObservationInput, CapacitySnapshot,
    GuardrailAction, ReplayOutcome, RiskBand, TargetedRefreshOutcome,
};
use super::capacity_memory::{
    CanonicalState, CapacityMemoryRecord, ReplayInfo, append_capacity_record,
    load_last_k_capacity_records, new_record_id, now_rfc3339,
};
use super::coherence::{CoherenceSignal, CoherenceState, next_coherence_state};
use super::events::{Event, TurnOutcomeStatus};
use super::ops::{Op, TurnPosture};
use super::session::Session;
use super::turn::{TurnContext, TurnToolCall, post_turn_snapshot, pre_turn_snapshot};

// === Types ===

/// Re-export of the engine configuration type
/// (canonical home: `codesmith_agent_runtime::engine_config`).
pub use crate::engine_config::EngineConfig;

/// Host-services trait in scope so the engine body can call
/// `self.host.lsp()` / `self.host.bg_registry()` / `self.host.subagents()`
/// etc. (impl lives in `runtime_traits`).
/// `TurnDispatchRequest` is the portable contract for the per-turn
/// tool-dispatcher factory; `SpawnSubAgentRequest` / `StructuredStateRequest`
/// for the spawn / cycle-state factories.
use crate::host_services::{
    HostServices, SpawnSubAgentRequest, StructuredStateRequest, TurnDispatchPlan,
    TurnDispatchRequest,
};

// Framework-core executor seam (slice 20 §E). `HostAgentExecutor` is the
// production `AgentExecutor` impl that absorbs the 10 in-loop guardrails; the
// four probe structs carry the host-coupled collaborators (LSP, compaction,
// capacity, sub-agent). `CallbackBridge` + `SessionChatHistory` close the
// framework ↔ host bridge. `AgentExecutor` (trait) is in scope so `.run()`
// resolves on the executor. The main turn is invoked through
// `Arc<dyn AgentExecutor>`, so the engine itself is the seam's consumer.
use crate::callback_bridge::CallbackBridge;
use crate::session_history::SessionChatHistory;
use codesmith_agent::callback::{Callback, StopReason};
use codesmith_agent::executor::{AgentExecutor, AgentExecutorConfig};
use codesmith_agent::tools::ToolSet;
use host_executor::{LspProbe, ReinjectProbe, TurnMetaProbe};

/// Prefix of every engine-injected runtime-event user message (verdict
/// flushes, deliverables notes, sub-agent completions). The VerifyAndReplan
/// reset and any other "latest user message" extraction must treat messages
/// starting with this prefix as runtime data, never as the user's
/// instruction — the engine appends these notes after the real query.
pub(crate) const RUNTIME_EVENT_PREFIX: &str = "<codesmith:runtime_event";

/// Reason the active turn was cancelled. The token from `tokio_util`
/// does not carry a cause, so the engine keeps a sibling latch
/// (`Engine::cancel_reason`, shared with `EngineHandle`) that the
/// turn-boundary commit reads to name who interrupted a response.
///
/// Known limitation: there is no pre-emption cause — no path cancels a
/// running turn because a new one started (queued input waits for the
/// turn to end), so none is modelled; add one with its first producer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    /// User-initiated cancel (Ctrl+C, Esc, ACP `session/cancel`).
    User,
    /// Out-of-process client cancel (runtime API turn interrupt — task
    /// manager stops ride the same path).
    External,
    /// The harness tore the turn down (ACP session close, the ACP turn
    /// wall-clock deadline).
    Internal,
}

impl CancelReason {
    /// The marker appended to the text an interrupted response had already
    /// shown the user, so the next request tells the model why it stopped.
    #[must_use]
    pub fn interruption_marker(self) -> &'static str {
        match self {
            Self::User => "[Response interrupted by the user.]",
            Self::External => "[Response interrupted: cancelled by an external client.]",
            Self::Internal => "[Response interrupted: the session shut down.]",
        }
    }
}

/// Run user input through the extension `Input` waterfall and return the
/// text the handlers left (round-9 TODO-62) — the one place every user-input
/// intake applies the seam: the submitted turn text (`handle_send_message`,
/// before the user message is composed), every mid-turn steer
/// (`HostAgentExecutor::push_steer_message`), and the executor's own seed
/// when it seeds the transcript (embeds). Dispatched at `scope` — the
/// turn's own (a sub-agent's follow-up input meets its agent-type scope,
/// where dylib-origin handlers are skipped). `None` (no extension runtime)
/// returns `text` unchanged.
pub(crate) async fn input_through_extensions(
    runner: Option<&Arc<codesmith_extensions::ExtensionRunner>>,
    scope: codesmith_agent::extension::Scope,
    text: String,
) -> String {
    let Some(runner) = runner else {
        return text;
    };
    let out = runner
        .emit_scoped(
            scope,
            codesmith_agent::extension::ExtensionEvent::Input(
                codesmith_agent::extension::InputEvent { text: text.clone() },
            ),
        )
        .await;
    match out.event {
        codesmith_agent::extension::ExtensionEvent::Input(event) => event.text,
        _ => text,
    }
}

/// The assistant message committing an interrupted response: the text the
/// user saw plus the reason marker (a generic one when no reason was latched).
pub(crate) fn interrupted_response_message(text: &str, reason: Option<CancelReason>) -> Message {
    let marker = reason.map_or("[Response interrupted.]", CancelReason::interruption_marker);
    Message {
        role: "assistant".to_string(),
        content: vec![ContentBlock::Text {
            text: format!("{}\n\n{marker}", text.trim_end()),
            cache_control: None,
        }],
    }
}

/// One mid-turn steer payload: the user text plus the store paths of any
/// admitted images. Text-only callers build it from a `String` /
/// `&str`; the runtime API's steer route admits attachments through the
/// same intake a turn's opening message uses and hands the image store
/// paths here, so a steer reaches the model in the same wire shape
/// (`[turn_meta, text, image…]`). Known limitation: image paths riding a
/// steer are appended to the transcript message but are NOT recorded in
/// the session's recent-media list — the post-compaction attachment
/// re-inject does not re-send them (a turn's opening message records them
/// via `Session::record_media_attachments`; see `engine/turn/seams.rs`).
#[derive(Debug, Clone)]
pub struct SteerInput {
    pub text: String,
    pub image_paths: Vec<std::path::PathBuf>,
}

impl From<String> for SteerInput {
    fn from(text: String) -> Self {
        Self {
            text,
            image_paths: Vec::new(),
        }
    }
}

impl From<&str> for SteerInput {
    fn from(text: &str) -> Self {
        Self::from(text.to_string())
    }
}

/// The core engine that processes operations and emits events
pub struct Engine {
    pub config: EngineConfig,
    pub host: Arc<dyn HostServices>,
    pub llm_client: Option<LlmClientHandle>,
    pub(crate) llm_client_error: Option<String>,
    pub(crate) api_key_env_only_recovery: Option<String>,
    pub session: Session,
    pub(crate) api_provider: ApiProvider,
    pub(crate) mcp_pool: Option<Arc<McpPool>>,
    pub(crate) rx_op: mpsc::Receiver<Op>,
    /// Wrapped in `Arc` (slice 20 §E) so the `HostAgentExecutor` can
    /// `Arc::clone` it per turn — the single consumer is the executor's
    /// `request_approval` (the legacy `await_tool_approval` path on `Engine`
    /// is retired with the legacy turn loop). The router lets a sub-agent ask
    /// through the same channel without stealing another waiter's answer.
    pub(crate) rx_approval: Arc<approval::ApprovalRouter>,
    /// `request_user_input` answers from the host. `Arc<tokio::sync::Mutex<…>>`
    /// for the same reason as `rx_steer`: the executor's question gate holds
    /// the guard across `recv().await`, and the receiver persists across turns
    /// (the `tx_user_input` half lives on `EngineHandle`).
    pub(crate) rx_user_input: Arc<AsyncMutex<mpsc::Receiver<UserInputDecision>>>,
    /// Wrapped in `Arc<tokio::sync::Mutex<…>>` (slice 20 §E); cloned per turn
    /// into the executor's `steer` field for the stale-drain + mid-stream drain.
    pub(crate) rx_steer: Arc<AsyncMutex<mpsc::Receiver<SteerInput>>>,
    pub(crate) tx_event: mpsc::Sender<Event>,
    /// Wakeup channel for the parent turn loop when a direct child sub-agent
    /// terminates (issue #756). Cloned into `SubAgentRuntime` so the runtime
    /// can fan completion events back into the engine.
    pub(crate) tx_subagent_completion: crate::subagent::SubAgentCompletionSender,
    /// Idle-wake signal (round 10 TODO-69): poked by
    /// [`SubAgentCompletionSender::send`] so the op loop — while idle — can
    /// synthesize the next turn and let the pre-request drain deliver the
    /// parked completions. See `engine::idle_wake`.
    pub(crate) idle_wake: Arc<Notify>,
    /// Receiver paired with `tx_subagent_completion`. Wrapped in an
    /// `Arc<tokio::sync::Mutex<…>>` (slice 20 §E) so the executor can
    /// `Arc::clone` it per turn — the single consumer is the executor's
    /// post-stream completion drain, which surfaces `<codesmith:subagent.done>`
    /// sentinels into the parent's transcript before deciding to end the turn.
    pub(crate) rx_subagent_completion: Arc<AsyncMutex<mpsc::UnboundedReceiver<SubAgentCompletion>>>,
    pub cancel_token: CancellationToken,
    /// Cancelled when the op loop ends — it returns or its future is dropped.
    /// Rides the engine-lifetime pollers (shell-job watcher, background-task
    /// poller, team watcher) and the result verifier's detached replay: none
    /// of them belongs to a turn, so none may hold a turn's token (the
    /// turn token is swapped at every turn start, and the construction-time
    /// one is never cancelled).
    pub(crate) lifetime_cancel: CancellationToken,
    pub(crate) shared_cancel_token: Arc<StdMutex<CancellationToken>>,
    /// Latched reason for the current cancellation, mirrored to
    /// `EngineHandle::cancel_reason`. Read by the turn-boundary commit
    /// ([`Self::commit_interrupted_response`]) to name who interrupted a
    /// response.
    pub(crate) cancel_reason: Arc<StdMutex<Option<CancelReason>>>,
    /// Whether a failed session-journal write was already surfaced.
    journal_failure_reported: bool,
    /// Orphaned by the legacy turn-loop retirement: it serialized tool calls
    /// through this lock; `HostAgentExecutor` runs tools sequentially in its
    /// own `run_inner`. Retained pending a follow-up slice that decides whether
    /// the executor needs cross-turn tool serialization.
    #[allow(dead_code)]
    pub(crate) tool_exec_lock: Arc<RwLock<()>>,
    pub capacity_controller: Arc<StdMutex<CapacityController>>,
    pub(crate) coherence_state: CoherenceState,
    pub turn_counter: u64,
    /// The mode the most recent `SendMessage` dispatched under, so
    /// `Op::EditLastTurn` re-sends with the same tool surface and system
    /// prompt. A hardcoded `AppMode::Agent` there let `/edit` in Plan mode
    /// silently re-dispatch with the full Agent surface.
    pub(crate) last_dispatched_mode: Option<AppMode>,
    /// Snapshot of the most recent real `Op::SendMessage` (round 10
    /// TODO-69). A synthesized turn reuses its parameters (mode, approval
    /// posture, tool lists, …) with the session's current model; only the
    /// content is replaced with the wake notice. `None` until the first
    /// user-driven turn. A host-side switch made without sending a turn
    /// reaches it through `Op::ChangeMode`, which folds its
    /// [`TurnPosture`] into the snapshot (see `engine::idle_wake`).
    pub(crate) last_send_op: Option<Op>,
    /// The next `Op::SendMessage` the op loop runs is engine-synthesized
    /// (idle wake / goal round). Set on the op-loop task immediately before
    /// that op runs and consumed at the top of `handle_send_message`, so it
    /// tags exactly that turn's `TurnStarted` — no queue sits between.
    pub(crate) synthesizing: bool,
    /// A goal round the driver decided on after the last turn, run at the
    /// next loop top unless a real op is waiting (real ops outrank rounds).
    pub(crate) pending_round: Option<Op>,
    /// Whether a `SendMessage` turn is currently executing (round 10
    /// TODO-69). Set at `handle_send_message` entry and cleared **before**
    /// the final `TurnComplete` is sent, so a frontend that pumps on
    /// `TurnComplete` can check this flag afterwards and keep pumping when
    /// another turn (queued behind a synthesized one) is already running.
    /// Surfaced through `EngineHandle::turn_in_flight`.
    pub(crate) turn_in_flight: Arc<AtomicBool>,
    /// Diagnostics collected by [`Engine::run_post_edit_lsp_hook`] (engine-
    /// level tests only: a turn's live flush is the executor's `LspProbe`).
    /// Drained by `flush_pending_lsp_diagnostics` into one synthetic user
    /// message.
    pub pending_lsp_blocks: Vec<crate::lsp_diagnostics::DiagnosticBlock>,
    /// P3-8 result claim verifier: verdicts produced by the post-turn
    /// background check ("model claimed tests pass — re-run says exit 1").
    /// Arc-shared with each turn's `HostAgentExecutor` so a verdict that
    /// lands after the turn ended persists until the next turn's first
    /// pre-request flush (same tail-injection semantics as
    /// [`Self::pending_lsp_blocks`]).
    pub(crate) pending_result_verifications: Arc<StdMutex<Vec<result_verifier::VerdictBlock>>>,
    /// P3-8 replay cost bound: per-tool-call execution durations
    /// (`duration_ms` metadata, keyed by tool-use id), recorded by each
    /// turn's executor at the transcript chokepoint. The post-turn claim
    /// verifier reads the selected command's duration to skip replaying
    /// originals that ran longer than
    /// `result_verifier::REPLAY_SOURCE_DURATION_LIMIT_MS`. Arc-shared with
    /// the per-turn executors like [`Self::pending_result_verifications`].
    /// Known limitation: one small entry per executed tool call, retained
    /// for the session's lifetime — tool-use ids are unique per session, so
    /// there is no key reuse, and the map dies with the engine.
    pub(crate) tool_durations: Arc<StdMutex<std::collections::HashMap<String, u64>>>,
    /// W2 P1-1 deliverables watchdog probe, built lazily on the first turn
    /// whose instruction parses deliverable paths. Engine-held so the
    /// re-note schedule (`DeliverablesProgress`) survives across turns —
    /// rebuilding per turn reset it and re-noted an unchanged gap every
    /// turn. Cloned into each turn's executor (clone shares the progress).
    pub(crate) deliverables_probe: Option<deliverables::DeliverablesProbe>,
    /// Cached SlopLedger gate block keyed by the ledger file's modified time.
    /// This keeps prompt refreshes cheap while still noticing append/update
    /// writes from slop ledger tools during the same session.
    pub(crate) slop_ledger_gate_cache: Option<(Option<SystemTime>, Option<String>)>,
    /// Knowledge On Demand prefetch orchestrator. Tracks already-surfaced
    /// memory paths and session byte budget across turns.
    #[allow(dead_code)]
    pub(crate) knowledge_prefetch: crate::knowledge::prefetch::KnowledgePrefetch,
    /// Sender half of the engine op channel. Cloned into long-lived background
    /// lifecycle tasks such as the team inbox poller watcher.
    pub(crate) tx_op: mpsc::Sender<Op>,
    /// Terminal-agnostic UI bridge (notifications + clipboard). Backed by
    /// `runtime_traits::ReplRuntimeUi` here; the trait object keeps the
    /// engine core decoupled from concrete terminal services so it can later
    /// move to `codesmith-agent-runtime`.
    pub runtime_ui: Arc<dyn crate::runtime_ui::RuntimeUi>,
    /// §F1 — bound extension runner, cloned into each fresh
    /// `HostAgentExecutor` so the per-turn seam emits (slice 1: TurnStart /
    /// ToolCall / ToolResult / TurnEnd) fan out to registered handlers.
    /// `None` when no extension runtime was built (embeds/tests skip via
    /// `with_extension_runner`'s default `None`); the emits are then no-ops.
    pub extension_runner: Option<Arc<codesmith_extensions::ExtensionRunner>>,
    /// Three-zone contract (#2264 Phase 2): per-turn composition staging.
    /// Staged at turn start with the working-set paths that feed this turn's
    /// `<turn_meta>` and the user message being composed; the message is
    /// committed to the session's AppendLog **before** the request loop runs
    /// (so the request-time scratch is empty in production — the request
    /// tail is the log tail), and the scratch is cleared when the turn's
    /// run returns. See `prompt_zones::TurnScratch`.
    pub turn_scratch: codesmith_session::zones::TurnScratch,
}

// === Internal tool helpers ===

/// How one `SendMessage` turn ended (round 10 TODO-71) — the op loop's
/// goal round driver reads it after `handle_send_message` returns.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TurnEnd {
    pub status: TurnOutcomeStatus,
    pub input_tokens: u32,
    pub output_tokens: u32,
}

impl Engine {
    /// Return the session transcript verbatim for a request snapshot.
    ///
    /// The transcript is the session's `AppendLog` (#2264): this snapshot is
    /// a plain `to_vec()` of its slice. `<turn_meta>` is stored on
    /// user-text messages when the message is appended. Do not rewrite
    /// historical messages at request time: doing so makes the API prefix
    /// differ from the bytes sent in earlier turns and destroys DeepSeek's
    /// KV prefix cache reuse.
    ///
    /// Relocated from `turn_loop.rs` in slice 49 §E (module convergence —
    /// that file was the retired engine turn loop's home and is now
    /// deleted; this accessor is test-referenced from the CLI).
    pub fn messages_with_turn_metadata(&self) -> Vec<Message> {
        self.session.messages.to_vec()
    }

    /// The engine's turn-in-flight flag (round 10 TODO-69), shared with
    /// `EngineHandle::turn_in_flight`. Hosts read it after a `TurnComplete`
    /// they pumped to decide whether another turn is already running (their
    /// own op queued behind a synthesized idle-wake turn) and keep pumping.
    #[must_use]
    pub fn turn_in_flight_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.turn_in_flight)
    }

    pub fn reset_cancel_token(&mut self) {
        let token = CancellationToken::new();
        self.cancel_token = token.clone();
        // Lock order: cancel_reason, then shared_cancel_token — matches
        // `EngineHandle::cancel_with_reason`, so resetting the pair is
        // atomic against a concurrent latch+cancel (which would otherwise
        // land on the fresh token with its reason already cleared).
        let mut slot = self
            .cancel_reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut shared = self
            .shared_cancel_token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *shared = token;
        *slot = None;
    }

    // === Knowledge On Demand helpers ===

    /// Spawn a KoD prefetch task for the current turn.
    ///
    /// Extracts the user query from session messages, clones the DeepSeek
    /// client for the side-query, and spawns the full prefetch pipeline
    /// (scan → rank → read → truncate) as a tokio task. The JoinHandle
    /// is stored in `self.knowledge_prefetch` for collection after tool
    /// execution.
    #[allow(dead_code)]
    fn kod_prefetch_spawn(&mut self) {
        if !self.config.kod_enabled {
            return;
        }

        let client = match self.llm_client.clone() {
            Some(c) => c,
            None => return, // No client → no prefetch
        };

        // Extract user query from the last real user message in session.
        let user_query = self
            .session
            .messages
            .iter()
            .rev()
            .find_map(|msg| {
                if msg.role == "user" {
                    msg.content.iter().find_map(|block| match block {
                        crate::models::ContentBlock::Text { text, .. } => Some(text.clone()),
                        _ => None,
                    })
                } else {
                    None
                }
            })
            .unwrap_or_default();

        // Skip prefetch for trivially short queries.
        if user_query.trim().len() < 5 {
            return;
        }

        let memory_dir = self.config.memory_dir.clone();
        let already_surfaced = self.knowledge_prefetch.already_surfaced_paths();
        let session_budget = self.knowledge_prefetch.session_budget();
        let cancel_token = self.cancel_token.clone();
        let model = self.config.model.clone();

        // Build the side_query_fn closure that wraps DeepSeek API calls.
        let side_query_fn = |system_prompt: String, user_message: String| {
            let request = crate::models::MessageRequest {
                model,
                messages: vec![crate::models::Message {
                    role: "user".to_string(),
                    content: vec![crate::models::ContentBlock::Text {
                        text: user_message,
                        cache_control: None,
                    }],
                }],
                max_tokens: 256,
                system: Some(crate::models::SystemPrompt::Text(system_prompt)),
                tools: None,
                tool_choice: None,
                metadata: None,
                thinking: None,
                reasoning_effort: None,
                stream: Some(false),
                temperature: Some(0.0), // Deterministic ranking
                top_p: None,
            };

            Box::pin(async move {
                let result = client
                    .create_message(request)
                    .await
                    .map_err(|e| format!("side-query API error: {e}"))?;

                // Extract text from response content blocks.
                let text = result
                    .content
                    .iter()
                    .find_map(|block| match block {
                        crate::models::ContentBlock::Text { text, .. } => Some(text.clone()),
                        _ => None,
                    })
                    .unwrap_or_default();

                Ok(text)
            })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = Result<String, String>> + Send>,
                >
        };

        let handle = tokio::spawn(async move {
            crate::knowledge::prefetch::run_prefetch(
                &user_query,
                &memory_dir,
                already_surfaced,
                session_budget,
                cancel_token,
                &[], // recent_tools — empty for now, can be wired later
                side_query_fn,
            )
            .await
            .unwrap_or_else(|_| crate::knowledge::prefetch::PrefetchResult {
                surfaced: vec![],
                scan_headers: vec![],
                duration_ms: 0,
            })
        });

        self.knowledge_prefetch.set_prefetch_handle(handle);
    }

    /// Collect KoD prefetch results and inject surfaced memories into context.
    ///
    /// Polls the prefetch JoinHandle with a 10-second timeout. If the
    /// prefetch completed, deduplicates against tool result file paths,
    /// enforces session byte budget, and injects surfaced memories as
    /// a `<system-reminder>` message. On timeout or error, silently skips.
    #[allow(dead_code)]
    async fn kod_prefetch_collect(&mut self) {
        let handle = match self.knowledge_prefetch.take_prefetch_handle() {
            Some(h) => h,
            None => return, // No prefetch was spawned this turn
        };

        let result = tokio::time::timeout(std::time::Duration::from_secs(10), handle).await;

        match result {
            Ok(Ok(prefetch_result)) => {
                if prefetch_result.surfaced.is_empty() {
                    return; // No relevant memories found
                }

                // Mark surfaced memories in tracking state.
                self.knowledge_prefetch
                    .mark_surfaced(&prefetch_result.surfaced)
                    .await;

                // Format surfaced memories for injection.
                let content =
                    crate::knowledge::prefetch::format_surfaced_memories(&prefetch_result.surfaced);

                // Inject as <system-reminder> synthetic user message.
                self.add_session_message(crate::models::Message {
                    role: "user".to_string(),
                    content: vec![crate::models::ContentBlock::Text {
                        text: format!("<system-reminder>\n{content}\n</system-reminder>"),
                        cache_control: None,
                    }],
                })
                .await;
            }
            Ok(Err(_)) | Err(_) => {
                // Prefetch task failed or timed out — silently skip.
                // No prefetch is better than a blocked turn.
            }
        }
    }
    pub fn decorate_auth_error_message(&self, message: String) -> String {
        let Some(hint) = self.api_key_env_only_recovery.as_ref() else {
            return message;
        };
        if crate::error_taxonomy::classify_error_message(&message) != ErrorCategory::Authentication
            || message.contains("no saved config key is present")
        {
            return message;
        }
        format!("{message}\n\n{hint}")
    }

    /// Run the engine event loop, with this session's policy store
    /// ([`crate::session::Session::policies`]) entered as the ambient
    /// scope — every policy read the turn awaits (tool-result
    /// formatting, compaction, working set) resolves this engine's set
    /// instead of a process-global one (the `retry_status` global→handle
    /// move, applied to the policy seam).
    pub async fn run(self) {
        let policies = self.session.policies.clone();
        policies.scope(self.run_inner()).await
    }

    /// The engine event loop body, run inside [`Self::run`]'s policy
    /// scope.
    #[allow(clippy::too_many_lines)]
    async fn run_inner(mut self) {
        // However the loop exits — a return or a dropped (aborted) future —
        // the engine lifetime ends with it: the pollers and any detached
        // replay observe the cancel.
        let _lifetime = EngineLifetimeGuard(self.lifetime_cancel.clone());
        // Round 10 TODO-70 — bridge background shell-job completions onto
        // the same drain seam as sub-agent completions (see
        // `engine::shell_bridge`). Runs for every host; without shell jobs
        // the poll is an empty-list no-op.
        crate::engine::shell_bridge::spawn_shell_job_watcher(
            std::sync::Arc::clone(&self.host),
            self.tx_subagent_completion.clone(),
            self.lifetime_cancel.clone(),
        );
        // Spawn background task poller — polls registry every 2s for status
        // changes and completion notifications.
        {
            let bg_registry = self.host.bg_registry();
            let tx_event = self.tx_event.clone();
            let cancel_token = self.lifetime_cancel.clone();
            spawn_supervised(
                "bg-task-poller",
                std::panic::Location::caller(),
                async move {
                    let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
                    loop {
                        interval.tick().await;
                        if cancel_token.is_cancelled() {
                            break;
                        }
                        // `poll_once` does poll + drain + evict under one
                        // registry lock and hands back the notifications so
                        // we can emit events without holding the lock across
                        // the `Event`-channel awaits.
                        for notification in bg_registry.poll_once().await {
                            let _ = tx_event
                                .send(Event::BackgroundTaskNotification { notification })
                                .await;
                        }
                    }
                },
            );
        }

        // Spawn AgentTeams leader inbox lifecycle watcher. The watcher starts a
        // poller when TeamContext becomes active and cancels it when the team is
        // deleted or the engine shuts down.
        if self.config.features.enabled(Feature::AgentTeams)
            && let Some(team_context) = self.config.team_context.clone()
        {
            let tx_op = self.tx_op.clone();
            let cancel_token = self.lifetime_cancel.clone();
            let host = self.host.clone();
            spawn_supervised(
                "team-lifecycle-watcher",
                std::panic::Location::caller(),
                async move {
                    let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
                    let mut active_team: Option<String> = None;
                    let mut poller_token: Option<CancellationToken> = None;
                    loop {
                        interval.tick().await;
                        if cancel_token.is_cancelled() {
                            if let Some(token) = poller_token.take() {
                                token.cancel();
                            }
                            break;
                        }

                        let current_team = {
                            let ctx = team_context.lock().await;
                            ctx.as_ref().map(|ctx| ctx.team_name.clone())
                        };

                        if current_team != active_team {
                            if let Some(token) = poller_token.take() {
                                token.cancel();
                            }
                            active_team = current_team.clone();
                            if let Some(team_name) = current_team {
                                let child_token = cancel_token.child_token();
                                poller_token = Some(child_token.clone());
                                let tx_op = tx_op.clone();
                                if let Err(err) =
                                    host.spawn_leader_inbox_poller(team_name, tx_op, child_token)
                                {
                                    // Without the poller this leader stops
                                    // receiving team dispatches entirely —
                                    // say so instead of degrading silently.
                                    tracing::error!("failed to spawn leader inbox poller: {err:#}");
                                }
                            }
                        }
                    }
                },
            );
        }

        // §F2b T5 — `SessionStart` brackets the session lifecycle (fires
        // once at engine entry, before the op loop). Emit-only.
        if let Some(runner) = &self.extension_runner {
            let _ = runner
                .emit(codesmith_agent::extension::ExtensionEvent::SessionStart {
                    reason: codesmith_agent::extension::SessionReason::Startup,
                })
                .await;
        }
        loop {
            // Round 10 TODO-69 — idle wake. While no turn is running (this
            // loop waiting on `rx_op` IS the idle state: turns execute
            // inline in the match below), a sub-agent completion parked in
            // the parent-completion channel synthesizes the next turn so
            // the executor's pre-request drain delivers it — the general-agent
            // inbox-wake equivalent, without a second queue (see
            // `engine::idle_wake`). Real ops always win the race
            // (`biased`), and a synthesized turn never queues ahead of a
            // waiting op. The select resolves to a marker first so the
            // decision can borrow `self` after the branch futures (one of
            // which holds `&mut self.rx_op`) are dropped.
            enum LoopWake {
                Op(Option<Op>),
                Wake,
            }
            // A decided goal round runs first unless a real op is waiting
            // (a waiting op wins; its turn's end re-runs the driver).
            let round = self.pending_round.take().filter(|_| self.rx_op.is_empty());
            let op = if let Some(round) = round {
                self.synthesizing = true;
                round
            } else {
                let wake = tokio::select! {
                    biased;
                    op = self.rx_op.recv() => LoopWake::Op(op),
                    _ = self.idle_wake.notified() => LoopWake::Wake,
                };
                match wake {
                    LoopWake::Op(Some(op)) => op,
                    LoopWake::Op(None) => break,
                    LoopWake::Wake => match self.idle_wake_op().await {
                        Some(op) => {
                            self.synthesizing = true;
                            op
                        }
                        None => continue,
                    },
                }
            };
            // The synthesized turn reuses the most recent real turn's
            // parameters; keep that snapshot current.
            if matches!(op, Op::SendMessage { .. }) {
                self.last_send_op = Some(op.clone());
            }
            // §F5d T4 — drop any `Library`s orphaned by a UI-thread reload.
            // This is the safe moment: the main turn's in-flight lease
            // (structural ownership, `turn_lease`) was released when
            // `handle_send_message` returned — same task as this loop —
            // and sub-agent leases on a builtin executor declare no dylib
            // exposure (5b: dylib-origin contributions never enter
            // sub-agent dispatch), so no such lease assembled under a
            // retired generation holds dylib handles here. The lease check
            // is the safety net for the holders that do: a drained-but-
            // outstanding child on an extension-registered executor, whose
            // loop is dylib code. Defer the `dlclose` and say
            // so, rather than dangle a vtable. Idempotent (empty pending
            // → no-op, and the lock is only taken when there is something
            // to drop). See spec §4a/§4b.
            if let Some(runner) = &self.extension_runner
                && runner.has_pending_drop()
            {
                // Extension-registered executors from the retired generation
                // go first: their factories' vtables live in the pending
                // libraries, so the registry must stop referencing them
                // before anything unmaps. The threshold the runner recorded
                // at drain time protects a dylib that re-registered during
                // the same reload's repopulate.
                if let Some(retired_below) = runner.retired_executor_sweep_threshold() {
                    let swept = sweep_retired_extension_turn_executors(retired_below);
                    if swept > 0 {
                        tracing::info!(
                            target: "codesmith_extensions",
                            "swept {swept} extension-registered turn executor(s) from the \
                             retired generation (below {retired_below})"
                        );
                    }
                }
                let stale = crate::turn_lease::shared_turn_leases()
                    .stale_dylib_holders(runner, runner.generation());
                if stale == 0 {
                    runner.drop_pending();
                } else {
                    tracing::warn!(
                        target: "codesmith_extensions",
                        "deferring dylib unload: {stale} in-flight turn(s) assembled under a \
                         retired extension generation may still hold dylib-origin handles"
                    );
                }
            }
            match op {
                Op::SendMessage {
                    content,
                    image_paths,
                    mode,
                    model,
                    goal_objective,
                    reasoning_effort,
                    reasoning_effort_auto,
                    auto_model,
                    allow_shell,
                    trust_mode,
                    auto_approve,
                    approval_mode,
                    translation_enabled,
                    show_thinking,
                    is_simple,
                    allowed_tools,
                    blocked_tools,
                } => {
                    let turn_end = self
                        .handle_send_message(
                            content,
                            image_paths,
                            mode,
                            model,
                            goal_objective,
                            reasoning_effort,
                            reasoning_effort_auto,
                            auto_model,
                            allow_shell,
                            trust_mode,
                            auto_approve,
                            approval_mode,
                            translation_enabled,
                            show_thinking,
                            is_simple,
                            allowed_tools,
                            blocked_tools,
                        )
                        .await;
                    // Round 10 TODO-71 — the goal round driver rides the
                    // same wake seam: a cleanly-ended turn with an active
                    // goal decides the next round, run at the next loop top.
                    self.pending_round = self.goal_round_after_turn(turn_end).await;
                }
                Op::CancelRequest => {
                    self.cancel_token.cancel();
                    self.reset_cancel_token();
                }
                Op::SpawnSubAgent { prompt } => {
                    let Some(client) = self.llm_client.clone() else {
                        let message = self
                            .llm_client_error
                            .as_deref()
                            .map(|err| format!("Failed to spawn sub-agent: {err}"))
                            .unwrap_or_else(|| {
                                "Failed to spawn sub-agent: API client not configured".to_string()
                            });
                        let _ = self
                            .tx_event
                            .send(Event::error(ErrorEnvelope::fatal(message)))
                            .await;
                        continue;
                    };

                    let mcp_pool = if self.config.features.enabled(Feature::Mcp) {
                        self.ensure_mcp_pool().await.ok()
                    } else {
                        None
                    };

                    let req = SpawnSubAgentRequest {
                        prompt: &prompt,
                        llm_client: client,
                        session: &self.session,
                        config: &self.config,
                        cancel_token: self.cancel_token.clone(),
                        tx_event: self.tx_event.clone(),
                        tx_subagent_completion: self.tx_subagent_completion.clone(),
                        mcp_pool,
                        runtime_ui: &self.runtime_ui,
                    };
                    match self.host.spawn_subagent(req).await {
                        Ok(snapshot) => {
                            let _ = self
                                .tx_event
                                .send(Event::status(format!(
                                    "Spawned sub-agent {}",
                                    snapshot.agent_id
                                )))
                                .await;
                        }
                        Err(err) => {
                            let _ = self
                                .tx_event
                                .send(Event::error(ErrorEnvelope::fatal(format!(
                                    "Failed to spawn sub-agent: {err}"
                                ))))
                                .await;
                        }
                    }
                }
                Op::ChangeMode { posture } => {
                    // A switch the host made between turns — a `/mode`, a
                    // trust or approval toggle, a runtime-API `PATCH`. The
                    // same bookkeeping a real turn does at
                    // `handle_send_message`, plus the snapshot a synthesized
                    // turn reuses (`engine::idle_wake`). Starts no turn: ops
                    // are claimed here, between turns, so a turn that was
                    // already running kept its own posture.
                    rebind_posture(self.last_send_op.as_mut(), &posture);
                    self.adopt_posture(&posture);
                    tracing::debug!(
                        target: "codesmith::engine",
                        "host posture recorded between turns: mode={:?} allow_shell={} \
                         trust_mode={} auto_approve={}",
                        posture.mode,
                        posture.allow_shell,
                        posture.trust_mode,
                        posture.auto_approve
                    );
                }
                Op::SetModel { model } => {
                    self.session.auto_model = model.trim().eq_ignore_ascii_case("auto");
                    self.session.model = model;
                    self.config.model.clone_from(&self.session.model);
                    self.refresh_compaction_context_window();
                    let _ = self
                        .tx_event
                        .send(Event::status(format!(
                            "Model set to: {}",
                            self.session.model
                        )))
                        .await;
                }
                Op::SetCompaction { mut config } => {
                    let enabled = config.enabled;
                    // The op is a host API: a caller that builds a config
                    // without the resolved window must not silently revert
                    // compaction to the static table. Fill it from the
                    // config's own model, which drives the summary request.
                    if config.context_window.is_none() {
                        config.context_window = Some(self.effective_context_window(&config.model));
                    }
                    if config.output_cap.is_none() {
                        config.output_cap =
                            crate::models::max_output_tokens_for_model(&config.model);
                    }
                    self.config.compaction = config;
                    let _ = self
                        .tx_event
                        .send(Event::status(format!(
                            "Auto-compaction {}",
                            if enabled { "enabled" } else { "disabled" }
                        )))
                        .await;
                }
                Op::SyncSession {
                    session_id,
                    messages,
                    system_prompt,
                    system_prompt_override,
                    model,
                    workspace,
                } => {
                    if let Some(session_id) = session_id {
                        self.session.id = session_id;
                    } else if messages.is_empty() && system_prompt.is_none() {
                        self.session.id = uuid::Uuid::new_v4().to_string();
                    }
                    self.rebuild_transcript(RebuildReason::SessionSync, messages);
                    self.session.compaction_summary_prompt =
                        extract_compaction_summary_prompt(system_prompt.clone());
                    self.session.system_prompt = system_prompt;
                    self.session.system_prompt_override =
                        system_prompt_override && self.session.system_prompt.is_some();
                    // The synced prompt is not the one the hash was stamped
                    // for — a thread resumed without a custom prompt syncs
                    // `None` — so the next turn's refresh must apply the
                    // assembled prompt instead of reading the stale hash as
                    // "already applied".
                    self.session.last_system_prompt_hash = None;
                    self.session.auto_model = model.trim().eq_ignore_ascii_case("auto");
                    self.session.model = model;
                    self.session.workspace = workspace.clone();
                    self.config.model.clone_from(&self.session.model);
                    self.refresh_compaction_context_window();
                    self.config.workspace = workspace.clone();
                    // The workspace moved: the session's effective cwd must
                    // follow it now, not one turn later. Mirrors the
                    // post-turn fold (worktree active → worktree path, else
                    // the workspace root) so `/cd` takes effect on the very
                    // next turn.
                    {
                        let wt_state = self.config.worktree_state.lock().unwrap();
                        self.session.cwd = match (&wt_state.active, &wt_state.worktree_path) {
                            (true, Some(wt)) => wt.clone(),
                            (true, None) | (false, _) => workspace.clone(),
                        };
                    }
                    // Directory walk up the parents — keep it off the
                    // engine loop (WSL2 /mnt/c stalls documented above).
                    let ctx = tokio::task::spawn_blocking({
                        let workspace = workspace.clone();
                        move || {
                            crate::project_context::load_project_context_with_parents(&workspace)
                        }
                    })
                    .await
                    .unwrap_or_else(|join_err| {
                        // JoinFailure only: the load itself is infallible.
                        tracing::warn!("project-context load task failed: {join_err}");
                        crate::project_context::load_project_context_with_parents(&workspace)
                    });
                    self.session.project_context = if ctx.has_instructions() {
                        Some(ctx)
                    } else {
                        None
                    };
                    self.session.rebuild_working_set().await;
                    self.rehydrate_latest_canonical_state_offloaded().await;
                    self.emit_session_updated().await;
                    let _ = self
                        .tx_event
                        .send(Event::status("Session context synced".to_string()))
                        .await;
                }
                Op::CompactContext => {
                    self.handle_manual_compaction(crate::ops::CompactMode::Full)
                        .await;
                }
                Op::CompactContextWithMode { mode } => {
                    self.handle_manual_compaction(mode).await;
                }
                Op::PurgeContext => {
                    self.handle_purge().await;
                }
                Op::EditLastTurn { new_message } => {
                    // #383: /edit — remove the last user+assistant exchange
                    // from the session, then re-send with the new content.
                    // Pop messages from the tail until we've removed the
                    // most recent user message and everything after it.
                    // First, find the last user message index.
                    let mut cut = None;
                    for (idx, msg) in self.session.messages.iter().enumerate().rev() {
                        if msg.role == "user" {
                            cut = Some(idx);
                            break;
                        }
                    }
                    if let Some(idx) = cut {
                        let kept = self.session.messages.as_slice()[..idx].to_vec();
                        self.rebuild_transcript(RebuildReason::EditRollback, kept);
                    }
                    // Now dispatch the new message as a normal send under
                    // the mode the edited turn ran in. `Agent` is only the
                    // fallback for a session that never dispatched a turn.
                    let mode = self.last_dispatched_mode.unwrap_or(AppMode::Agent);
                    self.handle_send_message(
                        new_message,
                        Vec::new(),
                        mode,
                        self.session.model.clone(),
                        self.config.goal_objective.clone(),
                        self.session.reasoning_effort.clone(),
                        self.session.reasoning_effort_auto,
                        self.session.auto_model,
                        self.session.allow_shell,
                        self.session.trust_mode,
                        self.session.auto_approve,
                        self.session.approval_mode,
                        self.config.translation_enabled,
                        self.config.show_thinking,
                        self.config.is_simple,
                        self.config.allowed_tools.clone(),
                        self.config.blocked_tools.clone(),
                    )
                    .await;
                    // The round driver deliberately rides only the
                    // `SendMessage` arm (see `engine::idle_wake`); the
                    // edited turn's clean end does not auto-drive.
                }
                Op::Shutdown => {
                    break;
                }

                // Background task operations.
                Op::CancelAllBackgroundTasks => {
                    let tasks = self.host.bg_registry().list_tasks().await;
                    let mut stopped = 0usize;
                    for task in &tasks {
                        if self.host.bg_registry().cancel_task(&task.id).await.is_ok() {
                            stopped += 1;
                        }
                    }
                    let message = if tasks.is_empty() {
                        "No background tasks to stop".to_string()
                    } else {
                        format!("Stopped {stopped} of {} background task(s)", tasks.len())
                    };
                    let _ = self.tx_event.send(Event::status(message)).await;
                }
                Op::BackgroundCurrentShell => {
                    self.host.bg_registry().background_all().await;
                    let _ = self
                        .tx_event
                        .send(Event::status(
                            "Requested backgrounding for foreground shell task(s)",
                        ))
                        .await;
                }
                #[allow(dead_code)]
                Op::StartDreamTask { memory_path } => {
                    let path = memory_path
                        .or_else(|| self.host.task_data_dir())
                        .unwrap_or_else(|| {
                            self.session.workspace.join(".codesmith").join("memory")
                        });
                    let task = self.host.bg_registry().register_dream_task(path).await;
                    let _ = self
                        .tx_event
                        .send(Event::BackgroundTaskStarted {
                            id: task.id.clone(),
                            task_type: task.task_type,
                            description: task.description.clone(),
                        })
                        .await;
                    let _ = self
                        .host
                        .bg_registry()
                        .update_task_status(&task.id, BackgroundTaskStatus::Completed, None)
                        .await;
                }
                Op::TeamInboxDispatch { dispatch } => {
                    self.handle_team_inbox_dispatch(dispatch).await;
                }
            }
            // Every op that changed the transcript reaches the journal
            // before the next one runs.
            self.flush_journal().await;
        }
        self.flush_journal().await;

        // #420: graceful MCP shutdown — send SIGTERM and give stdio servers
        // a brief window to exit before drop fires SIGKILL via kill_on_drop.
        // Best-effort: pool may not exist (no MCP configured); either way
        // the kill_on_drop fallback still reaps the children.
        if let Some(pool) = self.mcp_pool.as_ref() {
            pool.shutdown_all().await;
        }
        // §F2b T5 — `SessionShutdown` brackets the session lifecycle (fires
        // once at engine exit, after the op loop + MCP shutdown). Emit-only.
        if let Some(runner) = &self.extension_runner {
            let _ = runner
                .emit(codesmith_agent::extension::ExtensionEvent::SessionShutdown)
                .await;
        }
    }

    /// Commit the text an interrupted response had already shown the user
    /// (TODO-57), with a marker naming who interrupted it, so the next
    /// request carries what the user saw. A plain append — the prefix cache
    /// is untouched.
    async fn commit_interrupted_response(&mut self, text: &str) {
        let reason = *self
            .cancel_reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.push_session_message(interrupted_response_message(text, reason));
        self.emit_session_updated().await;
    }

    /// Close the tool calls left without a result at the transcript tail
    /// (TODO-57) — run at turn start, before the user message lands (a
    /// restored or op-mutated transcript), and at turn end after every
    /// post-run change (an alternate turn executor, a post-run reset), so a
    /// turn neither starts nor ends on a dangling call. Non-tail dangling
    /// calls are out of reach of an append — see
    /// `session_store::tail_tool_outcome_unknown_terminator`.
    async fn close_dangling_tool_calls(&mut self, origin: &str) {
        if let Some((terminator, closed)) =
            codesmith_session::store::tail_tool_outcome_unknown_terminator(
                &self.session.messages,
                origin,
            )
        {
            tracing::warn!(
                target: "codesmith_agent_runtime::engine",
                "closing {} dangling tool call(s) ({origin}): {closed:?}",
                closed.len()
            );
            self.push_session_message(terminator);
            self.emit_session_updated().await;
        }
    }

    /// Send the transcript changes recorded since the last flush to the
    /// configured session journal (round-9 TODO-58). Off the async runtime
    /// (blocking file I/O) but awaited, so journal order equals op order.
    /// A failed write is logged and surfaced once per engine; the turn goes
    /// on — the snapshot still saves, and the next flush retries with the
    /// entries that follow (the failed batch is not re-sent).
    ///
    /// Known limitation: flushes happen at op boundaries and before
    /// `TurnComplete` only, so a kill mid-turn loses the pending journal
    /// tail — the in-flight turn's requests are not reconstructable from the
    /// journal alone. Mid-turn crash recovery rides the REPL's crash
    /// checkpoint instead (cli `render.rs`), which advances on every
    /// transcript append.
    async fn flush_journal(&mut self) {
        let Some(journal) = self.config.session_journal.clone() else {
            return;
        };
        let entries = self.session.messages.take_journal_entries();
        if entries.is_empty() {
            return;
        }
        let session_id = self.session.id.clone();
        let outcome =
            tokio::task::spawn_blocking(move || journal.append(&session_id, entries)).await;
        let error = match outcome {
            Ok(Ok(())) => return,
            Ok(Err(err)) => err.to_string(),
            Err(join) => join.to_string(),
        };
        tracing::error!(
            target: "codesmith::session",
            session = %self.session.id,
            %error,
            "session journal write failed"
        );
        if !self.journal_failure_reported {
            self.journal_failure_reported = true;
            let _ = self
                .tx_event
                .send(Event::status(format!(
                    "warning: session journal write failed ({error}); the snapshot still saves"
                )))
                .await;
        }
    }

    async fn emit_session_updated(&mut self) {
        let _ = self
            .tx_event
            .send(Event::SessionUpdated {
                session_id: self.session.id.clone(),
                messages: self.session.messages.snapshot(),
                system_prompt: self.session.system_prompt.clone(),
                model: self.session.model.clone(),
                workspace: self.session.workspace.clone(),
            })
            .await;
    }

    pub async fn add_session_message(&mut self, message: Message) {
        self.push_session_message(message);
        self.emit_session_updated().await;
    }

    /// Sync fold+append shared by [`Self::add_session_message`] and the
    /// re-inject loop: every message entering the AppendLog must also fold
    /// into the extension message-projection hub, or projections silently
    /// diverge from the log until the next wholesale `refold_all`.
    fn push_session_message(&mut self, message: Message) {
        if let Some(hub) = self.message_projection_hub() {
            hub.fold_message(&message);
        }
        self.session.add_message(message);
    }

    /// The runner's message-projection hub, when an extension runtime is
    /// wired (`None` for embeds/tests — every fold site no-ops).
    fn message_projection_hub(
        &self,
    ) -> Option<codesmith_agent::extension::MessageProjectionHubArc> {
        self.extension_runner
            .as_ref()
            .map(|r| r.message_projection_hub())
    }

    /// Rebuild every projection from the current transcript (wholesale
    /// replacement paths).
    fn refold_message_projections(&self) {
        if let Some(hub) = self.message_projection_hub() {
            hub.refold_all(&self.session.messages);
        }
    }

    /// Audited transcript replacement + `Event::TranscriptRebuilt`
    /// emission — the engine-side wrapper over
    /// [`Session::rebuild_transcript`]. Every call site is a sanctioned
    /// KV-prefix-cache bust; the event names it for `/cache zones`.
    /// `try_send` (sync) so sync callers (`trim_oldest_messages_to_budget`)
    /// can use it too; drop-on-full matches the `SessionChatHistory::push`
    /// precedent (`TurnComplete` still carries the final transcript).
    fn rebuild_transcript(&mut self, reason: RebuildReason, messages: Vec<Message>) {
        self.session.rebuild_transcript(reason, messages);
        self.refold_message_projections();
        if let Some(record) = self.session.messages.last_rebuild() {
            let _ = self.tx_event.try_send(Event::TranscriptRebuilt {
                reason: record.reason.to_string(),
                before: record.before,
                after: record.after,
            });
        }
    }

    /// `<turn_meta>`-enriched `user` message for the session's current model
    /// route. Thin wrapper over the host-agnostic free fn
    /// `turn_meta::user_text_message_with_turn_metadata` (shared with the
    /// framework-core `TurnMetaProbe`); locks the now-`Arc<Mutex>`
    /// `WorkingSet` for the read.
    pub fn user_text_message_with_turn_metadata(&self, text: String) -> Message {
        self.user_text_message_with_turn_metadata_for_route(
            text,
            &self.session.model,
            self.session.auto_model,
            self.session.reasoning_effort.as_deref(),
            self.session.reasoning_effort_auto,
        )
    }

    pub fn user_text_message_with_turn_metadata_for_route(
        &self,
        text: String,
        routed_model: &str,
        auto_model: bool,
        reasoning_effort: Option<&str>,
        reasoning_effort_auto: bool,
    ) -> Message {
        let block = self.turn_metadata_content_block_for_route(
            routed_model,
            auto_model,
            reasoning_effort,
            reasoning_effort_auto,
        );
        Self::user_message_with_block(block, text)
    }

    /// [`Self::user_text_message_with_turn_metadata_for_route`] for
    /// engine-loop callers: the `<turn_meta>` block is built on the blocking
    /// pool (see [`Self::turn_metadata_content_block_offloaded`]).
    pub(crate) async fn user_text_message_with_turn_metadata_offloaded(
        &self,
        text: String,
        routed_model: &str,
        auto_model: bool,
        reasoning_effort: Option<&str>,
        reasoning_effort_auto: bool,
    ) -> Message {
        let block = self
            .turn_metadata_content_block_offloaded(
                routed_model,
                auto_model,
                reasoning_effort,
                reasoning_effort_auto,
            )
            .await;
        Self::user_message_with_block(block, text)
    }

    fn user_message_with_block(block: ContentBlock, text: String) -> Message {
        Message {
            role: "user".to_string(),
            content: vec![
                block,
                ContentBlock::Text {
                    text,
                    cache_control: None,
                },
            ],
        }
    }

    /// Build just the `<turn_meta>` `ContentBlock` for the given model route.
    /// Single source for the block on the `Engine` side — used by
    /// [`user_text_message_with_turn_metadata_for_route`] (wrapping the
    /// initial user message) and by [`enrich_reinject_message`] (prepending to
    /// a compaction re-inject candidate, slice 24 §E). Locks the
    /// now-`Arc<Mutex>` [`WorkingSet`] for the sync read; the block re-reads
    /// the working-set summary + conditional skills at call time (faithful to
    /// production, so a just-observed steer's paths surface in the next block).
    pub(crate) fn turn_metadata_content_block_for_route(
        &self,
        routed_model: &str,
        auto_model: bool,
        reasoning_effort: Option<&str>,
        reasoning_effort_auto: bool,
    ) -> ContentBlock {
        Self::build_turn_metadata_block(
            &self.session.working_set,
            &self.config.workspace,
            &self.session.cwd,
            &self.config.skills_dir,
            routed_model,
            auto_model,
            reasoning_effort,
            reasoning_effort_auto,
        )
    }

    /// [`Self::turn_metadata_content_block_for_route`] for engine-loop
    /// callers: the working-set read and the conditional-skills walk (a
    /// recursive filesystem scan of the workspace and the skills roots) run
    /// on the blocking pool, so a slow or network-mounted workspace cannot
    /// stall op/event processing (30 s+ stalls are documented for WSL2
    /// `/mnt/c`).
    pub(crate) async fn turn_metadata_content_block_offloaded(
        &self,
        routed_model: &str,
        auto_model: bool,
        reasoning_effort: Option<&str>,
        reasoning_effort_auto: bool,
    ) -> ContentBlock {
        let working_set = std::sync::Arc::clone(&self.session.working_set);
        let workspace = self.config.workspace.clone();
        let cwd = self.session.cwd.clone();
        let skills_dir = self.config.skills_dir.clone();
        let routed_model = routed_model.to_string();
        let reasoning_effort = reasoning_effort.map(str::to_string);
        tokio::task::spawn_blocking(move || {
            Self::build_turn_metadata_block(
                &working_set,
                &workspace,
                &cwd,
                &skills_dir,
                &routed_model,
                auto_model,
                reasoning_effort.as_deref(),
                reasoning_effort_auto,
            )
        })
        .await
        .expect("turn_meta build task")
    }

    /// The `<turn_meta>` block for one model route, from an explicit
    /// working-set handle: the one body behind the sync method (embeds and
    /// tests) and its offloaded twin (engine loop).
    #[allow(clippy::too_many_arguments)]
    fn build_turn_metadata_block(
        working_set: &std::sync::Mutex<crate::working_set::WorkingSet>,
        workspace: &std::path::Path,
        cwd: &std::path::Path,
        skills_dir: &std::path::Path,
        routed_model: &str,
        auto_model: bool,
        reasoning_effort: Option<&str>,
        reasoning_effort_auto: bool,
    ) -> ContentBlock {
        let working_set = working_set
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        turn_meta::turn_metadata_block(
            &working_set,
            workspace,
            cwd,
            skills_dir,
            routed_model,
            auto_model,
            reasoning_effort,
            reasoning_effort_auto,
        )
    }

    /// Prepend a `<turn_meta>` block to a compaction re-inject candidate
    /// message (slice 24 §E). Mirrors the `[turn_meta, content]` shape of
    /// [`user_text_message_with_turn_metadata`]: the re-inject message keeps
    /// its `<system-reminder>`-wrapped restoration body as the trailing block;
    /// the leading `<turn_meta>` gives the model current state (date / model
    /// route / working-set summary / conditional skills) immediately
    /// post-compaction. Enrich-only (no `observe_user_message`) — re-inject
    /// messages are synthetic system-reminders, not user intent (matches the
    /// LSP-flush precedent, slice 22 §E).
    /// The `<turn_meta>` block is built on the blocking pool (this runs in
    /// the engine loop).
    pub(crate) async fn enrich_reinject_message(&self, mut msg: Message) -> Message {
        let block = self
            .turn_metadata_content_block_offloaded(
                &self.session.model,
                self.session.auto_model,
                self.session.reasoning_effort.as_deref(),
                self.session.reasoning_effort_auto,
            )
            .await;
        msg.content.insert(0, block);
        msg
    }

    /// Make `posture` the posture the next turn is assembled under. Every
    /// real `Op::SendMessage` runs this at `handle_send_message`; between
    /// turns the op loop runs it for `Op::ChangeMode` alone, so
    /// `Op::EditLastTurn` — which reads these fields, not the snapshot —
    /// and a synthesized turn find the host's switch here instead of
    /// waiting for the next user message.
    fn adopt_posture(&mut self, posture: &TurnPosture) {
        self.last_dispatched_mode = Some(posture.mode);
        self.config.allowed_tools.clone_from(&posture.allowed_tools);
        self.config.blocked_tools.clone_from(&posture.blocked_tools);
        self.session.allow_shell = posture.allow_shell;
        self.config.allow_shell = posture.allow_shell;
        self.session.trust_mode = posture.trust_mode;
        self.config.trust_mode = posture.trust_mode;
        self.session.auto_approve = posture.auto_approve;
        self.session.approval_mode = if posture.auto_approve {
            crate::mode::ApprovalMode::Auto
        } else {
            posture.approval_mode
        };
    }

    /// Handle a send message operation
    #[allow(clippy::too_many_arguments)]
    async fn handle_send_message(
        &mut self,
        content: String,
        image_paths: Vec<PathBuf>,
        mode: AppMode,
        model: String,
        goal_objective: Option<String>,
        reasoning_effort: Option<String>,
        reasoning_effort_auto: bool,
        auto_model: bool,
        allow_shell: bool,
        trust_mode: bool,
        auto_approve: bool,
        approval_mode: crate::mode::ApprovalMode,
        translation_enabled: bool,
        show_thinking: bool,
        is_simple: bool,
        allowed_tools: Option<Vec<String>>,
        blocked_tools: Vec<String>,
    ) -> TurnEnd {
        // Consumed first: no exit below may leave the tag for the next turn.
        let synthesized = std::mem::take(&mut self.synthesizing);
        // Reset cancel token for fresh turn (in case previous was cancelled)
        self.reset_cancel_token();
        // Round 10 TODO-69 — a turn is executing from here until the final
        // `TurnComplete` (cleared just before it is sent). Frontends use this
        // to keep pumping when their own turn queues behind a synthesized
        // idle-wake turn.
        self.turn_in_flight.store(true, Ordering::SeqCst);

        // Stale-steer drain now happens inside the executor (slice 20 §E),
        // just before `executor.run` — see the wire-in below.

        // Create turn context first so start event includes a stable turn id.
        let mut turn = TurnContext::new(self.config.max_steps);
        self.turn_counter = self.turn_counter.saturating_add(1);
        self.capacity_controller
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mark_turn_start(self.turn_counter);

        // Emit turn started event IMMEDIATELY so the UI knows the turn is
        // active. The snapshot below can take 30+ seconds on slow filesystems
        // (e.g. WSL2 /mnt/c) and must not delay the TurnStarted event.
        let _ = self
            .tx_event
            .send(Event::TurnStarted {
                turn_id: turn.id.clone(),
                synthesized,
            })
            .await;

        // Snapshot the workspace BEFORE we touch a single tool. Run the git
        // work on the blocking pool so the async runtime stays responsive;
        // failure is non-fatal (the helper logs at WARN).
        if self.config.snapshots_enabled {
            // Clone the user prompt now — `content` is moved into
            // `user_text_message_with_turn_metadata_for_route` below, so we need
            // a copy for both pre- and post-turn snapshot labels. The
            // label carries a truncated first line so `/rewind`
            // listings are human-readable.
            let snapshot_prompt = content.clone();
            let pre_workspace = self.session.workspace.clone();
            let pre_seq = self.turn_counter;
            let pre_cap = self.config.snapshots_max_workspace_bytes;
            let _ = tokio::task::spawn_blocking(move || {
                pre_turn_snapshot(&pre_workspace, pre_seq, pre_cap, Some(&snapshot_prompt))
            })
            .await;
        }

        // A new turn means any leftover retry banner (success cleared
        // it, failure pinned it) is no longer relevant — reset to idle
        // so the footer doesn't display a stale failure row across
        // turns (#499).
        crate::retry_status::clear();

        // Clone user prompt for post-turn snapshot label before `content`
        // is moved into `user_text_message_with_turn_metadata_for_route` below.
        let snapshot_prompt_post = content.clone();

        // Check if we have the appropriate client
        if self.llm_client.is_none() {
            let message = self
                .llm_client_error
                .as_deref()
                .map(|err| format!("Failed to send message: {err}"))
                .unwrap_or_else(|| "Failed to send message: API client not configured".to_string());
            let _ = self
                .tx_event
                .send(Event::error(ErrorEnvelope::fatal_auth(message.clone())))
                .await;
            self.turn_in_flight.store(false, Ordering::SeqCst);
            let _ = self
                .tx_event
                .send(Event::TurnComplete {
                    usage: turn.usage.clone(),
                    status: TurnOutcomeStatus::Failed,
                    error: Some(message),
                    tool_catalog: None,
                    base_url: None,
                    reported_model: turn.reported_model.clone(),
                    failed_attempts: Vec::new(),
                })
                .await;
            return TurnEnd {
                status: TurnOutcomeStatus::Failed,
                input_tokens: turn.usage.input_tokens,
                output_tokens: turn.usage.output_tokens,
            };
        }

        // `Input` seam: handlers rewrite the submitted text before the
        // working set observes it and the user message is composed — the
        // executor runs with an empty seed, so this is where the main turn's
        // input meets the seam.
        let content = input_through_extensions(
            self.extension_runner.as_ref(),
            codesmith_agent::extension::Scope::Global,
            content,
        )
        .await;
        {
            // The probe stats every path-like token of the message: keep it
            // off the op loop (it stalls on slow mounts).
            let working_set = std::sync::Arc::clone(&self.session.working_set);
            let workspace = self.session.workspace.clone();
            let observed = content.clone();
            tokio::task::spawn_blocking(move || {
                working_set
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .observe_user_message(&observed, &workspace);
            })
            .await
            .expect("the working-set probe does not panic");
        }
        let _force_update_plan_first = should_force_update_plan_first(mode, &content);

        // Three-zone contract (#2264 Phase 2): stage this turn's composition
        // in the scratch zone. `working_set` records the exact path set the
        // `<turn_meta>` below renders (same `sorted_for_prompt` selection);
        // the user message stages here, then commits to the AppendLog before
        // any request runs — production commits at turn start, so the
        // request-time scratch is always empty.
        self.turn_scratch.clear();
        self.turn_scratch.working_set = self
            .session
            .working_set
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prompt_paths();
        let mut user_msg = self
            .user_text_message_with_turn_metadata_offloaded(
                content,
                &model,
                auto_model,
                reasoning_effort.as_deref(),
                reasoning_effort_auto,
            )
            .await;
        append_image_blocks(&mut user_msg, &image_paths);
        // TODO-50: remember the attachments outside the transcript so the
        // post-compaction re-inject hook can re-send them once compaction
        // has summarized the message that carried them.
        self.session.record_media_attachments(&image_paths);
        // A tool call left dangling at the tail (a restored or op-mutated
        // transcript) is closed before the user message lands — after it,
        // an appended result would no longer follow its call.
        self.close_dangling_tool_calls("closed at turn start").await;
        // P3-8: remember where this turn's transcript slice starts (the
        // user message below is its first entry) so the post-turn result
        // claim verifier can scan exactly this turn's assistant/tool traffic.
        let result_verifier_turn_start = self.session.messages.len();
        self.turn_scratch.user_message = Some(user_msg);
        let user_message = self.turn_scratch.user_message.take().expect("staged above");
        // Post-reload projection self-heal: `clear_message_projections`
        // (reload) marked the hub dirty; the new generation registered
        // before this turn started, so refold from the live transcript
        // first, then fold this turn's user message on top — the state
        // stays "fold of the log".
        if let Some(hub) = self.message_projection_hub() {
            if hub.take_dirty() {
                hub.refold_all(&self.session.messages);
            }
            hub.fold_message(&user_message);
        }
        self.session.add_message(user_message);

        let previous_goal_objective = self.config.goal_objective.clone();

        self.session.model = model;
        self.config.model.clone_from(&self.session.model);
        self.refresh_compaction_context_window();
        self.config.goal_objective = goal_objective.clone();
        if normalized_goal_objective(previous_goal_objective.as_deref())
            != normalized_goal_objective(goal_objective.as_deref())
        {
            sync_goal_state_from_host(
                &self.config.goal_state,
                normalized_goal_objective(goal_objective.as_deref()).as_deref(),
                None,
                false,
            );
        }
        self.adopt_posture(&TurnPosture {
            mode,
            allow_shell,
            trust_mode,
            auto_approve,
            approval_mode,
            allowed_tools,
            blocked_tools,
        });
        self.session.reasoning_effort = reasoning_effort;
        self.session.reasoning_effort_auto = reasoning_effort_auto;
        self.session.auto_model = auto_model;
        self.config.translation_enabled = translation_enabled;
        self.config.show_thinking = show_thinking;
        self.config.is_simple = is_simple;

        // Update system prompt to match current mode and include persisted compaction context.
        self.refresh_system_prompt_offloaded(mode).await;
        self.emit_session_updated().await;

        // Build tool registry and tool list for the current mode via the host
        // turn-dispatcher factory. MCP pool/tools are resolved here (they
        // mutate `self.mcp_pool` / call `self.mcp_tools()`) and handed to the
        // factory as already-connected portable values; everything else
        // (`ToolContext`, `ToolRegistryBuilder`, `SubAgentRuntime`, plugin
        // tools, catalog) is assembled host-side by `build_turn_dispatcher`.
        let mcp_pool = if self.config.features.enabled(Feature::Mcp) {
            self.ensure_mcp_pool().await.ok()
        } else {
            None
        };
        let mcp_tools = if self.config.features.enabled(Feature::Mcp) {
            self.mcp_tools().await
        } else {
            Vec::new()
        };

        let req = TurnDispatchRequest {
            mode,
            auto_approve,
            session: &self.session,
            config: &self.config,
            llm_client: self.llm_client.clone(),
            cancel_token: self.cancel_token.clone(),
            tx_event: self.tx_event.clone(),
            tx_subagent_completion: self.tx_subagent_completion.clone(),
            mcp_pool,
            mcp_tools,
            runtime_ui: &self.runtime_ui,
        };
        let plan = self.host.build_turn_dispatcher(req).await;
        let tool_catalog_for_event = match &plan {
            TurnDispatchPlan::NoTools => None,
            TurnDispatchPlan::Tools { tools, .. } => Some(tools.clone()),
        };
        // The same catalog is the request's tool surface — host-built, so
        // `apply_tool_selection` (`[tools] include`/`exclude`, the preset
        // tiers) has already run on it, and the deferral marks stay on: the
        // executor needs them to withhold declared-deferred tools (progressive
        // disclosure) and strips them itself when it emits the request, so no
        // provider ever meets the field.
        let request_catalog = tool_catalog_for_event.clone().map(Arc::new);
        let base_url_for_event = self
            .llm_client
            .as_ref()
            .map(|client| client.base_url().to_string());

        // Main turn: route through HostAgentExecutor (slice 20 §E) — the
        // framework-core executor with the 10 absorbed guardrails. The host
        // pre-pushed the enriched initial user message above (turn_meta +
        // working_set observe), so the executor is invoked with empty
        // `user_text` (its seed push is guarded with `if !user_text.is_empty()`).
        // The legacy engine turn loop is retired (deleted with its 3373-line body +
        // private helpers, formerly in the now-deleted turn_loop.rs).
        let client = self
            .llm_client
            .clone()
            .expect("llm_client guarded non-None at handle_send_message line 1070");
        let tools = plan
            .framework_tool_set()
            .cloned()
            .unwrap_or_else(|| Arc::new(ToolSet::default()));
        let hook_host = plan.tool_registry().and_then(|r| r.hook_host());
        let total_tokens = self
            .session
            .total_usage
            .input_tokens
            .saturating_add(self.session.total_usage.output_tokens)
            .min(u64::from(u32::MAX)) as u32;
        let hook_template = crate::hooks::HookContext::new()
            .with_mode(mode.label())
            .with_workspace(self.session.workspace.clone())
            .with_model(&self.session.model)
            .with_session_id(&self.session.telemetry_session_id)
            .with_thread_id(&self.session.id)
            .with_tokens(total_tokens);
        let callback: Arc<dyn Callback> = Arc::new(
            CallbackBridge::new(Some(self.tx_event.clone()), hook_host, hook_template)
                .with_extension_runner_if_some(self.extension_runner.clone()),
        );
        let executor_config = AgentExecutorConfig {
            max_steps: self.config.max_steps,
            max_tokens: effective_max_output_tokens_for_window(
                self.api_provider,
                &self.session.model,
                self.effective_context_window(&self.session.model),
            ),
            system: self.session.system_prompt.clone(),
            temperature: None,
        };
        let lsp_manager = self.host.lsp();
        let lsp = if lsp_manager.config().enabled {
            Some(LspProbe::new(lsp_manager, self.session.workspace.clone()))
        } else {
            None
        };
        // Snapshot an `Arc` clone of the working set + the model-routing
        // fields into a `TurnMetaProbe` (slice 22 §E) *before* the
        // `&mut self.session` borrow held by `SessionChatHistory` below — so
        // the executor can observe steers + wrap steer / LSP-flush pushes in
        // `<turn_meta>` during `run`, despite the session borrow. The model
        // fields mirror production's session-model variant of
        // `user_text_message_with_turn_metadata` (set above at
        // `self.session.model = model` / `auto_model` / `reasoning_effort*`).
        let turn_meta_probe = TurnMetaProbe::new(
            Arc::clone(&self.session.working_set),
            self.session.workspace.clone(),
            self.session.cwd.clone(),
            self.config.skills_dir.clone(),
            self.session.model.clone(),
            self.session.auto_model,
            self.session.reasoning_effort.clone(),
            self.session.reasoning_effort_auto,
        );
        // Snapshot `Arc` clones of the post-compaction reinject state sources
        // (slice 25b §E) *before* the `&mut self.session` borrow held by
        // `SessionChatHistory` below — so the executor can re-inject plan /
        // todos / subagents / read_files candidates DURING `run`, right after
        // `run_compaction` / `recover_context_overflow` replace the
        // transcript. `plan_state` / `todos` are already `Arc<tokio::Mutex<…>>`
        // on `EngineConfig`; `recent_read_files` is `Arc<std::sync::Mutex<…>>`
        // on `Session` (Arc-ified in slice 25b). Sub-agent state comes from
        // the `subagent_api` arg above (`self.host.subagents()`); the
        // `<turn_meta>` enrich block comes from `turn_meta_probe` above.
        let reinject_probe = ReinjectProbe::new(
            Arc::clone(&self.config.plan_state),
            Arc::clone(&self.config.todos),
            Arc::clone(&self.session.recent_read_files),
            Arc::clone(&self.session.recent_media),
            self.session.model.clone(),
            self.api_provider,
            self.effective_context_window(&self.session.model),
        );
        // W2 P1-1: deliverables watchdog — parse the output paths named in
        // the task instruction (first user text query) and let the turn
        // loop re-check them on disk every cadence, noting gaps mid-run.
        // Built lazily (a fresh engine may not have the first query yet)
        // and then held on the engine, so the re-note schedule survives
        // across turns instead of resetting with each turn's probe.
        if self.deliverables_probe.is_none() {
            self.deliverables_probe = non_empty_deliverables_probe(
                self.session
                    .messages
                    .iter()
                    .find(|m| crate::compaction::is_user_text_query(m))
                    .map(crate::compaction::message_text)
                    .as_deref(),
            );
        }
        // Kernel composition (general-agent model): snapshot this turn's kernel
        // services into `TurnDeps`, then resolve the configured factory
        // (`turn_executor`, default "builtin") from the process-shared
        // registry and build the main turn through the seam. The builtin
        // factory performs exactly the assembly this site used to inline;
        // the snapshot fields mirror the old construction's `Arc` clones
        // (all taken before the `&mut self.session` borrow below).
        let deps = executor_composition::TurnDeps {
            shape: executor_composition::TurnShape::Main,
            client,
            tools,
            callback,
            executor_config,
            request_model: None,
            reasoning_effort: None,
            tx_event: Some(self.tx_event.clone()),
            rx_steer: Arc::clone(&self.rx_steer),
            rx_approval: Some(Arc::clone(&self.rx_approval)),
            rx_user_input: Some(Arc::clone(&self.rx_user_input)),
            rx_subagent_completion: Some(Arc::clone(&self.rx_subagent_completion)),
            cancel_token: self.cancel_token.clone(),
            lsp,
            turn_meta: Some(turn_meta_probe),
            reinject: Some(reinject_probe),
            deliverables: self.deliverables_probe.clone(),
            open_tickets_note: self.config.open_tickets_note.clone(),
            // The main turn persists delivered steers with its transcript;
            // only the child journal needs the announcement.
            steer_delivered: None,
            context: Some(executor_composition::TurnContextSources {
                compaction: self.config.compaction.clone(),
                workspace: self.session.workspace.clone(),
                previous_summary: self.session.compaction_summary_prompt.clone(),
                fact_ledger: Arc::clone(&self.session.fact_ledger),
                api_provider: self.api_provider,
                model: self.session.model.clone(),
                effective_context_window: self.effective_context_window(&self.session.model),
                capacity_controller: Arc::clone(&self.capacity_controller),
                working_set: Arc::clone(&self.session.working_set),
                capacity_profile_window: self.config.capacity.profile_window,
                turn_counter: self.turn_counter,
            }),
            mode,
            max_subagents: self.config.max_subagents,
            max_spawn_depth: self.config.max_spawn_depth,
            plan_mode_state: Some(self.config.plan_mode_state.clone()),
            progressive_disclosure: tool_catalog_for_event.as_deref().is_some_and(|catalog| {
                progressive_disclosure_active(catalog, self.config.progressive_disclosure)
            }),
            stream_idle_timeout: if self.config.stream_idle_timeout.is_zero() {
                None
            } else {
                Some(self.config.stream_idle_timeout)
            },
            stream_idle_retry_increment: self.config.stream_idle_retry_increment,
            request_catalog,
            tool_dispatcher: plan.tool_registry().cloned(),
            extension_runner: self.extension_runner.clone(),
            prefix_stability: self.session.prefix_stability.clone(),
            pending_result_verifications: Some(Arc::clone(&self.pending_result_verifications)),
            tool_durations: Some(Arc::clone(&self.tool_durations)),
            subagents: self.host.subagents(),
            session_id: Some(self.session.id.clone()),
            rhai_loop: Some(self.config.rhai_loop.clone()),
        };
        // Dylib-tier kernel composition, before the selection resolves:
        // adopt any pending extension turn-executor contributions so a
        // freshly loaded/flushed loop is selectable this turn.
        if let Some(runner) = &self.extension_runner {
            runner
                .adopt_pending_turn_executors(executor_composition::adopt_extension_turn_executor);
        }
        let factory = match executor_composition::resolve_turn_executor(&self.config.turn_executor)
        {
            Ok(factory) => factory,
            Err(message) => {
                // Misconfiguration fails loud: the turn aborts with the
                // registered ids and the remedy (this resolution IS the
                // gate — an extension-contributed id exists only here).
                let _ = self
                    .tx_event
                    .send(Event::error(ErrorEnvelope::fatal(message.clone())))
                    .await;
                self.turn_in_flight.store(false, Ordering::SeqCst);
                let _ = self
                    .tx_event
                    .send(Event::TurnComplete {
                        usage: turn.usage.clone(),
                        status: TurnOutcomeStatus::Failed,
                        error: Some(message),
                        tool_catalog: None,
                        base_url: None,
                        reported_model: turn.reported_model.clone(),
                        failed_attempts: Vec::new(),
                    })
                    .await;
                return TurnEnd {
                    status: TurnOutcomeStatus::Failed,
                    input_tokens: turn.usage.input_tokens,
                    output_tokens: turn.usage.output_tokens,
                };
            }
        };
        // Structural ownership (general agent, `turn_lease`): hold this turn's
        // in-flight lease for the executor's lifetime — the reload drain,
        // the executor-replacement guard and the dlclose safety net all
        // read the registry. Taken after the factory resolved (a
        // misconfigured turn holds nothing) and declared BEFORE `built` so
        // it drops after the executor it covers. Depth 0 is what a reload
        // drain leaves alone (from the REPL no main turn is in flight; from
        // the `manage_mods` tool the main turn is the reload's initiator).
        // `dylib_exposed` whenever a runner is bound: the turn's
        // catalog/around chains may be dylib-origin — and an
        // extension-registered executor implies a runner anyway (its
        // registration is generation-bound to one).
        let _turn_lease =
            crate::turn_lease::shared_turn_leases().acquire(crate::turn_lease::TurnLeaseSpec {
                key: crate::turn_lease::TurnLeaseKey {
                    agent: self.session.id.clone(),
                    generation: self
                        .extension_runner
                        .as_ref()
                        .map_or(0, |runner| runner.generation()),
                    executor: self.config.turn_executor.clone(),
                },
                depth: 0,
                cancel: self.cancel_token.clone(),
                dylib_exposed: self.extension_runner.is_some(),
                scope: self.extension_runner.as_ref().map(Arc::downgrade),
            });
        let built = factory.build(deps);
        // The main turn is invoked through the `AgentExecutor` seam, held as
        // a trait object (`Arc<dyn AgentExecutor>`), composed via the
        // turn-executor registry above — the engine itself is the seam's
        // consumer. The post-run harvest (`drain_stale_steers` + the
        // `take_*` reads below) rides the dyn-safe `TurnHarvest` handle the
        // factory returned alongside the executor.
        let main_turn_executor: Arc<dyn AgentExecutor> = built.executor.clone();
        // Kernel composition, runtime half: snapshot the around-turn chain
        // at assembly (registration-effective-next-turn, the tools-change
        // discipline). The main turn's chain; a sub-agent's turn
        // (`run_child_turn`) snapshots its scope's view.
        let around_turn_handlers = self
            .extension_runner
            .as_ref()
            .map(|runner| runner.around_turn_handlers())
            .unwrap_or_default();
        let projection_hub = self.message_projection_hub();
        let mut history =
            SessionChatHistory::new_with_event_tx(&mut self.session, Some(self.tx_event.clone()))
                .with_projection_hub_if_some(projection_hub);
        // Drain steers queued between turns (mirrors the retired pre-turn
        // `while rx_steer.try_recv().is_ok() {}`).
        built.harvest.drain_stale_steers().await;
        let stop_reason = {
            let terminal = main_turn_executor.run(&mut history, String::new());
            if around_turn_handlers.is_empty() {
                // No-extension parity is structural: an empty chain is the
                // bare run, not a wrapper around it.
                terminal.await
            } else {
                let event = codesmith_agent::extension::TurnAroundEvent {
                    turn_id: turn.id.clone(),
                };
                codesmith_agent::extension::wrap_turn_dispatch(
                    &around_turn_handlers,
                    event,
                    terminal,
                )
                .await
            }
        };
        // Release the `&mut self.session` borrow before the post-turn logic
        // (cwd sync / `maybe_advance_cycle` / usage / `TurnComplete` / snapshot)
        // touches `self.session` again.
        drop(history);
        // Turn boundary (#2264): the scratch zone is ephemeral per turn —
        // its user message was committed to the AppendLog before the run and
        // its working-set snapshot only described this turn's `<turn_meta>`.
        self.turn_scratch.clear();
        if matches!(stop_reason, Ok(StopReason::Interrupted))
            && let Some(text) = built.harvest.take_interrupted_text()
        {
            self.commit_interrupted_response(&text).await;
        }
        // Harvest per-turn token usage from the executor (slice 21 §E). The
        // inline stream reducer captured `MessageStart`/`MessageDelta` usage
        // and accumulated it across the turn's streams; this replaces the
        // end-of-turn handoff the retired engine turn loop
        // (`turn.add_usage(&usage)`) used to do inline. Flows into
        // `total_usage.add` below and `Event::TurnComplete.usage`. The
        // executor is constructed fresh each turn, so this starts at zero.
        turn.usage = built.harvest.take_usage();
        // Same one-shot drain for the `MessageStart` model name (in practice the
        // requested id — see `ReplState::reported_model`); flows into
        // `Event::TurnComplete.reported_model`.
        turn.reported_model = built.harvest.take_reported_model();
        // P1-2 — the byte-capped session-log channel: one compact record
        // per completed turn, mirrored from the same harvest the UI's
        // TurnComplete reads (no new event vocabulary). Early-failure
        // completions that never ran the executor are not mirrored — see
        // `telemetry`'s known limitations.
        if let Some(sink) = self.config.telemetry_sink.as_ref()
            && sink.session_log_enabled()
        {
            sink.emit_session_log(serde_json::json!({
                "type": "turn_summary",
                "session_id": self.session.telemetry_session_id,
                "turn_id": turn.id,
                "input_tokens": turn.usage.input_tokens,
                "output_tokens": turn.usage.output_tokens,
                "reported_model": turn.reported_model,
            }));
        }
        // Round-3 TODO-42 — failed-attempt bookkeeping: harvest the turn's
        // failed model rounds (stamping each with the engine turn id the UI
        // saw in `TurnStarted`) onto `Event::TurnComplete`; the REPL persists
        // them onto `SavedSession::failed_attempts`. Log-only — the records
        // never re-enter a model request.
        let mut failed_attempts = built.harvest.take_failed_attempts();
        for record in &mut failed_attempts {
            record.turn_id.clone_from(&turn.id);
            // Journaled in turn order beside the transcript (TODO-59).
            self.session.messages.record_attempt(record.clone());
        }
        // Slice 25a/25c §E: apply the deferred compaction closure. The
        // executor recorded two post-`run` signals during `run`:
        //   • `summary_prompt` (25a) — from the full-compact arms of
        //     `run_compaction` / `recover_context_overflow`. The static
        //     `config.system` snapshot can't fold it mid-`run`; the host now
        //     has `&mut self.session` back, so it folds the summary into
        //     `session.system_prompt` + `compaction_summary_prompt` (visible
        //     to the NEXT turn's snapshot).
        //   • `post_compact_cleanup` (25c) — from the *non-merge* compaction
        //     arms (pre-request micro, recovery micro, hard-trim). The host
        //     runs `post_compact_cleanup` (force-rebuild working set + reset
        //     `last_system_prompt_hash` / `circuit_breaker` /
        //     `micro_compact_state` — the transcript the working set was
        //     derived from is now stale).
        // Order matters: merge FIRST then cleanup, mirroring production's
        // `partial→both` (`mod.rs:1901` merge → `:1905` cleanup). When both
        // fire, cleanup clears the `last_system_prompt_hash` merge just set
        // → `None` → the next turn re-assembles the system prompt
        // (re-folding the merged summary), matching production. The two
        // signals together encode the production XOR: full→merge,
        // micro/partial→cleanup. `reinject` (25b) ran DURING `run`.
        let compaction_summary = built.harvest.take_pending_compaction_summary();
        let needs_cleanup = built.harvest.take_pending_post_compact_cleanup();
        let had_summary = compaction_summary.prompt.is_some();
        if compaction_summary.prompt.is_some() || compaction_summary.folded {
            self.merge_compaction_summary(compaction_summary.prompt, compaction_summary.folded);
        }
        if needs_cleanup {
            crate::compaction::post_compact_cleanup::post_compact_cleanup(&mut self.session);
        }
        if had_summary || needs_cleanup {
            self.emit_session_updated().await;
        }
        // Slice 33 §E: apply the deferred capacity-gate (Gate A) decision. The
        // executor observed + decided mid-loop (seam 1 / seam 4) and signaled
        // via `pending_capacity_decision`. The host now has `&mut self.session`
        // back, so it applies the full `impl Engine` intervention cascade
        // (canonical-state persistence, system-prompt fold, transcript mutation,
        // event emission). The `apply_*` methods call `mark_intervention_applied`
        // again — idempotent (the executor already marked via the probe).
        if let Some(decision) = built.harvest.take_pending_capacity_decision() {
            let snapshot = self
                .capacity_controller
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .last_snapshot()
                .cloned();
            // Clone the client Arc before the `&mut self` borrow in the
            // `apply_*` calls — `as_deref()` on `self.llm_client` would hold
            // an immutable borrow of `self`, conflicting with the mutable one.
            let client_arc = self.llm_client.clone();
            match decision.action {
                GuardrailAction::TargetedContextRefresh => {
                    // §E slice 3c: the executor applied the transcript portion
                    // (LLM compaction + reinject + local-trim fallback) mid-loop
                    // at seam-1 via `ChatHistory` when this decision fired
                    // pre-request, storing the `TargetedRefreshOutcome`. Pass
                    // `skip_transcript = outcome.is_some()` so this runs only the
                    // state work (canonical persist, system-prompt fold, emit,
                    // mark) when a mid-loop refresh ran — it must NOT re-compact
                    // / re-reinject, which would double-mutate the transcript. A
                    // `TargetedContextRefresh` that fell through at seam-4 (risk
                    // grew mid-turn, no seam-1 mid-loop compaction) arrives as
                    // `outcome == None` → `skip_transcript = false` → the full
                    // cascade below, faithful to the pre-3c post-`run` path.
                    let outcome = built.harvest.take_pending_targeted_refresh_outcome();
                    let skip_transcript = outcome.is_some();
                    let client = client_arc.as_deref();
                    let _ = self
                        .apply_targeted_context_refresh(
                            &turn,
                            client,
                            mode,
                            snapshot.as_ref(),
                            skip_transcript,
                            outcome,
                        )
                        .await;
                }
                GuardrailAction::VerifyWithToolReplay => {
                    // §E slice 3b: the executor re-executed the replay candidate
                    // + pushed the `[verification replay]` note mid-loop via
                    // `ChatHistory` (`replay_and_push_verification_note`), storing
                    // the `ReplayOutcome`. Pass `skip_transcript = true` so this
                    // runs only the state work (canonical persist, system-prompt
                    // fold, emit, mark) using the carried outcome — it must NOT
                    // re-execute + re-push, which would double-inject the note.
                    // The state work here is outcome-dependent (canonical note,
                    // `ReplayInfo`, emit label), unlike `VerifyAndReplan`'s
                    // (slice 3a), which is why the outcome is handed across.
                    let outcome = built.harvest.take_pending_replay_outcome();
                    let _ = self
                        .apply_verify_with_tool_replay(
                            &turn,
                            mode,
                            snapshot.as_ref(),
                            plan.tool_registry().map(Arc::as_ref),
                            Arc::clone(&self.tool_exec_lock),
                            self.mcp_pool.clone(),
                            true,
                            outcome,
                        )
                        .await;
                }
                GuardrailAction::VerifyAndReplan => {
                    // §E slice 3a: the executor reset the transcript to
                    // `{latest_user, latest_verified}` mid-loop via `ChatHistory`
                    // when this decision fired (every `VerifyAndReplan` in this
                    // slot came from a seam with a `capacity_gate`, and that path
                    // applies the mid-loop reset). Pass `skip_transcript = true`
                    // so the post-`run` call runs only the state work (canonical
                    // persist, system-prompt fold, emit, mark) and does NOT
                    // re-wipe the transcript — which would discard the model's
                    // post-reset replanning work.
                    let _ = self
                        .apply_verify_and_replan(
                            &turn,
                            mode,
                            snapshot.as_ref(),
                            &decision.reason,
                            true,
                            built.harvest.take_pending_replan_before_tokens(),
                        )
                        .await;
                }
                GuardrailAction::NoIntervention => {}
            }
            self.emit_session_updated().await;
        }
        // §F2b T5 — `AgentSettled` fires after the post-run drain (compaction
        // merge + capacity-decision apply) completes — the engine has settled
        // the agent's run results. Emit-only.
        if let Some(runner) = &self.extension_runner {
            let _ = runner
                .emit(codesmith_agent::extension::ExtensionEvent::AgentSettled)
                .await;
        }
        let (status, error) = match stop_reason {
            // `PlanApproved` is a completed turn: the harness stopped it at a
            // point the model cannot act on, and the next dispatch starts the
            // implementation with the restored toolset (the REPL submits that
            // kickoff itself when it approves).
            Ok(StopReason::NoToolCalls)
            | Ok(StopReason::MaxSteps)
            | Ok(StopReason::PlanApproved) => (TurnOutcomeStatus::Completed, None),
            Ok(StopReason::Interrupted) => (TurnOutcomeStatus::Interrupted, None),
            Ok(StopReason::Error(msg)) => (TurnOutcomeStatus::Failed, Some(msg)),
            Err(e) => (TurnOutcomeStatus::Failed, Some(e.to_string())),
        };

        // Sync session.cwd from worktree state after each turn. P2-6: a cwd
        // captured by `exec_shell` this turn (the model `cd`'d) wins over the
        // worktree/workspace defaults — the slot is turn-scoped, so a turn
        // with no shell commands keeps the prior behavior. While a worktree
        // is active, only captures *inside* the worktree are honored (a `cd`
        // out of the tree must not leak the isolation boundary).
        {
            let captured = plan
                .tool_registry()
                .and_then(|registry| registry.session_cwd_override());
            let wt_state = self.config.worktree_state.lock().unwrap();
            let worktree = if wt_state.active {
                wt_state.worktree_path.clone()
            } else {
                None
            };
            match (captured, worktree) {
                (Some(captured), Some(wt)) if captured.starts_with(&wt) => {
                    self.session.cwd = captured;
                }
                (Some(captured), None) => {
                    self.session.cwd = captured;
                }
                (_, Some(wt)) => {
                    self.session.cwd = wt;
                }
                (None, None) => {
                    self.session.cwd = self.session.workspace.clone();
                }
            }
        }

        // Checkpoint-restart cycle boundary (issue #124). Run BEFORE
        // TurnComplete so the engine loop doesn't block the terminal after
        // the turn signal (#234). The status chip ("↻ context refreshing...")
        // is visible during the wait, and once TurnComplete fires the
        // terminal is immediately responsive. No-op unless the estimated
        // input tokens have crossed the per-cycle threshold.
        if matches!(status, TurnOutcomeStatus::Completed) {
            self.maybe_advance_cycle(mode).await;
        }

        self.close_dangling_tool_calls("closed at turn end").await;

        // Update session usage
        self.session.total_usage.add(&turn.usage);

        // The turn's transcript reaches the journal before the UI hears the
        // turn ended — hosts write the snapshot on `TurnComplete`, and the
        // journal must never trail it.
        self.flush_journal().await;

        // Emit turn complete event — after all post-turn bookkeeping so
        // the terminal is immediately responsive when the UI receives it.
        // The in-flight flag clears first (TODO-69): a frontend pumping on
        // `TurnComplete` re-checks it to decide whether to keep pumping, so
        // it must already read false by the time the event arrives.
        self.turn_in_flight.store(false, Ordering::SeqCst);
        let turn_end = TurnEnd {
            status,
            input_tokens: turn.usage.input_tokens,
            output_tokens: turn.usage.output_tokens,
        };
        let _ = self
            .tx_event
            .send(Event::TurnComplete {
                usage: turn.usage,
                status,
                error,
                tool_catalog: tool_catalog_for_event,
                base_url: base_url_for_event,
                reported_model: turn.reported_model,
                failed_attempts,
            })
            .await;

        // Post-turn snapshot. Fire-and-forget: TurnComplete is already
        // emitted, so the UI is unblocked and the user can type / select /
        // paste immediately (#234). The git work proceeds on the blocking
        // pool without forcing the engine loop to await it.
        if self.config.snapshots_enabled {
            // `snapshot_prompt_post` was cloned from `content` above,
            // before `content` was moved into the session messages.
            let post_workspace = self.session.workspace.clone();
            let post_seq = self.turn_counter;
            let post_cap = self.config.snapshots_max_workspace_bytes;
            crate::utils::spawn_blocking_supervised("post-turn-snapshot", move || {
                post_turn_snapshot(
                    &post_workspace,
                    post_seq,
                    post_cap,
                    Some(&snapshot_prompt_post),
                );
            });
        }

        // P3-8 result claim verifier — the first domino of the continuous
        // evolution loop. After a completed turn, scan this turn's transcript
        // slice for a "tests pass / build succeeds" claim in the final
        // assistant message; when found, re-run the verification-class
        // command the model itself executed this turn (approved-replay — see
        // `result_verifier` module docs for the safety contract) and record
        // the four-element verdict. Fire-and-forget like the post-turn
        // snapshot: TurnComplete is already out, the UI is unblocked, and the
        // verdict lands on the engine-held pending buffer for the next
        // turn's first pre-request flush — appended at the tail, never
        // rewriting history.
        if self.config.result_claim_verifier && matches!(status, TurnOutcomeStatus::Completed) {
            let start = result_verifier_turn_start.min(self.session.messages.len());
            let turn_messages: Vec<Message> = self.session.messages[start..].to_vec();
            if let Some(claim) = result_verifier::detect_claim(&turn_messages) {
                let command =
                    result_verifier::find_verification_command(&turn_messages, claim.kind).map(
                        |mut command| {
                            // The original execution's duration is not in the
                            // persisted transcript (tool-result blocks carry
                            // rendered content only) — read it from the
                            // engine-held per-turn duration record.
                            command.source_duration_ms = self
                                .tool_durations
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .get(&command.tool_use_id)
                                .copied();
                            command
                        },
                    );
                let dispatcher = plan.tool_registry().cloned();
                let pending = Arc::clone(&self.pending_result_verifications);
                let tx_event = self.tx_event.clone();
                let model = self.session.model.clone();
                // The replay must pass the same gates the turn's own
                // dispatch would: a dedicated callback bridge (hooks +
                // UI events bracket the re-run — `verify_claim` emits
                // on_tool_start/on_tool_end through it) and the cancel
                // token of the turn that produced the claim (an Esc on it
                // stops the replay); the engine-lifetime token stops it at
                // shutdown. An Esc on a LATER turn does not reach it.
                let hook_host = plan.tool_registry().and_then(|r| r.hook_host());
                let replay_callback: Arc<dyn Callback> = Arc::new(
                    CallbackBridge::new(
                        Some(self.tx_event.clone()),
                        hook_host,
                        crate::hooks::HookContext::new()
                            .with_workspace(self.session.workspace.clone())
                            .with_model(&self.session.model),
                    )
                    .with_extension_runner_if_some(self.extension_runner.clone()),
                );
                let cancel_token = self.cancel_token.clone();
                let lifetime_cancel = self.lifetime_cancel.clone();
                let extension_runner = self.extension_runner.clone();
                spawn_supervised(
                    "result-verifier",
                    std::panic::Location::caller(),
                    async move {
                        // Dropping the replay future kills the process it
                        // re-ran (the foreground wait's drop guard).
                        let block = tokio::select! {
                            block = result_verifier::verify_claim(
                                dispatcher,
                                Some(replay_callback),
                                cancel_token,
                                claim,
                                command,
                            ) => block,
                            () = lifetime_cancel.cancelled() => return,
                        };
                        pending
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(block.clone());
                        // P3-9 step 1: every verdict is appended to the
                        // local evolution log (best-effort — see
                        // `evolution_log`) so the machinery itself becomes
                        // observable before anything tries to evaluate it.
                        crate::evolution_log::record_verdict(
                            &model,
                            block.kind,
                            block.failure_type(),
                            &block.phrase,
                            block.command.as_deref(),
                            block.exit_code,
                        );
                        let _ = tx_event
                            .send(Event::ResultVerification {
                                verdict: block.kind,
                                claim: block.phrase.clone(),
                                command: block.command.clone(),
                                exit_code: block.exit_code,
                                failure_type: block.failure_type(),
                            })
                            .await;
                        // The same verdict reaches extension handlers as
                        // `result-verified` (emit-only) at the main-turn
                        // scope — a behavior mod (e.g. a reflexion ledger)
                        // reacts without parsing the transcript.
                        if let Some(runner) = extension_runner {
                            let _ = runner
                                .emit(codesmith_agent::extension::ExtensionEvent::ResultVerified(
                                    codesmith_agent::extension::ResultVerifiedEvent {
                                        verdict: block.kind.as_str().to_string(),
                                        claim: block.phrase.clone(),
                                        command: block.command.clone(),
                                        exit_code: block.exit_code,
                                    },
                                ))
                                .await;
                        }
                    },
                );
            }
        }
        turn_end
    }

    async fn handle_manual_compaction(&mut self, mode: crate::ops::CompactMode) {
        if matches!(mode, crate::ops::CompactMode::Memory) {
            self.handle_session_memory_compaction().await;
            return;
        }

        let id = format!("compact_{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let zero_usage = Usage {
            input_tokens: 0,
            output_tokens: 0,
            ..Usage::default()
        };
        let Some(client) = self.llm_client.clone() else {
            let message = "Manual compaction unavailable: API client not configured".to_string();
            self.emit_compaction_failed(id, false, message.clone())
                .await;
            let _ = self
                .tx_event
                .send(Event::error(ErrorEnvelope::fatal_auth(message.clone())))
                .await;
            let _ = self
                .tx_event
                .send(Event::TurnComplete {
                    usage: zero_usage,
                    status: TurnOutcomeStatus::Failed,
                    error: Some(message),
                    tool_catalog: None,
                    base_url: None,
                    reported_model: None,
                    failed_attempts: Vec::new(),
                })
                .await;
            return;
        };

        let start_message = "Manual context compaction started".to_string();
        self.emit_compaction_started(id.clone(), false, start_message)
            .await;

        let compaction_pins = self
            .session
            .working_set
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pinned_message_indices(&self.session.messages, &self.session.workspace);
        let compaction_paths = self
            .session
            .working_set
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .top_paths(24);
        let messages_before = self.session.messages.len();
        let mut turn_status = TurnOutcomeStatus::Completed;
        let mut turn_error = None;

        let enhancements = self.build_compaction_enhancements().await;
        match compact_messages_safe(
            &*client,
            &self.session.messages,
            &self.config.compaction,
            Some(&self.session.workspace),
            Some(&compaction_pins),
            Some(&compaction_paths),
            enhancements.as_ref(),
        )
        .await
        {
            Ok(result) => {
                if !result.messages.is_empty() || self.session.messages.is_empty() {
                    let messages_after = result.messages.len();
                    self.rebuild_transcript(RebuildReason::ManualCompaction, result.messages);
                    self.merge_compaction_summary(
                        result.summary_prompt,
                        result.summary_folded_previous,
                    );
                    let target_budget = context_input_budget_for_window(
                        self.effective_context_window(&self.session.model),
                        self.api_provider,
                        &self.session.model,
                    );
                    self.reinject_compaction_attachments(target_budget).await;
                    self.emit_session_updated().await;
                    let removed = messages_before.saturating_sub(messages_after);
                    let message = if result.retries_used > 0 {
                        format!(
                            "Compaction complete: {messages_before} → {messages_after} messages ({removed} removed, {} retries)",
                            result.retries_used
                        )
                    } else {
                        format!(
                            "Compaction complete: {messages_before} → {messages_after} messages ({removed} removed)"
                        )
                    };
                    self.emit_compaction_completed(
                        id,
                        false,
                        message,
                        Some(messages_before),
                        Some(messages_after),
                    )
                    .await;
                } else {
                    let message = "Compaction skipped: produced empty result".to_string();
                    self.emit_compaction_failed(id, false, message.clone())
                        .await;
                    turn_status = TurnOutcomeStatus::Failed;
                    turn_error = Some(message);
                }
            }
            Err(err) => {
                let message = format!("Manual context compaction failed: {err}");
                self.emit_compaction_failed(id, false, message.clone())
                    .await;
                let _ = self.tx_event.send(Event::status(message.clone())).await;
                turn_status = TurnOutcomeStatus::Failed;
                turn_error = Some(message);
            }
        }

        let _ = self
            .tx_event
            .send(Event::TurnComplete {
                usage: zero_usage,
                status: turn_status,
                error: turn_error,
                tool_catalog: None,
                base_url: None,
                reported_model: None,
                failed_attempts: Vec::new(),
            })
            .await;
    }

    async fn handle_session_memory_compaction(&mut self) {
        let id = format!("compact_{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let zero_usage = Usage {
            input_tokens: 0,
            output_tokens: 0,
            ..Usage::default()
        };

        self.emit_compaction_started(
            id.clone(),
            false,
            "Session-memory context compaction started".to_string(),
        )
        .await;

        let (memory_source, memory_content) = match self.session_memory_compaction_content().await {
            Ok(Some(content)) => content,
            Ok(None) => {
                let message = "Session-memory compaction skipped: no enabled MEMORY.md or user memory content found".to_string();
                self.emit_compaction_failed(id, false, message.clone())
                    .await;
                let _ = self.tx_event.send(Event::status(message.clone())).await;
                let _ = self
                    .tx_event
                    .send(Event::TurnComplete {
                        usage: zero_usage,
                        status: TurnOutcomeStatus::Failed,
                        error: Some(message),
                        tool_catalog: None,
                        base_url: None,
                        reported_model: None,
                        failed_attempts: Vec::new(),
                    })
                    .await;
                return;
            }
            Err(err) => {
                let message = format!("Session-memory compaction failed to load memory: {err}");
                self.emit_compaction_failed(id, false, message.clone())
                    .await;
                let _ = self.tx_event.send(Event::status(message.clone())).await;
                let _ = self
                    .tx_event
                    .send(Event::TurnComplete {
                        usage: zero_usage,
                        status: TurnOutcomeStatus::Failed,
                        error: Some(message),
                        tool_catalog: None,
                        base_url: None,
                        reported_model: None,
                        failed_attempts: Vec::new(),
                    })
                    .await;
                return;
            }
        };

        let config = &self.session.session_memory_compact_config;
        if !should_use_session_memory_compact(&memory_content, &self.session.messages, config) {
            let message = format!(
                "Session-memory compaction skipped: conversation is below the {} token threshold or memory is empty",
                config.max_retain_tokens
            );
            self.emit_compaction_failed(id, false, message.clone())
                .await;
            let _ = self.tx_event.send(Event::status(message.clone())).await;
            let _ = self
                .tx_event
                .send(Event::TurnComplete {
                    usage: zero_usage,
                    status: TurnOutcomeStatus::Failed,
                    error: Some(message),
                    tool_catalog: None,
                    base_url: None,
                    reported_model: None,
                    failed_attempts: Vec::new(),
                })
                .await;
            return;
        }

        let messages_before = self.session.messages.len();
        let result = session_memory_compact(&self.session.messages, &memory_content, config);
        let messages_after = result.messages.len();

        if result.removed_count == 0 || messages_after == messages_before {
            let message =
                "Session-memory compaction skipped: no messages could be removed".to_string();
            self.emit_compaction_failed(id, false, message.clone())
                .await;
            let _ = self.tx_event.send(Event::status(message.clone())).await;
            let _ = self
                .tx_event
                .send(Event::TurnComplete {
                    usage: zero_usage,
                    status: TurnOutcomeStatus::Failed,
                    error: Some(message),
                    tool_catalog: None,
                    base_url: None,
                    reported_model: None,
                    failed_attempts: Vec::new(),
                })
                .await;
            return;
        }

        self.rebuild_transcript(RebuildReason::ManualCompaction, result.messages);
        self.merge_compaction_summary(result.summary_prompt, false);
        let target_budget = context_input_budget_for_window(
            self.effective_context_window(&self.session.model),
            self.api_provider,
            &self.session.model,
        );
        self.reinject_compaction_attachments(target_budget).await;
        self.emit_session_updated().await;
        let removed = messages_before.saturating_sub(messages_after);
        let message = format!(
            "Session-memory compaction complete using {memory_source}: {messages_before} → {messages_after} messages ({removed} removed)"
        );
        self.emit_compaction_completed(
            id,
            false,
            message,
            Some(messages_before),
            Some(messages_after),
        )
        .await;
        let _ = self
            .tx_event
            .send(Event::TurnComplete {
                usage: zero_usage,
                status: TurnOutcomeStatus::Completed,
                error: None,
                tool_catalog: None,
                base_url: None,
                reported_model: None,
                failed_attempts: Vec::new(),
            })
            .await;
    }

    /// Reads the session-memory source file on the blocking pool — a
    /// real fs read, not worker-safe work.
    async fn session_memory_compaction_content(&self) -> std::io::Result<Option<(String, String)>> {
        let kod_enabled = self.config.kod_enabled;
        let memory_dir = self.config.memory_dir.clone();
        let memory_enabled = self.config.memory_enabled;
        let memory_path = self.config.memory_path.clone();
        tokio::task::spawn_blocking(move || {
            Self::session_memory_compaction_content_blocking(
                kod_enabled,
                &memory_dir,
                memory_enabled,
                &memory_path,
            )
        })
        .await
        .map_err(|e| std::io::Error::other(format!("memory read task failed: {e}")))?
    }

    fn session_memory_compaction_content_blocking(
        kod_enabled: bool,
        memory_dir: &std::path::Path,
        memory_enabled: bool,
        memory_path: &std::path::Path,
    ) -> std::io::Result<Option<(String, String)>> {
        if kod_enabled {
            let entrypoint = crate::knowledge::paths::resolve_memory_entrypoint(memory_dir);
            match std::fs::read_to_string(&entrypoint) {
                Ok(content) if !content.trim().is_empty() => {
                    return Ok(Some((entrypoint.display().to_string(), content)));
                }
                Ok(_) => return Ok(None),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(err),
            }
        }

        if memory_enabled {
            match std::fs::read_to_string(memory_path) {
                Ok(content) if !content.trim().is_empty() => {
                    return Ok(Some((memory_path.display().to_string(), content)));
                }
                Ok(_) => return Ok(None),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(err),
            }
        }

        Ok(None)
    }

    /// Build the [`HookContext`] used when firing `PreCompact` hooks from
    /// the compaction path. Kept minimal: workspace, model, and current
    /// input-token estimate — enough for a hook to decide what to preserve.
    fn build_compaction_hook_context(&self) -> HookContext {
        HookContext::new()
            .with_workspace(self.session.workspace.clone())
            .with_model(&self.session.model)
            .with_tokens(self.estimated_input_tokens().min(u32::MAX as usize) as u32)
    }

    /// Assemble the optional enhancements handed to [`compact_messages_safe`]:
    /// a cloned hook handle (`Arc<dyn HookHost>`, so the caller may mutate
    /// session state after the call) plus whatever session-memory content is
    /// currently on disk.
    ///
    /// Always returns `Some`: the session fact ledger is unconditionally
    /// attached (compaction drops feed it, and it renders into the summary),
    /// with hooks / session-memory added when available.
    async fn build_compaction_enhancements(&self) -> Option<CompactionEnhancements> {
        let hooks = self.host.hooks().map(|executor| {
            let context = self
                .build_compaction_hook_context()
                .with_session_id(&self.session.telemetry_session_id)
                .with_thread_id(&self.session.id);
            (executor, context)
        });

        let session_memory = match self.session_memory_compaction_content().await {
            Ok(Some((_source, content))) => Some(SessionMemorySidecar {
                memory_content: content,
                config: self.session.session_memory_compact_config.clone(),
            }),
            Ok(None) => None,
            Err(err) => {
                tracing::warn!(
                    target: "compaction",
                    error = %err,
                    "failed to load session memory for session-memory-first compaction; skipping",
                );
                None
            }
        };

        // Always present: the session fact ledger rides every host-side
        // compaction, with hooks / session-memory added when available.
        // Strategy directives stay `None` here: the mod-registered strategy
        // seam governs the executor's auto-compaction path (run_compaction)
        // in v1 — see `compaction::strategy` known limitations.
        Some(CompactionEnhancements {
            hooks,
            session_memory,
            fact_ledger: Some(Arc::clone(&self.session.fact_ledger)),
            strategy: None,
            // Fold the existing summary into the next request so the
            // carrier is replaced, not appended (same posture as the
            // executor's auto path).
            previous_summary: self
                .session
                .compaction_summary_prompt
                .as_ref()
                .map(crate::compaction::prompt_summary_text),
        })
    }

    async fn handle_purge(&mut self) {
        let zero_usage = Usage {
            input_tokens: 0,
            output_tokens: 0,
            ..Usage::default()
        };
        let Some(client) = self.llm_client.clone() else {
            let message = "Purge unavailable: API client not configured".to_string();
            emit_purge_failed(&self.tx_event, message.clone()).await;
            let _ = self
                .tx_event
                .send(Event::error(ErrorEnvelope::fatal_auth(message.clone())))
                .await;
            let _ = self
                .tx_event
                .send(Event::TurnComplete {
                    usage: zero_usage,
                    status: TurnOutcomeStatus::Failed,
                    error: Some(message),
                    tool_catalog: None,
                    base_url: None,
                    reported_model: None,
                    failed_attempts: Vec::new(),
                })
                .await;
            return;
        };

        emit_purge_started(
            &self.tx_event,
            "Agent context purge in progress\u{2026}".to_string(),
        )
        .await;
        let messages_before = self.session.messages.len();

        let (status, error) = match run_purge(
            client.as_ref(),
            &self.session.messages,
            &self.session.model,
            self.session.reasoning_effort.clone(),
            effective_max_output_tokens_for_window(
                self.api_provider,
                &self.session.model,
                self.effective_context_window(&self.session.model),
            ),
        )
        .await
        {
            Ok(result) => {
                let messages_after = result.messages.len();
                self.rebuild_transcript(RebuildReason::Purge, result.messages);
                self.emit_session_updated().await;

                let summary = format!(
                    "Purge complete: {messages_before} → {messages_after} messages \
                         ({} removed, {} condensed)",
                    result.removed_count, result.replaced_count,
                );
                emit_purge_completed(
                    &self.tx_event,
                    messages_before,
                    messages_after,
                    result.removed_count,
                    result.replaced_count,
                    summary,
                )
                .await;
                (TurnOutcomeStatus::Completed, None)
            }
            Err(e) => {
                emit_purge_failed(&self.tx_event, e.clone()).await;
                (TurnOutcomeStatus::Failed, Some(e))
            }
        };

        let _ = self
            .tx_event
            .send(Event::TurnComplete {
                usage: zero_usage,
                status,
                error,
                tool_catalog: None,
                base_url: None,
                reported_model: None,
                failed_attempts: Vec::new(),
            })
            .await;
    }

    /// The one context window for `model` on this engine's provider.
    ///
    /// Resolution order: [`EngineConfig::context_window_override`] → provider
    /// capability → static model table → the 128K legacy floor. Every
    /// window-dependent path (preflight, capacity observation, compaction
    /// limits, status via the host's mirror of the same resolver) reads this
    /// answer, so a configured 1M window can no longer be displayed while the
    /// engine enforces 200K. Callers normally pass `self.session.model`;
    /// `Op::SetCompaction` passes the incoming config's own model, which is
    /// the one its summary request will name.
    pub(crate) fn effective_context_window(&self, model: &str) -> u32 {
        crate::config_types::effective_context_window(
            self.api_provider,
            model,
            self.config.context_window_override,
        )
    }

    /// Re-resolve compaction's model and cached window after a model switch.
    /// The window must describe the model the summary request names, so both
    /// move together. `token_threshold` stays host-owned: a host may pin it
    /// (`/autocompact <tokens>`), and it pushes it through
    /// `Op::SetCompaction` — recomputing here would clobber that pin.
    fn refresh_compaction_context_window(&mut self) {
        self.config.compaction.model.clone_from(&self.session.model);
        let window = self.effective_context_window(&self.session.model);
        self.config.compaction.context_window = Some(window);
        self.config.compaction.output_cap =
            crate::models::max_output_tokens_for_model(&self.session.model);
    }

    pub fn estimated_input_tokens(&self) -> usize {
        estimate_input_tokens_conservative(
            &self.session.messages,
            self.session.system_prompt.as_ref(),
        )
    }

    fn trim_oldest_messages_to_budget(&mut self, target_input_budget: usize) -> usize {
        let mut removed = 0usize;
        // Work on a detached copy, then swap back through the audited
        // rebuild — the AppendLog type has no in-place `remove(0)`.
        let mut messages = self.session.messages.to_vec();
        while messages.len() > MIN_RECENT_MESSAGES_TO_KEEP
            && estimate_input_tokens_conservative(&messages, self.session.system_prompt.as_ref())
                > target_input_budget
        {
            messages.remove(0);
            removed = removed.saturating_add(1);
        }
        if removed > 0 {
            // Drop results orphaned by the trim so the transcript keeps the
            // every-tool_use-has-a-tool_result contract (see
            // `enforce_tool_pairs_after_front_trim`).
            removed += capacity_flow::enforce_tool_pairs_after_front_trim(&mut messages);
            // The audited wrapper: it refolds extension message projections
            // and emits `TranscriptRebuilt` — the direct session call skipped
            // both on a live capacity-cascade path.
            self.rebuild_transcript(RebuildReason::FrontTrim, messages);
        }
        removed
    }

    #[allow(dead_code)]
    async fn recover_context_overflow(
        &mut self,
        client: &dyn crate::llm_client::LlmClient,
        reason: &str,
    ) -> bool {
        let Some(target_budget) = context_input_budget_for_window(
            self.effective_context_window(&self.session.model),
            self.api_provider,
            &self.session.model,
        ) else {
            return false;
        };

        let id = format!("compact_{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let start_message = format!("Emergency context compaction started ({reason})");
        self.emit_compaction_started(id.clone(), true, start_message)
            .await;

        let before_tokens = self.estimated_input_tokens();
        let before_count = self.session.messages.len();

        // Phase 1: Responsive compact cascade — try cheapest recovery first.
        use crate::compaction::responsive_compact::{
            ResponsiveCompactAction, next_recovery_action,
        };
        let mut responsive_state = self.session.responsive_compact_state.clone();
        let mut recovery_attempt = 0u32;

        loop {
            let action = next_recovery_action(&responsive_state, recovery_attempt);
            match action {
                ResponsiveCompactAction::MicroCompact => {
                    let mut messages = self.session.messages.to_vec();
                    let sweep = crate::compaction::micro_compact::SweepRules::from_runner(
                        self.extension_runner.as_ref(),
                    );
                    let bytes = crate::compaction::micro_compact::micro_compact_messages(
                        &mut messages,
                        &mut self.session.micro_compact_state,
                        &sweep,
                    );
                    if bytes > 0 {
                        self.rebuild_transcript(RebuildReason::MicroCompaction, messages);
                        if self.estimated_input_tokens() <= target_budget {
                            crate::compaction::post_compact_cleanup::post_compact_cleanup(
                                &mut self.session,
                            );
                            let _ = self
                                .tx_event
                                .send(Event::status(
                                    "Emergency recovery: micro-compaction cleared enough context"
                                        .to_string(),
                                ))
                                .await;
                            self.emit_compaction_completed(
                                id.clone(),
                                true,
                                "Micro-compaction recovery".to_string(),
                                Some(before_count),
                                Some(self.session.messages.len()),
                            )
                            .await;
                            return true;
                        }
                    }
                    responsive_state.record_overflow();
                }
                ResponsiveCompactAction::PartialFrom | ResponsiveCompactAction::PartialUpTo => {
                    let direction = if action == ResponsiveCompactAction::PartialFrom {
                        crate::compaction::partial_compact::PartialCompactDirection::From
                    } else {
                        crate::compaction::partial_compact::PartialCompactDirection::UpTo
                    };
                    let pivot = crate::compaction::partial_compact::find_pivot_for_budget(
                        &self.session.messages,
                        direction,
                        target_budget / 2,
                    );
                    let request = crate::compaction::partial_compact::PartialCompactRequest {
                        direction,
                        pivot_index: pivot,
                        model: self.config.compaction.model.clone(),
                        context_window: self.config.compaction.context_window,
                        user_feedback: Some(reason.to_string()),
                    };
                    match crate::compaction::partial_compact::partial_compact(
                        client,
                        &self.session.messages,
                        &request,
                        self.config.compaction.cache_summary,
                    )
                    .await
                    {
                        Ok(result) => {
                            if !result.messages.is_empty() {
                                self.rebuild_transcript(
                                    RebuildReason::ContextOverflowRecovery,
                                    result.messages,
                                );
                                self.merge_compaction_summary(result.summary_prompt, false);
                                self.reinject_compaction_attachments(Some(target_budget))
                                    .await;
                                if self.estimated_input_tokens() <= target_budget {
                                    crate::compaction::post_compact_cleanup::post_compact_cleanup(
                                        &mut self.session,
                                    );
                                    let _ = self.tx_event.send(Event::status(
                                        format!("Emergency recovery: partial compaction ({}) succeeded", if direction == crate::compaction::partial_compact::PartialCompactDirection::From { "From" } else { "UpTo" })
                                    )).await;
                                    self.emit_compaction_completed(
                                        id.clone(),
                                        true,
                                        "Partial compaction recovery".to_string(),
                                        Some(before_count),
                                        Some(self.session.messages.len()),
                                    )
                                    .await;
                                    return true;
                                }
                            }
                            responsive_state.record_overflow();
                        }
                        Err(_) => {
                            responsive_state.record_overflow();
                        }
                    }
                }
                ResponsiveCompactAction::FullCompact => {
                    break; // Fall through to existing full compact logic below.
                }
                ResponsiveCompactAction::Fail => {
                    break; // No more recovery attempts — fall through to trim.
                }
            }
            recovery_attempt += 1;
            if responsive_state.is_exhausted() {
                break;
            }
        }

        self.session.responsive_compact_state = responsive_state;

        // Phase 2: Full LLM compaction (existing logic).
        let mut retries_used = 0u32;
        let mut summary_prompt = None;
        let mut compacted_messages = self.session.messages.to_vec();

        let mut forced_config = self.config.compaction.clone();
        forced_config.enabled = true;
        forced_config.token_threshold = forced_config
            .token_threshold
            .min(target_budget.saturating_sub(1))
            .max(1);
        // v0.8.11: forced compaction (capacity guardrail) bypasses the floor
        // because we're at a hard ceiling and have to free budget regardless
        // of cache cost.
        forced_config.auto_floor_tokens = 0;

        let enhancements = self.build_compaction_enhancements().await;
        match compact_messages_safe(
            client,
            &self.session.messages,
            &forced_config,
            Some(&self.session.workspace),
            None,
            None,
            enhancements.as_ref(),
        )
        .await
        {
            Ok(result) => {
                retries_used = result.retries_used;
                compacted_messages = result.messages;
                summary_prompt = result.summary_prompt;
            }
            Err(err) => {
                let _ = self
                    .tx_event
                    .send(Event::status(format!(
                        "Emergency compaction API pass failed: {err}. Falling back to local trim."
                    )))
                    .await;
            }
        }

        if !compacted_messages.is_empty() || self.session.messages.is_empty() {
            self.rebuild_transcript(RebuildReason::ContextOverflowRecovery, compacted_messages);
        }
        self.merge_compaction_summary(summary_prompt, false);
        self.reinject_compaction_attachments(Some(target_budget))
            .await;

        let trimmed = self.trim_oldest_messages_to_budget(target_budget);
        if trimmed > 0 {
            self.reinject_compaction_attachments(Some(target_budget))
                .await;
        }
        self.emit_session_updated().await;
        let after_tokens = self.estimated_input_tokens();
        let after_count = self.session.messages.len();
        let recovered = after_tokens <= target_budget
            && (after_tokens < before_tokens || after_count < before_count || trimmed > 0);

        if recovered {
            let removed = before_count.saturating_sub(after_count);
            let mut details = format!(
                "Emergency compaction complete: {before_count} → {after_count} messages ({removed} removed), ~{before_tokens} → ~{after_tokens} tokens"
            );
            if retries_used > 0 {
                details.push_str(&format!(" ({retries_used} retries)"));
            }
            if trimmed > 0 {
                details.push_str(&format!(", trimmed {trimmed} oldest"));
            }
            self.emit_compaction_completed(
                id,
                true,
                details.clone(),
                Some(before_count),
                Some(after_count),
            )
            .await;
            let _ = self.tx_event.send(Event::status(details)).await;
            return true;
        }

        let message = format!(
            "Emergency context compaction failed to reduce request below model limit \
             (estimate ~{after_tokens} tokens, budget ~{target_budget})."
        );
        self.emit_compaction_failed(id, true, message.clone()).await;
        let _ = self.tx_event.send(Event::status(message)).await;
        false
    }
    async fn ensure_mcp_pool(&mut self) -> Result<Arc<McpPool>, ToolError> {
        if let Some(pool) = self.mcp_pool.as_ref() {
            return Ok(Arc::clone(pool));
        }
        // The load reads and stats the config file: keep it off the op
        // loop (it stalls on slow mounts).
        let config_path = self.session.mcp_config_path.clone();
        let mut pool = tokio::task::spawn_blocking(move || McpPool::from_config_path(&config_path))
            .await
            .map_err(|join| {
                ToolError::execution_failed(format!("MCP config load task failed: {join}"))
            })?
            .map_err(|e| ToolError::execution_failed(format!("Failed to load MCP config: {e}")))?;
        if let Some(decider) = self.config.network_policy.as_ref() {
            pool = pool.with_network_policy(decider.clone());
        }
        let pool = Arc::new(pool);
        self.mcp_pool = Some(Arc::clone(&pool));
        Ok(pool)
    }

    async fn mcp_tools(&mut self) -> Vec<Tool> {
        let pool = match self.ensure_mcp_pool().await {
            Ok(pool) => pool,
            Err(err) => {
                let _ = self.tx_event.send(Event::status(err.to_string())).await;
                return Vec::new();
            }
        };

        let errors = pool.connect_all().await;
        for (server, err) in errors {
            let _ = self
                .tx_event
                .send(Event::status(format!(
                    "Failed to connect MCP server '{server}': {err:#}"
                )))
                .await;
        }

        pool.to_api_tools()
    }

    /// Handle a turn using the DeepSeek API.
    #[allow(clippy::too_many_lines)]
    /// Run the pre-request layered-context checkpoint (#159). Checks whether
    /// the active input estimate has crossed a soft-seam threshold and, if so,
    /// produces an `<archived_context>` block via Flash and appends it as an
    /// assistant message. Called from the executor turn loop before each API
    /// request so the model always has the latest navigation aids.
    #[allow(dead_code)]
    async fn layered_context_checkpoint(&mut self) {
        let Some(seam_mgr) = self.host.seam() else {
            return;
        };
        if !seam_mgr.enabled() {
            return;
        }

        let highest = seam_mgr.highest_level().await;
        let Some(level) = seam_mgr.seam_level_for(self.estimated_input_tokens(), highest) else {
            return;
        };

        // Determine the message range to summarize: everything before the
        // verbatim window. The verbatim window (last ~16 turns) stays
        // untouched so the model always has ground-truth recent context.
        let msg_count = self.session.messages.len();
        let verbatim_start = seam_mgr.verbatim_window_start(msg_count);
        if verbatim_start == 0 {
            return; // Not enough messages to summarize.
        }

        let msg_range_end = verbatim_start;
        let pinned = self
            .session
            .working_set
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pinned_message_indices(&self.session.messages, &self.session.workspace);

        let _ = self
            .tx_event
            .send(Event::status(format!(
                "⏻ producing L{level} context seam ({msg_range_end} messages)…"
            )))
            .await;

        // If we have existing seams, recompact; otherwise produce fresh.
        let existing_seams = seam_mgr.collect_seam_texts(&self.session.messages).await;
        let seam_text = if existing_seams.is_empty() {
            match seam_mgr
                .produce_soft_seam(
                    &self.session.messages,
                    level,
                    0,
                    msg_range_end,
                    Some(&self.session.workspace),
                    &pinned,
                )
                .await
            {
                Ok(text) => text,
                Err(err) => {
                    tracing::warn!("L{level} soft seam failed: {err}");
                    return;
                }
            }
        } else {
            let recent: Vec<&Message> = (0..msg_range_end)
                .filter_map(|i| self.session.messages.get(i))
                .collect();
            match seam_mgr
                .recompact(&existing_seams, &recent, level, 0, msg_range_end)
                .await
            {
                Ok(text) => text,
                Err(err) => {
                    tracing::warn!("L{level} recompact failed: {err}");
                    return;
                }
            }
        };

        if seam_text.is_empty() {
            return;
        }

        // Capture seam count before the mutable borrow below.
        let seam_count = seam_mgr.seam_count().await;

        // Append the seam as an assistant message. This is an append-only
        // operation — no messages are deleted. The prefix cache stays hot.
        self.add_session_message(Message {
            role: "assistant".to_string(),
            content: vec![ContentBlock::Text {
                text: seam_text,
                cache_control: None,
            }],
        })
        .await;

        let _ = self
            .tx_event
            .send(Event::status(format!(
                "⏻ L{level} seam complete ({seam_count} total, {msg_range_end} messages covered)"
            )))
            .await;
    }

    /// Advance the session's context cycle when the active input crosses
    /// its token threshold (issue #124). No-op in the common case.
    ///
    /// Caller must invoke this only at a clean turn boundary (no in-flight
    /// tool, no open stream, no pending approval modal). The phase guard
    /// inside `should_advance_cycle` is a defence-in-depth check; the
    /// engine's wider state machine is the primary enforcement layer.
    ///
    /// Sub-agents are intentionally NOT awaited: each sub-agent has its own
    /// context, the parent's reset doesn't invalidate them. Their handles
    /// are captured in the structured-state block so the next cycle can see
    /// they're still running.
    async fn maybe_advance_cycle(&mut self, mode: AppMode) {
        let estimated_input_tokens = self.estimated_input_tokens() as u64;
        // The trigger compares the live input estimate against the same
        // provider-aware budget the preflight and emergency recovery use. A
        // flat response-headroom reservation cannot be used here: any window
        // below it (every 200K Claude, most 128K gateway models) underflows to
        // a zero floor, and `input >= 0` fires a handoff after every turn.
        let input_budget = context_input_budget_for_window(
            self.effective_context_window(&self.session.model),
            self.api_provider,
            &self.session.model,
        )
        .map(|budget| budget as u64);
        if !should_advance_cycle(
            estimated_input_tokens,
            input_budget,
            &self.session.model,
            &self.config.cycle,
            false,
        ) {
            return;
        }

        let Some(client) = self.llm_client.clone() else {
            tracing::warn!("Cycle boundary skipped: API client not configured for briefing turn");
            return;
        };

        let from = self.session.cycle_count;
        let to = from.saturating_add(1);
        let archive_started = self.session.current_cycle_started;
        let max_briefing_tokens = self.config.cycle.briefing_max_for(&self.session.model);
        let trigger_floor_k =
            cycle_trigger_floor(input_budget, &self.session.model, &self.config.cycle) / 1_000;

        let _ = self
            .tx_event
            .send(Event::status(format!(
                "↻ context refreshing (cycle {from} → {to}, input {}K/{trigger_floor_k}K, generating briefing…)",
                estimated_input_tokens / 1_000
            )))
            .await;

        // 1. Generate the model-curated briefing. Prefer the Flash seam
        //    manager (#159) for cost and speed; fall back to the main model
        //    (legacy produce_briefing) when the seam manager isn't available.
        //    Raced against the turn's cancel token: the first Ctrl+C drops the
        //    in-flight request and leaves the session in the current cycle.
        let briefing_result = tokio::select! {
            biased;
            () = self.cancel_token.cancelled() => None,
            result = self.produce_cycle_briefing(&client, mode, max_briefing_tokens) => Some(result),
        };
        let Some(briefing_result) = briefing_result else {
            self.report_cycle_refresh_cancelled(from).await;
            return;
        };
        let briefing_text = match briefing_result {
            Ok(text) => text,
            Err(err) => {
                tracing::warn!("Cycle briefing turn failed; skipping cycle advance: {err}");
                let _ = self
                    .tx_event
                    .send(Event::status(format!(
                        "↻ cycle handoff failed (continuing in cycle {from}): {err}"
                    )))
                    .await;
                return;
            }
        };

        let briefing_tokens = estimate_briefing_tokens(&briefing_text);
        let now = chrono::Utc::now();
        let briefing = CycleBriefing {
            cycle: to,
            timestamp: now,
            briefing_text: briefing_text.clone(),
            token_estimate: briefing_tokens,
        };

        // 2. Archive the cycle to disk. If the archive write fails we still
        //    proceed with the swap — the briefing alone preserves enough
        //    state to continue, and the user can recover the lost archive
        //    from their session log if needed.
        // The archive serialises, writes and fsyncs the whole transcript:
        // blocking work, so it runs on the blocking pool.
        let archived = {
            let (id, model, messages) = (
                self.session.id.clone(),
                self.session.model.clone(),
                self.session.messages.to_vec(),
            );
            tokio::task::spawn_blocking(move || {
                archive_cycle(&id, to, &messages, &model, archive_started)
            })
            .await
            .unwrap_or_else(|join| Err(anyhow::Error::new(join)))
        };
        match archived {
            Ok(path) => {
                tracing::info!("Cycle {to} archived to {}", path.display());
            }
            Err(err) => {
                tracing::warn!("Failed to archive cycle {to}; continuing with swap: {err}");
            }
        }

        // 3. Capture structured state. Locks are held only for the snapshot.
        let ws_snapshot = self
            .session
            .working_set
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let state_block = self
            .host
            .capture_structured_state(StructuredStateRequest {
                mode_label: mode.label(),
                workspace: self.config.workspace.clone(),
                // The session's effective cwd (cd captures / /cd / worktree),
                // not the process launch directory — this text is
                // model-visible and must match where tools actually resolve
                // relative paths.
                cwd: Some(self.session.cwd.clone()),
                working_set: &ws_snapshot,
                todos: &self.config.todos,
                plan_state: &self.config.plan_state,
            })
            .await;

        // 4. Build the seed messages. The next cycle starts with the
        //    base system prompt (refreshed below) and these seeds. The
        //    fact ledger rides along — the compaction summary (its usual
        //    injection vehicle) is dropped at step 5 below.
        let fact_ledger_section = {
            let ledger = self
                .session
                .fact_ledger
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if ledger.is_empty() {
                None
            } else {
                Some(ledger.summary_section())
            }
        };
        let seed_messages = build_seed_messages(
            state_block.as_deref(),
            Some(&briefing),
            None, // pending_user_message — pulled from steer/queue elsewhere
            fact_ledger_section.as_deref(),
        );

        // 5. Atomic swap. Point of no return: a cancel that arrived while the
        //    archive and structured-state capture ran must not replace the
        //    transcript — the session stays in the current cycle instead.
        if self.cancel_token.is_cancelled() {
            self.report_cycle_refresh_cancelled(from).await;
            return;
        }
        self.rebuild_transcript(RebuildReason::CycleReset, seed_messages);
        self.session.cycle_count = to;
        self.session.current_cycle_started = now;
        self.session.cycle_briefings.push(briefing.clone());
        // Reset seam tracking for the new cycle.
        if let Some(seam_mgr) = self.host.seam() {
            seam_mgr.reset().await;
        }
        // Drop any compaction summary — that path is incompatible with the
        // fresh-context model and would Frankenstein-merge with the briefing.
        self.session.compaction_summary_prompt = None;
        self.refresh_system_prompt_offloaded(mode).await;
        self.emit_session_updated().await;

        let _ = self
            .tx_event
            .send(Event::CycleAdvanced {
                from,
                to,
                briefing: briefing.clone(),
            })
            .await;
        let _ = self
            .tx_event
            .send(Event::status(format!(
                "↻ context refreshed (cycle {from} → {to}, briefing: {briefing_tokens} tokens carried)"
            )))
            .await;
    }

    /// Produce the model-curated `<carry_forward>` briefing for a cycle
    /// handoff. Prefers the Flash seam manager (#159) for cost and speed; falls
    /// back to the main model (legacy [`produce_briefing`]) when the seam
    /// manager isn't available, holds no seam (nothing of the conversation
    /// would reach the briefing), or its call fails.
    async fn produce_cycle_briefing(
        &self,
        client: &LlmClientHandle,
        mode: AppMode,
        max_briefing_tokens: usize,
    ) -> Result<String> {
        if let Some(seam_mgr) = self.host.seam() {
            let seams = seam_mgr.collect_seam_texts(&self.session.messages).await;
            // The Flash path briefs from the archived seams plus the
            // structured state. With no seam there is nothing of the
            // conversation in it — and the only seam producer
            // (`layered_context_checkpoint`) has no caller — so the
            // legacy main-model briefing, which reads the transcript,
            // stays the path.
            if !seams.is_empty() {
                let state_text = {
                    // Snapshot the working set out of the lock —
                    // `capture_structured_state` is async and a `std::sync::Mutex`
                    // guard isn't `Send`, so it can't cross the `.await`. The clone
                    // is a correct point-in-time snapshot (this is the cycle-restart
                    // path, rare).
                    let ws_snapshot = self
                        .session
                        .working_set
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    self.host
                        .capture_structured_state(StructuredStateRequest {
                            mode_label: mode.label(),
                            workspace: self.config.workspace.clone(),
                            // Session cwd, not the process launch directory —
                            // the briefing text is model-visible state.
                            cwd: Some(self.session.cwd.clone()),
                            working_set: &ws_snapshot,
                            todos: &self.config.todos,
                            plan_state: &self.config.plan_state,
                        })
                        .await
                };
                match seam_mgr
                    .produce_flash_briefing(&seams, state_text.as_deref(), max_briefing_tokens)
                    .await
                {
                    Ok(text) => return Ok(text),
                    Err(err) => {
                        tracing::warn!("Flash briefing failed, falling back to main model: {err}");
                    }
                }
            }
        }
        produce_briefing(
            client.as_ref(),
            &self.session.model,
            &self.session.messages,
            max_briefing_tokens,
        )
        .await
    }

    /// Emit the "refresh was cancelled, no cycle advanced" status. Both
    /// cancellation points in `maybe_advance_cycle` report through here so the
    /// user-visible copy has one source.
    async fn report_cycle_refresh_cancelled(&self, from: u32) {
        let _ = self
            .tx_event
            .send(Event::status(format!(
                "↻ context refresh cancelled (continuing in cycle {from})"
            )))
            .await;
    }

    /// Mod-registered skills (route B) from the bound extension runner.
    /// Empty for embeds/tests without a runner. Snapshot-per-use: the
    /// catalogue render reads the live set, reload-clears take effect at
    /// the next refresh (same generation scoping as prompt sections).
    fn registered_skills_snapshot(&self) -> Vec<codesmith_agent::extension::SkillRegistration> {
        self.extension_runner
            .as_ref()
            .map(|runner| runner.registered_skills())
            .unwrap_or_default()
    }

    /// Blocking gather, for the sync [`Self::refresh_system_prompt`] used
    /// by embeds/tests.
    fn gather_prompt_fs_inputs_blocking(&mut self) -> PromptFsInputs {
        let (user_memory_block, knowledge_prompt_block) = self.memory_blocks();
        let skills_block = crate::skills::render_available_skills_context_with_registered(
            &self.config.workspace,
            Some(self.config.skills_dir.as_path()),
            &self.registered_skills_snapshot(),
        );
        let slop_gate_block = self.slop_ledger_gate_refresh();
        PromptFsInputs {
            user_memory_block,
            knowledge_prompt_block,
            skills_block,
            slop_gate_block,
        }
    }

    /// Offloaded gather for the engine loop: memory/skills/slop I/O runs
    /// on the blocking pool instead of stalling op/event processing
    /// (30 s+ stalls are documented for WSL2 `/mnt/c`).
    async fn gather_prompt_fs_inputs(&mut self) -> PromptFsInputs {
        let memory_dir = self.config.memory_dir.clone();
        let memory_enabled = self.config.memory_enabled;
        let memory_path = self.config.memory_path.clone();
        let kod_enabled = self.config.kod_enabled;
        let workspace = self.config.workspace.clone();
        let skills_dir = self.config.skills_dir.clone();
        let registered = self.registered_skills_snapshot();
        let slop_cache = self.slop_ledger_gate_cache.clone();
        let memory_blocks = tokio::task::spawn_blocking(move || {
            if kod_enabled {
                let kod_block = crate::memory::compose_kod_block(&memory_dir);
                match kod_block {
                    Some(block) => (None, Some(block)),
                    None => (
                        crate::memory::compose_block(memory_enabled, &memory_path),
                        None,
                    ),
                }
            } else {
                (
                    crate::memory::compose_block(memory_enabled, &memory_path),
                    None,
                )
            }
        })
        .await
        .unwrap_or((None, None));
        let skills_block = tokio::task::spawn_blocking(move || {
            crate::skills::render_available_skills_context_with_registered(
                &workspace,
                Some(skills_dir.as_path()),
                &registered,
            )
        })
        .await
        .unwrap_or_default();
        let (slop_modified, slop_gate_block) =
            tokio::task::spawn_blocking(move || slop_ledger_gate(slop_cache))
                .await
                .unwrap_or((None, None));
        self.slop_ledger_gate_cache = Some((slop_modified, slop_gate_block.clone()));
        PromptFsInputs {
            user_memory_block: memory_blocks.0,
            knowledge_prompt_block: memory_blocks.1,
            skills_block,
            slop_gate_block,
        }
    }

    fn memory_blocks(&self) -> (Option<String>, Option<String>) {
        if self.config.kod_enabled {
            let kod_block = crate::memory::compose_kod_block(&self.config.memory_dir);
            match kod_block {
                Some(block) => (None, Some(block)),
                None => (
                    crate::memory::compose_block(
                        self.config.memory_enabled,
                        &self.config.memory_path,
                    ),
                    None,
                ),
            }
        } else {
            (
                crate::memory::compose_block(self.config.memory_enabled, &self.config.memory_path),
                None,
            )
        }
    }

    /// SlopLedger completion-gate stat + (cache-miss) load, updating the
    /// engine cache with what the probe observed.
    fn slop_ledger_gate_refresh(&mut self) -> Option<String> {
        let (modified, block) = slop_ledger_gate(self.slop_ledger_gate_cache.clone());
        self.slop_ledger_gate_cache = Some((modified, block.clone()));
        block
    }

    /// Refresh the system prompt based on current mode and context.
    ///
    /// Sync variant (embeds/tests; I/O runs inline). Engine-loop callers
    /// use [`Self::refresh_system_prompt_offloaded`].
    pub fn refresh_system_prompt(&mut self, mode: AppMode) {
        let inputs = self.gather_prompt_fs_inputs_blocking();
        let build = self.prompt_build_inputs(inputs);
        let (base, gate_block) = build_base_prompt(mode, self.session.approval_mode, build);
        self.apply_system_prompt_refresh(gate_block, base);
    }

    /// Async variant of [`Self::refresh_system_prompt`] whose I/O — the
    /// input gather and the bundle build alike — runs on the blocking pool.
    pub async fn refresh_system_prompt_offloaded(&mut self, mode: AppMode) {
        let inputs = self.gather_prompt_fs_inputs().await;
        // The bundle build does its own filesystem work (the project
        // context pack walk, the tier lookup, `instructions`, handoff and
        // appended prompt files): it used to run inline on the engine's
        // task after only the three inputs above were offloaded.
        let build = self.prompt_build_inputs(inputs);
        let approval_mode = self.session.approval_mode;
        let (base, gate_block) = match tokio::task::spawn_blocking(move || {
            build_base_prompt(mode, approval_mode, build)
        })
        .await
        {
            Ok(built) => built,
            // Inline, a panic in the build unwound the caller: same here.
            Err(err) => match err.try_into_panic() {
                Ok(panic) => std::panic::resume_unwind(panic),
                Err(err) => unreachable!("a blocking task fails only by panicking: {err}"),
            },
        };
        self.apply_system_prompt_refresh(gate_block, base);
    }

    /// Everything the bundle build reads, owned: the build can run on the
    /// blocking pool.
    fn prompt_build_inputs(&self, inputs: PromptFsInputs) -> PromptBuildInputs {
        let PromptFsInputs {
            user_memory_block,
            knowledge_prompt_block,
            skills_block,
            slop_gate_block: gate_block,
        } = inputs;
        PromptBuildInputs {
            user_memory_block,
            knowledge_prompt_block,
            skills_block,
            gate_block,
            goal_objective: goal_objective_for_prompt(
                self.config.goal_objective.as_deref(),
                &self.config.goal_state,
            ),
            workspace: self.config.workspace.clone(),
            skills_dir: self.config.skills_dir.clone(),
            instructions: self.config.instructions.clone(),
            override_system_prompt: self.config.override_system_prompt.clone(),
            custom_system_prompt: self.config.custom_system_prompt.clone(),
            coordinator_system_prompt: self.config.coordinator_system_prompt.clone(),
            agent_system_prompt: self.config.agent_system_prompt.clone(),
            append_system_prompts: self.config.append_system_prompts.clone(),
            cache_breaker: self.config.cache_breaker.clone(),
            project_context_pack_enabled: self.config.project_context_pack_enabled,
            locale_tag: self.config.locale_tag.clone(),
            translation_enabled: self.config.translation_enabled,
            model: self.config.model.clone(),
            show_thinking: self.config.show_thinking,
            is_simple: self.config.is_simple,
            personality: self.config.personality,
        }
    }

    fn apply_system_prompt_refresh(&mut self, gate_block: Option<String>, base: SystemPrompt) {
        // SlopLedger completion-gate: inject unresolved slop entries into the
        // system prompt so the agent can autonomously review them before
        // claiming the task is done (#2127). The block itself was gathered
        // with the other fs inputs. Appended to the BASE prompt, before the
        // compaction summary is merged: the merge turns a `Text` prompt into
        // `Blocks`, and a gate appended after it was dropped at the first
        // compaction — for the rest of the session.
        let mut base = base;
        if let Some(ref block) = gate_block
            && let SystemPrompt::Text(prompt_text) = &mut base
        {
            prompt_text.push_str("\n\n");
            prompt_text.push_str(block);
        }
        let stable_prompt =
            merge_system_prompts(Some(&base), self.session.compaction_summary_prompt.clone());

        let stable_hash = system_prompt_hash(stable_prompt.as_ref());
        if self.session.system_prompt_override {
            self.session.last_system_prompt_hash = Some(stable_hash);
            return;
        }
        if self.session.last_system_prompt_hash != Some(stable_hash) {
            self.session.system_prompt = stable_prompt;
            self.session.last_system_prompt_hash = Some(stable_hash);
        }
    }

    /// Merge a compaction summary into the system prompt.
    ///
    /// **Zone affiliation (#2264)**: this mutates the system prompt, which is
    /// part of the `PinnedPrefix` zone in the three-zone contract. Compaction
    /// is the one intentional mid-session prefix mutation — the engine
    /// intentionally accepts the cache-invalidation cost because the
    /// context-reduction benefit outweighs it.
    pub fn merge_compaction_summary(
        &mut self,
        summary_prompt: Option<SystemPrompt>,
        folded_previous: bool,
    ) {
        let Some(summary_prompt) = summary_prompt else {
            return;
        };
        if folded_previous {
            // The summary folded its predecessor into itself
            // (PRESERVE/ADD/UPDATE over `<previous-summary>`): REPLACE the
            // carrier so repeated compactions stay one block — an appending
            // carrier grows the pinned prefix without bound on long
            // sessions. `session.system_prompt` carries the old summary as
            // its TAIL blocks (every merge and refresh appends there), so
            // the rebuild drops exactly that tail and appends the new one.
            let old_block_count = self
                .session
                .compaction_summary_prompt
                .as_ref()
                .and_then(|prompt| match prompt {
                    SystemPrompt::Blocks(blocks) => Some(blocks.len()),
                    SystemPrompt::Text(_) => None,
                })
                .unwrap_or(0);
            self.session.compaction_summary_prompt = Some(summary_prompt.clone());
            let merged = match self.session.system_prompt.take() {
                Some(SystemPrompt::Blocks(mut blocks)) => {
                    let keep = blocks.len().saturating_sub(old_block_count);
                    blocks.truncate(keep);
                    match &summary_prompt {
                        SystemPrompt::Blocks(new_blocks) => {
                            blocks.extend(new_blocks.iter().cloned());
                        }
                        SystemPrompt::Text(text) => {
                            blocks.push(crate::models::SystemBlock {
                                block_type: "text".to_string(),
                                text: text.clone(),
                                cache_control: None,
                            });
                        }
                    }
                    SystemPrompt::Blocks(blocks)
                }
                current => merge_system_prompts(current.as_ref(), Some(summary_prompt.clone()))
                    .unwrap_or_else(|| summary_prompt.clone()),
            };
            self.session.last_system_prompt_hash = Some(system_prompt_hash(Some(&merged)));
            self.session.system_prompt = Some(merged);
            return;
        }
        self.session.compaction_summary_prompt = merge_system_prompts(
            self.session.compaction_summary_prompt.as_ref(),
            Some(summary_prompt.clone()),
        );
        let merged =
            merge_system_prompts(self.session.system_prompt.as_ref(), Some(summary_prompt));
        self.session.last_system_prompt_hash = Some(system_prompt_hash(merged.as_ref()));
        self.session.system_prompt = merged;
    }

    /// Re-inject plan / todos / live sub-agents / recent `read_file` outputs
    /// after a context compaction so the model keeps its structural context.
    /// Each candidate is prepended with a `<turn_meta>` block (slice 24 §E) —
    /// date / model route / working-set summary / conditional skills — giving
    /// the model current state immediately post-compaction, consistent with
    /// the `[turn_meta, content]` shape of `user_text_message_with_turn_metadata`.
    /// Enrich-only (no `observe_user_message`) — re-inject messages are
    /// synthetic `<system-reminder>`s, not user intent (matches the LSP-flush
    /// precedent, slice 22 §E). Candidates are deduped against existing
    /// `session.messages` (byte-stable `<turn_meta>` keeps the equality check
    /// working across consecutive calls) and budget-trialled before the push.
    pub async fn reinject_compaction_attachments(
        &mut self,
        target_input_budget: Option<usize>,
    ) -> usize {
        let plan_snapshot = { self.config.plan_state.lock().await.snapshot() };
        let plan_summary =
            crate::compaction::attachment_reinject::format_plan_reinject_summary(&plan_snapshot);
        let todo_snapshot = { self.config.todos.lock().await.snapshot() };
        let todo_summary =
            crate::compaction::attachment_reinject::format_todo_reinject_summary(&todo_snapshot);
        let mut candidates = Vec::new();

        if let Some(message) = crate::compaction::attachment_reinject::reinject_plan_attachment(
            plan_summary.as_deref().unwrap_or(""),
        ) {
            candidates.push(message);
        }
        if let Some(todo_summary) = todo_summary {
            candidates.push(
                crate::compaction::attachment_reinject::compaction_reinject_message(format!(
                    "{}\n\n{todo_summary}",
                    crate::compaction::attachment_reinject::TODO_REINJECT_PREFIX
                )),
            );
        }
        let subagent_summaries = self.compaction_subagent_summaries().await;
        if let Some(message) = crate::compaction::attachment_reinject::reinject_subagent_attachments(
            &subagent_summaries,
        ) {
            candidates.push(message);
        }
        let recent_read_files = self
            .session
            .recent_read_files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        if let Some(message) =
            crate::compaction::attachment_reinject::reinject_read_file_attachments(
                &recent_read_files,
            )
        {
            candidates.push(message);
        }
        // TODO-50: re-send image attachments whose carrying message was
        // compacted away (skipped while the originals are still live).
        let recent_media = self
            .session
            .recent_media
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        if let Some(message) = crate::compaction::attachment_reinject::reinject_media_attachments(
            &recent_media,
            &self.session.messages,
        ) {
            candidates.push(message);
        }

        let mut injected = 0usize;
        // The transcript's cost is estimated once and advanced per accepted
        // candidate: cloning the whole (largest-ever, mid-compaction)
        // transcript and re-estimating it for every candidate was pure churn.
        let mut current_estimate = target_input_budget.map(|_| {
            estimate_input_tokens_conservative(
                &self.session.messages,
                self.session.system_prompt.as_ref(),
            )
        });
        for candidate in candidates {
            // Slice 24 §E: prepend a `<turn_meta>` block to each re-inject
            // candidate so the model gets current state (date / model route /
            // working-set summary / conditional skills) immediately
            // post-compaction. Enrich-only (no observe) — matches the LSP-flush
            // precedent (slice 22). Done here so the dedup check, budget trial,
            // and push all see the enriched candidate.
            let candidate = self.enrich_reinject_message(candidate).await;
            // Dedup on the payload (everything after the `<turn_meta>` block
            // at index 0): the block embeds cwd / working-set state and is
            // not byte-stable across compactions, so whole-message equality
            // re-injected the same reminder on every compaction.
            let payload = &candidate.content[1..];
            if self.session.messages.iter().any(|message| {
                message.role == candidate.role
                    && message.content.len() == candidate.content.len()
                    && &message.content[1..] == payload
            }) {
                continue;
            }
            if let (Some(target_budget), Some(current)) = (target_input_budget, current_estimate) {
                let candidate_cost =
                    estimate_input_tokens_conservative(std::slice::from_ref(&candidate), None);
                if current.saturating_add(candidate_cost) > target_budget {
                    continue;
                }
                current_estimate = Some(current.saturating_add(candidate_cost));
            }
            self.push_session_message(candidate);
            injected = injected.saturating_add(1);
        }
        injected
    }

    async fn compaction_subagent_summaries(
        &self,
    ) -> Vec<crate::compaction::attachment_reinject::AgentSummary> {
        // Slice 25b §E: the SubAgentResult → AgentSummary mapping lives in the
        // shared `summarize_subagents` free fn (compaction/attachment_reinject)
        // so the framework-core `HostAgentExecutor` reinject path (which holds
        // a `SubAgentApi`, not the full `HostServices`) can reuse it.
        let snapshots = self.host.subagents().live_running_snapshots().await;
        crate::compaction::attachment_reinject::summarize_subagents(&snapshots)
    }

    /// Assemble an [`Engine`] from pre-wired portable fields.
    ///
    /// This is the runtime-only constructor: host wiring, channel creation,
    /// system-prompt building, and LLM-client construction stay on the host
    /// side (`build_engine` in `codesmith-cli`), which calls into here once
    /// the portable fields are ready. Keeping `Engine` construction split this
    /// way lets the runtime body live in `codesmith-agent-runtime` free of
    /// CLI-concrete types (`Config`, `EngineHost`, …).
    #[allow(clippy::too_many_arguments)]
    pub fn new_runtime(
        config: EngineConfig,
        host: Arc<dyn HostServices>,
        llm_client: Option<LlmClientHandle>,
        llm_client_error: Option<String>,
        api_key_env_only_recovery: Option<String>,
        session: Session,
        api_provider: ApiProvider,
        rx_op: mpsc::Receiver<Op>,
        // Built by the caller rather than from a raw receiver here: the host
        // keeps an `Arc` handle so the sub-agents it spawns can wait on the
        // same channel (their path-access questions bubble to the same UI).
        rx_approval: Arc<approval::ApprovalRouter>,
        rx_user_input: mpsc::Receiver<UserInputDecision>,
        rx_steer: mpsc::Receiver<SteerInput>,
        tx_event: mpsc::Sender<Event>,
        tx_subagent_completion: crate::subagent::SubAgentCompletionSender,
        rx_subagent_completion: mpsc::UnboundedReceiver<SubAgentCompletion>,
        idle_wake: Arc<Notify>,
        cancel_token: CancellationToken,
        shared_cancel_token: Arc<StdMutex<CancellationToken>>,
        cancel_reason: Arc<StdMutex<Option<CancelReason>>>,
        tool_exec_lock: Arc<RwLock<()>>,
        capacity_controller: Arc<StdMutex<CapacityController>>,
        tx_op: mpsc::Sender<Op>,
        runtime_ui: Arc<dyn crate::runtime_ui::RuntimeUi>,
        extension_runner: Option<Arc<codesmith_extensions::ExtensionRunner>>,
    ) -> Self {
        // Publish memory excludes so every project-context load site —
        // including the per-turn prompt reloader in `prompts.rs` that has no
        // `EngineConfig` in scope — honours them (Plan 03 / finding F1).
        // `claudemd::memory_excludes()` reads this plus the
        // `CODESMITH_MEMORY_EXCLUDES` env var.
        if !config.memory_excludes.is_empty() {
            crate::claudemd::set_memory_excludes(config.memory_excludes.clone());
        }
        if let Some(objective) = normalized_goal_objective(config.goal_objective.as_deref()) {
            sync_goal_state_from_host(&config.goal_state, Some(&objective), None, false);
        }
        let mut engine = Engine {
            config,
            host,
            llm_client,
            llm_client_error,
            api_key_env_only_recovery,
            session,
            api_provider,
            mcp_pool: None,
            rx_op,
            rx_approval,
            rx_user_input: Arc::new(AsyncMutex::new(rx_user_input)),
            rx_steer: Arc::new(AsyncMutex::new(rx_steer)),
            tx_event,
            tx_subagent_completion,
            rx_subagent_completion: Arc::new(AsyncMutex::new(rx_subagent_completion)),
            idle_wake,
            last_send_op: None,
            synthesizing: false,
            pending_round: None,
            turn_in_flight: Arc::new(AtomicBool::new(false)),
            cancel_token,
            lifetime_cancel: CancellationToken::new(),
            shared_cancel_token,
            cancel_reason,
            journal_failure_reported: false,
            tool_exec_lock,
            capacity_controller,
            coherence_state: CoherenceState::default(),
            turn_counter: 0,
            last_dispatched_mode: None,
            turn_scratch: codesmith_session::zones::TurnScratch::new(),
            pending_lsp_blocks: Vec::new(),
            pending_result_verifications: Arc::new(StdMutex::new(Vec::new())),
            tool_durations: Arc::new(StdMutex::new(std::collections::HashMap::new())),
            deliverables_probe: None,
            slop_ledger_gate_cache: None,
            knowledge_prefetch: crate::knowledge::prefetch::KnowledgePrefetch::new(),
            tx_op,
            runtime_ui,
            extension_runner,
        };
        // Resolve the one context window once at construction and hand it to
        // compaction so its large-window limits share the preflight's
        // denominator. Model switches refresh it below.
        if engine.config.compaction.context_window.is_none() {
            let window = engine.effective_context_window(&engine.session.model);
            engine.config.compaction.context_window = Some(window);
        }
        if let Some(id) = engine.config.session_id.clone() {
            engine.session.id = id;
        }
        if engine.config.session_journal.is_some() {
            engine.session.messages.enable_journal();
        }
        engine.rehydrate_latest_canonical_state();
        engine
    }
}

/// Append native `Image` content blocks for attached image paths
/// (product-polish §1). Placed after the user text so the wire order is
/// `[turn_meta, text, image…]`; the media type is resolved from the file
/// extension at request-build time in the rig adapter.
fn append_image_blocks(message: &mut Message, image_paths: &[PathBuf]) {
    message
        .content
        .extend(image_paths.iter().map(|path| ContentBlock::Image {
            source: ImageSource::File {
                path: path.clone(),
                media_type: None,
            },
        }));
}

/// SlopLedger completion-gate stat + (on an mtime cache miss) load.
/// Free fn taking the cache by value so the offloaded prompt gather can
/// run it under `spawn_blocking`; callers store the returned pair back
/// into the engine cache.
fn slop_ledger_gate(
    cache: Option<(Option<SystemTime>, Option<String>)>,
) -> (Option<SystemTime>, Option<String>) {
    let modified = crate::slop_ledger::SlopLedger::default_path()
        .ok()
        .and_then(|path| std::fs::metadata(path).ok())
        .and_then(|metadata| metadata.modified().ok());

    if let Some((cached_modified, cached_block)) = &cache
        && *cached_modified == modified
    {
        return (modified, cached_block.clone());
    }

    let loaded = crate::slop_ledger::SlopLedger::load()
        .ok()
        .and_then(|ledger| {
            if ledger.has_open_entries() {
                ledger.completion_gate_summary()
            } else {
                None
            }
        });
    (modified, loaded)
}

/// Filesystem-derived inputs to the system prompt. Gathering them is
/// pure I/O (memory files, skills scan, slop-ledger stat/load), so the
/// async refresh path offloads it via `spawn_blocking`.
struct PromptFsInputs {
    user_memory_block: Option<String>,
    knowledge_prompt_block: Option<String>,
    skills_block: Option<String>,
    slop_gate_block: Option<String>,
}

/// Everything the base-prompt build reads, owned, so the build can run on
/// the blocking pool.
struct PromptBuildInputs {
    user_memory_block: Option<String>,
    knowledge_prompt_block: Option<String>,
    skills_block: Option<String>,
    gate_block: Option<String>,
    goal_objective: Option<String>,
    workspace: PathBuf,
    skills_dir: PathBuf,
    instructions: Vec<prompts::InstructionSource>,
    override_system_prompt: Option<String>,
    custom_system_prompt: Option<String>,
    coordinator_system_prompt: Option<String>,
    agent_system_prompt: Option<String>,
    append_system_prompts: Vec<prompts::PromptAppendSource>,
    cache_breaker: Option<String>,
    project_context_pack_enabled: bool,
    locale_tag: String,
    translation_enabled: bool,
    model: String,
    show_thinking: bool,
    is_simple: bool,
    personality: prompts::Personality,
}

/// Build the base system prompt, before the slop gate and the compaction
/// summary are merged, and hand back the gate block it carried. Reads
/// workspace files: inline for embeds, on the blocking pool for the engine
/// loop.
fn build_base_prompt(
    mode: AppMode,
    approval_mode: crate::mode::ApprovalMode,
    build: PromptBuildInputs,
) -> (SystemPrompt, Option<String>) {
    let PromptBuildInputs {
        user_memory_block,
        knowledge_prompt_block,
        skills_block,
        gate_block,
        goal_objective,
        workspace,
        skills_dir,
        instructions,
        override_system_prompt,
        custom_system_prompt,
        coordinator_system_prompt,
        agent_system_prompt,
        append_system_prompts,
        cache_breaker,
        project_context_pack_enabled,
        locale_tag,
        translation_enabled,
        model,
        show_thinking,
        is_simple,
        personality,
    } = build;
    let runtime_context = prompts::PromptSessionContext {
        user_memory_block: user_memory_block.as_deref(),
        knowledge_prompt_block: knowledge_prompt_block.as_deref(),
        goal_objective: goal_objective.as_deref(),
        project_context_pack_enabled,
        locale_tag: &locale_tag,
        translation_enabled,
        model_id: &model,
        show_thinking,
        is_simple,
        personality,
        skills_block,
    }
    .runtime();
    let base = prompts::effective_prompt_bundle_for_mode_with_runtime_context_and_approval(
        mode,
        &workspace,
        None,
        Some(&skills_dir),
        Some(&instructions),
        prompts::PromptRuntimeContext {
            override_system_prompt: override_system_prompt.as_deref(),
            custom_system_prompt: custom_system_prompt.as_deref(),
            coordinator_system_prompt: coordinator_system_prompt.as_deref(),
            agent_system_prompt: agent_system_prompt.as_deref(),
            append_system_prompts: &append_system_prompts,
            cache_breaker: cache_breaker.as_deref(),
            ..runtime_context
        },
        approval_mode,
    )
    .render_system_prompt();
    (base, gate_block)
}

/// Cancels the engine-lifetime token when dropped — however `run_inner`
/// exits (see [`Engine::lifetime_cancel`]).
struct EngineLifetimeGuard(CancellationToken);

impl Drop for EngineLifetimeGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub fn system_prompt_hash(prompt: Option<&SystemPrompt>) -> u64 {
    let mut hasher = DefaultHasher::new();
    match prompt {
        Some(SystemPrompt::Text(text)) => {
            0u8.hash(&mut hasher);
            text.hash(&mut hasher);
        }
        Some(SystemPrompt::Blocks(blocks)) => {
            1u8.hash(&mut hasher);
            for block in blocks {
                block.block_type.hash(&mut hasher);
                block.text.hash(&mut hasher);
                if let Some(cache_control) = &block.cache_control {
                    cache_control.cache_type.hash(&mut hasher);
                }
            }
        }
        None => {
            2u8.hash(&mut hasher);
        }
    }
    hasher.finish()
}

fn normalized_goal_objective(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn sync_goal_state_from_host(
    goal_state: &SharedGoalState,
    objective: Option<&str>,
    token_budget: Option<u32>,
    completed: bool,
) {
    match goal_state.lock() {
        Ok(mut state) => state.sync_from_host(objective, token_budget, completed),
        Err(err) => tracing::warn!("goal state lock poisoned while syncing host goal: {err}"),
    }
}

pub fn goal_objective_for_prompt(
    configured_goal: Option<&str>,
    goal_state: &SharedGoalState,
) -> Option<String> {
    match goal_state.lock() {
        Ok(state) => {
            if state.objective().is_some() {
                return state.is_active().then(|| {
                    state
                        .objective()
                        .expect("checked goal objective")
                        .to_string()
                });
            }
        }
        Err(err) => tracing::warn!("goal state lock poisoned while building prompt: {err}"),
    }
    normalized_goal_objective(configured_goal)
}

mod approval;
mod capacity_flow;
// Re-exported for one consumer: the cli's engine tests, which drive the
// error-escalation checkpoint the executor loop runs. The probe is an
// executor-internal type, not part of this crate's public contract.
pub use self::capacity_flow::CapacityGateProbe;
mod context;
pub use context::compact_tool_result_for_context;
pub use context::{
    COMPACTION_SUMMARY_MARKER, TURN_MAX_OUTPUT_TOKENS, context_input_budget,
    context_input_budget_for_provider, context_input_budget_for_window,
    effective_max_output_tokens, effective_max_output_tokens_for_provider,
    effective_max_output_tokens_for_window, extract_compaction_summary_prompt,
    is_context_length_error_message,
};
// Items below use a private `use` (not `pub use`): they are referenced only
// within the engine crate (intra-`engine` access via `super::`) and are not
// part of the public `engine::` surface consumed by `codesmith-cli`. The CLI
// bridge lists every item it depends on explicitly; anything not on that list
// is kept private here. Private `use` bindings remain visible to this
// module's descendants, so sibling submodules still resolve them via `super::`.
use context::{MIN_RECENT_MESSAGES_TO_KEEP, estimate_input_tokens_conservative, summarize_text};
/// Build the deliverables watchdog probe from the task instruction text,
/// or `None` when no deliverable paths parse out (interactive chats, tasks
/// without disk outputs).
fn non_empty_deliverables_probe(
    instruction: Option<&str>,
) -> Option<deliverables::DeliverablesProbe> {
    let paths = instruction
        .map(deliverables::parse_deliverables)
        .unwrap_or_default();
    if paths.is_empty() {
        None
    } else {
        Some(deliverables::DeliverablesProbe::new(paths))
    }
}

pub mod child_turn;
mod deliverables;
mod dispatch;
pub mod executor_composition;
mod idle_wake;
mod inbox;
mod loop_guard;
mod lsp_hooks;
mod plan_reminder;
mod result_verifier;
pub mod rhai_executor;
mod runtime_event;
mod shell_bridge;
mod streaming;
mod team_inbox;
mod tool_catalog;
mod tool_execution;
mod turn;
mod turn_meta;

pub mod host_executor;

pub fn default_active_native_tool_names() -> &'static [&'static str] {
    // Delegates to `crate::tools::tool_catalog`. The list itself is defined
    // in `codesmith-prompts`, which renders the core-tool taxonomy from it.
    crate::tools::default_active_native_tool_names()
}

pub use self::approval::{ApprovalDecision, ApprovalRouter, ApprovalWaitError, UserInputDecision};
pub use self::dispatch::should_parallelize_tool_batch;
pub use self::dispatch::{
    MAX_PARALLEL_BATCH, ToolExecOutcome, ToolExecutionBatch, ToolExecutionPlan,
    caller_allowed_for_tool, format_tool_error, plan_tool_execution_batches,
    should_force_update_plan_first, should_stop_after_plan_tool,
};
use self::dispatch::{
    ParallelToolResult, ParallelToolResultEntry, ToolExecGuard, mcp_tool_is_parallel_safe,
    mcp_tool_is_read_only, parse_parallel_tool_calls,
};
pub use self::executor_composition::{
    BUILTIN_TURN_EXECUTOR_ID, BuiltTurn, TurnContextSources, TurnDeps, TurnExecutorFactory,
    TurnExecutorRegistration, TurnExecutorRegistry, TurnExecutorSlot, TurnHarvest, TurnShape,
    adopt_extension_turn_executor, contribute_turn_executor, register_extension_turn_executor,
    resolve_turn_executor, shared_turn_executors, sweep_retired_extension_turn_executors,
    turn_executor_is_extension_origin, turn_executor_status, validate_turn_executor_id,
};
// `TurnDeps` field types from otherwise-private modules — reachable for the
// host-tier executor seam.
pub use self::deliverables::DeliverablesProbe;
pub use self::lsp_hooks::edited_paths_for_tool;
pub use self::result_verifier::VerdictBlock;
pub use self::streaming::TOOL_CALL_START_MARKERS;
pub use self::streaming::{
    FAKE_WRAPPER_NOTICE, MAX_STREAM_ERRORS_BEFORE_FAIL, MAX_TRANSPARENT_STREAM_RETRIES,
    ToolCallDeltaFilter, ToolUseState, contains_fake_tool_wrapper, filter_tool_call_delta,
    should_transparently_retry_stream,
};
use self::tool_catalog::{MULTI_TOOL_PARALLEL_NAME, REQUEST_USER_INPUT_NAME};
pub use self::tool_catalog::{
    TOOL_SEARCH_NAME, activated_by_transcript, active_tool_list_from_catalog,
    active_tools_for_step, apply_mcp_tool_deferral, apply_native_deferral_overrides,
    apply_tool_selection, build_model_tool_catalog, execute_tool_search, initial_active_tools,
    is_tool_search_tool, maybe_activate_requested_deferred_tool,
    maybe_hydrate_requested_deferred_tool, preflight_requested_deferred_tool,
    progressive_disclosure_active, tool_search_control_tool, tool_search_loaded_sentinel,
};

#[cfg(test)]
mod slop_gate_tests {
    use super::slop_ledger_gate;
    use crate::slop_ledger::{SlopBucket, SlopConfidence, SlopEntry, SlopLedger, SlopSeverity};

    /// The completion-gate stat cache: a missing ledger reports nothing, a
    /// matching cache entry short-circuits the load, and a ledger with open
    /// entries reports its gate summary (keyed by the file's mtime).
    #[test]
    fn slop_ledger_gate_reads_missing_cached_and_open_ledgers() {
        let _guard = crate::test_support::lock_test_env();
        let dir = tempfile::tempdir().expect("tempdir");
        let _home =
            crate::test_support::EnvVarGuard::set("CODESMITH_HOME", dir.path().join("home"));

        // No ledger on disk: no mtime, no block.
        assert_eq!(slop_ledger_gate(None), (None, None));

        // A cache entry whose mtime matches (both absent) is served as-is —
        // the load is skipped even when it names a block.
        assert_eq!(
            slop_ledger_gate(Some((None, Some("cached block".to_string())))),
            (None, Some("cached block".to_string()))
        );

        // A ledger with an open entry loads and reports its gate summary.
        let mut ledger = SlopLedger::load().expect("fresh ledger at the default path");
        ledger.append(vec![SlopEntry::new(
            SlopBucket::StaleDocs,
            SlopSeverity::Low,
            SlopConfidence::Certain,
            "stale pair".to_string(),
            "docs/CLI.md drifted from its cn twin".to_string(),
        )]);
        ledger.save().expect("save ledger");

        let (modified, block) = slop_ledger_gate(None);
        let modified = modified.expect("the saved ledger has an mtime");
        let block = block.expect("open entries produce a completion gate block");
        assert!(block.contains("stale pair"), "{block}");

        // A stale cache (wrong mtime) reloads; a fresh one is served whole.
        let (cached_mtime, served) =
            slop_ledger_gate(Some((Some(modified), Some("served".to_string()))));
        assert_eq!(cached_mtime, Some(modified));
        assert_eq!(served.as_deref(), Some("served"));
        let (reloaded_mtime, reloaded) = slop_ledger_gate(Some((None, Some("stale".to_string()))));
        assert_eq!(reloaded_mtime, Some(modified));
        assert!(reloaded.unwrap().contains("stale pair"));
    }
}
