//! Session persistence: the record types, the format-governance decode
//! pipeline, the [`SessionStore`] seam, and the [`FileSessionStore`] file
//! provider (one JSON file per session under `~/.codesmith/sessions/`).
//!
//! Framework-side home of the REPL resume contract — schema evolution and
//! load-time governance are decided here, not in any one host.
//!
//! Recording-layer role (each owning module states its role): a
//! `SavedSession` file is a **loadable snapshot** — a copy of the transcript
//! plus cache/snapshot fields (last request envelope, fact ledger). For
//! REPL and ACP sessions the durable record of the transcript is the
//! append-only session journal (`crate::journal`); the snapshot is
//! the load cache of its fold, stamped with the journal size it covers
//! (`journal_bytes`) so a load can tell when the journal has moved on. Foldable state is deliberately NOT persisted here: todo/plan/
//! recent-read-file projections rebuild from the transcript at load (see
//! `codesmith_agent_runtime::projections`), while non-refoldable state
//! (the fact ledger, whose source messages compaction may drop) snapshots.
//! The transcript remains the authority — a damaged snapshot field
//! degrades one field, not the session.
//!
//! ## Format governance (dev-plan TODO-29)
//!
//! The persisted shape carries a monotonic `CURRENT_SESSION_SCHEMA_VERSION`
//! in its header (`schema_version`). Doctrine (the general agent's `SESSION_FORMAT_VERSION`):
//! migrations are **adjacent** (v n → v n+1 only) and run **in memory at
//! load** (`migrate_session_format`) — committed session files on disk are
//! never rewritten by a migration; a newer-than-supported version refuses
//! loud instead of being silently misread; an absent version field is the
//! oldest shape (defaults to v1).
//!
//! Unknown content-block types written by a newer build are ignored
//! (dropped with a log line) at load — envelope-level `ignorable`
//! semantics, so an old reader never crashes on a new file. Known block
//! types stay strictly validated: a malformed known block fails the load
//! loud. Known limitation: unknown blocks are dropped, not round-tripped —
//! a closed Rust enum cannot faithfully carry them; if lossless
//! preservation is ever needed, add a raw-payload variant then.
//!
//! Interrupted turns (assistant `tool_use` with no recorded `tool_result` —
//! Ctrl-C mid-tool, a crash between call and result) are repaired at load
//! with `TOOL_OUTCOME_UNKNOWN` terminators inserted right after each call
//! (`repair_interrupted_tool_calls`) so the resumed transcript satisfies
//! provider tool_call/tool_result pairing and adjacency; the live engine
//! closes tail calls the same way at turn boundaries
//! ([`tail_tool_outcome_unknown_terminator`]). Known limitation: the snapshot
//! records no dispatch state, so `TOOL_NOT_STARTED` (interrupted before
//! dispatch) cannot be distinguished from `TOOL_OUTCOME_UNKNOWN` (dispatched,
//! result lost) — the conservative `TOOL_OUTCOME_UNKNOWN` is always used;
//! `TOOL_NOT_STARTED` stays reserved for a future dispatch ledger.

use crate::artifacts::ArtifactRecord;
use crate::models::{ContentBlock, Message, SystemPrompt};

use crate::primitives::write_atomic;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

/// Maximum number of sessions to retain
const MAX_SESSIONS: usize = 50;

/// Persisted session format version. Monotonic: bump only with an adjacent
/// migration in [`migrate_session_format`]; never rewrite committed session
/// files on disk — migrations run in memory at load.
const CURRENT_SESSION_SCHEMA_VERSION: u32 = 1;

const fn default_session_schema_version() -> u32 {
    CURRENT_SESSION_SCHEMA_VERSION
}

/// Content-block `type` tags this build understands. Must mirror the
/// `ContentBlock` enum in `codesmith_agent::models`; the sync is pinned by
/// `known_block_types_cover_every_content_block_variant`. A block whose
/// `type` is a string outside this set is dropped (with a log line) at load.
const KNOWN_CONTENT_BLOCK_TYPES: &[&str] = &[
    "text",
    "image",
    "thinking",
    "tool_use",
    "tool_result",
    "server_tool_use",
    "tool_search_tool_result",
    "code_execution_tool_result",
];

/// Drop unknown content-block types from a parsed session record
/// (envelope-level `ignorable` semantics). Blocks with a missing or
/// non-string `type` are KEPT so strict deserialization fails loud on
/// malformed known-shape corruption instead of silently swallowing it.
/// Returns the number of dropped blocks.
fn sanitize_unknown_content_blocks(value: &mut serde_json::Value) -> usize {
    let Some(messages) = value.get_mut("messages").and_then(|m| m.as_array_mut()) else {
        return 0;
    };
    let mut dropped = 0usize;
    for message in messages {
        let Some(content) = message.get_mut("content").and_then(|c| c.as_array_mut()) else {
            continue;
        };
        content.retain(|block| {
            let known = match block.get("type") {
                Some(tag) if tag.is_string() => tag
                    .as_str()
                    .is_some_and(|tag| KNOWN_CONTENT_BLOCK_TYPES.contains(&tag)),
                // Missing / non-string tag: malformed, not "newer format" —
                // keep it and let `from_value` fail loud.
                _ => true,
            };
            if !known {
                dropped += 1;
                tracing::warn!(
                    target: "codesmith::session",
                    block_type = block
                        .get("type")
                        .and_then(|t| t.as_str())
                        .unwrap_or("<non-string>"),
                    "dropping unknown content block type (session written by a newer build)"
                );
            }
            known
        });
    }
    dropped
}

/// Adjacent in-memory migration chain for the persisted session format.
/// The caller has already gated `schema_version <=
/// CURRENT_SESSION_SCHEMA_VERSION`; each arm bumps exactly +1 and the next
/// arm runs, so any historical version reaches current through adjacent
/// steps only. With only v1 on disk the chain is empty — v2+ migrations
/// slot in as new arms here.
fn migrate_session_format(session: &mut SavedSession) {
    match session.schema_version {
        1 => {}
        other => {
            // Unreachable behind the caller's version gate; stay loud rather
            // than silently pretending an unknown version is current.
            tracing::warn!(
                target: "codesmith::session",
                version = other,
                "session schema version has no migration entry; loading as-is"
            );
        }
    }
}

/// Crash-repair vocabulary (dev-plan TODO-29): close tool calls whose turn
/// was interrupted before the result was recorded with a
/// `TOOL_OUTCOME_UNKNOWN` `tool_result` terminator, inserted right after the
/// call's assistant message (after any results it already has) — strict
/// providers reject a tool result that does not directly follow its call.
/// Load time owns a plain `Vec`, so the insert costs no prefix cache.
/// Idempotent by construction — a terminator answers its call, so a
/// repaired-and-resaved session repairs to nothing. Returns the repaired
/// call ids in first-appearance order (empty when already balanced).
pub(crate) fn repair_interrupted_tool_calls(session: &mut SavedSession) -> Vec<String> {
    let mut remaining: std::collections::HashSet<String> =
        crate::transcript::unanswered_tool_use_ids(&session.messages)
            .into_iter()
            .collect();
    let mut repaired = Vec::new();
    let mut index = 0;
    while index < session.messages.len() && !remaining.is_empty() {
        if session.messages[index].role == "assistant" {
            let ids: Vec<String> = session.messages[index]
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolUse { id, .. } if remaining.remove(id) => Some(id.clone()),
                    _ => None,
                })
                .collect();
            if !ids.is_empty() {
                let mut at = index + 1;
                while at < session.messages.len() && is_tool_result_batch(&session.messages[at]) {
                    at += 1;
                }
                session
                    .messages
                    .insert(at, tool_outcome_unknown_message(&ids, "session-repair"));
                repaired.extend(ids);
                index = at;
            }
        }
        index += 1;
    }
    repaired
}

/// The live counterpart of `repair_interrupted_tool_calls` for an
/// append-only transcript: a terminator message for the unanswered calls of
/// the **tail** assistant message — the last assistant message, followed by
/// nothing but tool-result batches — plus the closed ids; `None` when there
/// is nothing at the tail to close. Shared by the engine's turn-start and
/// turn-end commits so a live transcript does not rely on the outbound
/// wire sanitizer silently dropping a dangling call.
///
/// Known limitation: a dangling call that is no longer at the tail (a
/// transcript change put other messages after it) is not closed here —
/// appending a result that does not directly follow its call would make
/// strict providers reject the request. The outbound sanitizer strips such
/// a call from the wire copy, and a reload repairs it in place.
pub fn tail_tool_outcome_unknown_terminator(
    messages: &[Message],
    origin: &str,
) -> Option<(Message, Vec<String>)> {
    let mut tail_start = messages.len();
    while tail_start > 0 && is_tool_result_batch(&messages[tail_start - 1]) {
        tail_start -= 1;
    }
    let assistant = messages.get(tail_start.checked_sub(1)?)?;
    if assistant.role != "assistant" {
        return None;
    }
    let answered: std::collections::HashSet<&str> = messages[tail_start..]
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect();
    let ids: Vec<String> = assistant
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. } if !answered.contains(id.as_str()) => Some(id.clone()),
            _ => None,
        })
        .collect();
    if ids.is_empty() {
        return None;
    }
    Some((tool_outcome_unknown_message(&ids, origin), ids))
}

/// A user message made only of tool results (one batch of a tool round).
fn is_tool_result_batch(message: &Message) -> bool {
    message.role == "user"
        && !message.content.is_empty()
        && message
            .content
            .iter()
            .all(|block| matches!(block, ContentBlock::ToolResult { .. }))
}

/// One `TOOL_OUTCOME_UNKNOWN` terminator per id. `origin` names who closed
/// the calls; the text also tells the model the call may have run.
fn tool_outcome_unknown_message(ids: &[String], origin: &str) -> Message {
    Message {
        role: "user".to_string(),
        content: ids
            .iter()
            .map(|id| ContentBlock::ToolResult {
                tool_use_id: id.clone(),
                content: format!(
                    "TOOL_OUTCOME_UNKNOWN: the turn was interrupted before this tool call's \
                     result was recorded ({origin}); it may or may not have run — repeat it \
                     only if doing so is safe"
                ),
                is_error: Some(true),
                content_blocks: None,
            })
            .collect(),
    }
}

fn normalize_managed_dir(path: PathBuf) -> std::io::Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "managed directory path cannot be empty",
        ));
    }
    // `ParentDir` is rejected unconditionally: `..` smuggles out of the
    // intended directory whether the path is relative or absolute (the old
    // `&& path.is_relative()` guard skipped the whole check for absolute
    // paths, where `RootDir`/`Prefix` necessarily appear, letting
    // `/home/x/app/../../elsewhere` pass). `RootDir`/`Prefix` are only
    // meaningful as a rejection for relative paths — every absolute path
    // contains them by definition.
    if path.components().any(|c| matches!(c, Component::ParentDir))
        || (path.is_relative()
            && path
                .components()
                .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir)))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "managed directory path cannot contain traversal components",
        ));
    }
    if path.is_absolute() {
        return Ok(path);
    }
    // Relative managed paths resolve against the process launch directory —
    // config-load semantics (like a relative --config argument), not session
    // cwd semantics.
    std::env::current_dir().map(|cwd| cwd.join(path))
}

/// An `@`-mention or attachment reference captured with a session
/// (moved from the retired ratatui file-mention module).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextReference {
    pub kind: ContextReferenceKind,
    pub source: ContextReferenceSource,
    /// Short badge for terminal display, e.g. `file`, `dir`, `image`.
    pub badge: String,
    /// Compact display label from the transcript, without the leading `@`.
    pub label: String,
    /// Resolved target path or URI-equivalent string.
    pub target: String,
    pub included: bool,
    pub expanded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextReferenceKind {
    File,
    Directory,
    Missing,
    Unsupported,
    MediaMention,
    MediaAttachment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextReferenceSource {
    AtMention,
    Attachment,
}

/// Durable context-reference metadata attached to a user message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContextReference {
    pub message_index: usize,
    pub reference: ContextReference,
}

/// Session metadata stored with each saved session
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMetadata {
    /// Unique session identifier
    pub id: String,
    /// Human-readable title (derived from first message)
    pub title: String,
    /// When the session was created
    pub created_at: DateTime<Utc>,
    /// When the session was last updated
    pub updated_at: DateTime<Utc>,
    /// Number of messages in the session
    pub message_count: usize,
    /// Total tokens used
    pub total_tokens: u64,
    /// Model used for the session
    pub model: String,
    /// Model name carried by the last turn's stream — in practice the requested
    /// id (`ReplState::reported_model` records why). Kept in agreement with the
    /// REPL status-bar label, which a configured `[providers.<id>]
    /// display_model` overrides. Absent when no response has been saved yet or
    /// the frame carries none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_model: Option<String>,
    /// Workspace directory
    pub workspace: PathBuf,
    /// Optional mode label (agent/plan/etc.)
    #[serde(default)]
    pub mode: Option<String>,
    /// Accumulated cost data for persisted billing and high-water mark.
    #[serde(default)]
    pub cost: SessionCostSnapshot,
    /// Source session id when this session was created with `deepseek fork`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    /// Source message count at fork time. This is intentionally coarse:
    /// current saved sessions are linear JSON files, not per-entry trees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from_message_count: Option<usize>,
    /// Cumulative turn duration in seconds (sum of completed turn elapsed
    /// times). Persisted so the footer "worked" chip survives restarts
    /// (#2038).
    #[serde(default)]
    pub cumulative_turn_secs: u64,
}

/// Cost and high-water-mark fields persisted with each session.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct SessionCostSnapshot {
    /// Accumulated parent-turn session cost in USD.
    #[serde(default)]
    pub session_cost_usd: f64,
    /// Accumulated parent-turn session cost in CNY.
    #[serde(default)]
    pub session_cost_cny: f64,
    /// Accumulated sub-agent/background LLM cost in USD.
    #[serde(default)]
    pub subagent_cost_usd: f64,
    /// Accumulated sub-agent/background LLM cost in CNY.
    #[serde(default)]
    pub subagent_cost_cny: f64,
    /// Max-ever displayed session+subagent cost in USD (preserves #244
    /// monotonic guarantee across session restarts).
    #[serde(default)]
    pub displayed_cost_high_water_usd: f64,
    /// Max-ever displayed session+subagent cost in CNY.
    #[serde(default)]
    pub displayed_cost_high_water_cny: f64,
}

impl SessionMetadata {
    /// Copy cost fields from another metadata (used when forking a session).
    #[allow(dead_code)]
    pub fn copy_cost_from(&mut self, other: &SessionMetadata) {
        self.cost = other.cost;
    }

    /// Record additive lineage metadata for a forked saved session.
    pub fn mark_forked_from(&mut self, parent: &SessionMetadata) {
        self.parent_session_id = Some(parent.id.clone());
        self.forked_from_message_count = Some(parent.message_count);
    }
}

/// Summary-level record of one failed model attempt in a turn (round-3
/// TODO-42): a stream round that died without usable content (transparent
/// retries exhausted, deterministic auth/invalid-input rejection, pre-stream
/// hard fail) or surfaced billed partial content. Log-only bookkeeping —
/// persisted on [`SavedSession::failed_attempts`] so a restart can answer
/// "which turns failed, why, how many retries"; never enters the transcript
/// or a model request (the general agent's `assistant/attempt` contract, summary level).
///
/// Known limitations: summary only — no per-stream events (stream-level
/// detail belongs to the opt-in record/replay path); only the main-session
/// executor records attempts (sub-agent, compaction-command and hunt flows
/// emit `TurnComplete` without records); the one-shot `exec` path receives
/// the records on the event but does not persist them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttemptRecord {
    /// Engine-minted turn id (matches `Event::TurnStarted`); stamped by the
    /// engine at the end-of-turn harvest, not by the executor.
    pub turn_id: String,
    /// 0-based step index within the turn (one model request per step).
    pub step: u32,
    /// Error-taxonomy label (`ErrorCategory` display string, e.g. "network").
    pub error_category: String,
    /// The failed round's terminal error message.
    pub error_message: String,
    /// Transparent retries spent before the round gave up.
    pub transparent_retries: u32,
    /// Whether the failed round surfaced billed partial content (no retry).
    pub partial_content: bool,
    /// Wall-clock duration of the failed round, retries included (ms).
    pub duration_ms: u64,
}

/// One tool-approval decision, as the host reached it.
///
/// The REPL's approval gate used to leave no trace at all: the prompt and the
/// answer scrolled off the terminal, and a session file could not tell a
/// hand-approved `apply_patch` from one covered by an earlier "always". This
/// record is written for **every** gated call — including the ones the host
/// answers without asking, which is where the ambiguity lived.
///
/// Log-only: never part of the transcript, never sent to a model, and carrying
/// no authority (the grants themselves live in the host's session set and
/// `approvals.toml`). Read it as the record of what the user actually agreed to.
///
/// Known limitations, by design: the path-access and sandbox-elevation
/// questions are separate gates and are not recorded here yet; approvals a
/// sub-agent surfaces through the parent's prompt are recorded as the parent's
/// (that prompt is where the answer came from); the one-shot `exec` path never
/// prompts, so it writes none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalRecord {
    /// The engine's tool-call id (`Event::ApprovalRequired.id`).
    pub tool_call_id: String,
    /// Tool the call was made against.
    pub tool_name: String,
    /// The exact-call key — what `[e]` denies.
    pub approval_key: String,
    /// The grouping key — one part per family for a chained shell command, and
    /// `exact:<hash>` for a call with no family. `[a]` records these parts.
    pub grouping_key: String,
    /// How the decision was reached: one of the four answers
    /// (`run-once`, `always-session`, `never-this`, `skip`), `yolo` for the
    /// answer that switched the session into auto-approve, `feedback` for a
    /// refusal carrying text for the model, or a path that never asked
    /// (`auto-mode` for an approval mode that suppresses prompts,
    /// `session-grant` / `workspace-grant` for a call covered by an earlier
    /// `[a]` or a persisted grant, `session-deny` for one covered by `[e]`).
    pub decision: String,
    /// The text handed to the running turn, for `feedback`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
    /// Workspace the call was authorized in.
    pub workspace: String,
    /// When the answer was recorded.
    pub at: DateTime<Utc>,
}

/// A saved session containing full conversation history
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedSession {
    /// Schema version for migration compatibility
    #[serde(default = "default_session_schema_version")]
    pub schema_version: u32,
    /// Session metadata
    pub metadata: SessionMetadata,
    /// Conversation messages
    pub messages: Vec<Message>,
    /// System prompt if any
    pub system_prompt: Option<String>,
    /// Request envelope (event-sourcing slice 2): the tool catalog and API
    /// base URL of the LAST model request in this session — the persisted
    /// counterpart of `SessionState::last_tool_catalog`/`last_base_url`.
    /// `None` on sessions saved before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool_catalog: Option<Vec<crate::models::Tool>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_base_url: Option<String>,
    /// Event-sourcing slice 4 — the fact ledger (compaction invariants:
    /// refuted assumptions, file map, constraints) so hard-won lessons
    /// survive restarts. `None` on sessions saved before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fact_ledger: Option<crate::fact_ledger::FactLedger>,
    /// Compact linked context references for user-visible `@path` and
    /// `/attach` mentions. Optional for backward-compatible session loads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_references: Vec<SessionContextReference>,
    /// Metadata registry of large outputs produced during this session.
    /// Artifact contents are stored in the session-owned artifact directory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<ArtifactRecord>,
    /// Failed-attempt bookkeeping (round-3 TODO-42): summary records of this
    /// session's model rounds that failed. Log-only — never part of the
    /// transcript or any model request. Empty on sessions saved before the
    /// field existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_attempts: Vec<AttemptRecord>,
    /// Approval decisions the host's gate reached (round-4): one record per
    /// gated tool call, whether the user answered the prompt or an earlier
    /// grant answered it. Log-only — never part of the transcript or any model
    /// request. Empty on sessions saved before the field existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approvals: Vec<ApprovalRecord>,
    /// Size in bytes of the session journal (`<id>.journal.jsonl`, round-9
    /// TODO-58) when this snapshot was written — stamped by
    /// [`FileSessionStore::save_session`] and
    /// [`FileSessionStore::save_checkpoint`]. A load whose journal has grown
    /// past it recovers the transcript from the journal. `None` when no
    /// journal existed, or the snapshot was written by a build that kept
    /// none (the snapshot then stays authoritative).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_bytes: Option<u64>,
}

/// File-backed [`SessionStore`] provider: one pretty-JSON
/// `<sessions>/<id>.json` per session, atomic writes, crash checkpoints
/// under `<sessions>/checkpoints/`, plus REPL conveniences (prefix
/// resolution, search, prune, workspace-scoped latest) that live on the
/// file layout rather than the trait.
#[derive(Debug, Clone)]
pub struct FileSessionStore {
    /// Directory where sessions are stored
    sessions_dir: PathBuf,
}

impl FileSessionStore {
    fn validated_session_path(&self, id: &str) -> std::io::Result<PathBuf> {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Session id cannot be empty",
            ));
        }
        if trimmed == "checkpoints" {
            // Reserved: the checkpoint subsystem owns
            // `<sessions>/checkpoints/`. "checkpoints" is a perfectly
            // valid session id by the charset check, and a caller-owned id
            // that collided would make `delete_session("checkpoints")`
            // `remove_dir_all` the crash-recovery directory.
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "session id 'checkpoints' is reserved",
            ));
        }
        if !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Invalid session id '{id}'"),
            ));
        }
        Ok(self.sessions_dir.join(format!("{trimmed}.json")))
    }

    /// Create a new `FileSessionStore` with the specified sessions directory
    pub fn new(sessions_dir: PathBuf) -> std::io::Result<Self> {
        let sessions_dir = normalize_managed_dir(sessions_dir)?;
        // Ensure the sessions directory exists
        fs::create_dir_all(&sessions_dir)?;
        Ok(Self { sessions_dir })
    }

    /// Create a `FileSessionStore` using the default location.
    pub fn default_location() -> std::io::Result<Self> {
        Self::new(default_sessions_dir()?)
    }

    /// Return the resolved sessions directory path.
    pub fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    /// Save a session to disk using atomic write (temp file + fsync + rename).
    pub fn save_session(&self, session: &SavedSession) -> std::io::Result<PathBuf> {
        let path = self.validated_session_path(&session.metadata.id)?;
        let content = self.stamped_json(session)?;

        // Atomic write via write_atomic (NamedTempFile + fsync + persist)
        write_atomic(&path, content.as_bytes())?;

        // Clean up old sessions if we have too many. The session is
        // already durably written at this point, so a cleanup failure must
        // not turn into a spurious save failure (or look like data loss).
        if let Err(err) = self.cleanup_old_sessions() {
            tracing::warn!(target: "codesmith::session", %err, "post-save session cleanup failed");
        }

        Ok(path)
    }

    /// Save a crash-recovery checkpoint for in-flight turns: the transcript
    /// as it stood at turn start, stamped with the journal size it covers
    /// like any other persisted form. The turn that was in flight when the
    /// process died may since have reached the journal, and the next launch
    /// re-reads this copy through [`Self::load_checkpoint`] — an unstamped
    /// one used to be re-stamped there as covering the whole journal, so
    /// that turn was never recovered.
    ///
    /// Known limitation: the stamp is taken when the write runs, on the
    /// blocking pool. A turn whose first op already flushed inside that
    /// window is stamped as covered and is not recovered.
    pub fn save_checkpoint(&self, session: &SavedSession) -> std::io::Result<PathBuf> {
        let checkpoints = self.sessions_dir.join("checkpoints");
        fs::create_dir_all(&checkpoints)?;
        let path = checkpoints.join("latest.json");
        let content = self.stamped_json(session)?;
        write_atomic(&path, content.as_bytes())?;
        Ok(path)
    }

    /// Load the most recent crash-recovery checkpoint if present, folded up
    /// to the journal like a snapshot: for a session whose turn-end save
    /// never ran, this file is the only persisted copy of its transcript.
    pub fn load_checkpoint(&self) -> std::io::Result<Option<SavedSession>> {
        let path = self.sessions_dir.join("checkpoints").join("latest.json");
        if !path.exists() {
            return Ok(None);
        }
        let content = fs::read_to_string(&path)?;
        let mut session = Self::decode_session(&content)?;
        self.recover_from_journal(&mut session);
        Ok(Some(session))
    }

    /// The session serialized with the journal size it covers stamped in
    /// (`None` when it has no journal). Every persisted form goes through
    /// here. For a snapshot taken at a turn boundary the journal already
    /// holds everything the transcript shows — the engine journals before it
    /// reports a turn complete; for a checkpoint that is exactly what the
    /// stamp lets a later load check.
    fn stamped_json(&self, session: &SavedSession) -> std::io::Result<String> {
        let journal_bytes = self.journal_len(&session.metadata.id);
        let content = if journal_bytes == session.journal_bytes {
            serde_json::to_string_pretty(&session)
        } else {
            let mut stamped = session.clone();
            stamped.journal_bytes = journal_bytes;
            serde_json::to_string_pretty(&stamped)
        };
        content.map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    /// Clear any crash-recovery checkpoint.
    pub fn clear_checkpoint(&self) -> std::io::Result<()> {
        let path = self.sessions_dir.join("checkpoints").join("latest.json");
        if path.exists() {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    /// Load a session by ID
    pub fn load_session(&self, id: &str) -> std::io::Result<SavedSession> {
        let path = self.validated_session_path(id)?;

        let content = fs::read_to_string(&path)?;
        let mut session = Self::decode_session(&content)?;
        self.recover_from_journal(&mut session);
        Ok(session)
    }

    /// Current size of `id`'s journal, `None` when it has none.
    fn journal_len(&self, id: &str) -> Option<u64> {
        let path = crate::journal::journal_path(&self.sessions_dir, id).ok()?;
        fs::metadata(path).ok().map(|meta| meta.len())
    }

    /// The journal is the durable record; the snapshot caches its fold. A
    /// journal that grew past the size the snapshot recorded (a crash
    /// between journal append and snapshot write, or an op that changed the
    /// transcript after the last snapshot) wins. A snapshot that recorded
    /// no size was written by a build without journals — it stays
    /// authoritative, so a downgrade-then-upgrade never rolls a session
    /// back. An unreadable journal keeps the snapshot (logged).
    fn recover_from_journal(&self, session: &mut SavedSession) {
        let Some(recorded) = session.journal_bytes else {
            return;
        };
        let Some(current) = self.journal_len(&session.metadata.id) else {
            return;
        };
        if current <= recorded {
            return;
        }
        let Ok(path) = crate::journal::journal_path(&self.sessions_dir, &session.metadata.id)
        else {
            return;
        };
        match crate::journal::read_journal(&path)
            .and_then(|entries| crate::journal::fold_transcript(&entries))
        {
            Ok(messages) => {
                tracing::info!(
                    target: "codesmith::session",
                    id = %session.metadata.id,
                    snapshot = session.messages.len(),
                    journal = messages.len(),
                    "snapshot trails its journal; transcript recovered from the journal"
                );
                session.messages = messages;
                session.journal_bytes = Some(current);
                repair_interrupted_tool_calls(session);
            }
            Err(err) => tracing::warn!(
                target: "codesmith::session",
                id = %session.metadata.id,
                %err,
                "session journal unreadable; keeping the snapshot"
            ),
        }
    }

    /// Decode one persisted session record through the format-governance
    /// pipeline (see the module docs): tolerate unknown content-block types
    /// (dropped, diagnosable), gate the schema version, run the adjacent
    /// migration chain, then apply the interrupted-turn repair vocabulary.
    /// Both load paths (`load_session`, `load_checkpoint`) go through here
    /// so no consumer can bypass governance.
    fn decode_session(content: &str) -> std::io::Result<SavedSession> {
        let mut value: serde_json::Value = serde_json::from_str(content)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        sanitize_unknown_content_blocks(&mut value);
        let mut session: SavedSession = serde_json::from_value(value)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if session.schema_version > CURRENT_SESSION_SCHEMA_VERSION {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "Session schema v{} is newer than supported v{}",
                    session.schema_version, CURRENT_SESSION_SCHEMA_VERSION
                ),
            ));
        }
        migrate_session_format(&mut session);
        session.system_prompt = strip_legacy_truncation_note(session.system_prompt);
        let repaired = repair_interrupted_tool_calls(&mut session);
        if !repaired.is_empty() {
            tracing::info!(
                target: "codesmith::session",
                repaired = ?repaired,
                "closed interrupted tool calls with TOOL_OUTCOME_UNKNOWN terminators"
            );
        }
        Ok(session)
    }

    /// Load a session by partial ID prefix
    pub fn load_session_by_prefix(&self, prefix: &str) -> std::io::Result<SavedSession> {
        let sessions = self.list_sessions()?;

        let matches: Vec<_> = sessions
            .into_iter()
            .filter(|s| s.id.starts_with(prefix))
            .collect();

        match matches.len() {
            0 => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("No session found with prefix: {prefix}"),
            )),
            1 => self.load_session(&matches[0].id),
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "Ambiguous prefix '{}' matches {} sessions",
                    prefix,
                    matches.len()
                ),
            )),
        }
    }

    /// List all saved sessions, sorted by most recently updated
    pub fn list_sessions(&self) -> std::io::Result<Vec<SessionMetadata>> {
        let mut sessions = Vec::new();

        for entry in fs::read_dir(&self.sessions_dir)? {
            let entry = entry?;
            let path = entry.path();

            if path.extension().is_some_and(|ext| ext == "json") {
                // An unparseable file (corruption, partial write, legacy
                // quirk) is skipped but logged: without this it silently
                // disappears from pickers, prefix resolution, prune, and
                // workspace-resume, and users see sessions "lost" with
                // nothing in the logs.
                match Self::load_session_metadata(&path) {
                    Ok(session) => sessions.push(session),
                    Err(err) => tracing::warn!(
                        target: "codesmith::session",
                        path = %path.display(),
                        %err,
                        "skipping unparseable session file"
                    ),
                }
            }
        }

        // Sort by updated_at descending (most recent first)
        sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at));

        Ok(sessions)
    }

    /// Load only the metadata from a session file.
    ///
    /// Optimization for #337: previously this called
    /// `serde_json::from_reader` which forces serde to scan every token in
    /// the file just to validate JSON structure — including the
    /// (potentially many MB of) `messages` and `tool_log` arrays we're
    /// going to discard. For a user with hundreds of long sessions, a
    /// single `list_sessions()` call could chew through tens of MB of
    /// JSON per startup.
    ///
    /// We now read at most 64 KB up front and string-extract the
    /// top-level `metadata` object, which is invariably tiny (~500 B)
    /// and appears before any large `messages`/`tool_log` payload. We
    /// fall back to a full-file read only if the prefix doesn't yield a
    /// parseable metadata block (e.g. an oddly-formatted legacy file).
    fn load_session_metadata(path: &Path) -> std::io::Result<SessionMetadata> {
        use std::io::Read;

        const PREFIX_BYTES: usize = 64 * 1024;
        let mut file = fs::File::open(path)?;
        let mut buf = Vec::with_capacity(PREFIX_BYTES);
        file.by_ref()
            .take(PREFIX_BYTES as u64)
            .read_to_end(&mut buf)?;

        if let Some(metadata) = extract_top_level_metadata(&buf) {
            return Ok(metadata);
        }

        // Metadata wasn't extractable from the prefix (truncated mid-block,
        // unusual key ordering, etc.). Read the rest and try again with the
        // full buffer before giving up.
        let mut rest = Vec::new();
        file.read_to_end(&mut rest)?;
        buf.extend_from_slice(&rest);
        extract_top_level_metadata(&buf).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "session file missing parseable `metadata` block",
            )
        })
    }

    /// Delete a session by ID
    pub fn delete_session(&self, id: &str) -> std::io::Result<()> {
        let path = self.validated_session_path(id)?;
        fs::remove_file(path)?;
        let session_dir = self.sessions_dir.join(id.trim());
        if session_dir.exists() {
            fs::remove_dir_all(session_dir)?;
        }
        // The REPL's inbox journal `<id>.inbox.jsonl` (TODO-48) dies with
        // its session — every delete path (MAX_SESSIONS eviction, prune,
        // explicit delete) funnels here, and an explicit delete must not
        // leave a journal the startup sweep would later harvest. Best-effort:
        // the REPL startup sweep stays the backstop for one that will not
        // remove.
        let journal = self.sessions_dir.join(format!("{}.inbox.jsonl", id.trim()));
        if let Err(err) = fs::remove_file(&journal)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                target: "session",
                id = %id.trim(),
                %err,
                "failed to remove the inbox journal for a deleted session"
            );
        }
        // The session journal (TODO-58) is the session's own record and
        // dies with it on the same paths.
        if let Ok(session_journal) = crate::journal::journal_path(&self.sessions_dir, id)
            && let Err(err) = fs::remove_file(&session_journal)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                target: "session",
                id = %id.trim(),
                %err,
                "failed to remove the session journal for a deleted session"
            );
        }
        Ok(())
    }

    /// Clean up old sessions to stay within `MAX_SESSIONS` limit.
    pub fn cleanup_old_sessions(&self) -> std::io::Result<()> {
        let sessions = self.list_sessions()?;

        if sessions.len() > MAX_SESSIONS {
            // Delete oldest sessions — surfacing failures: a silent
            // `let _` hid evictions that failed (or evicted a session
            // still open elsewhere) with zero signal.
            for session in sessions.iter().skip(MAX_SESSIONS) {
                if let Err(err) = self.delete_session(&session.id) {
                    tracing::warn!(
                        target: "session",
                        id = %session.id,
                        %err,
                        "failed to evict session over MAX_SESSIONS cap"
                    );
                }
            }
        }

        Ok(())
    }

    /// Remove session files whose `updated_at` is older than `max_age`
    /// from the persisted-sessions directory. Returns the number of
    /// records pruned. Building block for #406's phase-2 auto-archive
    /// on boot; today the user-facing entry point is the
    /// `/sessions prune <days>` slash command.
    ///
    /// Crash-recovery safety: skips the running checkpoint
    /// (`checkpoints/latest.json`) and any file under `checkpoints/`
    /// — those are owned by the checkpoint subsystem and live with
    /// stricter durability rules. Only top-level `<session_id>.json`
    /// files are candidates.
    ///
    /// `max_age` is checked against the metadata's `updated_at`
    /// timestamp embedded in the JSON, not the filesystem mtime — the
    /// user may have rsynced their `~/.codesmith` between machines and
    /// fs mtimes can lie.
    pub fn prune_sessions_older_than(
        &self,
        max_age: std::time::Duration,
    ) -> std::io::Result<usize> {
        let cutoff = Utc::now()
            - chrono::Duration::from_std(max_age).unwrap_or(chrono::Duration::days(365 * 10));
        let sessions = self.list_sessions()?;
        let mut pruned = 0usize;
        for session in sessions {
            if session.updated_at < cutoff {
                if let Err(err) = self.delete_session(&session.id) {
                    tracing::warn!(
                        target: "session",
                        session = session.id,
                        ?err,
                        "session prune skipped a record",
                    );
                    continue;
                }
                pruned += 1;
            }
        }
        Ok(pruned)
    }

    /// Get the most recent session scoped to the current workspace.
    pub fn get_latest_session_for_workspace(
        &self,
        workspace: &Path,
    ) -> std::io::Result<Option<SessionMetadata>> {
        let sessions = self.list_sessions()?;
        // Hoist the current workspace's canonical path and git root out
        // of the per-session loop: `workspace_scope_matches` resolves
        // both per call, costing O(sessions × depth) stat() walks on
        // every resume/list.
        let current_canonical = fs::canonicalize(workspace).ok();
        let current_root = find_git_root(workspace);
        Ok(sessions.into_iter().find(|session| {
            workspace_scope_matches_precomputed(
                &session.workspace,
                workspace,
                current_canonical.as_deref(),
                current_root.as_ref(),
            ) && !is_empty_auto_created_session(session)
        }))
    }

    /// Search sessions by title
    pub fn search_sessions(&self, query: &str) -> std::io::Result<Vec<SessionMetadata>> {
        let query_lower = query.to_lowercase();
        let sessions = self.list_sessions()?;

        Ok(sessions
            .into_iter()
            .filter(|s| s.title.to_lowercase().contains(&query_lower))
            .collect())
    }
}

/// Framework seam for durable session persistence (definition side of the
/// seam triple; `FileSessionStore` is the file provider, the CLI REPL and
/// app-server thread resume are the consumers).
///
/// Implementations own durability, listing, deletion, and crash
/// checkpoints. Known limitations of the contract: single-writer per
/// session assumed (no cross-process locking); `load` resolves exact ids
/// only — prefix/fuzzy resolution is a provider convenience, not part of
/// the seam.
#[async_trait::async_trait]
pub trait SessionStore: Send + Sync {
    /// Persist `session` atomically (an implementation that cannot must
    /// fail loud, never half-write).
    async fn save(&self, session: &SavedSession) -> anyhow::Result<()>;
    /// Load a session by exact id through the format-governance decode
    /// pipeline.
    async fn load(&self, id: &str) -> anyhow::Result<SavedSession>;
    /// List saved sessions, most recently updated first.
    async fn list(&self) -> anyhow::Result<Vec<SessionMetadata>>;
    /// Delete a session and its side-car directories.
    async fn delete(&self, id: &str) -> anyhow::Result<()>;
    /// Persist the crash-recovery checkpoint.
    async fn save_checkpoint(&self, session: &SavedSession) -> anyhow::Result<()>;
    /// Load the crash-recovery checkpoint, if one exists.
    async fn load_checkpoint(&self) -> anyhow::Result<Option<SavedSession>>;
    /// Drop the crash-recovery checkpoint.
    async fn clear_checkpoint(&self) -> anyhow::Result<()>;
}

/// Decode one persisted session record through the format-governance
/// pipeline (see the module docs). Public so non-file providers and tools
/// reuse the exact same governance as [`FileSessionStore`].
pub fn decode_saved_session(content: &str) -> std::io::Result<SavedSession> {
    FileSessionStore::decode_session(content)
}

#[async_trait::async_trait]
impl SessionStore for FileSessionStore {
    async fn save(&self, session: &SavedSession) -> anyhow::Result<()> {
        let this = self.clone();
        let session = session.clone();
        tokio::task::spawn_blocking(move || this.save_session(&session))
            .await
            .map_err(anyhow::Error::from)?
            .map(|_| ())
            .map_err(anyhow::Error::from)
    }

    async fn load(&self, id: &str) -> anyhow::Result<SavedSession> {
        let this = self.clone();
        let id = id.to_string();
        tokio::task::spawn_blocking(move || this.load_session(&id))
            .await
            .map_err(anyhow::Error::from)?
            .map_err(anyhow::Error::from)
    }

    async fn list(&self) -> anyhow::Result<Vec<SessionMetadata>> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.list_sessions())
            .await
            .map_err(anyhow::Error::from)?
            .map_err(anyhow::Error::from)
    }

    async fn delete(&self, id: &str) -> anyhow::Result<()> {
        let this = self.clone();
        let id = id.to_string();
        tokio::task::spawn_blocking(move || this.delete_session(&id))
            .await
            .map_err(anyhow::Error::from)?
            .map_err(anyhow::Error::from)
    }

    async fn save_checkpoint(&self, session: &SavedSession) -> anyhow::Result<()> {
        let this = self.clone();
        let session = session.clone();
        tokio::task::spawn_blocking(move || this.save_checkpoint(&session))
            .await
            .map_err(anyhow::Error::from)?
            .map(|_| ())
            .map_err(anyhow::Error::from)
    }

    async fn load_checkpoint(&self) -> anyhow::Result<Option<SavedSession>> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.load_checkpoint())
            .await
            .map_err(anyhow::Error::from)?
            .map_err(anyhow::Error::from)
    }

    async fn clear_checkpoint(&self) -> anyhow::Result<()> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.clear_checkpoint())
            .await
            .map_err(anyhow::Error::from)?
            .map_err(anyhow::Error::from)
    }
}

pub fn workspace_scope_matches(saved_workspace: &Path, current_workspace: &Path) -> bool {
    let current_canonical = fs::canonicalize(current_workspace).ok();
    let current_root = find_git_root(current_workspace);
    workspace_scope_matches_precomputed(
        saved_workspace,
        current_workspace,
        current_canonical.as_deref(),
        current_root.as_ref(),
    )
}

/// [`workspace_scope_matches`] with the current workspace's canonical
/// path and git root already resolved, so per-session callers do not
/// repeat those filesystem walks inside a loop.
fn workspace_scope_matches_precomputed(
    saved_workspace: &Path,
    current_workspace: &Path,
    current_canonical: Option<&Path>,
    current_root: Option<&PathBuf>,
) -> bool {
    if paths_equivalent_with(saved_workspace, current_workspace, current_canonical) {
        return true;
    }

    match (find_git_root(saved_workspace), current_root) {
        (Some(saved_root), Some(current_root)) => paths_equivalent(&saved_root, current_root),
        _ => false,
    }
}

fn is_empty_auto_created_session(session: &SessionMetadata) -> bool {
    session.message_count == 0 && session.title.trim().eq_ignore_ascii_case("New Session")
}

fn paths_equivalent(lhs: &Path, rhs: &Path) -> bool {
    paths_equivalent_with(lhs, rhs, fs::canonicalize(rhs).ok().as_deref())
}

/// [`paths_equivalent`] with `rhs`'s canonical form already resolved.
fn paths_equivalent_with(lhs: &Path, rhs: &Path, rhs_canonical: Option<&Path>) -> bool {
    let lhs_canonical = fs::canonicalize(lhs).ok();
    match (lhs_canonical, rhs_canonical) {
        (Some(lhs), Some(rhs)) => lhs == rhs,
        _ => lhs == rhs,
    }
}

fn find_git_root(path: &Path) -> Option<PathBuf> {
    let mut current = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    loop {
        if is_git_metadata_entry(&current.join(".git")) {
            return Some(current);
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => return None,
        }
    }
}

fn is_git_metadata_entry(path: &Path) -> bool {
    if path.is_dir() {
        return path.join("HEAD").is_file();
    }

    fs::read_to_string(path)
        .map(|content| content.trim_start().starts_with("gitdir:"))
        .unwrap_or(false)
}

/// Resolve the default session directory path (`~/.codesmith/sessions`).
pub fn default_sessions_dir() -> std::io::Result<PathBuf> {
    codesmith_config::resolve_state_dir("sessions")
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::NotFound, e.to_string()))
}

/// Create a new `SavedSession` from conversation state
pub fn create_saved_session(
    messages: &[Message],
    model: &str,
    workspace: &Path,
    total_tokens: u64,
    system_prompt: Option<&SystemPrompt>,
) -> SavedSession {
    create_saved_session_with_mode(
        messages,
        model,
        workspace,
        total_tokens,
        system_prompt,
        None,
    )
}

/// Create a new `SavedSession` from conversation state with optional mode label
pub fn create_saved_session_with_mode(
    messages: &[Message],
    model: &str,
    workspace: &Path,
    total_tokens: u64,
    system_prompt: Option<&SystemPrompt>,
    mode: Option<&str>,
) -> SavedSession {
    create_saved_session_with_id_and_mode(
        Uuid::new_v4().to_string(),
        messages,
        model,
        workspace,
        total_tokens,
        system_prompt,
        mode,
    )
}

/// Title for a transcript: the first user message's prompt, or `New Session`
/// when no user text is there to name it.
pub fn derive_title(messages: &[Message]) -> String {
    messages
        .iter()
        .find(|m| m.role == "user")
        .and_then(|m| {
            m.content.iter().find_map(|block| match block {
                ContentBlock::Text { text, .. } => {
                    let prompt = extract_user_prompt(text);
                    (!prompt.is_empty()).then(|| truncate_title(prompt, 50))
                }
                _ => None,
            })
        })
        .unwrap_or_else(|| "New Session".to_string())
}

/// Create a new `SavedSession` using a caller-owned session id.
pub fn create_saved_session_with_id_and_mode(
    id: String,
    messages: &[Message],
    model: &str,
    workspace: &Path,
    total_tokens: u64,
    system_prompt: Option<&SystemPrompt>,
    mode: Option<&str>,
) -> SavedSession {
    let now = Utc::now();
    let title = derive_title(messages);

    SavedSession {
        schema_version: CURRENT_SESSION_SCHEMA_VERSION,
        last_tool_catalog: None,
        last_base_url: None,
        fact_ledger: None,
        metadata: SessionMetadata {
            id,
            title,
            created_at: now,
            updated_at: now,
            message_count: messages.len(),
            total_tokens,
            model: model.to_string(),
            reported_model: None,
            workspace: workspace.to_path_buf(),
            mode: mode.map(str::to_string),
            cost: SessionCostSnapshot::default(),
            parent_session_id: None,
            forked_from_message_count: None,
            cumulative_turn_secs: 0,
        },
        messages: messages.to_vec(),
        system_prompt: system_prompt_to_string(system_prompt),
        context_references: Vec::new(),
        artifacts: Vec::new(),
        failed_attempts: Vec::new(),
        approvals: Vec::new(),
        journal_bytes: None,
    }
}

/// Update an existing session with new messages
pub fn update_session(
    mut session: SavedSession,
    messages: &[Message],
    total_tokens: u64,
    system_prompt: Option<&SystemPrompt>,
) -> SavedSession {
    session.schema_version = CURRENT_SESSION_SCHEMA_VERSION;
    session.messages.clear();
    session.messages.extend_from_slice(messages);
    session.metadata.updated_at = Utc::now();
    session.metadata.message_count = messages.len();
    session.metadata.total_tokens = total_tokens;
    if system_prompt.is_some() {
        session.system_prompt = system_prompt_to_string(system_prompt);
    }
    session
}

/// Strip a stale `[Session note]` block that was written by the old
/// 500-message cap. Only removes notes that contain the specific
/// "older messages were dropped" phrase — ordinary user-added
/// `[Session note]` prompts are left untouched.
fn strip_legacy_truncation_note(system_prompt: Option<String>) -> Option<String> {
    let sp = system_prompt?;
    let Some(trimmed) = sp.strip_prefix("[Session note]\n") else {
        return Some(sp);
    };
    // Only strip if this is the known cap_messages note.
    if !trimmed.contains("older messages were dropped") {
        return Some(sp);
    }
    // The note block ends with "\n\n---\n\n" followed by the real prompt.
    // If the separator is absent (note-format drift), KEEP the original
    // prompt — returning None used to discard the user's entire system
    // prompt on load.
    match trimmed.find("\n\n---\n\n") {
        Some(pos) => Some(trimmed[pos + "\n\n---\n\n".len()..].to_string()),
        None => Some(sp.to_string()),
    }
}

/// String-scan a JSON byte buffer for the top-level `"metadata":{...}`
/// block and return it parsed. Returns `None` if no balanced metadata
/// object is present in the buffer.
///
/// Supports the optimisation in `FileSessionStore::load_session_metadata`
/// (#337). The scanner is brace-balanced and string-aware so a `{` or
/// `}` appearing inside a string literal doesn't perturb the depth
/// count.
fn extract_top_level_metadata(buf: &[u8]) -> Option<SessionMetadata> {
    let s = std::str::from_utf8(buf).ok()?;
    let bytes = s.as_bytes();

    // Find the FIRST `"metadata"` key that appears outside of any string
    // literal. Walking with brace/string awareness costs almost nothing
    // and avoids matching `metadata` inside an earlier message body.
    let key_pat = b"\"metadata\"";
    let mut idx = 0usize;
    let mut in_string = false;
    let mut escape = false;
    let key_offset = loop {
        if idx >= bytes.len() {
            return None;
        }
        let c = bytes[idx];
        if escape {
            escape = false;
            idx += 1;
            continue;
        }
        if c == b'\\' {
            escape = true;
            idx += 1;
            continue;
        }
        if c == b'"' {
            // If we're already in a string, this closes it; otherwise it
            // opens one. When entering a string at exactly this position,
            // check for the key match AND validate that a colon follows —
            // a candidate whose match is a string VALUE (e.g. the literal
            // "metadata" appearing before the real key) must advance the
            // scan, not abort it: the old early `return None` (and the
            // full-buffer retry repeating the same mis-target) made a
            // valid metadata block later in the file permanently
            // unfindable.
            if !in_string && bytes[idx..].starts_with(key_pat) {
                let mut probe = idx + key_pat.len();
                while probe < bytes.len() && (bytes[probe] as char).is_whitespace() {
                    probe += 1;
                }
                if probe < bytes.len() && bytes[probe] == b':' {
                    break idx;
                }
            }
            in_string = !in_string;
            idx += 1;
            continue;
        }
        idx += 1;
    };

    // Position past the key.
    let after_key = key_offset + key_pat.len();
    // Find the colon that separates key from value (skip whitespace).
    let mut after_colon = after_key;
    while after_colon < bytes.len() && (bytes[after_colon] as char).is_whitespace() {
        after_colon += 1;
    }
    if after_colon >= bytes.len() || bytes[after_colon] != b':' {
        return None;
    }
    after_colon += 1;
    while after_colon < bytes.len() && (bytes[after_colon] as char).is_whitespace() {
        after_colon += 1;
    }
    if after_colon >= bytes.len() || bytes[after_colon] != b'{' {
        return None;
    }

    // Walk the object, balancing braces.
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escape = false;
    let mut end = None;
    for (i, &c) in bytes[after_colon..].iter().enumerate() {
        let abs = after_colon + i;
        if escape {
            escape = false;
            continue;
        }
        if c == b'\\' {
            escape = true;
            continue;
        }
        if c == b'"' {
            in_string = !in_string;
            continue;
        }
        if in_string {
            continue;
        }
        match c {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(abs + 1);
                    break;
                }
            }
            _ => {}
        }
    }
    let end = end?;
    serde_json::from_str::<SessionMetadata>(&s[after_colon..end]).ok()
}

fn system_prompt_to_string(system_prompt: Option<&SystemPrompt>) -> Option<String> {
    match system_prompt {
        Some(SystemPrompt::Text(text)) => Some(text.clone()),
        Some(SystemPrompt::Blocks(blocks)) => Some(
            blocks
                .iter()
                .map(|b| b.text.clone())
                .collect::<Vec<_>>()
                .join("\n\n---\n\n"),
        ),
        None => None,
    }
}

/// Truncate a session ID to 8 characters for compact display.
/// Returns a `&str` borrowing from the input — no allocation.
pub fn truncate_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// Strip a leading `<turn_meta>...</turn_meta>` block from saved user text.
///
/// Older sessions can have turn metadata prefixed to the first user message.
/// The session picker and generated session titles should show the user's
/// prompt, not the cache/debug envelope.
fn extract_user_prompt(raw: &str) -> &str {
    let trimmed = raw.trim_start();
    let Some(after_open) = trimmed.strip_prefix("<turn_meta>") else {
        return trimmed;
    };
    if let Some(close_pos) = after_open.find("</turn_meta>") {
        return after_open[close_pos + "</turn_meta>".len()..].trim_start();
    }
    after_open.trim_start()
}

/// Clean a stored title for display, falling back to a neutral label.
pub(crate) fn extract_title(raw: &str) -> &str {
    let title = extract_user_prompt(raw);
    if title.is_empty() { "Session" } else { title }
}

/// Truncate a string to create a title (character-safe for UTF-8)
fn truncate_title(s: &str, max_len: usize) -> String {
    let s = s.trim();
    let first_line = s.lines().next().unwrap_or(s);

    let char_count = first_line.chars().count();
    if char_count <= max_len {
        first_line.to_string()
    } else {
        // `max_len < 3` must not underflow: saturate, and let the later
        // filter cap the resulting over-length title at `max_len`.
        let truncated: String = first_line.chars().take(max_len.saturating_sub(3)).collect();
        format!("{truncated}...")
    }
}

/// Format a session for display in a picker
pub fn format_session_line(meta: &SessionMetadata) -> String {
    let age = format_age(&meta.updated_at);
    let truncated_title = truncate_title(extract_title(&meta.title), 40);
    let fork_label = meta
        .parent_session_id
        .as_deref()
        .map(|parent| format!(" | fork {}", truncate_id(parent)))
        .unwrap_or_default();

    format!(
        "{} | {} | {} msgs{} | {}",
        truncate_id(&meta.id),
        truncated_title,
        meta.message_count,
        fork_label,
        age
    )
}

/// Format a datetime as relative age
fn format_age(dt: &DateTime<Utc>) -> String {
    let now = Utc::now();
    let duration = now.signed_duration_since(*dt);

    if duration.num_minutes() < 1 {
        "just now".to_string()
    } else if duration.num_hours() < 1 {
        format!("{}m ago", duration.num_minutes())
    } else if duration.num_days() < 1 {
        format!("{}h ago", duration.num_hours())
    } else if duration.num_weeks() < 1 {
        format!("{}d ago", duration.num_days())
    } else {
        format!("{}w ago", duration.num_weeks())
    }
}

// === Unit Tests ===

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ContentBlock;
    use std::fs;
    use tempfile::tempdir;

    /// Event-sourcing slice 2 — a session saved before the envelope fields
    /// existed still loads; the envelope reads back as `None`.
    #[test]
    fn saved_session_legacy_load_has_no_envelope() {
        let legacy = r#"{
            "schema_version": 1,
            "metadata": {
                "id": "s1", "title": "t", "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z", "message_count": 0,
                "total_tokens": 0, "model": "m", "workspace": "/tmp",
                "cost": {"session_cost": 0.0, "session_cost_cny": 0.0,
                          "subagent_cost": 0.0, "subagent_cost_cny": 0.0}
            },
            "messages": []
        }"#;
        let parsed: SavedSession = serde_json::from_str(legacy).expect("legacy session loads");
        assert!(parsed.last_tool_catalog.is_none());
        assert!(parsed.last_base_url.is_none());
        assert!(parsed.fact_ledger.is_none());
        assert!(
            parsed.failed_attempts.is_empty(),
            "sessions saved before the failed-attempt field load with no records"
        );
    }

    /// Round-3 TODO-42 — failed-attempt records survive a save/load
    /// round-trip, and the field is omitted (not `[]`) when empty, so the
    /// persisted shape stays identical to pre-TODO-42 sessions.
    #[test]
    fn failed_attempts_round_trip_and_empty_omission() {
        let record = AttemptRecord {
            turn_id: "t-1".to_string(),
            step: 2,
            error_category: "network".to_string(),
            error_message: "connection reset by peer".to_string(),
            transparent_retries: 3,
            partial_content: false,
            duration_ms: 421,
        };
        let mut session = create_saved_session(
            &[make_test_message("user", "hello")],
            "m",
            std::path::Path::new("/tmp"),
            0,
            None,
        );
        session.failed_attempts.push(record.clone());
        let json = serde_json::to_value(&session).expect("serialize");
        let records = json
            .get("failed_attempts")
            .and_then(|v| v.as_array())
            .expect("records serialize");
        assert_eq!(records.len(), 1);
        let back: SavedSession = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back.failed_attempts, vec![record]);

        session.failed_attempts.clear();
        let empty_json = serde_json::to_value(&session).expect("serialize");
        assert!(
            empty_json.get("failed_attempts").is_none(),
            "empty records must be omitted, keeping the legacy JSON shape"
        );
    }

    #[test]
    fn approvals_round_trip_and_empty_omission() {
        let record = ApprovalRecord {
            tool_call_id: "call-1".to_string(),
            tool_name: "exec_shell".to_string(),
            approval_key: "shell:exec_shell:abc".to_string(),
            grouping_key: "shell:cargo build + cargo clippy".to_string(),
            decision: "always-session".to_string(),
            feedback: None,
            workspace: "/tmp".to_string(),
            at: DateTime::from_timestamp(1_700_000_000, 0).expect("timestamp"),
        };
        let mut session = create_saved_session(
            &[make_test_message("user", "hello")],
            "m",
            std::path::Path::new("/tmp"),
            0,
            None,
        );
        session.approvals.push(record.clone());
        let json = serde_json::to_value(&session).expect("serialize");
        assert_eq!(
            json.get("approvals")
                .and_then(|v| v.as_array())
                .map(Vec::len),
            Some(1)
        );
        let back: SavedSession = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back.approvals, vec![record]);

        session.approvals.clear();
        let empty_json = serde_json::to_value(&session).expect("serialize");
        assert!(
            empty_json.get("approvals").is_none(),
            "empty records must be omitted, keeping the legacy JSON shape"
        );
    }

    fn make_test_message(role: &str, text: &str) -> Message {
        Message {
            role: role.to_string(),
            content: vec![ContentBlock::Text {
                text: text.to_string(),
                cache_control: None,
            }],
        }
    }

    fn write_session_record(
        manager: &FileSessionStore,
        id: &str,
        workspace: &Path,
        updated_at: DateTime<Utc>,
    ) {
        let session = SavedSession {
            last_tool_catalog: None,
            last_base_url: None,
            fact_ledger: None,
            schema_version: CURRENT_SESSION_SCHEMA_VERSION,
            messages: vec![make_test_message("user", "hi")],
            metadata: SessionMetadata {
                id: id.to_string(),
                title: format!("session-{id}"),
                created_at: updated_at,
                updated_at,
                message_count: 1,
                total_tokens: 0,
                model: "deepseek-v4-flash".to_string(),
                reported_model: None,
                workspace: workspace.to_path_buf(),
                mode: None,
                cost: SessionCostSnapshot::default(),
                parent_session_id: None,
                forked_from_message_count: None,
                cumulative_turn_secs: 0,
            },
            system_prompt: None,
            context_references: Vec::new(),
            artifacts: Vec::new(),
            failed_attempts: Vec::new(),
            approvals: Vec::new(),
            journal_bytes: None,
        };
        manager.save_session(&session).expect("save");
    }

    fn write_empty_session_record(
        manager: &FileSessionStore,
        id: &str,
        workspace: &Path,
        updated_at: DateTime<Utc>,
    ) {
        let session = SavedSession {
            last_tool_catalog: None,
            last_base_url: None,
            fact_ledger: None,
            schema_version: CURRENT_SESSION_SCHEMA_VERSION,
            messages: Vec::new(),
            metadata: SessionMetadata {
                id: id.to_string(),
                title: "New Session".to_string(),
                created_at: updated_at,
                updated_at,
                message_count: 0,
                total_tokens: 0,
                model: "deepseek-v4-pro".to_string(),
                reported_model: None,
                workspace: workspace.to_path_buf(),
                mode: Some("yolo".to_string()),
                cost: SessionCostSnapshot::default(),
                parent_session_id: None,
                forked_from_message_count: None,
                cumulative_turn_secs: 0,
            },
            system_prompt: None,
            context_references: Vec::new(),
            artifacts: Vec::new(),
            failed_attempts: Vec::new(),
            approvals: Vec::new(),
            journal_bytes: None,
        };
        manager.save_session(&session).expect("save empty");
    }

    #[test]
    fn test_session_manager_new() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        assert!(tmp.path().join("sessions").exists());
        let _ = manager;
    }

    #[test]
    fn test_save_and_load_session() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");

        let messages = vec![
            make_test_message("user", "Hello!"),
            make_test_message("assistant", "Hi there!"),
        ];

        let session = create_saved_session(&messages, "test-model", tmp.path(), 100, None);
        let session_id = session.metadata.id.clone();

        manager.save_session(&session).expect("save");

        let loaded = manager.load_session(&session_id).expect("load");
        assert_eq!(loaded.metadata.id, session_id);
        assert_eq!(loaded.messages.len(), 2);
    }

    #[test]
    fn save_session_preserves_large_tool_outputs_for_cache_fidelity() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        let raw = "RAW_SESSION_SENTINEL\n".repeat(2_000);
        let messages = vec![
            Message {
                role: "assistant".to_string(),
                content: vec![ContentBlock::ToolUse {
                    id: "call-big".to_string(),
                    name: "exec_shell".to_string(),
                    input: serde_json::json!({"command": "cargo test -p codesmith-cli"}),
                    caller: None,
                }],
            },
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call-big".to_string(),
                    content: raw.clone(),
                    is_error: None,
                    content_blocks: None,
                }],
            },
        ];
        let mut session = create_saved_session(&messages, "test-model", tmp.path(), 100, None);
        session.artifacts.push(crate::artifacts::ArtifactRecord {
            id: "art_call-big".to_string(),
            kind: crate::artifacts::ArtifactKind::ToolOutput,
            session_id: session.metadata.id.clone(),
            tool_call_id: "call-big".to_string(),
            tool_name: "exec_shell".to_string(),
            created_at: Utc::now(),
            byte_size: raw.len() as u64,
            preview: "checking crate ... error[E0425]".to_string(),
            storage_path: PathBuf::from("artifacts/art_call-big.txt"),
        });

        let path = manager.save_session(&session).expect("save");
        let persisted_json = fs::read_to_string(path).expect("read persisted session");
        // Raw output is preserved in-session so resume can hit the LLM cache.
        assert!(persisted_json.contains("RAW_SESSION_SENTINEL"));

        let loaded = manager.load_session(&session.metadata.id).expect("load");
        let ContentBlock::ToolResult { content, .. } = &loaded.messages[1].content[0] else {
            panic!("expected loaded tool result");
        };
        // Loaded session retains the original output for cache fidelity.
        assert!(content.contains("RAW_SESSION_SENTINEL"));
        assert!(!content.contains("[TOOL_OUTPUT_RECEIPT]"));
    }

    #[test]
    fn load_session_preserves_legacy_large_tool_outputs_for_cache_fidelity() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        let raw = "RAW_LEGACY_RESUME_SENTINEL\n".repeat(2_000);
        let messages = vec![
            Message {
                role: "assistant".to_string(),
                content: vec![ContentBlock::ToolUse {
                    id: "call-legacy".to_string(),
                    name: "exec_shell".to_string(),
                    input: serde_json::json!({"command": "cargo check"}),
                    caller: None,
                }],
            },
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call-legacy".to_string(),
                    content: raw.clone(),
                    is_error: None,
                    content_blocks: None,
                }],
            },
        ];
        let mut session = create_saved_session(&messages, "test-model", tmp.path(), 100, None);
        session.artifacts.push(crate::artifacts::ArtifactRecord {
            id: "art_call-legacy".to_string(),
            kind: crate::artifacts::ArtifactKind::ToolOutput,
            session_id: session.metadata.id.clone(),
            tool_call_id: "call-legacy".to_string(),
            tool_name: "exec_shell".to_string(),
            created_at: Utc::now(),
            byte_size: raw.len() as u64,
            preview: "cargo check output".to_string(),
            storage_path: PathBuf::from("artifacts/art_call-legacy.txt"),
        });
        let path = manager
            .validated_session_path(&session.metadata.id)
            .expect("path");
        fs::write(
            &path,
            serde_json::to_string_pretty(&session).expect("serialize legacy session"),
        )
        .expect("write legacy raw session");
        assert!(
            fs::read_to_string(&path)
                .expect("read legacy raw")
                .contains("RAW_LEGACY_RESUME_SENTINEL")
        );

        let loaded = manager.load_session(&session.metadata.id).expect("load");
        let ContentBlock::ToolResult { content, .. } = &loaded.messages[1].content[0] else {
            panic!("expected loaded tool result");
        };
        // Loaded session preserves original output so resume can hit the LLM cache.
        assert!(content.contains("RAW_LEGACY_RESUME_SENTINEL"));
        assert!(!content.contains("[TOOL_OUTPUT_RECEIPT]"));
    }

    #[test]
    fn test_list_sessions() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");

        // Create a few sessions
        for i in 0..3 {
            let messages = vec![make_test_message("user", &format!("Session {i}"))];
            let session = create_saved_session(&messages, "test-model", tmp.path(), 100, None);
            manager.save_session(&session).expect("save");
        }

        let sessions = manager.list_sessions().expect("list");
        assert_eq!(sessions.len(), 3);
    }

    #[test]
    fn latest_session_for_workspace_ignores_newer_other_directory() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        let workspace_a = tmp.path().join("aa").join("aaa");
        let workspace_b = tmp.path().join("bb").join("bbb");
        fs::create_dir_all(&workspace_a).expect("mkdir workspace a");
        fs::create_dir_all(&workspace_b).expect("mkdir workspace b");

        write_session_record(
            &manager,
            "current-workspace",
            &workspace_a,
            Utc::now() - chrono::Duration::minutes(10),
        );
        write_session_record(&manager, "other-workspace", &workspace_b, Utc::now());

        let global = manager
            .list_sessions()
            .expect("list")
            .into_iter()
            .next()
            .expect("global latest");
        assert_eq!(global.id, "other-workspace");

        let scoped = manager
            .get_latest_session_for_workspace(&workspace_a)
            .expect("latest for workspace")
            .expect("scoped latest");
        assert_eq!(scoped.id, "current-workspace");
    }

    #[test]
    fn latest_session_for_workspace_ignores_invalid_parent_git_marker() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        let workspace_a = tmp.path().join("aa").join("aaa");
        let workspace_b = tmp.path().join("bb").join("bbb");
        fs::create_dir_all(&workspace_a).expect("mkdir workspace a");
        fs::create_dir_all(&workspace_b).expect("mkdir workspace b");
        fs::create_dir_all(tmp.path().join(".git")).expect("mkdir invalid git marker");

        write_session_record(
            &manager,
            "current-workspace",
            &workspace_a,
            Utc::now() - chrono::Duration::minutes(10),
        );
        write_session_record(&manager, "other-workspace", &workspace_b, Utc::now());

        let scoped = manager
            .get_latest_session_for_workspace(&workspace_a)
            .expect("latest for workspace")
            .expect("scoped latest");
        assert_eq!(scoped.id, "current-workspace");
    }

    #[test]
    fn latest_session_for_workspace_matches_same_git_repository() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        let repo = tmp.path().join("repo");
        let repo_app = repo.join("apps").join("client");
        let repo_crate = repo.join("crates").join("server");
        let other_repo = tmp.path().join("other").join("project");
        fs::create_dir_all(repo.join(".git")).expect("mkdir .git");
        fs::write(repo.join(".git").join("HEAD"), "ref: refs/heads/main\n").expect("write HEAD");
        fs::create_dir_all(&repo_app).expect("mkdir repo app");
        fs::create_dir_all(&repo_crate).expect("mkdir repo crate");
        fs::create_dir_all(&other_repo).expect("mkdir other repo");

        write_session_record(
            &manager,
            "same-repo",
            &repo_app,
            Utc::now() - chrono::Duration::minutes(5),
        );
        write_session_record(&manager, "other-repo", &other_repo, Utc::now());

        let scoped = manager
            .get_latest_session_for_workspace(&repo_crate)
            .expect("latest for workspace")
            .expect("same repo latest");
        assert_eq!(scoped.id, "same-repo");
    }

    #[test]
    fn latest_session_for_workspace_skips_empty_auto_created_session() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        let workspace = tmp.path().join("repo");
        fs::create_dir_all(&workspace).expect("mkdir workspace");

        write_session_record(
            &manager,
            "interrupted-user-turn",
            &workspace,
            Utc::now() - chrono::Duration::minutes(5),
        );
        write_empty_session_record(&manager, "empty-auto-shell", &workspace, Utc::now());

        let global = manager
            .list_sessions()
            .expect("list")
            .into_iter()
            .next()
            .expect("global latest");
        assert_eq!(global.id, "empty-auto-shell");

        let scoped = manager
            .get_latest_session_for_workspace(&workspace)
            .expect("latest for workspace")
            .expect("scoped latest");
        assert_eq!(scoped.id, "interrupted-user-turn");
    }

    #[test]
    fn test_load_by_prefix() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");

        let messages = vec![make_test_message("user", "Test session")];
        let session = create_saved_session(&messages, "test-model", tmp.path(), 100, None);
        let prefix = truncate_id(&session.metadata.id).to_string();
        manager.save_session(&session).expect("save");

        let loaded = manager.load_session_by_prefix(&prefix).expect("load");
        assert_eq!(loaded.messages.len(), 1);
    }

    #[test]
    fn test_delete_session() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");

        let messages = vec![make_test_message("user", "To be deleted")];
        let session = create_saved_session(&messages, "test-model", tmp.path(), 100, None);
        let session_id = session.metadata.id.clone();

        manager.save_session(&session).expect("save");
        assert!(manager.load_session(&session_id).is_ok());

        manager.delete_session(&session_id).expect("delete");
        assert!(manager.load_session(&session_id).is_err());
    }

    #[test]
    fn delete_session_removes_artifact_directory() {
        let tmp = tempdir().expect("tempdir");
        let sessions_dir = tmp.path().join("sessions");
        let manager = FileSessionStore::new(sessions_dir.clone()).expect("new");

        let session = create_saved_session(
            &[make_test_message("user", "artifact session")],
            "test-model",
            tmp.path(),
            100,
            None,
        );
        let session_id = session.metadata.id.clone();
        let artifact_dir = sessions_dir.join(&session_id).join("artifacts");
        fs::create_dir_all(&artifact_dir).expect("artifact dir");
        fs::write(artifact_dir.join("art_call.txt"), "raw output").expect("artifact file");

        manager.save_session(&session).expect("save");
        manager.delete_session(&session_id).expect("delete");

        assert!(!sessions_dir.join(format!("{session_id}.json")).exists());
        assert!(!sessions_dir.join(&session_id).exists());
    }

    #[test]
    fn delete_session_removes_inbox_journal() {
        let tmp = tempdir().expect("tempdir");
        let sessions_dir = tmp.path().join("sessions");
        let manager = FileSessionStore::new(sessions_dir.clone()).expect("new");

        let session = create_saved_session(
            &[make_test_message("user", "queued-then-deleted")],
            "test-model",
            tmp.path(),
            100,
            None,
        );
        let session_id = session.metadata.id.clone();
        // The journal is written straight to disk (TODO-43 precedent): the
        // store must clean its sibling whatever wrote it.
        let journal = sessions_dir.join(format!("{session_id}.inbox.jsonl"));
        fs::write(&journal, "{\"content\":\"queued\",\"enqueued_at\":0}\n").expect("journal");

        manager.save_session(&session).expect("save");
        manager.delete_session(&session_id).expect("delete");

        assert!(!journal.exists());
    }

    #[test]
    fn test_session_id_rejects_invalid_characters() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");

        let err = manager
            .load_session("../outside")
            .expect_err("invalid id should fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

        let err = manager
            .delete_session("sess bad")
            .expect_err("invalid id should fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn test_session_manager_rejects_relative_traversal_dir() {
        let err = FileSessionStore::new(PathBuf::from("../sessions"))
            .expect_err("relative traversal directory should fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn test_truncate_title() {
        assert_eq!(truncate_title("Short", 50), "Short");
        assert_eq!(
            truncate_title("This is a very long title that should be truncated", 20),
            "This is a very lo..."
        );
        assert_eq!(truncate_title("Line 1\nLine 2", 50), "Line 1");
    }

    #[test]
    fn extract_user_prompt_strips_turn_meta_prefix() {
        assert_eq!(
            extract_user_prompt("<turn_meta>{\"cache\":\"x\"}</turn_meta>\nReal prompt"),
            "Real prompt"
        );
        assert_eq!(extract_user_prompt("  Real prompt"), "Real prompt");
        assert_eq!(
            extract_user_prompt("<turn_meta>{\"unterminated\":true}\nReal prompt"),
            "{\"unterminated\":true}\nReal prompt"
        );
    }

    #[test]
    fn create_saved_session_uses_prompt_after_turn_meta_for_title() {
        let tmp = tempdir().expect("tempdir");
        let messages = vec![make_test_message(
            "user",
            "<turn_meta>{\"cache\":\"x\"}</turn_meta>\nFix the session picker history pane",
        )];
        let session = create_saved_session(&messages, "test-model", tmp.path(), 100, None);
        assert_eq!(
            session.metadata.title,
            "Fix the session picker history pane"
        );
    }

    #[test]
    fn test_format_age() {
        let now = Utc::now();
        assert_eq!(format_age(&now), "just now");

        let hour_ago = now - chrono::Duration::hours(2);
        assert_eq!(format_age(&hour_ago), "2h ago");

        let day_ago = now - chrono::Duration::days(3);
        assert_eq!(format_age(&day_ago), "3d ago");
    }

    #[test]
    fn test_update_session() {
        let tmp = tempdir().expect("tempdir");

        let messages = vec![make_test_message("user", "Hello")];
        let session = create_saved_session(&messages, "test-model", tmp.path(), 50, None);

        let new_messages = vec![
            make_test_message("user", "Hello"),
            make_test_message("assistant", "Hi!"),
        ];

        let updated = update_session(session, &new_messages, 100, None);
        assert_eq!(updated.messages.len(), 2);
        assert_eq!(updated.metadata.total_tokens, 100);
    }

    #[test]
    fn save_load_round_trip_preserves_all_messages_for_cache_fidelity() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        // Covers the old 500-message cap boundary and well beyond.
        for count in [0, 1, 500, 501, 600, 1000] {
            let original: Vec<_> = (0..count)
                .map(|i| {
                    make_test_message(
                        if i % 2 == 0 { "user" } else { "assistant" },
                        &format!("round-trip message {i}"),
                    )
                })
                .collect();

            let session = create_saved_session(&original, "test-model", tmp.path(), 0, None);
            manager.save_session(&session).expect("save");
            let loaded = manager.load_session(&session.metadata.id).expect("load");

            assert_eq!(
                loaded.messages.len(),
                count,
                "count preserved for count={count}"
            );
            assert_eq!(
                loaded.messages, original,
                "every message byte-identical after round-trip for count={count}"
            );
        }
    }

    #[test]
    fn workspace_scope_matches_subdirectories_in_same_git_checkout() {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let nested = repo.join("crates").join("cli");
        fs::create_dir_all(&nested).expect("mkdir nested");
        fs::write(repo.join(".git"), "gitdir: .git/worktrees/repo").expect("write git marker");

        assert!(workspace_scope_matches(&repo, &nested));
    }

    #[test]
    fn workspace_scope_rejects_sibling_git_checkouts() {
        let tmp = tempdir().expect("tempdir");
        let first = tmp.path().join("repo-a");
        let second = tmp.path().join("repo-b");
        fs::create_dir_all(&first).expect("mkdir first");
        fs::create_dir_all(&second).expect("mkdir second");
        fs::write(first.join(".git"), "gitdir: .git/worktrees/a").expect("write first marker");
        fs::write(second.join(".git"), "gitdir: .git/worktrees/b").expect("write second marker");

        assert!(!workspace_scope_matches(&first, &second));
    }

    #[test]
    fn truncate_title_tiny_max_len_does_not_underflow() {
        // `max_len < 3` used to compute `max_len - 3` on usize: panic in
        // debug, usize::MAX in release.
        let title = truncate_title("a meaningful session title", 2);
        assert_eq!(title, "...");
        assert_eq!(truncate_title("hello", 5), "hello");
        assert_eq!(truncate_title("hello world", 8), "hello...");
    }

    #[test]
    fn test_session_context_references_round_trip() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        let mut session = create_saved_session(
            &[make_test_message("user", "read @src/main.rs")],
            "deepseek-v4-pro",
            tmp.path(),
            0,
            None,
        );
        session.context_references.push(SessionContextReference {
            message_index: 0,
            reference: ContextReference {
                kind: ContextReferenceKind::File,
                source: ContextReferenceSource::AtMention,
                badge: "file".to_string(),
                label: "src/main.rs".to_string(),
                target: tmp.path().join("src/main.rs").display().to_string(),
                included: true,
                expanded: true,
                detail: Some("included".to_string()),
            },
        });

        let path = manager.save_session(&session).expect("save session");
        let loaded = manager
            .load_session(&session.metadata.id)
            .expect("load session");
        assert!(path.exists());
        assert_eq!(loaded.context_references, session.context_references);
    }

    #[test]
    fn test_checkpoint_rejects_newer_schema() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        let checkpoints = tmp.path().join("sessions").join("checkpoints");
        fs::create_dir_all(&checkpoints).expect("create checkpoints dir");
        let path = checkpoints.join("latest.json");
        fs::write(
            &path,
            r#"{
                "schema_version": 999,
                "metadata": {
                    "id": "sid",
                    "title": "bad",
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z",
                    "message_count": 0,
                    "total_tokens": 0,
                    "model": "m",
                    "workspace": "/tmp",
                    "mode": null
                },
                "messages": [],
                "system_prompt": null
            }"#,
        )
        .expect("write checkpoint");

        let err = manager.load_checkpoint().expect_err("should reject schema");
        assert!(err.to_string().contains("newer than supported"));
    }

    #[test]
    fn test_load_session_rejects_newer_schema() {
        let tmp = tempdir().expect("tempdir");
        let sessions_dir = tmp.path().join("sessions");
        let manager = FileSessionStore::new(sessions_dir.clone()).expect("new");

        let id = "future-session";
        let path = sessions_dir.join(format!("{id}.json"));
        fs::write(
            &path,
            r#"{
                "schema_version": 999,
                "metadata": {
                    "id": "future-session",
                    "title": "future",
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z",
                    "message_count": 0,
                    "total_tokens": 0,
                    "model": "m",
                    "workspace": "/tmp",
                    "mode": null
                },
                "messages": [],
                "system_prompt": null
            }"#,
        )
        .expect("write session");

        let err = manager.load_session(id).expect_err("should reject schema");
        assert!(
            err.to_string().contains("newer than supported"),
            "unexpected error: {err}"
        );
    }

    /// Regression for #337: metadata extraction skips the (potentially
    /// huge) `messages` array — it must succeed even when the messages
    /// array is megabytes long. The `"metadata"` string inside the message
    /// body sits after the metadata object, where the scan never reads it;
    /// a decoy ahead of the key is pinned by the test below.
    #[test]
    fn extract_top_level_metadata_skips_huge_messages_array() {
        // A large `messages` payload with the literal string `"metadata"`
        // in a user message. `SavedSession` writes `metadata` before
        // `messages` and the scan returns at the metadata object's closing
        // brace, so it never reads this far: what is pinned here is that
        // extraction needs only the prefix, not that the decoy is skipped.
        let big_text = format!(
            r#"this message references "metadata" inside it, repeated:{}"#,
            "x".repeat(20_000)
        );
        let json = format!(
            r#"{{
                "schema_version": 1,
                "metadata": {{
                    "id": "abc-123",
                    "title": "Real Session",
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-02T00:00:00Z",
                    "message_count": 12,
                    "total_tokens": 4096,
                    "model": "deepseek-v4-flash",
                    "workspace": "/tmp"
                }},
                "messages": [
                    {{ "role": "user", "content": [ {{ "Text": {{ "text": {big_text:?} }} }} ] }}
                ]
            }}"#
        );

        let extracted =
            extract_top_level_metadata(json.as_bytes()).expect("metadata extractable from prefix");
        assert_eq!(extracted.id, "abc-123");
        assert_eq!(extracted.title, "Real Session");
        assert_eq!(extracted.message_count, 12);
        assert_eq!(extracted.total_tokens, 4096);
    }

    /// A `"metadata"` string VALUE ahead of the real key — a note, a tag —
    /// is a candidate the scan must step over, not a reason to give up:
    /// the scanner used to return `None` on any candidate not followed by
    /// a colon, which made a valid metadata block later in the file
    /// unfindable.
    #[test]
    fn extract_top_level_metadata_skips_a_metadata_string_value_before_the_key() {
        let json = r#"{
            "schema_version": 1,
            "note": "metadata",
            "metadata": {
                "id": "abc-123",
                "title": "Real Session",
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-02T00:00:00Z",
                "message_count": 12,
                "total_tokens": 4096,
                "model": "deepseek-v4-flash",
                "workspace": "/tmp"
            },
            "messages": []
        }"#;

        let extracted = extract_top_level_metadata(json.as_bytes())
            .expect("a metadata string value before the key is stepped over");
        assert_eq!(extracted.id, "abc-123");
    }

    #[test]
    fn extract_top_level_metadata_handles_braces_inside_strings() {
        // A title containing `{` and `}` inside the metadata block must
        // not throw off the brace counter.
        let json = r#"{
            "metadata": {
                "id": "x",
                "title": "weird { title } with braces",
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z",
                "message_count": 0,
                "total_tokens": 0,
                "model": "m",
                "workspace": "/tmp"
            },
            "messages": []
        }"#;
        let extracted = extract_top_level_metadata(json.as_bytes())
            .expect("brace-in-string survives the scanner");
        assert_eq!(extracted.title, "weird { title } with braces");
    }

    #[test]
    fn saved_session_deserializes_without_artifacts_as_empty_registry() {
        let json = r#"{
            "schema_version": 1,
            "metadata": {
                "id": "legacy-session",
                "title": "legacy",
                "created_at": "2026-05-08T00:00:00Z",
                "updated_at": "2026-05-08T00:00:00Z",
                "message_count": 0,
                "total_tokens": 0,
                "model": "deepseek-v4-pro",
                "workspace": "/tmp"
            },
            "messages": [],
            "system_prompt": null
        }"#;

        let session: SavedSession = serde_json::from_str(json).expect("legacy session loads");
        assert!(session.artifacts.is_empty());
        assert!(session.metadata.parent_session_id.is_none());
        assert!(session.metadata.forked_from_message_count.is_none());
    }

    #[test]
    fn fork_lineage_metadata_round_trips_and_formats() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        let parent = create_saved_session(
            &[
                make_test_message("user", "try approach A"),
                make_test_message("assistant", "A looks viable"),
            ],
            "deepseek-v4-pro",
            Path::new("/tmp"),
            42,
            None,
        );
        let mut forked = create_saved_session(
            &parent.messages,
            &parent.metadata.model,
            &parent.metadata.workspace,
            parent.metadata.total_tokens,
            None,
        );
        forked.metadata.mark_forked_from(&parent.metadata);

        manager.save_session(&forked).expect("save fork");
        let loaded = manager
            .load_session(&forked.metadata.id)
            .expect("load fork");

        assert_eq!(
            loaded.metadata.parent_session_id.as_deref(),
            Some(parent.metadata.id.as_str())
        );
        assert_eq!(loaded.metadata.forked_from_message_count, Some(2));
        assert!(format_session_line(&loaded.metadata).contains("fork "));
    }

    #[test]
    fn save_and_load_session_preserves_artifact_metadata() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        let mut session = create_saved_session(
            &[make_test_message("user", "run tests")],
            "deepseek-v4-pro",
            Path::new("/tmp"),
            0,
            None,
        );
        session.artifacts.push(crate::artifacts::ArtifactRecord {
            id: "art_call_big".to_string(),
            kind: crate::artifacts::ArtifactKind::ToolOutput,
            session_id: session.metadata.id.clone(),
            tool_call_id: "call-big".to_string(),
            tool_name: "exec_shell".to_string(),
            created_at: Utc::now(),
            byte_size: 512_000,
            preview: "cargo test output".to_string(),
            storage_path: PathBuf::from("/tmp/tool_outputs/call-big.txt"),
        });

        manager.save_session(&session).expect("save");
        let loaded = manager.load_session(&session.metadata.id).expect("load");

        assert_eq!(loaded.artifacts, session.artifacts);
    }

    // ---- #406 prune_sessions_older_than ----
    //
    // The helper is a building block for the auto-archive design: it
    // removes session files older than a threshold while leaving fresh
    // ones (and the checkpoint directory) alone. Tests cover the empty
    // case, the all-fresh case, the all-stale case, and the mixed case.

    fn write_session_with_updated_at(
        manager: &FileSessionStore,
        id: &str,
        updated_at: DateTime<Utc>,
    ) {
        // Build a minimal SavedSession by hand so the test isn't tied
        // to whatever the helper functions emit; we just need a
        // metadata block whose `updated_at` matches the requested
        // value.
        write_session_record(manager, id, Path::new("/tmp"), updated_at);
    }

    #[test]
    fn prune_sessions_older_than_returns_zero_for_empty_dir() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        let pruned = manager
            .prune_sessions_older_than(std::time::Duration::from_secs(3600))
            .expect("prune");
        assert_eq!(pruned, 0);
    }

    #[test]
    fn prune_sessions_older_than_keeps_fresh_records() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        // All updated within the last hour.
        write_session_with_updated_at(
            &manager,
            "fresh-1",
            Utc::now() - chrono::Duration::minutes(30),
        );
        write_session_with_updated_at(
            &manager,
            "fresh-2",
            Utc::now() - chrono::Duration::minutes(5),
        );
        let pruned = manager
            .prune_sessions_older_than(std::time::Duration::from_secs(3600))
            .expect("prune");
        assert_eq!(pruned, 0);
        // Both files still on disk.
        assert_eq!(manager.list_sessions().expect("list").len(), 2);
    }

    #[test]
    fn prune_sessions_older_than_removes_stale_records() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        // Two stale records ≥7 days old.
        write_session_with_updated_at(&manager, "stale-1", Utc::now() - chrono::Duration::days(8));
        write_session_with_updated_at(&manager, "stale-2", Utc::now() - chrono::Duration::days(30));
        let pruned = manager
            .prune_sessions_older_than(std::time::Duration::from_secs(7 * 24 * 3600))
            .expect("prune");
        assert_eq!(pruned, 2);
        assert_eq!(manager.list_sessions().expect("list").len(), 0);
    }

    #[test]
    fn prune_sessions_older_than_only_removes_stale_records_in_mixed_dir() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        write_session_with_updated_at(&manager, "fresh", Utc::now() - chrono::Duration::hours(1));
        write_session_with_updated_at(&manager, "stale", Utc::now() - chrono::Duration::days(60));
        let pruned = manager
            .prune_sessions_older_than(std::time::Duration::from_secs(7 * 24 * 3600))
            .expect("prune");
        assert_eq!(pruned, 1);
        let remaining = manager.list_sessions().expect("list");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "fresh");
    }

    #[test]
    fn prune_sessions_older_than_skips_checkpoint_directory() {
        // The checkpoint subsystem owns `<sessions>/checkpoints/` — prune
        // must not walk into it. The checkpoint is a genuinely stale
        // record, as a crash-recovery checkpoint of an old session would
        // be: a prune that reached it would take it, and one that listed
        // it would count it. (An unparseable file proved nothing —
        // listing drops it before prune compares any age.)
        let tmp = tempdir().expect("tempdir");
        let sessions_dir = tmp.path().join("sessions");
        let manager = FileSessionStore::new(sessions_dir.clone()).expect("new");
        let checkpoint_file = sessions_dir.join("checkpoints").join("latest.json");
        let mut checkpoint = create_saved_session(
            &[make_test_message("user", "crash")],
            "m",
            tmp.path(),
            0,
            None,
        );
        checkpoint.metadata.updated_at = Utc::now() - chrono::Duration::days(60);
        manager
            .save_checkpoint(&checkpoint)
            .expect("save checkpoint");

        write_session_with_updated_at(&manager, "stale", Utc::now() - chrono::Duration::days(60));
        let pruned = manager
            .prune_sessions_older_than(std::time::Duration::from_secs(7 * 24 * 3600))
            .expect("prune");
        assert_eq!(pruned, 1, "the top-level stale session should be removed");
        assert!(
            checkpoint_file.exists(),
            "checkpoint file should be untouched"
        );
        let survivor = manager
            .load_checkpoint()
            .expect("readable")
            .expect("the checkpoint survives the prune");
        assert_eq!(survivor.metadata.id, checkpoint.metadata.id);
        assert_eq!(
            manager.list_sessions().expect("list").len(),
            0,
            "the checkpoint is not a session record"
        );
    }

    // === format governance (dev-plan TODO-29) =============================

    /// Raw minimal session JSON with the given `messages` array verbatim —
    /// for fixtures the typed API cannot express (unknown block types,
    /// absent version field).
    fn write_raw_session_record(dir: &Path, id: &str, messages_json: &str, extra_top_level: &str) {
        let raw = format!(
            r#"{{
                "metadata": {{
                    "id": "{id}", "title": "t", "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z", "message_count": 1,
                    "total_tokens": 0, "model": "m", "workspace": "/tmp"
                }},
                "messages": {messages_json}{extra_top_level}
            }}"#
        );
        fs::write(dir.join(format!("{id}.json")), raw).expect("write raw session");
    }

    fn dangling_tool_call_messages() -> Vec<Message> {
        vec![
            make_test_message("user", "run the thing"),
            Message {
                role: "assistant".to_string(),
                content: vec![ContentBlock::ToolUse {
                    id: "call_dangling".to_string(),
                    name: "exec_shell".to_string(),
                    input: serde_json::json!({"command": "sleep 9999"}),
                    caller: None,
                }],
            },
            make_test_message("user", "(interrupted)"),
        ]
    }

    /// Regression guard for the crash-repair vocabulary: a session persisted
    /// with an interrupted turn (assistant `tool_use` with no `tool_result`)
    /// must load WITH a `TOOL_OUTCOME_UNKNOWN` terminator closing the
    /// dangling call — otherwise the resumed transcript violates provider
    /// tool_call/tool_result pairing and the next request is rejected.
    #[test]
    fn load_session_repairs_interrupted_tool_calls() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");

        let session = create_saved_session(
            &dangling_tool_call_messages(),
            "test-model",
            tmp.path(),
            0,
            None,
        );
        let id = session.metadata.id.clone();
        manager.save_session(&session).expect("save");

        let loaded = manager.load_session(&id).expect("load");
        assert!(
            loaded
                .messages
                .iter()
                .any(|m| m.content.iter().any(|b| matches!(
                    b,
                    ContentBlock::ToolResult {
                        tool_use_id, content, is_error, ..
                    } if tool_use_id == "call_dangling"
                        && content.contains("TOOL_OUTCOME_UNKNOWN")
                        && *is_error == Some(true)
                ))),
            "dangling tool call must gain a TOOL_OUTCOME_UNKNOWN terminator: {:?}",
            loaded.messages
        );
        assert!(
            crate::transcript::tool_call_pairs_balanced(&loaded.messages),
            "repaired transcript must be pair-balanced"
        );

        // Idempotence: re-saving the repaired session and reloading must not
        // stack a second terminator for the same call.
        manager.save_session(&loaded).expect("resave");
        let reloaded = manager.load_session(&id).expect("reload");
        let terminators = reloaded
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter(|b| {
                matches!(
                    b,
                    ContentBlock::ToolResult { content, .. } if content.contains("TOOL_OUTCOME_UNKNOWN")
                )
            })
            .count();
        assert_eq!(terminators, 1, "repair must be idempotent");
    }

    /// The journal is the durable record and the snapshot its cache: a turn
    /// that reached the journal but not the snapshot (a crash between the
    /// two writes) is recovered on load.
    #[test]
    fn load_recovers_the_transcript_when_the_snapshot_trails_its_journal() {
        use crate::journal::{FileSessionJournal, JournalEntry, SessionJournal};
        let tmp = tempdir().expect("tempdir");
        let store = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        let journal = FileSessionJournal::new(store.sessions_dir());
        let first = vec![
            make_test_message("user", "one"),
            make_test_message("assistant", "two"),
        ];
        let session = create_saved_session(&first, "test-model", tmp.path(), 0, None);
        let id = session.metadata.id.clone();
        journal
            .append(&id, vec![JournalEntry::Append { messages: first }])
            .expect("journal");
        store.save_session(&session).expect("save");
        journal
            .append(
                &id,
                vec![JournalEntry::Append {
                    messages: vec![
                        make_test_message("user", "three"),
                        make_test_message("assistant", "four"),
                    ],
                }],
            )
            .expect("journal the next turn");

        let loaded = store.load_session(&id).expect("load");
        assert_eq!(loaded.messages.len(), 4, "{:?}", loaded.messages);
        assert_eq!(loaded.messages[3], make_test_message("assistant", "four"));
    }

    /// A checkpoint is written at turn start and re-read by the next launch.
    /// The turn that was in flight may have reached the journal before the
    /// process died: the checkpoint must carry the journal size it covers,
    /// and loading it must fold that turn back in — an unstamped copy was
    /// re-stamped at launch as covering the whole journal, and the turn was
    /// lost for good.
    #[test]
    fn load_checkpoint_recovers_a_turn_that_reached_the_journal() {
        use crate::journal::{FileSessionJournal, JournalEntry, SessionJournal};
        let tmp = tempdir().expect("tempdir");
        let store = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        let journal = FileSessionJournal::new(store.sessions_dir());
        let first = vec![
            make_test_message("user", "one"),
            make_test_message("assistant", "two"),
        ];
        let session = create_saved_session(&first, "test-model", tmp.path(), 0, None);
        let id = session.metadata.id.clone();
        journal
            .append(
                &id,
                vec![JournalEntry::Append {
                    messages: first.clone(),
                }],
            )
            .expect("journal");
        let journal_len = fs::metadata(
            crate::journal::journal_path(store.sessions_dir(), &id).expect("journal path"),
        )
        .expect("journal metadata")
        .len();

        store.save_checkpoint(&session).expect("save checkpoint");
        let written =
            fs::read_to_string(store.sessions_dir().join("checkpoints").join("latest.json"))
                .expect("read checkpoint");
        let written: serde_json::Value = serde_json::from_str(&written).expect("checkpoint json");
        assert_eq!(
            written["journal_bytes"], journal_len,
            "the checkpoint must record the journal size it covers"
        );

        journal
            .append(
                &id,
                vec![JournalEntry::Append {
                    messages: vec![
                        make_test_message("user", "three"),
                        make_test_message("assistant", "four"),
                    ],
                }],
            )
            .expect("journal the next turn");

        let loaded = store
            .load_checkpoint()
            .expect("load checkpoint")
            .expect("checkpoint present");
        assert_eq!(loaded.messages.len(), 4, "{:?}", loaded.messages);
        assert_eq!(loaded.messages[3], make_test_message("assistant", "four"));

        // What the launcher does next: persist it as a regular session. That
        // save must stamp the recovered transcript, so a later load of the
        // session keeps all four messages.
        store.save_session(&loaded).expect("persist");
        assert_eq!(
            store
                .load_session(&id)
                .expect("load session")
                .messages
                .len(),
            4
        );
    }

    /// A snapshot that recorded no journal size was written by a build
    /// without journals — it stays authoritative even when a journal exists,
    /// so a downgrade-then-upgrade never rolls the session back.
    #[test]
    fn a_snapshot_without_a_recorded_journal_size_stays_authoritative() {
        use crate::journal::{FileSessionJournal, JournalEntry, SessionJournal};
        let tmp = tempdir().expect("tempdir");
        let store = FileSessionStore::new(tmp.path().join("sessions")).expect("new");
        let snapshot_messages = vec![
            make_test_message("user", "one"),
            make_test_message("assistant", "older build added this"),
        ];
        let session = create_saved_session(&snapshot_messages, "test-model", tmp.path(), 0, None);
        let id = session.metadata.id.clone();
        FileSessionJournal::new(store.sessions_dir())
            .append(
                &id,
                vec![JournalEntry::Append {
                    messages: vec![make_test_message("user", "one")],
                }],
            )
            .expect("journal");
        let path = store.validated_session_path(&id).expect("path");
        fs::write(&path, serde_json::to_string(&session).expect("json")).expect("write");

        let loaded = store.load_session(&id).expect("load");
        assert_eq!(loaded.messages, snapshot_messages);
    }

    /// Strict providers reject a tool result that does not directly follow
    /// its call, so the repair inserts the terminator right after the call's
    /// assistant message — not at the tail behind later messages.
    #[test]
    fn repair_inserts_terminator_directly_after_its_call() {
        let mut session = create_saved_session(
            &dangling_tool_call_messages(),
            "test-model",
            std::path::Path::new("/tmp"),
            0,
            None,
        );
        let repaired = repair_interrupted_tool_calls(&mut session);
        assert_eq!(repaired, vec!["call_dangling".to_string()]);
        let call_at = session
            .messages
            .iter()
            .position(|m| {
                m.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolUse { id, .. } if id == "call_dangling"))
            })
            .expect("call present");
        assert!(
            matches!(
                session.messages[call_at + 1].content.as_slice(),
                [ContentBlock::ToolResult { tool_use_id, .. }] if tool_use_id == "call_dangling"
            ),
            "terminator must directly follow its call: {:?}",
            session.messages
        );
    }

    /// The same repair vocabulary applies to the crash-recovery checkpoint
    /// (the `--continue` path).
    #[test]
    fn load_checkpoint_repairs_interrupted_tool_calls() {
        let tmp = tempdir().expect("tempdir");
        let manager = FileSessionStore::new(tmp.path().join("sessions")).expect("new");

        let session = create_saved_session(
            &dangling_tool_call_messages(),
            "test-model",
            tmp.path(),
            0,
            None,
        );
        manager.save_checkpoint(&session).expect("save checkpoint");

        let loaded = manager
            .load_checkpoint()
            .expect("load checkpoint")
            .expect("checkpoint present");
        assert!(
            loaded.messages.iter().any(|m| {
                m.content.iter().any(|b| matches!(
                b,
                ContentBlock::ToolResult { tool_use_id, content, .. }
                    if tool_use_id == "call_dangling" && content.contains("TOOL_OUTCOME_UNKNOWN")
            ))
            }),
            "checkpoint repair must close the dangling call"
        );
    }

    /// Regression guard for unknown-event tolerance (envelope-level
    /// `ignorable`): a session file written by a NEWER CodeSmith carrying an
    /// unknown content-block type must not fail the whole load — the unknown
    /// block is dropped (diagnosably) and the known blocks survive. Known
    /// block types stay strictly validated: a malformed known block still
    /// fails loud.
    #[test]
    fn load_session_tolerates_unknown_content_block_types() {
        let tmp = tempdir().expect("tempdir");
        let dir = tmp.path().join("sessions");
        fs::create_dir_all(&dir).expect("mkdir");
        write_raw_session_record(
            &dir,
            "future-block",
            r#"[
                { "role": "user", "content": [
                    { "type": "text", "text": "hello" },
                    { "type": "future_block", "payload": { "x": 1 } }
                ]}
            ]"#,
            r#", "schema_version": 1"#,
        );

        let manager = FileSessionStore::new(dir).expect("new");
        let loaded = manager
            .load_session("future-block")
            .expect("an unknown block type from a newer format must not kill the load");
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(
            loaded.messages[0].content.len(),
            1,
            "unknown block dropped, known block kept"
        );
        assert!(matches!(
            &loaded.messages[0].content[0],
            ContentBlock::Text { text, .. } if text == "hello"
        ));
    }

    /// Version contract pins: the format version is a monotonic constant
    /// that lives in the persisted header; absent means the oldest shape
    /// (defaults to 1); newer-than-supported refuses loud (never silently
    /// misreads).
    #[test]
    fn saved_session_serializes_version_into_persistent_header() {
        let session = create_saved_session(
            &[make_test_message("user", "hi")],
            "m",
            Path::new("/tmp"),
            0,
            None,
        );
        let json = serde_json::to_string(&session).expect("serialize");
        assert!(
            json.contains(&format!(
                "\"schema_version\":{CURRENT_SESSION_SCHEMA_VERSION}"
            )),
            "version constant must be serialized into the persisted header: {json}"
        );
    }

    #[test]
    fn load_session_defaults_absent_schema_version_to_one() {
        let tmp = tempdir().expect("tempdir");
        let dir = tmp.path().join("sessions");
        fs::create_dir_all(&dir).expect("mkdir");
        write_raw_session_record(
            &dir,
            "no-version",
            r#"[{ "role": "user", "content": [{ "type": "text", "text": "hi" }] }]"#,
            "",
        );

        let manager = FileSessionStore::new(dir).expect("new");
        let loaded = manager.load_session("no-version").expect("load");
        assert_eq!(
            loaded.schema_version, 1,
            "absent version field = oldest shape (v1)"
        );
    }

    #[test]
    fn load_session_rejects_newer_schema_loudly() {
        let tmp = tempdir().expect("tempdir");
        let dir = tmp.path().join("sessions");
        fs::create_dir_all(&dir).expect("mkdir");
        write_raw_session_record(
            &dir,
            "newer-version",
            r#"[{ "role": "user", "content": [{ "type": "text", "text": "hi" }] }]"#,
            r#", "schema_version": 99"#,
        );

        let manager = FileSessionStore::new(dir).expect("new");
        let err = manager
            .load_session("newer-version")
            .expect_err("newer-than-supported schema must refuse");
        assert!(
            err.to_string().contains("newer"),
            "refusal must be diagnosable about the version gap: {err}"
        );
    }

    /// Sync pin: every `ContentBlock` variant's serialized `type` tag must be
    /// in `KNOWN_CONTENT_BLOCK_TYPES` — a new variant added to the enum
    /// without extending the set would make older builds drop the newer
    /// build's own blocks at load.
    #[test]
    fn known_block_types_cover_every_content_block_variant() {
        fn tag_of(block: &ContentBlock) -> String {
            serde_json::to_value(block)
                .expect("serialize block")
                .get("type")
                .and_then(|t| t.as_str())
                .expect("tagged enum carries a type tag")
                .to_string()
        }
        let now = chrono::Utc::now().to_rfc3339();
        let blocks = vec![
            ContentBlock::Text {
                text: "t".into(),
                cache_control: None,
            },
            ContentBlock::Image {
                source: codesmith_agent::models::ImageSource::Base64 {
                    media_type: "image/png".into(),
                    data: "x".into(),
                },
            },
            ContentBlock::Thinking {
                thinking: "th".into(),
            },
            ContentBlock::ToolUse {
                id: "c".into(),
                name: "n".into(),
                input: serde_json::json!({}),
                caller: None,
            },
            ContentBlock::ToolResult {
                tool_use_id: "c".into(),
                content: "r".into(),
                is_error: None,
                content_blocks: None,
            },
            ContentBlock::ServerToolUse {
                id: "s".into(),
                name: "n".into(),
                input: serde_json::json!({}),
            },
            ContentBlock::ToolSearchToolResult {
                tool_use_id: "c".into(),
                content: serde_json::json!({}),
            },
            ContentBlock::CodeExecutionToolResult {
                tool_use_id: "c".into(),
                content: serde_json::json!({}),
            },
        ];
        let _ = now;
        for block in &blocks {
            let tag = tag_of(block);
            assert!(
                KNOWN_CONTENT_BLOCK_TYPES.contains(&tag.as_str()),
                "ContentBlock tag '{tag}' missing from KNOWN_CONTENT_BLOCK_TYPES"
            );
        }
    }
}
