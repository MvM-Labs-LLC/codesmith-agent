//! Agent Client Protocol stdio adapter.
//!
//! Baseline: `initialize`, `session/new`, `session/prompt`,
//! `session/cancel`, `shutdown`. Round-8 TODO-51 adds the session surface
//! and puts prompts through the engine.
//!
//! **An ACP session is a saved session**: the same
//! `~/.codesmith/sessions/<id>.json` record the REPL writes, with a plain
//! UUID id. `session/list` enumerates the store (scoped to a `cwd`'s
//! checkout when given), `session/resume` — and `session/load`, the ACP v1
//! name — reloads one and replays its turns as `session/update` chunks, and
//! `session/close` releases the live one. A conversation started in the
//! editor continues with `/resume` in the terminal, and the other way round.
//!
//! **A prompt is an engine turn.** Each live session owns one engine —
//! [`headless_engine_config`], the same configuration `codesmith exec` runs
//! with — created lazily at its first prompt, plus one pump task that is the
//! engine's only event reader: text deltas relay as `agent_message_chunk`,
//! reasoning as `agent_thought_chunk`, tool calls as `tool_call` /
//! `tool_call_update`. A prompt completes through a per-session oneshot the
//! pump resolves on the `TurnComplete` of the turn that *is* the prompt's:
//! a turn that started while the slot was pending and was not
//! engine-synthesized (`TurnStarted { synthesized: false }`) — so an idle
//! wake or goal round the engine runs between prompts neither completes a
//! queued prompt early nor steals its turn. Two prompts are
//! never in flight on one session: the second is refused with
//! `invalid_params` (ACP clients await one response before the next).
//!
//! **Approvals ask the client.** When the engine gates a tool call, the pump
//! sends `session/request_permission` (allow once / allow for this session /
//! deny) and waits up to [`PERMISSION_TIMEOUT`] for the client's response,
//! which the read loop routes back by JSON-RPC id. Anything but an explicit
//! allow — a denial, an error, a cancellation, no answer — refuses the
//! call: the surface fails closed, as `codesmith exec` does without
//! `--auto`. "Allow for this session" remembers the approval grouping key
//! for the live session, like the REPL's session grants.
//!
//! Persistence follows "model-visible means logged": a completed turn is
//! written before `session/prompt` answers, from the engine's
//! `SessionUpdated` transcript. When the write fails, the reply is still
//! delivered and the prompt is answered with a JSON-RPC error naming the
//! cause — the editor keeps the text, and a missing record is reported
//! rather than silent. The store is opened when the server starts; an
//! unusable sessions directory fails the start.
//!
//! Stdout stays protocol-clean for editor clients.
//!
//! **The session surface is complete enough for a control plane.** A
//! session reports its model catalog and modes (`agent` / `plan`), accepts
//! `session/set_model` and `session/set_mode`, merges the client's
//! `mcpServers` over the user's MCP config into a per-session file, and
//! advertises `/compact` (the generic ACP clients run it as a prompt).
//! Path-access and sandbox-elevation gates are asked as permission
//! requests; `request_user_input` uses form elicitation when the client
//! advertises it. `session/load` replays text, reasoning, tool calls, and
//! tool results with `_meta.isReplay`.
//!
//! Known limitations (recorded beside the behaviour they bound):
//!
//! - ACP v2 (config options, session fork) is not negotiated: the server
//!   answers `protocolVersion` 1, and clients use the v1 fallback.
//! - `request_user_input` needs the client's form elicitation capability;
//!   without it the call is cancelled, as `exec` does.
//! - Session "always" approval grants live in memory with the live session
//!   and do not reach the REPL's grant store. A path-access "allow for this
//!   session" additionally persists through the workspace trust list.
//! - `session/list` has no paging; the store's own retention cap bounds it.
//! - One engine per live session; `MAX_ACP_SESSIONS` bounds the count.
//! - Client-supplied MCP servers are merged at session open; changing them
//!   requires a new `session/new` or `session/load`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context as _, Result};
use codesmith_agent_runtime::mcp::{McpConfig, McpServerConfig};
use codesmith_agent_runtime::mode::ApprovalMode;
use codesmith_agent_runtime::user_input::{UserInputAnswer, UserInputRequest, UserInputResponse};
use codesmith_session::store::{
    FileSessionStore, SessionMetadata, create_saved_session_with_id_and_mode, update_session,
    workspace_scope_matches,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;

use crate::app_state::AppMode;
use crate::config::Config;
use crate::core::engine::{
    CancelReason, EngineHandle, EngineHost, HeadlessEngineOptions, headless_engine_config,
    spawn_engine,
};
use crate::core::events::{Event, TurnOutcomeStatus};
use crate::media::EncodedAttachment;
use crate::models::{ContentBlock, Message, SystemPrompt};
use crate::prompts::PromptAppendSource;
use crate::settings::Settings;
use codesmith_agent_runtime::ops::Op;

const ACP_PROTOCOL_VERSION: u64 = 1;

/// Upper bound on tracked sessions; the oldest is evicted beyond it.
const MAX_ACP_SESSIONS: usize = 128;

/// Appended to the engine's base prompt for every ACP session, so the
/// request stays recognizable as an ACP turn (and the model knows its
/// audience).
const ACP_EDITOR_NOTE: &str = "You are answering inside an ACP-compatible \
editor client. Give concise, actionable responses.";

/// Stdout is shared between the read loop, per-session pumps, and prompt
/// tasks, which write `session/update` notifications and JSON-RPC responses.
type SharedWriter<W> = Arc<tokio::sync::Mutex<W>>;

pub async fn run_acp_server(config: Config, model: String) -> Result<()> {
    let store = FileSessionStore::default_location()
        .context("ACP sessions are saved sessions; the sessions directory must be usable")?;
    let settings = Settings::load_off_runtime().await.unwrap_or_default();
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    let mut reader = BufReader::new(stdin).lines();
    let writer: SharedWriter<tokio::io::BufWriter<tokio::io::Stdout>> =
        Arc::new(tokio::sync::Mutex::new(tokio::io::BufWriter::new(stdout)));
    let mut server = AcpServer::new(config, model, store, settings);

    while let Some(line) = reader.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }

        let message: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(err) => {
                let mut writer = writer.lock().await;
                write_jsonrpc_error(&mut *writer, None, -32700, format!("invalid json: {err}"))
                    .await?;
                continue;
            }
        };

        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            // JSON-RPC 2.0: a notification (no `id`) must never receive a
            // reply — only the `-32700` parse-error case above may answer
            // with a null id, because there the request id is undetectable.
            if let Some(id) = message.get("id").cloned() {
                let mut writer = writer.lock().await;
                write_jsonrpc_error(
                    &mut *writer,
                    Some(id),
                    -32600,
                    "jsonrpc version must be 2.0",
                )
                .await?;
            }
            continue;
        }

        let id = message.get("id").cloned();
        let method = match message.get("method").and_then(Value::as_str) {
            Some(method) => method,
            None => {
                // A client RESPONSE (id, no method, `result`/`error`) must
                // never be replied to — JSON-RPC 2.0 forbids answering a
                // response, and strict clients (Zed among them) drop the
                // connection on it. Swallow it whether or not its waiter is
                // still pending: a late answer to a timed-out permission
                // request, or a duplicated reply, is not a protocol error.
                if message.get("result").is_some() || message.get("error").is_some() {
                    route_client_response(&server.shared, &message);
                    continue;
                }
                if route_client_response(&server.shared, &message) {
                    continue;
                }
                if let Some(id) = id.clone() {
                    let mut writer = writer.lock().await;
                    write_jsonrpc_error(&mut *writer, Some(id), -32600, "missing method").await?;
                }
                continue;
            }
        };
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));

        match server
            .handle_request(method, params, id.clone(), writer.clone())
            .await
        {
            Ok(AcpDispatch::Response(result)) => {
                if let Some(id) = id {
                    let mut writer = writer.lock().await;
                    write_jsonrpc_result(&mut *writer, id, result).await?;
                }
            }
            // The spawned prompt task writes its own response/error lines.
            Ok(AcpDispatch::Spawned) => {}
            Ok(AcpDispatch::Shutdown) => {
                if let Some(id) = id {
                    let mut writer = writer.lock().await;
                    write_jsonrpc_result(&mut *writer, id, json!(null)).await?;
                }
                break;
            }
            Err(err) => {
                // Notifications (no `id`) get no reply, per JSON-RPC 2.0.
                if let Some(id) = id {
                    let mut writer = writer.lock().await;
                    write_jsonrpc_error(&mut *writer, Some(id), err.code, err.message).await?;
                }
            }
        }
    }

    Ok(())
}

/// What `session/prompt` is answered with once the turn completes.
struct PromptOutcome {
    status: TurnOutcomeStatus,
    error: Option<String>,
    /// Input + output tokens of the completed turn.
    tokens: u64,
}

struct AcpServer {
    config: Config,
    model: String,
    store: FileSessionStore,
    settings: Settings,
    shared: AcpShared,
}

struct AcpSession {
    /// Creation stamp; the oldest session is evicted once the map grows
    /// past `MAX_ACP_SESSIONS`.
    created_at: Instant,
    /// Monotonic identity of this map entry: bumped every time the id is
    /// re-inserted (a `session/new`/`session/resume` replacing an entry) so
    /// `ensure_engine` can detect that the session it built an engine for
    /// was replaced while the build was in flight.
    generation: u64,
    /// The editor's `cwd` from `session/new`, or the saved session's
    /// workspace on resume — what the record's `workspace` field says.
    workspace: PathBuf,
    /// The transcript as the engine last reported it (`SessionUpdated`), or
    /// the saved messages on resume until the engine takes over. What the
    /// next save writes.
    history: Arc<Vec<Message>>,
    /// Same provenance as [`AcpSession::history`].
    system_prompt: Option<SystemPrompt>,
    /// The model this conversation uses. Seeded from the server default for
    /// a new session, from the saved record on resume, and replaced by
    /// `session/set_model`; each prompt's `SendMessage` carries it, so a
    /// switch applies from the next turn on.
    model: String,
    /// Per-session MCP config the client supplied in `session/new` /
    /// `session/load` (merged over the user's `mcp.json`), or `None` when
    /// the session has no client servers and the engine reads the user
    /// config directly. Removed when the live session is released.
    mcp_config_path: Option<PathBuf>,
    /// The session's agent mode (`agent` or `plan`), selected through
    /// `session/set_mode`; each prompt's `SendMessage` carries it.
    mode: AppMode,
    /// Created at the session's first prompt; one engine per session.
    engine: Option<EngineHandle>,
    /// The engine's only event reader.
    pump_task: Option<tokio::task::AbortHandle>,
    /// The in-flight prompt's completion slot, if any.
    pending_prompt: Option<oneshot::Sender<PromptOutcome>>,
    /// The running turn is the pending prompt's own (started after the slot
    /// was reserved and not engine-synthesized) — its `TurnComplete`
    /// resolves the slot. Any other running turn leaves the slot waiting.
    prompt_turn_live: bool,
    /// The pending prompt is a `/compact`: manual compaction emits no
    /// `TurnStarted`, so its `CompactionCompleted` / `CompactionFailed`
    /// resolves the slot instead.
    compact_prompt_live: bool,
    /// A `session/cancel` that arrived while a prompt was pending but its
    /// turn had not started: the engine may not exist yet, and an engine
    /// that does resets its cancel token at turn start. `run_turn` honours
    /// it at the send point; a turn start clears it, so it can never
    /// cancel a later prompt.
    cancel_requested: bool,
    /// Monotonic per-session prompt generation: lets an abandoned turn
    /// clear ITS reservation without clobbering a newer prompt's slot
    /// after a close/resume re-created the same session id.
    prompt_generation: u64,
    /// Approval grouping keys the client allowed "for this session".
    approved_keys: HashSet<String>,
    /// The session's row in `codesmith dashboard`, with what its pump needs
    /// between events. `None` until the first prompt builds the engine.
    live: Option<AcpLive>,
}

/// An ACP session's `codesmith dashboard` row: the heartbeat handle plus the
/// facts no pump event carries.
struct AcpLive {
    session: crate::dashboard::registry::LiveSession,
    /// Wall-clock start of the turn in flight; `None` while idle.
    turn_started_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The context window of the session's current model, resolved where the
    /// config is in reach (`ensure_engine`, `session/set_model`).
    context_window: Option<u32>,
}

/// Lock the session map, tolerating a poisoned lock: the map is only ever
/// held for brief critical sections, so a panic elsewhere must not take
/// every session down with it.
fn lock_sessions(
    sessions: &Mutex<HashMap<String, AcpSession>>,
) -> std::sync::MutexGuard<'_, HashMap<String, AcpSession>> {
    sessions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Same poisoned-lock recovery for the permission-waiter map.
fn lock_waiters(
    waiters: &Mutex<HashMap<String, oneshot::Sender<Value>>>,
) -> std::sync::MutexGuard<'_, HashMap<String, oneshot::Sender<Value>>> {
    waiters
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// State shared by the read loop, the per-session pumps, and prompt tasks.
#[derive(Clone, Default)]
struct AcpShared {
    sessions: Arc<Mutex<HashMap<String, AcpSession>>>,
    /// Server-initiated requests (`session/request_permission`,
    /// `elicitation/create`) awaiting the client's response, keyed by the
    /// JSON-RPC id the client echoes.
    request_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    /// The client advertised ACP form elicitation. Without it
    /// `request_user_input` is cancelled rather than asked into the void.
    elicitation_form: Arc<AtomicBool>,
}

/// How long the client has to answer `session/request_permission` before
/// the call is refused — the runtime-thread API's approval timeout.
const PERMISSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// The client's answer to one permission request.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Permission {
    Allow,
    /// Allow now and remember the approval's grouping key for the session.
    AllowAlways,
    Deny,
}

/// Deliver a client RESPONSE (an id, no method) to its waiter, if any.
/// Returns whether the message was one of ours.
fn route_client_response(shared: &AcpShared, message: &Value) -> bool {
    let Some(id) = message.get("id") else {
        return false;
    };
    let key = match id {
        Value::String(key) => key.clone(),
        other => other.to_string(),
    };
    let waiter = lock_waiters(&shared.request_waiters).remove(&key);
    match waiter {
        Some(waiter) => waiter.send(message.clone()).is_ok(),
        None => false,
    }
}

/// The options a `session/request_permission` offers, in order.
fn permission_options() -> Value {
    json!([
        { "optionId": "allow_once", "name": "Allow", "kind": "allow_once" },
        { "optionId": "allow_always", "name": "Allow for this session", "kind": "allow_always" },
        { "optionId": "reject_once", "name": "Deny", "kind": "reject_once" },
    ])
}

/// Sandbox elevation is one retry with an elevated policy; there is nothing
/// to remember for later calls.
fn permission_options_once() -> Value {
    json!([
        { "optionId": "allow_once", "name": "Retry with elevated sandbox", "kind": "allow_once" },
        { "optionId": "reject_once", "name": "Keep it denied", "kind": "reject_once" },
    ])
}

/// Map the client's response to a decision. Fail closed: anything but an
/// explicit allow is a denial (an error object, a cancellation, a timeout,
/// or an unknown optionId).
fn permission_from_response(response: &Value) -> Permission {
    if response.get("error").is_some() {
        return Permission::Deny;
    }
    let outcome = response.pointer("/result/outcome");
    let selected = outcome
        .and_then(|o| o.get("outcome"))
        .and_then(Value::as_str)
        == Some("selected");
    if !selected {
        return Permission::Deny;
    }
    match outcome
        .and_then(|o| o.get("optionId"))
        .and_then(Value::as_str)
    {
        Some("allow_always") => Permission::AllowAlways,
        Some("allow_once") | Some("allow") => Permission::Allow,
        _ => Permission::Deny,
    }
}

/// Ask the client, with a caller-chosen deadline (the production timeout is
/// [`PERMISSION_TIMEOUT`]; tests shrink it).
async fn ask_permission_within<W>(
    shared: &AcpShared,
    writer: &SharedWriter<W>,
    session_id: &str,
    tool_call: Value,
    options: Value,
    timeout: std::time::Duration,
) -> Permission
where
    W: AsyncWrite + Unpin,
{
    let request_id = uuid::Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    lock_waiters(&shared.request_waiters).insert(request_id.clone(), tx);
    let sent = {
        let mut writer = writer.lock().await;
        write_json_line(
            &mut *writer,
            json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "method": "session/request_permission",
                "params": {
                    "sessionId": session_id,
                    "toolCall": tool_call,
                    "options": options,
                }
            }),
        )
        .await
    };
    if sent.is_err() {
        lock_waiters(&shared.request_waiters).remove(&request_id);
        return Permission::Deny;
    }
    let answer = tokio::time::timeout(timeout, rx).await;
    lock_waiters(&shared.request_waiters).remove(&request_id);
    match answer {
        Ok(Ok(response)) => permission_from_response(&response),
        // A dropped waiter or the deadline: refused, never waved through.
        _ => Permission::Deny,
    }
}

async fn ask_permission<W>(
    shared: &AcpShared,
    writer: &SharedWriter<W>,
    session_id: &str,
    tool_call: Value,
) -> Permission
where
    W: AsyncWrite + Unpin,
{
    ask_permission_within(
        shared,
        writer,
        session_id,
        tool_call,
        permission_options(),
        PERMISSION_TIMEOUT,
    )
    .await
}

/// Ask the client's form elicitation for a `request_user_input` call.
/// `None` means the client declined, cancelled, timed out, or answered
/// something that does not match the offered options — every one is a
/// cancellation, never a guessed answer.
async fn ask_user_input<W>(
    shared: &AcpShared,
    writer: &SharedWriter<W>,
    session_id: &str,
    tool_call_id: &str,
    request: &UserInputRequest,
) -> Option<UserInputResponse>
where
    W: AsyncWrite + Unpin,
{
    let waiter_id = uuid::Uuid::new_v4().to_string();
    let rpc_id = waiter_id.clone();
    let (tx, rx) = oneshot::channel();
    lock_waiters(&shared.request_waiters).insert(waiter_id.clone(), tx);
    let sent = {
        let mut writer = writer.lock().await;
        write_json_line(
            &mut *writer,
            json!({
                "jsonrpc": "2.0",
                "id": rpc_id,
                "method": "elicitation/create",
                "params": {
                    "sessionId": session_id,
                    "toolCallId": tool_call_id,
                    "message": "The assistant needs your input",
                    "mode": "form",
                    "requestedSchema": elicitation_schema(request),
                }
            }),
        )
        .await
    };
    if sent.is_err() {
        lock_waiters(&shared.request_waiters).remove(&waiter_id);
        return None;
    }
    let answer = tokio::time::timeout(PERMISSION_TIMEOUT, rx).await;
    lock_waiters(&shared.request_waiters).remove(&waiter_id);
    match answer {
        Ok(Ok(response)) => elicitation_response(&response, request),
        _ => None,
    }
}

/// One `string` enum property per question; CodeSmith's options are labels
/// only, and every question is required (the REPL's prompt requires one
/// choice per question too).
fn elicitation_schema(request: &UserInputRequest) -> Value {
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    for question in &request.questions {
        let labels: Vec<&str> = question
            .options
            .iter()
            .map(|option| option.label.as_str())
            .collect();
        properties.insert(
            question.id.clone(),
            json!({
                "type": "string",
                "title": &question.header,
                "description": &question.question,
                "enum": labels,
            }),
        );
        required.push(question.id.clone());
    }
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
    })
}

/// Map an `elicitation/create` response onto `request_user_input`'s answer
/// shape. Only an explicit `accept` with one offered option per question
/// counts; the label is also the value (as in the REPL).
fn elicitation_response(response: &Value, request: &UserInputRequest) -> Option<UserInputResponse> {
    if response.get("error").is_some() {
        return None;
    }
    let result = response.get("result")?;
    if result.get("action").and_then(Value::as_str)? != "accept" {
        return None;
    }
    let content = result.get("content")?.as_object()?;
    let mut answers = Vec::new();
    for question in &request.questions {
        let selected = content.get(&question.id)?.as_str()?;
        let option = question
            .options
            .iter()
            .find(|option| option.label == selected)?;
        answers.push(UserInputAnswer {
            id: question.id.clone(),
            label: option.label.clone(),
            value: option.label.clone(),
        });
    }
    Some(UserInputResponse { answers })
}

#[derive(Debug)]
enum AcpDispatch {
    Response(Value),
    /// A prompt task was spawned; it will answer the request itself.
    Spawned,
    Shutdown,
}

#[derive(Debug)]
struct AcpError {
    code: i32,
    message: String,
}

impl AcpServer {
    fn new(config: Config, model: String, store: FileSessionStore, settings: Settings) -> Self {
        Self {
            config,
            model,
            store,
            settings,
            shared: AcpShared::default(),
        }
    }

    async fn handle_request<W>(
        &mut self,
        method: &str,
        params: Value,
        id: Option<Value>,
        writer: SharedWriter<W>,
    ) -> std::result::Result<AcpDispatch, AcpError>
    where
        W: AsyncWrite + Unpin + Send + 'static,
    {
        match method {
            "initialize" => {
                // Form elicitation is the only channel for
                // `request_user_input`; without the client capability the
                // tool result stays the same cancellation exec reports.
                let form = params
                    .pointer("/clientCapabilities/elicitation/form")
                    .is_some_and(|value| !value.is_null());
                self.shared.elicitation_form.store(form, Ordering::SeqCst);
                Ok(AcpDispatch::Response(initialize_result(
                    params.get("protocolVersion").and_then(Value::as_u64),
                    self.config.vision_supported_for_model(&self.model),
                )))
            }
            "session/new" => Ok(AcpDispatch::Response(
                self.new_session(params, writer.clone()).await?,
            )),
            "session/list" => Ok(AcpDispatch::Response(self.list_sessions(params).await?)),
            "session/load" | "session/resume" => {
                let result = self.resume_session(params, writer).await?;
                Ok(AcpDispatch::Response(result))
            }
            "session/set_model" => Ok(AcpDispatch::Response(self.set_session_model(params).await?)),
            "session/set_mode" => Ok(AcpDispatch::Response(
                self.set_session_mode(params, writer).await?,
            )),
            "session/delete" => Ok(AcpDispatch::Response(self.delete_session(params).await?)),
            "session/fork" => Ok(AcpDispatch::Response(self.fork_session(params).await?)),
            "session/prompt" => {
                self.spawn_prompt(id, params, writer)?;
                Ok(AcpDispatch::Spawned)
            }
            "session/cancel" => {
                if let Some(session_id) = params.get("sessionId").and_then(Value::as_str) {
                    self.cancel_session(session_id);
                }
                Ok(AcpDispatch::Response(json!(null)))
            }
            "session/close" => {
                let session_id = required_session_id(&params)?.to_string();
                self.close_session(&session_id);
                Ok(AcpDispatch::Response(json!(null)))
            }
            "shutdown" => Ok(AcpDispatch::Shutdown),
            _ => Err(AcpError::method_not_found(method)),
        }
    }

    async fn new_session<W>(
        &mut self,
        params: Value,
        writer: SharedWriter<W>,
    ) -> std::result::Result<Value, AcpError>
    where
        W: AsyncWrite + Unpin + Send + 'static,
    {
        // ACP's `session/new` carries the editor's `cwd`; a lenient client
        // that omits it still gets the process cwd rather than an error.
        let workspace = params
            .get("cwd")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .ok_or_else(|| AcpError::invalid_params("cwd is required"))?;
        // Plain UUID, like a REPL session: the record is shared, and the
        // REPL's 8-char prefix display must not read "codesmit" for every
        // ACP session.
        let session_id = uuid::Uuid::new_v4().to_string();
        let mcp_servers = mcp_servers_param(&params);
        let mcp_config_path = write_session_mcp_config(&self.config, &mcp_servers).await?;
        let model = self.model.clone();
        {
            let mut sessions = lock_sessions(&self.shared.sessions);
            evict_oldest_if_full(&mut sessions);
            sessions.insert(
                session_id.clone(),
                AcpSession {
                    created_at: Instant::now(),
                    generation: 0,
                    workspace,
                    history: Arc::new(Vec::new()),
                    system_prompt: None,
                    model: model.clone(),
                    mcp_config_path,
                    mode: AppMode::Agent,
                    engine: None,
                    pump_task: None,
                    pending_prompt: None,
                    prompt_turn_live: false,
                    compact_prompt_live: false,
                    cancel_requested: false,
                    prompt_generation: 0,
                    approved_keys: HashSet::new(),
                    live: None,
                },
            );
        }
        {
            let mut writer = writer.lock().await;
            write_session_update(&mut *writer, &session_id, available_commands())
                .await
                .map_err(AcpError::internal)?;
        }
        Ok(json!({
            "sessionId": session_id,
            "models": model_state(&model),
            "modes": mode_state(AppMode::Agent),
        }))
    }

    /// `session/list [cwd]` — the saved sessions, newest first, scoped to
    /// `cwd`'s checkout when given (the REPL's workspace rule).
    async fn list_sessions(&self, params: Value) -> std::result::Result<Value, AcpError> {
        let cwd = params.get("cwd").and_then(Value::as_str).map(PathBuf::from);
        // The workspace scope canonicalizes and walks up for `.git` once
        // per session: it runs with the store read, on the blocking pool.
        let sessions = with_store(&self.store, move |store| {
            let sessions = store.list_sessions()?;
            Ok(match cwd.as_deref() {
                Some(cwd) => sessions
                    .into_iter()
                    .filter(|meta| workspace_scope_matches(&meta.workspace, cwd))
                    .collect(),
                None => sessions,
            })
        })
        .await
        .map_err(AcpError::internal)?;
        let sessions: Vec<Value> = sessions.into_iter().map(session_summary).collect();
        Ok(json!({ "sessions": sessions }))
    }

    /// `session/resume` / `session/load` — reload a saved session, replay
    /// its text turns as update chunks, and make it the live session under
    /// its own id (replacing one already open here). The engine is created
    /// lazily at the next prompt, with this history synced in.
    async fn resume_session<W>(
        &mut self,
        params: Value,
        writer: SharedWriter<W>,
    ) -> std::result::Result<Value, AcpError>
    where
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let session_id = required_session_id(&params)?.to_string();
        let mcp_servers = mcp_servers_param(&params);
        let lookup = session_id.clone();
        let saved = match with_store(&self.store, move |store| store.load_session(&lookup)).await {
            Ok(saved) => saved,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput
                ) =>
            {
                return Err(AcpError::invalid_params(format!(
                    "unknown sessionId {session_id:?} ({err})"
                )));
            }
            Err(err) => return Err(AcpError::internal(err)),
        };
        {
            let mut writer = writer.lock().await;
            // A tool result arrives in the following user message; the call
            // is replayed in_progress there and completed by its result.
            let with_results: HashSet<&str> = saved
                .messages
                .iter()
                .flat_map(|message| &message.content)
                .filter_map(|block| match block {
                    ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
                    _ => None,
                })
                .collect();
            for message in &saved.messages {
                let role = message.role.as_str();
                for block in &message.content {
                    let update = match block {
                        ContentBlock::Text { text, .. } if role == "user" => {
                            chunk_update("user_message_chunk", text.clone())
                        }
                        ContentBlock::Text { text, .. } if role == "assistant" => {
                            chunk_update("agent_message_chunk", text.clone())
                        }
                        ContentBlock::Thinking { thinking } if role == "assistant" => {
                            chunk_update("agent_thought_chunk", thinking.clone())
                        }
                        ContentBlock::ToolUse {
                            id, name, input, ..
                        } if role == "assistant" => json!({
                            "sessionUpdate": "tool_call",
                            "toolCallId": id,
                            "title": tool_title(name, input),
                            "kind": tool_kind(name),
                            "status": if with_results.contains(id.as_str()) {
                                "in_progress"
                            } else {
                                "failed"
                            },
                            "rawInput": input,
                        }),
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                            ..
                        } if role == "user" => tool_call_update(
                            tool_use_id,
                            if is_error == &Some(true) {
                                "failed"
                            } else {
                                "completed"
                            },
                            content,
                        ),
                        _ => continue,
                    };
                    write_replay_update(&mut *writer, &session_id, update)
                        .await
                        .map_err(AcpError::internal)?;
                }
            }
            write_session_update(&mut *writer, &session_id, available_commands())
                .await
                .map_err(AcpError::internal)?;
        }
        // Capture the entry's generation BEFORE closing: the fresh entry
        // must carry generation+1 so an engine built against the removed
        // entry (in-flight `ensure_engine`) is never installed into it.
        let next_generation = lock_sessions(&self.shared.sessions)
            .get(&session_id)
            .map_or(0, |session| session.generation + 1);
        // A saved record names the model it ran with; continuing an imported
        // conversation on the server default silently switched models. An
        // older record without one falls back to the server default.
        let model = if saved.metadata.model.trim().is_empty() {
            self.model.clone()
        } else {
            saved.metadata.model
        };
        let mcp_config_path = write_session_mcp_config(&self.config, &mcp_servers).await?;
        self.close_session(&session_id);
        let mut sessions = lock_sessions(&self.shared.sessions);
        evict_oldest_if_full(&mut sessions);
        sessions.insert(
            session_id,
            AcpSession {
                created_at: Instant::now(),
                generation: next_generation,
                workspace: saved.metadata.workspace,
                history: Arc::new(saved.messages),
                system_prompt: saved.system_prompt.map(SystemPrompt::Text),
                model: model.clone(),
                mcp_config_path,
                mode: AppMode::Agent,
                engine: None,
                pump_task: None,
                pending_prompt: None,
                prompt_turn_live: false,
                compact_prompt_live: false,
                cancel_requested: false,
                prompt_generation: 0,
                approved_keys: HashSet::new(),
                live: None,
            },
        );
        Ok(json!({
            "models": model_state(&model),
            "modes": mode_state(AppMode::Agent),
        }))
    }

    /// `session/set_model` — switch this conversation's model. Applies from
    /// the next turn (each prompt carries the selection); a live engine also
    /// gets `Op::SetModel` so its compaction window follows immediately.
    async fn set_session_model(&mut self, params: Value) -> std::result::Result<Value, AcpError> {
        let session_id = required_session_id(&params)?.to_string();
        let model = params
            .get("modelId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .ok_or_else(|| AcpError::invalid_params("modelId is required"))?
            .to_string();
        let engine = {
            let mut sessions = lock_sessions(&self.shared.sessions);
            let Some(session) = sessions.get_mut(&session_id) else {
                return Err(AcpError::invalid_params("unknown sessionId"));
            };
            session.model.clone_from(&model);
            // The window follows the model: the dashboard's context
            // percentage is taken against it.
            if let Some(live) = session.live.as_mut() {
                live.context_window = self.config.effective_context_window(&model);
            }
            session.engine.clone()
        };
        if let Some(engine) = engine {
            publish_acp_live(&engine, &self.shared, &session_id).await;
            engine
                .send(Op::SetModel {
                    model: model.clone(),
                })
                .await
                .map_err(AcpError::internal)?;
        }
        // Keep an existing record in step with the switch; the next turn's
        // `persist_turn` deliberately preserves a resumed record's model, so
        // this is the only write that records an explicit selection.
        let store = self.store.clone();
        let lookup = session_id.clone();
        let selected = model.clone();
        with_store(&store, move |store| match store.load_session(&lookup) {
            Ok(mut saved) => {
                saved.metadata.model = selected;
                store.save_session(&saved).map(|_| ())
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        })
        .await
        .map_err(AcpError::internal)?;
        Ok(json!({}))
    }

    /// `session/set_mode` — switch between `agent` and `plan`. The mode
    /// rides the next prompt's `SendMessage`; `current_mode_update` keeps
    /// the client's picker in step. No auto-approving mode is offered: a
    /// client that supervises approvals must stay able to see them.
    async fn set_session_mode<W>(
        &mut self,
        params: Value,
        writer: SharedWriter<W>,
    ) -> std::result::Result<Value, AcpError>
    where
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let session_id = required_session_id(&params)?.to_string();
        let mode_id = params
            .get("modeId")
            .and_then(Value::as_str)
            .ok_or_else(|| AcpError::invalid_params("modeId is required"))?;
        let mode = mode_from_id(mode_id).ok_or_else(|| {
            AcpError::invalid_params(format!(
                "unknown modeId {mode_id:?} (expected \"agent\" or \"plan\")"
            ))
        })?;
        {
            let mut sessions = lock_sessions(&self.shared.sessions);
            let Some(session) = sessions.get_mut(&session_id) else {
                return Err(AcpError::invalid_params("unknown sessionId"));
            };
            session.mode = mode;
        }
        {
            let mut writer = writer.lock().await;
            write_session_update(
                &mut *writer,
                &session_id,
                json!({
                    "sessionUpdate": "current_mode_update",
                    "currentModeId": mode_id_for(mode),
                }),
            )
            .await
            .map_err(AcpError::internal)?;
        }
        Ok(json!({}))
    }

    /// `session/delete` — release the live session (if any) and remove its
    /// saved record. Idempotent: a probe's cleanup deletes a session that
    /// never wrote one.
    async fn delete_session(&mut self, params: Value) -> std::result::Result<Value, AcpError> {
        let session_id = required_session_id(&params)?.to_string();
        self.close_session(&session_id);
        let store = self.store.clone();
        let id = session_id.clone();
        with_store(&store, move |store| match store.delete_session(&id) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        })
        .await
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::InvalidInput {
                AcpError::invalid_params(format!("invalid sessionId {session_id:?}: {err}"))
            } else {
                AcpError::internal(err)
            }
        })?;
        Ok(json!({}))
    }

    /// `session/fork` — open a new live session on the source's transcript.
    /// Nothing is written until the fork completes a turn, so a fork that is
    /// never prompted leaves the source untouched.
    async fn fork_session(&mut self, params: Value) -> std::result::Result<Value, AcpError> {
        let source_id = required_session_id(&params)?.to_string();
        let mcp_servers = mcp_servers_param(&params);
        let live = {
            let sessions = lock_sessions(&self.shared.sessions);
            sessions.get(&source_id).map(|session| {
                (
                    session.workspace.clone(),
                    session.history.clone(),
                    session.system_prompt.clone(),
                    session.model.clone(),
                    session.mode,
                )
            })
        };
        let (workspace, history, system_prompt, model, mode) = match live {
            Some(live) => live,
            None => {
                let store = self.store.clone();
                let lookup = source_id.clone();
                let saved = with_store(&store, move |store| store.load_session(&lookup))
                    .await
                    .map_err(|err| {
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput
                        ) {
                            AcpError::invalid_params(format!(
                                "unknown sessionId {source_id:?} ({err})"
                            ))
                        } else {
                            AcpError::internal(err)
                        }
                    })?;
                let model = if saved.metadata.model.trim().is_empty() {
                    self.model.clone()
                } else {
                    saved.metadata.model
                };
                (
                    saved.metadata.workspace,
                    Arc::new(saved.messages),
                    saved.system_prompt.map(SystemPrompt::Text),
                    model,
                    AppMode::Agent,
                )
            }
        };
        let new_id = uuid::Uuid::new_v4().to_string();
        let mcp_config_path = write_session_mcp_config(&self.config, &mcp_servers).await?;
        {
            let mut sessions = lock_sessions(&self.shared.sessions);
            evict_oldest_if_full(&mut sessions);
            sessions.insert(
                new_id.clone(),
                AcpSession {
                    created_at: Instant::now(),
                    generation: 0,
                    workspace,
                    history,
                    system_prompt,
                    model: model.clone(),
                    mcp_config_path,
                    mode,
                    engine: None,
                    pump_task: None,
                    pending_prompt: None,
                    prompt_turn_live: false,
                    compact_prompt_live: false,
                    cancel_requested: false,
                    prompt_generation: 0,
                    approved_keys: HashSet::new(),
                    live: None,
                },
            );
        }
        Ok(json!({
            "sessionId": new_id,
            "models": model_state(&model),
            "modes": mode_state(mode),
        }))
    }

    /// Validate the prompt request and reserve the session's one prompt
    /// slot, then run the turn on its own task so the read loop stays free
    /// to accept `session/cancel` (and other requests) while it runs. The
    /// task owns the response for `id`.
    fn spawn_prompt<W>(
        &mut self,
        id: Option<Value>,
        params: Value,
        writer: SharedWriter<W>,
    ) -> std::result::Result<(), AcpError>
    where
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let session_id = required_session_id(&params)?.to_string();
        let prompt = extract_prompt_text(params.get("prompt")).unwrap_or_default();
        let images = extract_prompt_images(params.get("prompt"))?;
        if prompt.trim().is_empty() && images.is_empty() {
            return Err(AcpError::invalid_params(
                "prompt must include text or an image",
            ));
        }
        let (completion_tx, completion_rx) = oneshot::channel::<PromptOutcome>();
        let model;
        let mode;
        {
            let mut sessions = lock_sessions(&self.shared.sessions);
            let Some(session) = sessions.get_mut(&session_id) else {
                return Err(AcpError::invalid_params("unknown sessionId"));
            };
            if session.pending_prompt.is_some() {
                return Err(AcpError::invalid_params(
                    "a prompt is already in flight for this session — session/cancel it first",
                ));
            }
            model = session.model.clone();
            mode = session.mode;
            session.prompt_generation = session.prompt_generation.wrapping_add(1);
            session.pending_prompt = Some(completion_tx);
        }

        let mut request = TurnRequest {
            config: self.config.clone(),
            settings: self.settings.clone(),
            model,
            store: self.store.clone(),
            session_id,
            prompt,
            images,
            mode,
            generation: 0,
        };
        {
            let sessions = lock_sessions(&self.shared.sessions);
            if let Some(session) = sessions.get(&request.session_id) {
                request.generation = session.prompt_generation;
            }
        }
        let shared = self.shared.clone();
        tokio::spawn(async move {
            let outcome = run_turn(request, completion_rx, &shared, writer.clone()).await;
            let mut writer = writer.lock().await;
            let _ = match outcome {
                Ok(outcome) => answer_completed_prompt(&mut *writer, id, &outcome).await,
                Err(err) => write_jsonrpc_error(&mut *writer, id, -32603, err.to_string()).await,
            };
        });
        Ok(())
    }

    /// End the in-flight turn of `session_id`, if any: the engine cancels,
    /// the pump resolves the pending prompt as interrupted, and the
    /// cancelled prompt's own task answers its request with `cancelled`.
    fn cancel_session(&mut self, session_id: &str) {
        let mut sessions = lock_sessions(&self.shared.sessions);
        let Some(session) = sessions.get_mut(session_id) else {
            return;
        };
        if let Some(engine) = session.engine.as_ref() {
            engine.cancel();
        }
        // The prompt's turn has not started: there may be no engine yet,
        // and an engine that exists resets its cancel token at turn start.
        // Latch the cancel; `run_turn` honours it at the send point.
        if session.pending_prompt.is_some() && !session.prompt_turn_live {
            session.cancel_requested = true;
        }
    }

    /// Drop the session from memory — engine shut down, pump aborted,
    /// in-flight prompt (if any) answered `cancelled` by its own task when
    /// its completion slot drops. The saved record stays: close is not
    /// delete.
    fn close_session(&mut self, session_id: &str) {
        let mut sessions = lock_sessions(&self.shared.sessions);
        if let Some(session) = sessions.remove(session_id) {
            release(session);
        }
    }
}

/// What one prompt carries into its turn.
struct TurnRequest {
    config: Config,
    settings: Settings,
    model: String,
    store: FileSessionStore,
    session_id: String,
    prompt: String,
    /// Inline image blocks from the prompt; admitted through the media
    /// intake before the turn starts.
    images: Vec<EncodedAttachment>,
    /// The session's mode at prompt time (`agent` / `plan`).
    mode: AppMode,
    /// Generation of this turn's slot reservation (see
    /// `Session::prompt_generation`): abandoned-turn cleanup only clears
    /// the slot when it still belongs to THIS turn.
    generation: u64,
}

/// Consume a `session/cancel` latched before the turn could start: the
/// engine is created lazily at the first prompt, so a cancel that lands
/// before then has no cancel token to fire. `run_turn` checks this at the
/// send point; taking the latch here keeps it from cancelling a later prompt.
fn take_latched_cancel(shared: &AcpShared, session_id: &str) -> bool {
    lock_sessions(&shared.sessions)
        .get_mut(session_id)
        .is_some_and(|session| std::mem::take(&mut session.cancel_requested))
}

/// Run one prompt: resolve the route, ensure the session's engine exists,
/// send the message, and wait for the pump to report the turn's outcome.
/// Persistence happens here, before the prompt is answered.
async fn run_turn<W>(
    request: TurnRequest,
    completion: oneshot::Receiver<PromptOutcome>,
    shared: &AcpShared,
    writer: SharedWriter<W>,
) -> anyhow::Result<PromptOutcome>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let TurnRequest {
        config,
        settings,
        model,
        store,
        session_id,
        prompt,
        images,
        mode,
        generation,
    } = request;

    // Abandoned-turn cleanup: clear OUR slot reservation (a close/resume
    // can re-create the same session id with a NEWER reservation — the
    // generation check keeps us from clobbering it).
    let release_slot = |shared: &AcpShared| {
        let mut sessions = lock_sessions(&shared.sessions);
        if let Some(session) = sessions.get_mut(&session_id)
            && session.prompt_generation == generation
        {
            session.pending_prompt = None;
        }
    };
    let engine;
    if is_compact_prompt(&prompt) {
        // Manual compaction: no model turn, no route resolution. Its
        // `CompactionCompleted` / `CompactionFailed` (not a TurnComplete)
        // resolves the prompt slot, since compaction emits no TurnStarted.
        engine = match ensure_engine(
            shared,
            &config,
            &settings,
            store.sessions_dir(),
            &session_id,
            &model,
            writer,
        )
        .await
        {
            Ok(engine) => engine,
            Err(err) => {
                release_slot(shared);
                return Err(err);
            }
        };
        // A cancel that arrived before this prompt could start: the
        // compaction is not sent, and the prompt answers interrupted.
        if take_latched_cancel(shared, &session_id) {
            release_slot(shared);
            return Ok(PromptOutcome {
                status: TurnOutcomeStatus::Interrupted,
                error: None,
                tokens: 0,
            });
        }
        {
            let mut sessions = lock_sessions(&shared.sessions);
            if let Some(session) = sessions.get_mut(&session_id)
                && session.prompt_generation == generation
            {
                session.compact_prompt_live = true;
            }
        }
        if let Err(err) = engine.send(Op::CompactContext).await {
            {
                let mut sessions = lock_sessions(&shared.sessions);
                if let Some(session) = sessions.get_mut(&session_id) {
                    session.compact_prompt_live = false;
                }
            }
            release_slot(shared);
            return Err(err).context("send compaction request to the engine");
        }
    } else {
        let (prompt, image_paths) = match admit_images(prompt, images).await {
            Ok(admitted) => admitted,
            Err(err) => {
                release_slot(shared);
                return Err(err);
            }
        };
        let route = crate::main_root::resolve_cli_auto_route(&config, &model, &prompt).await;
        let reasoning_effort = route
            .reasoning_effort
            .map(|effort| effort.as_setting().to_string());
        engine = match ensure_engine(
            shared,
            &config,
            &settings,
            store.sessions_dir(),
            &session_id,
            &route.model,
            writer,
        )
        .await
        {
            Ok(engine) => engine,
            Err(err) => {
                // The slot leaks otherwise: nothing will take() it, and every
                // later session/prompt is refused with "already in flight".
                release_slot(shared);
                return Err(err);
            }
        };
        // A cancel that arrived before this turn could start (no engine yet,
        // or before the engine's turn-start token reset): the turn is not
        // sent.
        if take_latched_cancel(shared, &session_id) {
            release_slot(shared);
            return Ok(PromptOutcome {
                status: TurnOutcomeStatus::Interrupted,
                error: None,
                tokens: 0,
            });
        }
        if let Err(err) = engine
            .send(Op::SendMessage {
                content: prompt,
                image_paths,
                mode,
                model: route.model.clone(),
                goal_objective: None,
                allowed_tools: None,
                blocked_tools: Vec::new(),
                reasoning_effort,
                reasoning_effort_auto: route.auto_model,
                auto_model: route.auto_model,
                allow_shell: config.allow_shell(),
                trust_mode: false,
                auto_approve: false,
                translation_enabled: false,
                show_thinking: settings.show_thinking,
                is_simple: settings.is_simple,
                approval_mode: config
                    .approval_policy
                    .as_deref()
                    .and_then(ApprovalMode::from_config_value)
                    .unwrap_or_default(),
            })
            .await
        {
            release_slot(shared);
            return Err(err).context("send prompt to the engine");
        }
    }

    // Wall-clock bound: the sender lives in the session map (not the
    // pump), so a dead or stalled engine that never emits TurnComplete
    // would otherwise leave this await — and the slot — stuck forever.
    const TURN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(3600);

    let outcome = match tokio::time::timeout(TURN_DEADLINE, completion).await {
        Ok(Ok(outcome)) => outcome,
        // The session closed (its slot was dropped); the turn is over.
        Ok(Err(_)) => {
            engine.cancel_with_reason(CancelReason::Internal);
            return Ok(PromptOutcome {
                status: TurnOutcomeStatus::Interrupted,
                error: None,
                tokens: 0,
            });
        }
        // Deadline: cancel the engine, free OUR slot, answer interrupted.
        Err(_) => {
            engine.cancel_with_reason(CancelReason::Internal);
            release_slot(shared);
            return Ok(PromptOutcome {
                status: TurnOutcomeStatus::Interrupted,
                error: Some("turn exceeded the 1h wall-clock deadline".to_string()),
                tokens: 0,
            });
        }
    };

    // Persist the engine's transcript before answering; on failure the
    // caller reports it instead of answering success.
    let (history, system_prompt, workspace) = {
        let sessions = lock_sessions(&shared.sessions);
        match sessions.get(session_id.as_str()) {
            Some(session) => (
                session.history.clone(),
                session.system_prompt.clone(),
                session.workspace.clone(),
            ),
            None => (
                Arc::new(Vec::new()),
                None,
                std::env::current_dir().unwrap_or_default(),
            ),
        }
    };
    let persist = if history.is_empty() {
        Ok(())
    } else {
        let store_model = model;
        with_store(&store, move |store| {
            persist_turn(
                store,
                &session_id,
                &workspace,
                &store_model,
                &history[..],
                outcome.tokens,
                system_prompt.as_ref(),
            )
        })
        .await
    };
    match persist {
        Ok(()) => Ok(outcome),
        Err(err) => Err(anyhow::anyhow!(
            "reply delivered but the session was not saved: {err}"
        )),
    }
}

/// Admit prompt images through the same durable attachment store the REPL
/// and HTTP turn API use; an image-only prompt keeps a non-empty text
/// placeholder, the shape every provider round-trips.
async fn admit_images(
    prompt: String,
    images: Vec<EncodedAttachment>,
) -> anyhow::Result<(String, Vec<PathBuf>)> {
    if images.is_empty() {
        return Ok((prompt, Vec::new()));
    }
    let intake = crate::media::ingest_encoded_attachments(images)
        .await
        .map_err(anyhow::Error::msg)?;
    let mut content = prompt;
    if !intake.content_appendix.is_empty() {
        content.push_str("\n\n");
        content.push_str(&intake.content_appendix);
    }
    if content.is_empty() {
        content = "[image]".to_string();
    }
    Ok((content, intake.image_paths))
}

/// Create the session's engine and pump at its first prompt, or return the
/// existing one. A resumed session's saved transcript is synced in.
async fn ensure_engine<W>(
    shared: &AcpShared,
    config: &Config,
    settings: &Settings,
    sessions_dir: &Path,
    session_id: &str,
    model: &str,
    writer: SharedWriter<W>,
) -> anyhow::Result<EngineHandle>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (existing, workspace, history, system_prompt, generation, session_mcp) = {
        let sessions = lock_sessions(&shared.sessions);
        let Some(session) = sessions.get(session_id) else {
            anyhow::bail!("unknown sessionId {session_id:?}");
        };
        (
            session.engine.clone(),
            session.workspace.clone(),
            session.history.clone(),
            session.system_prompt.clone(),
            session.generation,
            session.mcp_config_path.clone(),
        )
    };
    if let Some(engine) = existing {
        return Ok(engine);
    }
    // The session is about to run: give it its `codesmith dashboard` row. A
    // session replaced while its engine was built drops it again below.
    let live =
        crate::dashboard::registry::LiveSession::start(crate::dashboard::registry::LiveSnapshot {
            session_id: Some(session_id),
            workspace: &workspace,
            messages: &history,
            system_prompt: system_prompt.as_ref(),
            model: model.to_string(),
            turn_started_at: None,
            context_window: config.effective_context_window(model),
            last_prompt_tokens: None,
            agents: &[],
        })
        .map(|session| AcpLive {
            session,
            turn_started_at: None,
            context_window: config.effective_context_window(model),
        });
    let mut engine_config = headless_engine_config(
        config,
        settings,
        HeadlessEngineOptions {
            model: model.to_string(),
            workspace: workspace.clone(),
            auto_approve: false,
            trust_mode: false,
            max_subagents: config.max_subagents(),
            override_system_prompt: None,
            append_system_prompts: vec![PromptAppendSource::inline("acp-editor", ACP_EDITOR_NOTE)],
            cache_breaker: None,
            allowed_tools: None,
            team_context: None,
        },
    )?;
    // Client-supplied MCP servers (merged over the user's config) live in a
    // per-session file; without one the engine reads the user's mcp.json.
    if let Some(path) = session_mcp {
        engine_config.mcp_config_path = path;
    }
    // An ACP session is a saved session keyed by its ACP id: the engine
    // starts under that id so the journal (round-9 TODO-58) pairs with the
    // snapshot `persist_turn` writes.
    engine_config.session_id = Some(session_id.to_string());
    // The pump reads events while idle and pairs a prompt with its own
    // turn only (`AcpSession::prompt_turn_live`), so engine-synthesized
    // turns (idle wake, goal rounds) are safe here.
    engine_config.idle_wake = true;
    engine_config.session_journal = Some(std::sync::Arc::new(
        codesmith_session::journal::FileSessionJournal::new(sessions_dir),
    ));
    let engine = spawn_engine(engine_config, config, EngineHost::default());
    if !history.is_empty() {
        engine
            .send(Op::SyncSession {
                session_id: Some(session_id.to_string()),
                messages: (*history).clone(),
                system_prompt,
                system_prompt_override: false,
                model: model.to_string(),
                workspace,
            })
            .await
            .context("sync the resumed session into the engine")?;
    }
    let pump = tokio::spawn(pump_events(
        engine.clone(),
        shared.clone(),
        session_id.to_string(),
        writer,
    ));
    let mut sessions = lock_sessions(&shared.sessions);
    match sessions.get_mut(session_id) {
        Some(session) if session.generation == generation => {
            session.engine = Some(engine.clone());
            session.pump_task = Some(pump.abort_handle());
            session.live = live;
        }
        // Closed or REPLACED while the engine was being built (e.g. a
        // concurrent `session/resume` for the same id removed and re-inserted
        // the entry): a plain `get_mut` success here would install an engine
        // built from the replaced entry's workspace/history into the fresh
        // session. The generation mismatch names that case.
        _ => {
            pump.abort();
            release_engine(engine);
            anyhow::bail!("session {session_id:?} went away while its engine was built");
        }
    }
    Ok(engine)
}

/// Write one session update on behalf of the pump. `false` means stdout is
/// gone (editor crashed / pipe closed): once writes fail, every further
/// event would stream into a void while an in-flight `session/prompt` waits
/// out its completion — so the caller stops the pump, and the pending
/// prompt's sender is dropped here, which the waiter resolves as
/// `Interrupted` (cancelling the engine) instead of hanging.
async fn pump_emit<W>(
    writer: &SharedWriter<W>,
    shared: &AcpShared,
    session_id: &str,
    update: Value,
) -> bool
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut writer = writer.lock().await;
    let ok = write_session_update(&mut *writer, session_id, update)
        .await
        .is_ok();
    drop(writer);
    if !ok {
        let mut sessions = lock_sessions(&shared.sessions);
        if let Some(session) = sessions.get_mut(session_id) {
            drop(session.pending_prompt.take());
        }
    }
    ok
}

/// Mirror an ACP session into its `codesmith dashboard` row: the transcript,
/// the context estimate, and the sub-agents running right now.
async fn publish_acp_live(engine: &EngineHandle, shared: &AcpShared, session_id: &str) {
    let agents = engine.subagent_api.list().await;
    let sessions = lock_sessions(&shared.sessions);
    let Some(session) = sessions.get(session_id) else {
        return;
    };
    let Some(live) = session.live.as_ref() else {
        return;
    };
    live.session
        .publish(crate::dashboard::registry::LiveSnapshot {
            session_id: Some(session_id),
            workspace: &session.workspace,
            messages: &session.history,
            system_prompt: session.system_prompt.as_ref(),
            model: session.model.clone(),
            turn_started_at: live.turn_started_at,
            context_window: live.context_window,
            last_prompt_tokens: None,
            agents: &agents,
        });
}

/// Stream engine events to the client as `session/update` notifications
/// until the engine (or the write side) goes away; the pump is the engine's
/// only event reader, so `ensure_engine` aborts it when a session closes and
/// the successor must not be confused with its predecessor.
async fn pump_events<W>(
    engine: EngineHandle,
    shared: AcpShared,
    session_id: String,
    writer: SharedWriter<W>,
) where
    W: AsyncWrite + Unpin + Send + 'static,
{
    loop {
        let event = {
            let mut rx = engine.rx_event.write().await;
            rx.recv().await
        };
        let Some(event) = event else {
            return;
        };
        match event {
            Event::MessageDelta { content, .. } => {
                if !pump_emit(
                    &writer,
                    &shared,
                    &session_id,
                    chunk_update("agent_message_chunk", content),
                )
                .await
                {
                    return;
                }
            }
            Event::ThinkingDelta { content, .. } => {
                if !pump_emit(
                    &writer,
                    &shared,
                    &session_id,
                    chunk_update("agent_thought_chunk", content),
                )
                .await
                {
                    return;
                }
            }
            Event::ToolCallStarted { id, name, input } => {
                if !pump_emit(
                    &writer,
                    &shared,
                    &session_id,
                    json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": id,
                        "title": tool_title(&name, &input),
                        "kind": tool_kind(&name),
                        "status": "in_progress",
                        // Clients use the raw input for their own policy
                        // (path containment) and card rendering; sending it
                        // only on the approval request left auto-approved
                        // calls opaque.
                        "rawInput": input,
                    }),
                )
                .await
                {
                    return;
                }
            }
            Event::ToolCallProgress { id, output } => {
                if !pump_emit(
                    &writer,
                    &shared,
                    &session_id,
                    tool_call_update(&id, "in_progress", &output),
                )
                .await
                {
                    return;
                }
            }
            Event::ToolCallComplete { id, result, .. } => {
                let (status, text) = match result {
                    Ok(output) => (
                        if output.success {
                            "completed"
                        } else {
                            "failed"
                        },
                        output.content,
                    ),
                    Err(err) => ("failed", err.to_string()),
                };
                if !pump_emit(
                    &writer,
                    &shared,
                    &session_id,
                    tool_call_update(&id, status, &text),
                )
                .await
                {
                    return;
                }
            }
            // The permission channel: a session "always" grant answers
            // directly; otherwise the client is asked over
            // `session/request_permission`, and no answer is a refusal.
            Event::ApprovalRequired {
                id,
                tool_name,
                input,
                approval_grouping_key,
                intent_summary,
                ..
            } => {
                let granted = {
                    let sessions = lock_sessions(&shared.sessions);
                    sessions.get(&session_id).is_some_and(|session| {
                        session.approved_keys.contains(&approval_grouping_key)
                    })
                };
                let decision = if granted {
                    Permission::Allow
                } else {
                    let title = intent_summary
                        .filter(|intent| !intent.trim().is_empty())
                        .map(|intent| format!("{tool_name}: {intent}"))
                        .unwrap_or_else(|| tool_title(&tool_name, &input));
                    ask_permission(
                        &shared,
                        &writer,
                        &session_id,
                        json!({
                            "toolCallId": id.clone(),
                            "title": title,
                            "kind": tool_kind(&tool_name),
                            "status": "pending",
                            "rawInput": input,
                        }),
                    )
                    .await
                };
                match decision {
                    Permission::AllowAlways => {
                        {
                            let mut sessions = lock_sessions(&shared.sessions);
                            if let Some(session) = sessions.get_mut(&session_id) {
                                session.approved_keys.insert(approval_grouping_key);
                            }
                        }
                        let _ = engine.approve_tool_call(id).await;
                    }
                    Permission::Allow => {
                        let _ = engine.approve_tool_call(id).await;
                    }
                    Permission::Deny => {
                        let _ = engine.deny_tool_call(id).await;
                    }
                }
            }
            // Path access and sandbox elevation are approval questions with a
            // concrete tool call: ask the client instead of refusing outright.
            Event::PathAccessRequired {
                id,
                tool_name,
                path,
            } => {
                let session_state = {
                    let sessions = lock_sessions(&shared.sessions);
                    sessions
                        .get(&session_id)
                        .map(|session| (session.workspace.clone(), session.mode))
                };
                let Some((workspace, _mode)) = session_state else {
                    let _ = engine.deny_tool_call(id).await;
                    continue;
                };
                let path_text = path.display().to_string();
                let tool_call = json!({
                    "toolCallId": id.clone(),
                    "title": format!("{tool_name}: access {path_text}"),
                    "kind": tool_kind(&tool_name),
                    "status": "pending",
                    "locations": [{ "path": path_text.clone() }],
                    "rawInput": { "path": path_text },
                });
                let decision = ask_permission(&shared, &writer, &session_id, tool_call).await;
                match decision {
                    Permission::AllowAlways => {
                        // Persist first: a failed write must not look like
                        // "remembered" (the REPL's rule).
                        let trust_workspace = workspace;
                        let trust_path = path;
                        let _ = tokio::task::spawn_blocking(move || {
                            crate::workspace_trust::add(&trust_workspace, &trust_path)
                        })
                        .await;
                        let _ = engine.approve_tool_call(id).await;
                    }
                    Permission::Allow => {
                        let _ = engine.approve_tool_call(id).await;
                    }
                    Permission::Deny => {
                        let _ = engine.deny_tool_call(id).await;
                    }
                }
            }
            Event::ElevationRequired {
                tool_id,
                tool_name,
                command,
                denial_reason,
                ..
            } => {
                let session_state = {
                    let sessions = lock_sessions(&shared.sessions);
                    sessions
                        .get(&session_id)
                        .map(|session| (session.workspace.clone(), session.mode))
                };
                let Some((workspace, mode)) = session_state else {
                    let _ = engine.deny_tool_call(tool_id).await;
                    continue;
                };
                let tool_call = json!({
                    "toolCallId": tool_id.clone(),
                    "title": format!("{tool_name}: {denial_reason}"),
                    "kind": "execute",
                    "status": "pending",
                    "rawInput": { "command": command },
                });
                let decision = ask_permission_within(
                    &shared,
                    &writer,
                    &session_id,
                    tool_call,
                    permission_options_once(),
                    PERMISSION_TIMEOUT,
                )
                .await;
                if decision == Permission::Deny {
                    let _ = engine.deny_tool_call(tool_id).await;
                } else {
                    let policy =
                        crate::core::engine::tool_setup::sandbox_policy_for_mode(mode, &workspace);
                    let _ = engine.retry_tool_with_policy(tool_id, policy).await;
                }
            }
            Event::UserInputRequired { id, request } => {
                if !shared.elicitation_form.load(Ordering::SeqCst) {
                    // The client cannot show a form; keep exec's answer.
                    let _ = engine.cancel_user_input(id).await;
                } else {
                    // Ask off the pump: the pump must keep draining events
                    // (cancel, tool completion) while the user answers.
                    let shared = shared.clone();
                    let writer = writer.clone();
                    let engine = engine.clone();
                    let session_id = session_id.clone();
                    tokio::spawn(async move {
                        match ask_user_input(&shared, &writer, &session_id, &id, &request).await {
                            Some(response) => {
                                let _ = engine.submit_user_input(id, response).await;
                            }
                            None => {
                                let _ = engine.cancel_user_input(id).await;
                            }
                        }
                    });
                }
            }
            Event::SessionUpdated {
                messages,
                system_prompt,
                ..
            } => {
                {
                    let mut sessions = lock_sessions(&shared.sessions);
                    if let Some(session) = sessions.get_mut(&session_id) {
                        session.history = messages;
                        session.system_prompt = system_prompt;
                    }
                }
                // Each append moves the context estimate the dashboard shows.
                publish_acp_live(&engine, &shared, &session_id).await;
            }
            Event::TurnStarted { synthesized, .. } => {
                {
                    let mut sessions = lock_sessions(&shared.sessions);
                    if let Some(session) = sessions.get_mut(&session_id) {
                        session.prompt_turn_live = !synthesized && session.pending_prompt.is_some();
                        if !synthesized {
                            // The turn started: a latch set from here on belongs
                            // to a later prompt, not to this one.
                            session.cancel_requested = false;
                        }
                        // A synthesized turn (idle wake, goal round) is work too.
                        if let Some(live) = session.live.as_mut() {
                            live.turn_started_at = Some(chrono::Utc::now());
                        }
                    }
                }
                publish_acp_live(&engine, &shared, &session_id).await;
            }
            Event::TurnComplete {
                status,
                error,
                usage,
                ..
            } => {
                let outcome = PromptOutcome {
                    status,
                    error,
                    tokens: u64::from(usage.input_tokens) + u64::from(usage.output_tokens),
                };
                {
                    let mut sessions = lock_sessions(&shared.sessions);
                    if let Some(session) = sessions.get_mut(&session_id) {
                        // Only the prompt's own turn resolves it (see
                        // `AcpSession::prompt_turn_live`); any other turn's
                        // completion leaves the slot for the next one.
                        if session.prompt_turn_live
                            && let Some(pending) = session.pending_prompt.take()
                        {
                            let _ = pending.send(outcome);
                        }
                        session.prompt_turn_live = false;
                        if let Some(live) = session.live.as_mut() {
                            live.turn_started_at = None;
                        }
                    }
                }
                publish_acp_live(&engine, &shared, &session_id).await;
            }
            Event::CompactionCompleted {
                auto: false,
                message,
                ..
            } => {
                let pending = {
                    let mut sessions = lock_sessions(&shared.sessions);
                    match sessions.get_mut(&session_id) {
                        Some(session) if session.compact_prompt_live => {
                            session.pending_prompt.take()
                        }
                        _ => None,
                    }
                };
                if let Some(pending) = pending {
                    if !pump_emit(
                        &writer,
                        &shared,
                        &session_id,
                        chunk_update("agent_message_chunk", message),
                    )
                    .await
                    {
                        return;
                    }
                    {
                        let mut sessions = lock_sessions(&shared.sessions);
                        if let Some(session) = sessions.get_mut(&session_id) {
                            session.compact_prompt_live = false;
                            // A cancel latched while the compaction ran belongs
                            // to this prompt; no TurnStarted will clear it.
                            session.cancel_requested = false;
                        }
                    }
                    let _ = pending.send(PromptOutcome {
                        status: TurnOutcomeStatus::Completed,
                        error: None,
                        tokens: 0,
                    });
                }
            }
            Event::CompactionFailed {
                auto: false,
                message,
                ..
            } => {
                let pending = {
                    let mut sessions = lock_sessions(&shared.sessions);
                    match sessions.get_mut(&session_id) {
                        Some(session) if session.compact_prompt_live => {
                            session.pending_prompt.take()
                        }
                        _ => None,
                    }
                };
                if let Some(pending) = pending {
                    if !pump_emit(
                        &writer,
                        &shared,
                        &session_id,
                        chunk_update("agent_message_chunk", message.clone()),
                    )
                    .await
                    {
                        return;
                    }
                    {
                        let mut sessions = lock_sessions(&shared.sessions);
                        if let Some(session) = sessions.get_mut(&session_id) {
                            session.compact_prompt_live = false;
                            // A cancel latched while the compaction ran belongs
                            // to this prompt; no TurnStarted will clear it.
                            session.cancel_requested = false;
                        }
                    }
                    let _ = pending.send(PromptOutcome {
                        status: TurnOutcomeStatus::Failed,
                        error: Some(message),
                        tokens: 0,
                    });
                }
            }
            // A sub-agent started or finished: the row's nested children move.
            Event::AgentSpawned { .. } | Event::AgentComplete { .. } => {
                publish_acp_live(&engine, &shared, &session_id).await;
            }
            _ => {}
        }
    }
}

/// Answer one completed prompt: the record is already written, so a failure
/// here is the turn's own.
async fn answer_completed_prompt<W>(
    writer: &mut W,
    id: Option<Value>,
    outcome: &PromptOutcome,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let Some(id) = id else {
        return Ok(());
    };
    match &outcome.status {
        TurnOutcomeStatus::Failed => {
            write_jsonrpc_error(
                writer,
                Some(id),
                -32603,
                outcome
                    .error
                    .clone()
                    .unwrap_or_else(|| "turn failed".to_string()),
            )
            .await
        }
        status => {
            write_jsonrpc_result(writer, id, json!({ "stopReason": stop_reason(status) })).await
        }
    }
}

fn stop_reason(status: &TurnOutcomeStatus) -> &'static str {
    match status {
        TurnOutcomeStatus::Completed => "end_turn",
        TurnOutcomeStatus::Interrupted => "cancelled",
        // Failed turns are answered as errors before reaching here; this is
        // the unreachable mapping.
        TurnOutcomeStatus::Failed => "end_turn",
    }
}

/// Abort the pump and shut the engine down. The session's `codesmith
/// dashboard` row goes with it: dropping the heartbeat handle cancels its
/// writer, which removes the record.
fn release(session: AcpSession) {
    if let Some(pump) = session.pump_task {
        pump.abort();
    }
    if let Some(engine) = session.engine {
        release_engine(engine);
    }
    if let Some(path) = session.mcp_config_path {
        tokio::spawn(async move {
            let _ = tokio::fs::remove_file(path).await;
        });
    }
}

fn release_engine(engine: EngineHandle) {
    tokio::spawn(async move {
        let _ = engine.send(Op::Shutdown).await;
    });
}

/// Bound the tracked-session count: evict the oldest beyond
/// `MAX_ACP_SESSIONS` (aborting its pump and shutting its engine down).
fn evict_oldest_if_full(sessions: &mut HashMap<String, AcpSession>) {
    if sessions.len() >= MAX_ACP_SESSIONS
        && let Some(oldest) = sessions
            .iter()
            .min_by_key(|(_, session)| session.created_at)
            .map(|(id, _)| id.clone())
        && let Some(session) = sessions.remove(&oldest)
    {
        release(session);
    }
}

fn required_session_id(params: &Value) -> std::result::Result<&str, AcpError> {
    params
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| AcpError::invalid_params("sessionId is required"))
}

/// The store is `std::fs`; its reads and writes run off the runtime worker.
async fn with_store<T: Send + 'static>(
    store: &FileSessionStore,
    op: impl FnOnce(&FileSessionStore) -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    let store = store.clone();
    tokio::task::spawn_blocking(move || op(&store))
        .await
        .map_err(std::io::Error::other)?
}

/// Write the session's conversation after a completed turn. An existing
/// record — an earlier ACP turn, or a REPL session resumed here — is
/// reloaded and updated, so metadata the REPL changed meanwhile (a
/// `/rename`) survives and a resumed session keeps its own system prompt
/// and mode; otherwise the record is created with the engine's prompt and
/// the `acp` mode.
fn persist_turn(
    store: &FileSessionStore,
    session_id: &str,
    workspace: &Path,
    model: &str,
    messages: &[Message],
    turn_tokens: u64,
    system_prompt: Option<&SystemPrompt>,
) -> std::io::Result<()> {
    let saved = match store.load_session(session_id) {
        Ok(existing) => {
            let total = existing.metadata.total_tokens.saturating_add(turn_tokens);
            update_session(existing, messages, total, None)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            create_saved_session_with_id_and_mode(
                session_id.to_string(),
                messages,
                model,
                workspace,
                turn_tokens,
                system_prompt,
                Some("acp"),
            )
        }
        Err(err) => return Err(err),
    };
    store.save_session(&saved).map(|_| ())
}

/// One `session/list` row.
fn session_summary(meta: SessionMetadata) -> Value {
    json!({
        "sessionId": meta.id,
        "title": meta.title,
        "cwd": meta.workspace.display().to_string(),
        "model": meta.model,
        "messageCount": meta.message_count,
        "createdAt": meta.created_at.to_rfc3339(),
        "updatedAt": meta.updated_at.to_rfc3339(),
    })
}

/// ACP's `SessionModelState`. The server knows the configured model and
/// `auto` (per-request routing); other ids become selectable through the
/// client's custom-model entry, which calls `session/set_model` directly.
fn model_state(current: &str) -> Value {
    let mut available = vec![json!({
        "modelId": current,
        "name": current,
    })];
    if !current.eq_ignore_ascii_case("auto") {
        available.push(json!({
            "modelId": "auto",
            "name": "Auto",
            "description": "Route each request to a configured model",
        }));
    }
    json!({
        "currentModelId": current,
        "availableModels": available,
    })
}

/// ACP's `SessionModeState`. Only modes that do not widen the approval
/// posture are offered; `yolo`/`coordinator` stay configuration.
fn mode_state(current: AppMode) -> Value {
    json!({
        "currentModeId": mode_id_for(current),
        "availableModes": [
            {
                "id": "agent",
                "name": "Agent",
                "description": "Read, edit, and run tools in the workspace",
            },
            {
                "id": "plan",
                "name": "Plan",
                "description": "Read-only planning: inspect and propose, do not change files",
            },
        ],
    })
}

fn mode_id_for(mode: AppMode) -> &'static str {
    match mode {
        AppMode::Plan => "plan",
        _ => "agent",
    }
}

fn mode_from_id(id: &str) -> Option<AppMode> {
    match id {
        "agent" => Some(AppMode::Agent),
        "plan" => Some(AppMode::Plan),
        _ => None,
    }
}

/// The `mcpServers` array a client sends with `session/new` / `session/load`.
fn mcp_servers_param(params: &Value) -> Vec<Value> {
    params
        .get("mcpServers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// ACP's env/header list is `[{ "name": ..., "value": ... }]` in v2 and may
/// be a plain object in older v1 payloads; normalize either into the map
/// CodeSmith's MCP config uses.
fn name_value_map(
    value: Option<&Value>,
    field: &str,
) -> std::result::Result<HashMap<String, String>, AcpError> {
    let Some(value) = value else {
        return Ok(HashMap::new());
    };
    let mut out = HashMap::new();
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                let Some(text) = value.as_str() else {
                    return Err(AcpError::invalid_params(format!(
                        "MCP {field} value for {key:?} must be a string"
                    )));
                };
                out.insert(key.clone(), text.to_string());
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                let name = item.get("name").and_then(Value::as_str).ok_or_else(|| {
                    AcpError::invalid_params(format!("MCP {field}[{index}].name is required"))
                })?;
                let value = item.get("value").and_then(Value::as_str).ok_or_else(|| {
                    AcpError::invalid_params(format!("MCP {field}[{index}].value must be a string"))
                })?;
                out.insert(name.to_string(), value.to_string());
            }
        }
        other => {
            return Err(AcpError::invalid_params(format!(
                "MCP {field} must be an object or an array, got {other}"
            )));
        }
    }
    Ok(out)
}

fn stdio_mcp_config(
    object: &serde_json::Map<String, Value>,
    index: usize,
) -> std::result::Result<Value, AcpError> {
    let command = object
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .ok_or_else(|| {
            AcpError::invalid_params(format!(
                "mcpServers[{index}].command is required for a stdio server"
            ))
        })?;
    let mut args = Vec::new();
    if let Some(values) = object.get("args") {
        let Some(values) = values.as_array() else {
            return Err(AcpError::invalid_params(format!(
                "mcpServers[{index}].args must be an array of strings"
            )));
        };
        for value in values {
            let Some(arg) = value.as_str() else {
                return Err(AcpError::invalid_params(format!(
                    "mcpServers[{index}].args must be an array of strings"
                )));
            };
            args.push(arg.to_string());
        }
    }
    Ok(json!({
        "command": command,
        "args": args,
        "env": name_value_map(object.get("env"), "env")?,
    }))
}

fn url_mcp_config(
    object: &serde_json::Map<String, Value>,
    index: usize,
    transport: Option<&str>,
) -> std::result::Result<Value, AcpError> {
    let url = object
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            AcpError::invalid_params(format!(
                "mcpServers[{index}].url is required for a URL server"
            ))
        })?;
    let mut config = json!({
        "url": url,
        "headers": name_value_map(object.get("headers"), "headers")?,
    });
    if let Some(transport) = transport {
        config["transport"] = json!(transport);
    }
    Ok(config)
}

/// Parse the ACP `mcpServers` array into CodeSmith's `McpServerConfig`
/// shapes. `acp`-tunneled servers are skipped: this server does not
/// advertise that capability, so a conforming client never sends one.
fn acp_mcp_config(
    servers: &[Value],
) -> std::result::Result<HashMap<String, McpServerConfig>, AcpError> {
    let mut configs = HashMap::new();
    for (index, server) in servers.iter().enumerate() {
        let Some(object) = server.as_object() else {
            return Err(AcpError::invalid_params(format!(
                "mcpServers[{index}] must be an object"
            )));
        };
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                AcpError::invalid_params(format!("mcpServers[{index}].name is required"))
            })?
            .to_string();
        let transport = object.get("type").and_then(Value::as_str);
        let config = match transport {
            Some("acp") => continue,
            Some("stdio") => stdio_mcp_config(object, index)?,
            Some("http") => url_mcp_config(object, index, None)?,
            Some("sse") => url_mcp_config(object, index, Some("sse"))?,
            Some(other) => {
                return Err(AcpError::invalid_params(format!(
                    "mcpServers[{index}] has unsupported transport {other:?}"
                )));
            }
            None if object.contains_key("command") => stdio_mcp_config(object, index)?,
            None if object.contains_key("url") => url_mcp_config(object, index, None)?,
            None => {
                return Err(AcpError::invalid_params(format!(
                    "mcpServers[{index}] needs a command (stdio) or url (http)"
                )));
            }
        };
        let config: McpServerConfig = serde_json::from_value(config).map_err(|err| {
            AcpError::invalid_params(format!("mcpServers[{index}] ({name:?}): {err}"))
        })?;
        configs.insert(name, config);
    }
    Ok(configs)
}

/// Merge the client's MCP servers over the user's `mcp.json` and write the
/// result to a per-session file (0600). The engine reads that path instead
/// of the user config for this session; `release` deletes it.
async fn write_session_mcp_config(
    config: &Config,
    servers: &[Value],
) -> std::result::Result<Option<PathBuf>, AcpError> {
    if servers.is_empty() {
        return Ok(None);
    }
    let client_servers = acp_mcp_config(servers)?;
    let user_path = config.mcp_config_path();
    let mut merged = match tokio::fs::read_to_string(&user_path).await {
        Ok(body) => serde_json::from_str::<McpConfig>(&body).map_err(|err| {
            AcpError::invalid_params(format!(
                "MCP config {} is invalid: {err}",
                user_path.display()
            ))
        })?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => McpConfig::default(),
        Err(err) => {
            return Err(AcpError::internal(format!(
                "read MCP config {}: {err}",
                user_path.display()
            )));
        }
    };
    // Client-provided servers win a name collision: the client owns this
    // session's MCP surface.
    merged.servers.extend(client_servers);
    let body = serde_json::to_vec_pretty(&merged).map_err(AcpError::internal)?;
    let path =
        std::env::temp_dir().join(format!("codesmith-acp-mcp-{}.json", uuid::Uuid::new_v4()));
    let write_path = path.clone();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        use std::io::Write as _;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&write_path)?;
        file.write_all(&body)
    })
    .await
    .map_err(std::io::Error::other)
    .map_err(AcpError::internal)?
    .map_err(AcpError::internal)?;
    Ok(Some(path))
}

/// A `sessionUpdate` carrying one text chunk.
fn chunk_update(kind: &str, text: String) -> Value {
    json!({
        "sessionUpdate": kind,
        "content": { "type": "text", "text": text }
    })
}

/// The slash commands this agent advertises. `compact` is the one the
/// client can drive as a plain prompt (`compactViaAdvertisedCommand` in
/// t3code sends `/compact`).
fn available_commands() -> Value {
    json!({
        "sessionUpdate": "available_commands_update",
        "availableCommands": [
            {
                "name": "compact",
                "description": "Compact this conversation now",
            }
        ]
    })
}

/// A prompt that asks for manual compaction instead of a model turn.
fn is_compact_prompt(prompt: &str) -> bool {
    prompt.trim() == "/compact"
}

/// A `tool_call_update` with one text content block.
fn tool_call_update(tool_call_id: &str, status: &str, text: &str) -> Value {
    json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": tool_call_id,
        "status": status,
        "content": [ { "type": "content", "content": { "type": "text", "text": text } } ]
    })
}

/// The ACP activity kind for a CodeSmith tool name.
fn tool_kind(name: &str) -> &'static str {
    let name = name.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| name.contains(n));
    if has(&["edit", "write", "patch", "create", "delete", "remove"]) {
        "edit"
    } else if has(&["shell", "exec", "command", "run_"]) {
        "execute"
    } else if has(&["fetch", "web", "http"]) {
        // Before the read list: `web_search` is a fetch, not a read.
        "fetch"
    } else if has(&["read", "grep", "glob", "search", "list", "find", "tree"]) {
        "read"
    } else {
        "other"
    }
}

/// A one-line title for a `tool_call`: the tool name plus a capped argument
/// summary.
fn tool_title(name: &str, input: &Value) -> String {
    let args = input.to_string();
    if args.is_empty() || args == "{}" {
        return name.to_string();
    }
    let capped: String = args.chars().take(120).collect();
    format!("{name} {capped}")
}

impl AcpError {
    fn invalid_params(message: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: message.into(),
        }
    }

    fn internal(err: impl std::fmt::Display) -> Self {
        Self {
            code: -32603,
            message: err.to_string(),
        }
    }

    fn method_not_found(method: &str) -> Self {
        Self {
            code: -32601,
            message: format!("method not found: {method}"),
        }
    }
}

fn initialize_result(client_protocol_version: Option<u64>, image_supported: bool) -> Value {
    json!({
        "protocolVersion": client_protocol_version
            .map(|version| version.min(ACP_PROTOCOL_VERSION))
            .unwrap_or(ACP_PROTOCOL_VERSION),
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": {
                "image": image_supported,
                "audio": false,
                "embeddedContext": true
            },
            "mcpCapabilities": {
                "http": true,
                "sse": true
            },
            "sessionCapabilities": {
                "list": {},
                "resume": {},
                "close": {},
                "delete": {},
                "fork": {}
            }
        },
        "agentInfo": {
            "name": "codesmith",
            "title": "codesmith",
            "version": env!("CARGO_PKG_VERSION")
        },
        "authMethods": []
    })
}

fn extract_prompt_text(prompt: Option<&Value>) -> Option<String> {
    match prompt? {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            let parts = blocks
                .iter()
                .filter_map(content_block_text)
                .collect::<Vec<_>>();
            (!parts.is_empty()).then(|| parts.join("\n\n"))
        }
        _ => None,
    }
}

fn content_block_text(block: &Value) -> Option<String> {
    match block.get("type").and_then(Value::as_str)? {
        "text" => block
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string),
        "resource" => resource_text(block),
        "resource_link" | "resourceLink" => resource_link_text(block),
        _ => None,
    }
}

/// Decode ACP `image` blocks (`{ mimeType, data: base64 }`) into the media
/// intake's attachment shape. A malformed image fails the prompt rather than
/// silently dropping the attachment.
fn extract_prompt_images(
    prompt: Option<&Value>,
) -> std::result::Result<Vec<EncodedAttachment>, AcpError> {
    use base64::Engine as _;

    let Some(Value::Array(blocks)) = prompt else {
        return Ok(Vec::new());
    };
    let mut images = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        if block.get("type").and_then(Value::as_str) != Some("image") {
            continue;
        }
        let media_type = block
            .get("mimeType")
            .and_then(Value::as_str)
            .or_else(|| block.get("mediaType").and_then(Value::as_str))
            .ok_or_else(|| {
                AcpError::invalid_params(format!("prompt block {index}: image needs mimeType"))
            })?;
        let data = block.get("data").and_then(Value::as_str).ok_or_else(|| {
            AcpError::invalid_params(format!("prompt block {index}: image needs base64 data"))
        })?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|err| {
                AcpError::invalid_params(format!(
                    "prompt block {index}: image is not valid base64: {err}"
                ))
            })?;
        images.push(EncodedAttachment {
            name: None,
            media_type: Some(media_type.to_string()),
            width: None,
            height: None,
            bytes,
        });
    }
    Ok(images)
}

fn resource_text(block: &Value) -> Option<String> {
    let resource = block.get("resource").unwrap_or(block);
    if let Some(text) = resource.get("text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    resource_link_text(resource)
}

fn resource_link_text(block: &Value) -> Option<String> {
    let uri = block
        .get("uri")
        .or_else(|| block.pointer("/resource/uri"))
        .and_then(Value::as_str)?;
    Some(format!("@{uri}"))
}

async fn write_session_update<W>(writer: &mut W, session_id: &str, update: Value) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    write_session_update_with_meta(writer, session_id, update, false).await
}

/// History replayed by `session/load` is marked (`_meta.isReplay`), so a
/// client does not mistake it for live turn progress.
async fn write_replay_update<W>(writer: &mut W, session_id: &str, update: Value) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    write_session_update_with_meta(writer, session_id, update, true).await
}

async fn write_session_update_with_meta<W>(
    writer: &mut W,
    session_id: &str,
    update: Value,
    replay: bool,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut params = json!({
        "sessionId": session_id,
        "update": update
    });
    if replay {
        params["_meta"] = json!({ "isReplay": true });
    }
    let notification = json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": params
    });
    write_json_line(writer, notification).await
}

async fn write_jsonrpc_result<W>(writer: &mut W, id: Value, result: Value) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let id = jsonrpc_response_id(id);
    write_json_line(
        writer,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result
        }),
    )
    .await
}

async fn write_jsonrpc_error<W>(
    writer: &mut W,
    id: Option<Value>,
    code: i32,
    message: impl Into<String>,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let id = id.map(jsonrpc_response_id);
    write_json_line(
        writer,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message.into()
            }
        }),
    )
    .await
}

async fn write_json_line<W>(writer: &mut W, value: Value) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    writer.write_all(value.to_string().as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

fn jsonrpc_response_id(id: Value) -> Value {
    match id {
        Value::Null => Value::Null,
        Value::String(_) => id,
        Value::Number(number) => Value::String(number.to_string()),
        other => Value::String(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(role: &str, text: &str) -> Message {
        Message {
            role: role.to_string(),
            content: vec![ContentBlock::Text {
                text: text.to_string(),
                cache_control: None,
            }],
        }
    }

    fn tool_only_assistant() -> Message {
        Message {
            role: "assistant".to_string(),
            content: vec![ContentBlock::ToolUse {
                id: "call-1".to_string(),
                name: "read_file".to_string(),
                input: serde_json::json!({}),
                caller: None,
            }],
        }
    }

    /// The answer to [`tool_only_assistant`]; a paired call loads as saved
    /// (an unpaired one gets a `TOOL_OUTCOME_UNKNOWN` terminator appended).
    fn tool_result() -> Message {
        Message {
            role: "user".to_string(),
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call-1".to_string(),
                content: "fn main() {}".to_string(),
                is_error: None,
                content_blocks: None,
            }],
        }
    }

    fn temp_store() -> (tempfile::TempDir, FileSessionStore) {
        let tmp = tempfile::tempdir().unwrap();
        let store = FileSessionStore::new(tmp.path().join("sessions")).unwrap();
        (tmp, store)
    }

    fn server_over(store: FileSessionStore) -> AcpServer {
        AcpServer::new(
            Config::default(),
            "test-model".to_string(),
            store,
            Settings::default(),
        )
    }

    fn server_over_config(config: Config, store: FileSessionStore) -> AcpServer {
        AcpServer::new(config, "test-model".to_string(), store, Settings::default())
    }

    fn sink() -> SharedWriter<Vec<u8>> {
        Arc::new(tokio::sync::Mutex::new(Vec::new()))
    }

    fn response(dispatch: std::result::Result<AcpDispatch, AcpError>) -> Value {
        match dispatch {
            Ok(AcpDispatch::Response(value)) => value,
            other => panic!("expected a response dispatch, got {other:?}"),
        }
    }

    async fn written_lines(writer: &SharedWriter<Vec<u8>>) -> Vec<Value> {
        let bytes = writer.lock().await;
        String::from_utf8(bytes.clone())
            .expect("utf8")
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("each line is json"))
            .collect()
    }

    /// Open a live session directly, the way `session/new` does, without
    /// going through the dispatcher.
    fn open_session(server: &mut AcpServer, id: &str, workspace: &Path) {
        lock_sessions(&server.shared.sessions).insert(
            id.to_string(),
            AcpSession {
                created_at: Instant::now(),
                generation: 0,
                workspace: workspace.to_path_buf(),
                history: Arc::new(Vec::new()),
                system_prompt: None,
                model: "test-model".to_string(),
                mcp_config_path: None,
                mode: AppMode::Agent,
                engine: None,
                pump_task: None,
                pending_prompt: None,
                prompt_turn_live: false,
                compact_prompt_live: false,
                cancel_requested: false,
                prompt_generation: 0,
                approved_keys: HashSet::new(),
                live: None,
            },
        );
    }

    #[test]
    fn initialize_advertises_the_session_surface() {
        let result = initialize_result(Some(1), false);

        assert_eq!(result["protocolVersion"], 1);
        assert_eq!(result["agentInfo"]["name"], "codesmith");
        assert_eq!(result["agentCapabilities"]["loadSession"], true);
        for method in ["list", "resume", "close", "delete", "fork"] {
            assert!(
                result["agentCapabilities"]["sessionCapabilities"]
                    .get(method)
                    .is_some(),
                "session capability {method} not advertised"
            );
        }
        assert_eq!(
            result["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
            true
        );
        assert_eq!(result["authMethods"], json!([]));
    }

    #[test]
    fn extract_prompt_text_accepts_text_and_resource_blocks() {
        let prompt = json!([
            { "type": "text", "text": "Review this file" },
            {
                "type": "resource",
                "resource": {
                    "uri": "file:///tmp/app.rs",
                    "mimeType": "text/rust",
                    "text": "fn main() {}"
                }
            },
            { "type": "resource_link", "uri": "file:///tmp/lib.rs" }
        ]);

        let text = extract_prompt_text(Some(&prompt)).expect("prompt text");

        assert!(text.contains("Review this file"));
        assert!(text.contains("fn main() {}"));
        assert!(text.contains("@file:///tmp/lib.rs"));
    }

    #[test]
    fn extract_prompt_images_decodes_base64() {
        let prompt = json!([
            { "type": "text", "text": "look" },
            { "type": "image", "mimeType": "image/png", "data": "aGVsbG8=" }
        ]);
        let images = extract_prompt_images(Some(&prompt)).expect("images");
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].media_type.as_deref(), Some("image/png"));
        assert_eq!(images[0].bytes, b"hello");

        for bad in [
            json!([{ "type": "image", "data": "aGVsbG8=" }]),
            json!([{ "type": "image", "mimeType": "image/png", "data": "not base64!" }]),
        ] {
            let err = extract_prompt_images(Some(&bad)).unwrap_err();
            assert_eq!(err.code, -32602);
        }
        assert!(
            extract_prompt_images(Some(&json!("plain text")))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn initialize_advertises_images_only_when_supported() {
        assert_eq!(
            initialize_result(Some(1), true)["agentCapabilities"]["promptCapabilities"]["image"],
            true
        );
        assert_eq!(
            initialize_result(Some(1), false)["agentCapabilities"]["promptCapabilities"]["image"],
            false
        );
    }

    #[test]
    fn tool_calls_map_to_acp_kinds() {
        assert_eq!(tool_kind("edit_file"), "edit");
        assert_eq!(tool_kind("write_file"), "edit");
        assert_eq!(tool_kind("exec_shell"), "execute");
        assert_eq!(tool_kind("read_file"), "read");
        assert_eq!(tool_kind("grep"), "read");
        assert_eq!(tool_kind("web_search"), "fetch");
        assert_eq!(tool_kind("agent_open"), "other");

        let title = tool_title("read_file", &serde_json::json!({"path": "src/lib.rs"}));
        assert!(title.starts_with("read_file "));
        assert!(title.contains("src/lib.rs"));
        assert_eq!(tool_title("plan", &serde_json::json!({})), "plan");
    }

    #[tokio::test]
    async fn session_new_keeps_the_editor_cwd_and_saves_nothing_yet() {
        let (tmp, store) = temp_store();
        let mut server = server_over(store);
        let writer = sink();
        let cwd = tmp.path().join("proj");

        let created = response(
            server
                .handle_request(
                    "session/new",
                    json!({ "cwd": cwd.display().to_string() }),
                    Some(json!(1)),
                    writer.clone(),
                )
                .await,
        );
        let id = created["sessionId"].as_str().unwrap().to_string();
        assert!(
            uuid::Uuid::parse_str(&id).is_ok(),
            "a plain UUID, like a REPL session: {id}"
        );
        {
            let sessions = lock_sessions(&server.shared.sessions);
            assert_eq!(sessions[&id].workspace, cwd);
            assert!(sessions[&id].engine.is_none(), "engines are lazy");
        }

        let listed = response(
            server
                .handle_request("session/list", json!({}), Some(json!(2)), writer.clone())
                .await,
        );
        assert_eq!(
            listed["sessions"],
            json!([]),
            "no record until a turn completes"
        );
    }

    #[tokio::test]
    async fn a_completed_turn_is_saved_listed_and_scoped_by_cwd() {
        let (tmp, store) = temp_store();
        let mut server = server_over(store.clone());
        let writer = sink();
        let cwd = tmp.path().join("proj");
        std::fs::create_dir_all(&cwd).unwrap();
        open_session(&mut server, "acp-1", &cwd);

        let first_turn = [text("user", "hello there"), text("assistant", "hi")];
        persist_turn(
            &store,
            "acp-1",
            &cwd,
            "test-model",
            &first_turn,
            42,
            Some(&SystemPrompt::Text("acp prompt".to_string())),
        )
        .unwrap();

        let listed = response(
            server
                .handle_request("session/list", json!({}), Some(json!(1)), writer.clone())
                .await,
        );
        let rows = listed["sessions"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["sessionId"], "acp-1");
        assert_eq!(rows[0]["title"], "hello there");
        assert_eq!(rows[0]["messageCount"], 2);
        assert_eq!(rows[0]["cwd"], cwd.display().to_string());

        // Scoped listing: the editor's own project sees it, another does not.
        let scoped = response(
            server
                .handle_request(
                    "session/list",
                    json!({ "cwd": cwd.display().to_string() }),
                    Some(json!(2)),
                    writer.clone(),
                )
                .await,
        );
        assert_eq!(scoped["sessions"].as_array().unwrap().len(), 1);
        let elsewhere = response(
            server
                .handle_request(
                    "session/list",
                    json!({ "cwd": tmp.path().join("other").display().to_string() }),
                    Some(json!(3)),
                    writer.clone(),
                )
                .await,
        );
        assert_eq!(elsewhere["sessions"], json!([]));

        // A later turn updates the record: tokens accumulate, the shape stays.
        let second_turn = [
            text("user", "hello there"),
            text("assistant", "hi"),
            text("user", "again"),
            text("assistant", "yo"),
        ];
        persist_turn(&store, "acp-1", &cwd, "test-model", &second_turn, 8, None).unwrap();
        let saved = store.load_session("acp-1").unwrap();
        assert_eq!(saved.metadata.total_tokens, 50);
        assert_eq!(saved.metadata.message_count, 4);
        assert_eq!(saved.metadata.mode.as_deref(), Some("acp"));
        assert_eq!(saved.system_prompt.as_deref(), Some("acp prompt"));
    }

    #[test]
    fn a_resumed_repl_session_keeps_its_prompt_mode_and_model() {
        let (tmp, store) = temp_store();
        let cwd = tmp.path().join("proj");
        let repl = create_saved_session_with_id_and_mode(
            "repl-1".to_string(),
            &[text("user", "q"), text("assistant", "a")],
            "deepseek-chat",
            &cwd,
            10,
            Some(&SystemPrompt::Text("repl prompt".to_string())),
            None,
        );
        store.save_session(&repl).unwrap();

        let next_turn = [
            text("user", "q"),
            text("assistant", "a"),
            text("user", "from acp"),
            text("assistant", "ok"),
        ];
        persist_turn(&store, "repl-1", &cwd, "test-model", &next_turn, 5, None).unwrap();

        let after = store.load_session("repl-1").unwrap();
        assert_eq!(after.system_prompt.as_deref(), Some("repl prompt"));
        assert_eq!(after.metadata.mode, None);
        assert_eq!(after.metadata.model, "deepseek-chat");
        assert_eq!(after.metadata.total_tokens, 15);
    }

    #[test]
    fn acp_mcp_config_normalizes_stdio_and_url_shapes() {
        let servers = vec![
            json!({
                "name": "stdio-v1",
                "command": "node",
                "args": ["server.js"],
                "env": [{ "name": "A", "value": "1" }],
            }),
            json!({
                "type": "stdio",
                "name": "stdio-v2",
                "command": "npx",
                "args": ["pkg"],
                "env": { "B": "2" },
            }),
            json!({
                "type": "http",
                "name": "web",
                "url": "https://example.test/mcp",
                "headers": [{ "name": "Authorization", "value": "Bearer t" }],
            }),
            json!({
                "type": "sse",
                "name": "legacy",
                "url": "https://example.test/sse",
            }),
            json!({ "type": "acp", "name": "tunnel", "serverId": "t3" }),
        ];

        let configs = acp_mcp_config(&servers).unwrap();
        assert_eq!(configs.len(), 4, "acp-tunneled servers are skipped");
        assert_eq!(configs["stdio-v1"].command.as_deref(), Some("node"));
        assert_eq!(
            configs["stdio-v1"].env.get("A").map(String::as_str),
            Some("1")
        );
        assert_eq!(configs["stdio-v2"].command.as_deref(), Some("npx"));
        assert_eq!(
            configs["stdio-v2"].env.get("B").map(String::as_str),
            Some("2")
        );
        assert_eq!(
            configs["web"].url.as_deref(),
            Some("https://example.test/mcp")
        );
        assert_eq!(
            configs["web"]
                .headers
                .get("Authorization")
                .map(String::as_str),
            Some("Bearer t")
        );
        assert_eq!(configs["legacy"].transport.as_deref(), Some("sse"));
    }

    #[test]
    fn acp_mcp_config_rejects_an_unknown_transport() {
        let err = acp_mcp_config(&[json!({
            "type": "carrier-pigeon",
            "name": "odd",
        })])
        .unwrap_err();
        assert_eq!(err.code, -32602);
    }

    #[tokio::test]
    async fn session_new_merges_client_mcp_servers_over_the_user_config() {
        let (tmp, store) = temp_store();
        let user_mcp = tmp.path().join("mcp.json");
        std::fs::write(&user_mcp, r#"{"mcpServers":{"user":{"command":"user"}}}"#).unwrap();
        let config = Config {
            mcp_config_path: Some(user_mcp.display().to_string()),
            ..Config::default()
        };
        let mut server = server_over_config(config, store);

        let result = response(
            server
                .handle_request(
                    "session/new",
                    json!({
                        "cwd": tmp.path(),
                        "mcpServers": [{
                            "type": "stdio",
                            "name": "client",
                            "command": "client",
                            "args": [],
                            "env": [],
                        }],
                    }),
                    Some(json!(1)),
                    sink(),
                )
                .await,
        );
        let session_id = result["sessionId"].as_str().unwrap();
        let path = {
            let sessions = lock_sessions(&server.shared.sessions);
            sessions[session_id]
                .mcp_config_path
                .clone()
                .expect("client servers write a session config")
        };
        let merged: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(merged["servers"]["user"]["command"], "user");
        assert_eq!(merged["servers"]["client"]["command"], "client");
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn new_session_reports_the_model_and_auto_is_selectable() {
        let (_tmp, store) = temp_store();
        let mut server = server_over(store);
        let result = response(
            server
                .handle_request(
                    "session/new",
                    json!({ "cwd": "/tmp" }),
                    Some(json!(1)),
                    sink(),
                )
                .await,
        );

        assert_eq!(result["models"]["currentModelId"], "test-model");
        let models = result["models"]["availableModels"].as_array().unwrap();
        assert!(models.iter().any(|m| m["modelId"] == "test-model"));
        assert!(models.iter().any(|m| m["modelId"] == "auto"));

        assert_eq!(result["modes"]["currentModeId"], "agent");
        let modes = result["modes"]["availableModes"].as_array().unwrap();
        assert!(modes.iter().any(|mode| mode["id"] == "agent"));
        assert!(modes.iter().any(|mode| mode["id"] == "plan"));
        assert!(
            !modes.iter().any(|mode| mode["id"] == "yolo"),
            "an auto-approving mode is not offered over ACP"
        );
    }

    #[tokio::test]
    async fn set_mode_updates_the_session_and_notifies_the_client() {
        let (tmp, store) = temp_store();
        let mut server = server_over(store);
        let cwd = tmp.path().join("proj");
        open_session(&mut server, "acp-mode", &cwd);
        let writer = sink();

        let result = response(
            server
                .handle_request(
                    "session/set_mode",
                    json!({ "sessionId": "acp-mode", "modeId": "plan" }),
                    Some(json!(1)),
                    writer.clone(),
                )
                .await,
        );
        assert_eq!(result, json!({}));

        assert_eq!(
            lock_sessions(&server.shared.sessions)["acp-mode"].mode,
            AppMode::Plan
        );
        let updates = written_lines(&writer).await;
        assert!(updates.iter().any(|line| {
            line["params"]["update"]["sessionUpdate"] == "current_mode_update"
                && line["params"]["update"]["currentModeId"] == "plan"
        }));
    }

    #[tokio::test]
    async fn set_mode_refuses_an_unknown_mode() {
        let (tmp, store) = temp_store();
        let mut server = server_over(store);
        let cwd = tmp.path().join("proj");
        open_session(&mut server, "acp-mode", &cwd);

        let err = server
            .handle_request(
                "session/set_mode",
                json!({ "sessionId": "acp-mode", "modeId": "yolo" }),
                Some(json!(1)),
                sink(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, -32602);
    }

    #[tokio::test]
    async fn a_plan_session_sends_plan_mode_with_its_prompt() {
        let (tmp, store) = temp_store();
        let mut server = server_over(store);
        let cwd = tmp.path().join("proj");
        open_session(&mut server, "acp-plan", &cwd);
        let mut mock = crate::core::engine::mock_engine_handle();
        {
            let mut sessions = lock_sessions(&server.shared.sessions);
            let session = sessions.get_mut("acp-plan").expect("session");
            session.engine = Some(mock.handle.clone());
            session.mode = AppMode::Plan;
        }

        server
            .spawn_prompt(
                Some(json!(1)),
                json!({
                    "sessionId": "acp-plan",
                    "prompt": [{ "type": "text", "text": "outline the change" }],
                }),
                sink(),
            )
            .expect("prompt accepted");

        let op = tokio::time::timeout(std::time::Duration::from_secs(2), mock.rx_op.recv())
            .await
            .expect("the prompt op arrives")
            .expect("op channel open");
        match op {
            Op::SendMessage { mode, .. } => assert_eq!(mode, AppMode::Plan),
            other => panic!("expected SendMessage, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn set_model_switches_the_live_session_and_its_saved_record() {
        let (tmp, store) = temp_store();
        let cwd = tmp.path().join("proj");
        let saved = create_saved_session_with_id_and_mode(
            "sess-model".to_string(),
            &[text("user", "q"), text("assistant", "a")],
            "old-model",
            &cwd,
            0,
            None,
            None,
        );
        store.save_session(&saved).unwrap();
        let mut server = server_over(store);
        let writer = sink();

        server
            .handle_request(
                "session/resume",
                json!({ "sessionId": "sess-model" }),
                Some(json!(1)),
                writer.clone(),
            )
            .await
            .unwrap();
        let updated = response(
            server
                .handle_request(
                    "session/set_model",
                    json!({ "sessionId": "sess-model", "modelId": "new-model" }),
                    Some(json!(2)),
                    writer.clone(),
                )
                .await,
        );
        assert_eq!(updated, json!({}));

        {
            let sessions = lock_sessions(&server.shared.sessions);
            assert_eq!(sessions["sess-model"].model, "new-model");
        }
        let saved = server.store.load_session("sess-model").unwrap();
        assert_eq!(saved.metadata.model, "new-model");
    }

    #[tokio::test]
    async fn set_model_refuses_an_unknown_session() {
        let (_tmp, store) = temp_store();
        let mut server = server_over(store);
        let err = server
            .handle_request(
                "session/set_model",
                json!({ "sessionId": "nope", "modelId": "m" }),
                Some(json!(1)),
                sink(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, -32602);
    }

    #[tokio::test]
    async fn session_new_advertises_the_compact_command() {
        let (_tmp, store) = temp_store();
        let mut server = server_over(store);
        let writer = sink();
        server
            .handle_request(
                "session/new",
                json!({ "cwd": "/tmp" }),
                Some(json!(1)),
                writer.clone(),
            )
            .await
            .unwrap();

        let lines = written_lines(&writer).await;
        let update = lines
            .iter()
            .find(|line| line["params"]["update"]["sessionUpdate"] == "available_commands_update")
            .expect("the command catalog is advertised");
        let commands = update["params"]["update"]["availableCommands"]
            .as_array()
            .unwrap();
        assert!(commands.iter().any(|command| command["name"] == "compact"));
    }

    #[test]
    fn only_an_exact_compact_prompt_compacts() {
        assert!(is_compact_prompt("/compact"));
        assert!(is_compact_prompt("  /compact\n"));
        assert!(!is_compact_prompt("/compact please keep the goals"));
        assert!(!is_compact_prompt("/compactx"));
    }

    #[tokio::test]
    async fn a_compact_prompt_sends_the_compaction_op() {
        let (tmp, store) = temp_store();
        let mut server = server_over(store);
        let cwd = tmp.path().join("proj");
        open_session(&mut server, "acp-compact", &cwd);
        let mut mock = crate::core::engine::mock_engine_handle();
        {
            let mut sessions = lock_sessions(&server.shared.sessions);
            sessions.get_mut("acp-compact").expect("session").engine = Some(mock.handle.clone());
        }

        server
            .spawn_prompt(
                Some(json!(1)),
                json!({
                    "sessionId": "acp-compact",
                    "prompt": [{ "type": "text", "text": "/compact" }],
                }),
                sink(),
            )
            .expect("prompt accepted");

        let op = tokio::time::timeout(std::time::Duration::from_secs(2), mock.rx_op.recv())
            .await
            .expect("the compaction op arrives")
            .expect("op channel open");
        assert!(matches!(op, Op::CompactContext));
        assert!(
            lock_sessions(&server.shared.sessions)["acp-compact"].compact_prompt_live,
            "the prompt slot waits on the compaction, not a model turn"
        );
    }

    #[tokio::test]
    async fn compaction_completion_resolves_the_compact_prompt() {
        let (tmp, store) = temp_store();
        let mut server = server_over(store);
        let cwd = tmp.path().join("proj");
        open_session(&mut server, "acp-compact-done", &cwd);
        let mock = crate::core::engine::mock_engine_handle();
        let writer = sink();
        let (slot_tx, slot_rx) = oneshot::channel::<PromptOutcome>();
        {
            let mut sessions = lock_sessions(&server.shared.sessions);
            let session = sessions.get_mut("acp-compact-done").expect("session");
            session.engine = Some(mock.handle.clone());
            session.pending_prompt = Some(slot_tx);
            session.compact_prompt_live = true;
        }
        let pump = tokio::spawn(pump_events(
            mock.handle.clone(),
            server.shared.clone(),
            "acp-compact-done".to_string(),
            writer.clone(),
        ));

        mock.tx_event
            .send(Event::CompactionCompleted {
                id: "compact_1".to_string(),
                auto: false,
                message: "Compaction complete: 4 → 2 messages".to_string(),
                messages_before: Some(4),
                messages_after: Some(2),
            })
            .await
            .expect("event channel");

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), slot_rx)
            .await
            .expect("the prompt resolves")
            .expect("slot channel open");
        assert_eq!(outcome.status, TurnOutcomeStatus::Completed);
        let lines = written_lines(&writer).await;
        assert!(lines.iter().any(|line| {
            line["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
                && line["params"]["update"]["content"]["text"]
                    == "Compaction complete: 4 → 2 messages"
        }));
        pump.abort();
    }

    #[tokio::test]
    async fn resume_replays_text_turns_and_takes_the_saved_workspace() {
        let (tmp, store) = temp_store();
        let cwd = tmp.path().join("proj");
        std::fs::create_dir_all(&cwd).unwrap();
        let messages = vec![
            text("user", "q1"),
            text("assistant", "a1"),
            tool_only_assistant(),
            tool_result(),
            text("user", "q2"),
        ];
        let saved = create_saved_session_with_id_and_mode(
            "sess-replay".to_string(),
            &messages,
            "m",
            &cwd,
            0,
            None,
            None,
        );
        store.save_session(&saved).unwrap();

        let mut server = server_over(store);
        let writer = sink();

        let dispatch = server
            .handle_request(
                "session/resume",
                json!({ "sessionId": "sess-replay" }),
                Some(json!(3)),
                writer.clone(),
            )
            .await;
        let result = response(dispatch);
        assert_eq!(result["models"]["currentModelId"], "m");
        assert!(
            result["models"]["availableModels"]
                .as_array()
                .is_some_and(|models| models.iter().any(|m| m["modelId"] == "auto")),
            "auto stays selectable"
        );

        let updates = written_lines(&writer).await;
        let replay: Vec<&Value> = updates
            .iter()
            .filter(|u| u["params"]["update"]["sessionUpdate"] != "available_commands_update")
            .collect();
        let kinds: Vec<&str> = replay
            .iter()
            .filter_map(|u| u["params"]["update"]["sessionUpdate"].as_str())
            .collect();
        assert_eq!(
            kinds,
            [
                "user_message_chunk",
                "agent_message_chunk",
                "tool_call",
                "tool_call_update",
                "user_message_chunk"
            ],
            "text, tool calls, and tool results replay in order"
        );
        assert!(
            updates
                .iter()
                .any(|u| { u["params"]["update"]["sessionUpdate"] == "available_commands_update" }),
            "a resumed session advertises the command catalog too"
        );
        assert_eq!(replay[1]["params"]["update"]["content"]["text"], "a1");
        assert!(
            replay
                .iter()
                .all(|u| u["params"]["_meta"]["isReplay"] == true),
            "loaded history is marked as replay, not live output"
        );
        assert_eq!(replay[2]["params"]["update"]["toolCallId"], "call-1");
        assert_eq!(replay[2]["params"]["update"]["kind"], "read");
        assert_eq!(replay[2]["params"]["update"]["status"], "in_progress");
        assert_eq!(replay[3]["params"]["update"]["status"], "completed");
        assert_eq!(
            replay[3]["params"]["update"]["content"][0]["content"]["text"],
            "fn main() {}"
        );
        assert!(
            updates
                .iter()
                .all(|u| u["params"]["sessionId"] == "sess-replay")
        );

        {
            let sessions = lock_sessions(&server.shared.sessions);
            let session = &sessions["sess-replay"];
            assert_eq!(
                session.history.len(),
                5,
                "tool turns stay in the history the engine syncs in"
            );
            assert_eq!(session.workspace, cwd);
            assert!(
                session.engine.is_none(),
                "the engine is created at the next prompt"
            );
        }

        // The protocol's v1 name answers the same way.
        let alias = server
            .handle_request(
                "session/load",
                json!({ "sessionId": "sess-replay" }),
                Some(json!(4)),
                writer.clone(),
            )
            .await;
        assert_eq!(response(alias)["models"]["currentModelId"], "m");
    }

    #[tokio::test]
    async fn resume_of_an_unknown_session_is_invalid_params() {
        let (_tmp, store) = temp_store();
        let mut server = server_over(store);
        let writer = sink();

        let err = server
            .handle_request(
                "session/resume",
                json!({ "sessionId": "nope" }),
                Some(json!(5)),
                writer.clone(),
            )
            .await
            .unwrap_err();

        assert_eq!(err.code, -32602);
        assert!(err.message.contains("nope"), "{}", err.message);
    }

    #[tokio::test]
    async fn a_second_prompt_while_one_is_in_flight_is_refused() {
        let (tmp, store) = temp_store();
        let mut server = server_over(store);
        let cwd = tmp.path().join("proj");
        open_session(&mut server, "acp-busy", &cwd);

        // Reserve the prompt slot directly, as spawn_prompt does; no engine
        // is needed to test the one-prompt-per-session rule.
        let (tx, _rx) = oneshot::channel();
        lock_sessions(&server.shared.sessions)
            .get_mut("acp-busy")
            .expect("session opened")
            .pending_prompt = Some(tx);

        let err = server
            .handle_request(
                "session/prompt",
                json!({ "sessionId": "acp-busy", "prompt": "again" }),
                Some(json!(1)),
                sink(),
            )
            .await
            .unwrap_err();

        assert_eq!(err.code, -32602);
        assert!(err.message.contains("in flight"), "{}", err.message);
    }

    #[tokio::test]
    async fn close_forgets_the_live_session_and_keeps_the_record() {
        let (tmp, store) = temp_store();
        let mut server = server_over(store.clone());
        let writer = sink();
        let cwd = tmp.path().join("proj");
        let created = response(
            server
                .handle_request(
                    "session/new",
                    json!({ "cwd": cwd.display().to_string() }),
                    Some(json!(1)),
                    writer.clone(),
                )
                .await,
        );
        let id = created["sessionId"].as_str().unwrap().to_string();
        persist_turn(
            &store,
            &id,
            &cwd,
            "test-model",
            &[text("user", "hi"), text("assistant", "yo")],
            3,
            None,
        )
        .unwrap();

        let closed = response(
            server
                .handle_request(
                    "session/close",
                    json!({ "sessionId": id }),
                    Some(json!(2)),
                    writer.clone(),
                )
                .await,
        );
        assert_eq!(closed, json!(null));
        assert!(lock_sessions(&server.shared.sessions).is_empty());
        assert_eq!(
            store.list_sessions().unwrap().len(),
            1,
            "close is not delete"
        );
    }

    #[tokio::test]
    async fn delete_removes_the_live_session_and_its_record() {
        let (tmp, store) = temp_store();
        let mut server = server_over(store.clone());
        let writer = sink();
        let cwd = tmp.path().join("proj");
        let created = response(
            server
                .handle_request(
                    "session/new",
                    json!({ "cwd": cwd.display().to_string() }),
                    Some(json!(1)),
                    writer.clone(),
                )
                .await,
        );
        let id = created["sessionId"].as_str().unwrap().to_string();
        persist_turn(
            &store,
            &id,
            &cwd,
            "test-model",
            &[text("user", "hi"), text("assistant", "yo")],
            3,
            None,
        )
        .unwrap();

        let deleted = response(
            server
                .handle_request(
                    "session/delete",
                    json!({ "sessionId": id.clone() }),
                    Some(json!(2)),
                    writer.clone(),
                )
                .await,
        );
        assert_eq!(deleted, json!({}));
        assert!(lock_sessions(&server.shared.sessions).is_empty());
        assert!(
            store.load_session(&id).is_err(),
            "delete removes the saved record too"
        );
    }

    #[tokio::test]
    async fn delete_is_idempotent_for_an_unknown_session() {
        let (_tmp, store) = temp_store();
        let mut server = server_over(store);
        let deleted = response(
            server
                .handle_request(
                    "session/delete",
                    json!({ "sessionId": "never-existed" }),
                    Some(json!(1)),
                    sink(),
                )
                .await,
        );
        assert_eq!(deleted, json!({}));
    }

    #[tokio::test]
    async fn fork_copies_the_source_transcript_into_a_new_live_session() {
        let (tmp, store) = temp_store();
        let cwd = tmp.path().join("proj");
        let saved = create_saved_session_with_id_and_mode(
            "src".to_string(),
            &[text("user", "q"), text("assistant", "a")],
            "m",
            &cwd,
            0,
            None,
            None,
        );
        store.save_session(&saved).unwrap();
        let mut server = server_over(store.clone());

        let result = response(
            server
                .handle_request(
                    "session/fork",
                    json!({ "sessionId": "src", "cwd": cwd.display().to_string() }),
                    Some(json!(1)),
                    sink(),
                )
                .await,
        );
        let forked = result["sessionId"].as_str().unwrap().to_string();
        assert_ne!(forked, "src");
        assert_eq!(result["models"]["currentModelId"], "m");
        {
            let sessions = lock_sessions(&server.shared.sessions);
            let session = &sessions[&forked];
            assert_eq!(session.history.len(), 2);
            assert_eq!(session.model, "m");
            assert!(session.engine.is_none(), "the fork's engine is lazy");
        }
        assert!(
            store.load_session("src").is_ok(),
            "the source record stays untouched"
        );
    }

    #[tokio::test]
    async fn fork_refuses_an_unknown_source() {
        let (_tmp, store) = temp_store();
        let mut server = server_over(store);
        let err = server
            .handle_request(
                "session/fork",
                json!({ "sessionId": "nope" }),
                Some(json!(1)),
                sink(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, -32602);
    }

    #[tokio::test]
    async fn session_update_is_protocol_clean_single_line_json() {
        let mut out = Vec::new();

        write_session_update(
            &mut out,
            "sess_1",
            chunk_update("agent_message_chunk", "hello\nworld".to_string()),
        )
        .await
        .expect("write update");

        let line = String::from_utf8(out).expect("utf8");
        assert_eq!(line.lines().count(), 1);
        let value: Value = serde_json::from_str(line.trim()).expect("json");
        assert_eq!(value["method"], "session/update");
        assert_eq!(value["params"]["sessionId"], "sess_1");
        assert_eq!(
            value["params"]["update"]["sessionUpdate"],
            "agent_message_chunk"
        );
        assert_eq!(value["params"]["update"]["content"]["text"], "hello\nworld");
    }

    #[tokio::test]
    async fn jsonrpc_result_stringifies_numeric_ids_for_zed_acp() {
        let mut out = Vec::new();

        write_jsonrpc_result(&mut out, json!(1), json!({"ok": true}))
            .await
            .expect("write result");

        let line = String::from_utf8(out).expect("utf8");
        let value: Value = serde_json::from_str(line.trim()).expect("json");
        assert_eq!(value["id"], "1");
        assert_eq!(value["result"], json!({"ok": true}));
    }

    #[tokio::test]
    async fn jsonrpc_error_keeps_absent_id_null() {
        let mut out = Vec::new();

        write_jsonrpc_error(&mut out, None, -32700, "invalid json")
            .await
            .expect("write error");

        let line = String::from_utf8(out).expect("utf8");
        let value: Value = serde_json::from_str(line.trim()).expect("json");
        assert_eq!(value["id"], Value::Null);
        assert_eq!(value["error"]["code"], -32700);
    }

    /// Drain what the sink writer has collected so far.
    async fn take_lines(writer: &SharedWriter<Vec<u8>>) -> Vec<Value> {
        let mut bytes = writer.lock().await;
        let text = String::from_utf8(std::mem::take(&mut *bytes)).expect("utf8");
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("each line is json"))
            .collect()
    }

    fn pick_one_request() -> UserInputRequest {
        use codesmith_agent_runtime::user_input::{UserInputOption, UserInputQuestion};
        UserInputRequest {
            questions: vec![UserInputQuestion {
                header: "Pick one".to_string(),
                id: "q1".to_string(),
                question: "Which option?".to_string(),
                options: vec![
                    UserInputOption {
                        label: "Yes".to_string(),
                        description: "take it".to_string(),
                    },
                    UserInputOption {
                        label: "No".to_string(),
                        description: "leave it".to_string(),
                    },
                ],
            }],
        }
    }

    #[test]
    fn elicitation_schema_asks_each_question_as_a_required_enum() {
        let schema = elicitation_schema(&pick_one_request());
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["q1"]["title"], "Pick one");
        assert_eq!(schema["properties"]["q1"]["enum"], json!(["Yes", "No"]));
        assert_eq!(schema["required"], json!(["q1"]));
    }

    #[test]
    fn elicitation_response_requires_an_offered_option() {
        let request = pick_one_request();
        let accepted = json!({
            "result": { "action": "accept", "content": { "q1": "Yes" } }
        });
        let answer = elicitation_response(&accepted, &request).expect("accepted answer");
        assert_eq!(answer.answers.len(), 1);
        assert_eq!(answer.answers[0].label, "Yes");

        for refused in [
            json!({"result": {"action": "decline"}}),
            json!({"result": {"action": "cancel"}}),
            json!({"result": {"action": "accept", "content": {}}}),
            json!({"result": {"action": "accept", "content": {"q1": "Maybe"}}}),
            json!({"error": {"code": -1, "message": "dismissed"}}),
        ] {
            assert!(
                elicitation_response(&refused, &request).is_none(),
                "{refused}"
            );
        }
    }

    #[tokio::test]
    async fn initialize_records_form_elicitation_support() {
        let (_tmp, store) = temp_store();
        let mut server = server_over(store);
        server
            .handle_request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": { "elicitation": { "form": {} } },
                }),
                Some(json!(1)),
                sink(),
            )
            .await
            .unwrap();
        assert!(server.shared.elicitation_form.load(Ordering::SeqCst));

        // A client without the capability (or a later bare initialize)
        // turns it off again.
        server
            .handle_request(
                "initialize",
                json!({ "protocolVersion": 1, "clientCapabilities": {} }),
                Some(json!(2)),
                sink(),
            )
            .await
            .unwrap();
        assert!(!server.shared.elicitation_form.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn ask_user_input_round_trips_an_accepted_form() {
        let shared = AcpShared::default();
        let writer = sink();
        let request = pick_one_request();
        let task = {
            let shared = shared.clone();
            let writer = writer.clone();
            tokio::spawn(async move {
                ask_user_input(&shared, &writer, "sess", "call-1", &request).await
            })
        };

        let line = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let lines = written_lines(&writer).await;
                if let Some(line) = lines.first() {
                    return line.clone();
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the elicitation request is written");
        assert_eq!(line["method"], "elicitation/create");
        assert_eq!(line["params"]["sessionId"], "sess");
        assert_eq!(line["params"]["mode"], "form");

        let response = json!({
            "jsonrpc": "2.0",
            "id": line["id"].clone(),
            "result": { "action": "accept", "content": { "q1": "No" } },
        });
        assert!(route_client_response(&shared, &response));

        let answer = task.await.unwrap().expect("an accepted answer");
        assert_eq!(answer.answers[0].label, "No");
    }

    #[test]
    fn permission_responses_map_fail_closed() {
        let allow =
            json!({"result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}}});
        assert_eq!(permission_from_response(&allow), Permission::Allow);
        let always =
            json!({"result": {"outcome": {"outcome": "selected", "optionId": "allow_always"}}});
        assert_eq!(permission_from_response(&always), Permission::AllowAlways);
        for refused in [
            json!({"result": {"outcome": {"outcome": "cancelled"}}}),
            json!({"result": {"outcome": {"outcome": "selected", "optionId": "mystery"}}}),
            json!({"error": {"code": -1, "message": "user dismissed"}}),
            json!({"result": {}}),
        ] {
            assert_eq!(
                permission_from_response(&refused),
                Permission::Deny,
                "{refused}"
            );
        }
    }

    #[test]
    fn a_client_response_reaches_its_waiter() {
        let shared = AcpShared::default();
        let (tx, mut rx) = oneshot::channel();
        lock_waiters(&shared.request_waiters).insert("perm-7".to_string(), tx);

        let response = json!({"jsonrpc": "2.0", "id": "perm-7", "result": {"outcome": {}}});
        assert!(route_client_response(&shared, &response));
        assert_eq!(
            rx.try_recv().expect("the response was delivered"),
            response,
            "the waiter sees the whole response object"
        );
        assert!(
            !route_client_response(&shared, &response),
            "the waiter is gone once answered"
        );
        assert!(
            !route_client_response(&shared, &json!({"result": {}})),
            "no id"
        );
    }

    /// The permission round-trip without an engine: the request goes out on
    /// the wire, the client's response comes back through the read loop's
    /// router, and a client that never answers is refused at the deadline.
    #[tokio::test]
    async fn ask_permission_round_trips_and_times_out() {
        let shared = AcpShared::default();
        let writer = sink();
        let tool_call = json!({"toolCallId": "call-1", "title": "write_file", "kind": "edit"});

        let ask = tokio::spawn({
            let shared = shared.clone();
            let writer = writer.clone();
            let tool_call = tool_call.clone();
            async move {
                ask_permission_within(
                    &shared,
                    &writer,
                    "sess-1",
                    tool_call,
                    permission_options(),
                    std::time::Duration::from_secs(5),
                )
                .await
            }
        });

        // Read the request the server wrote, answer it as the client would.
        // Bounded: a request that never reaches the wire must fail, not hang.
        let request = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let lines = take_lines(&writer).await;
                if let Some(line) = lines.into_iter().find(|line| {
                    line.get("method").and_then(Value::as_str) == Some("session/request_permission")
                }) {
                    break line;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the permission request must reach the wire");
        assert_eq!(request["params"]["sessionId"], "sess-1");
        assert_eq!(request["params"]["toolCall"], tool_call);
        assert!(
            !request["params"]["options"]
                .as_array()
                .expect("options offered")
                .is_empty()
        );
        let answer = json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}}
        });
        assert!(route_client_response(&shared, &answer));
        assert_eq!(ask.await.expect("task"), Permission::Allow);

        // No answer inside the deadline: refused.
        let denied = ask_permission_within(
            &shared,
            &sink(),
            "sess-1",
            tool_call,
            permission_options(),
            std::time::Duration::from_millis(10),
        )
        .await;
        assert_eq!(denied, Permission::Deny);
    }

    // === Round 11 TODO-74 — turn-scoped prompt outcome ======================

    /// Drive the pump with hand-made events over a mock engine and report
    /// whether the reserved slot resolved (and with what status).
    async fn pump_scenario(events: Vec<Event>) -> Option<PromptOutcome> {
        pump_scenario_with_slot_after(events, 0).await.0
    }

    /// Same, but the prompt slot is reserved only after the pump has
    /// consumed the first `split` events (modeling a prompt arriving mid-
    /// turn: the running turn's `TurnStarted` precedes the reservation).
    /// Also hands back the writer the pump streamed into: every
    /// notification is written before the `TurnComplete` that resolves the
    /// slot, so the writer is complete once the outcome is in.
    async fn pump_scenario_with_slot_after(
        events: Vec<Event>,
        split: usize,
    ) -> (Option<PromptOutcome>, SharedWriter<Vec<u8>>) {
        let (tmp, store) = temp_store();
        let mut server = server_over(store);
        let cwd = tmp.path().join("proj");
        open_session(&mut server, "acp-t74", &cwd);
        let mock = crate::core::engine::mock_engine_handle();
        {
            let mut sessions = lock_sessions(&server.shared.sessions);
            sessions.get_mut("acp-t74").expect("session opened").engine = Some(mock.handle.clone());
        }
        let (slot_tx, slot_rx) = oneshot::channel::<PromptOutcome>();
        let mut slot_tx = Some(slot_tx);
        let shared = server.shared.clone();
        let install_slot = |slot: &mut Option<oneshot::Sender<PromptOutcome>>| {
            lock_sessions(&shared.sessions)
                .get_mut("acp-t74")
                .expect("session")
                .pending_prompt = slot.take();
        };
        if split == 0 {
            install_slot(&mut slot_tx);
        }

        let writer = sink();
        let pump = tokio::spawn(pump_events(
            mock.handle.clone(),
            server.shared.clone(),
            "acp-t74".to_string(),
            writer.clone(),
        ));
        for (index, event) in events.into_iter().enumerate() {
            if index == split && split != 0 {
                // One beat so the pump consumes the earlier events first —
                // the ordering the scenario is about (the split == 0 case
                // installed the slot before the pump started).
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                install_slot(&mut slot_tx);
            }
            mock.tx_event.send(event).await.expect("event channel");
        }
        // Give the pump a beat to (wrongly) resolve the slot, if it would.
        let settled = tokio::time::timeout(std::time::Duration::from_millis(150), slot_rx).await;
        pump.abort();
        (
            settled
                .map(|resolved| resolved.expect("slot channel open"))
                .ok(),
            writer,
        )
    }

    fn completed_turn() -> Event {
        Event::TurnComplete {
            usage: Default::default(),
            status: TurnOutcomeStatus::Completed,
            error: None,
            tool_catalog: None,
            base_url: None,
            reported_model: None,
            failed_attempts: Vec::new(),
        }
    }

    /// An engine-synthesized turn (idle wake / goal round) completing
    /// between the prompt and its own turn must NOT resolve the prompt —
    /// the old first-TurnComplete-wins resolution completed it early.
    #[tokio::test]
    async fn a_synthesized_turn_does_not_complete_a_pending_prompt() {
        let outcome = pump_scenario(vec![
            Event::TurnStarted {
                turn_id: "wake-1".to_string(),
                synthesized: true,
            },
            completed_turn(),
            Event::TurnStarted {
                turn_id: "real-1".to_string(),
                synthesized: false,
            },
        ])
        .await;
        assert!(
            outcome.is_none(),
            "the synthesized turn's completion must not resolve the prompt"
        );
    }

    /// The prompt resolves on the TurnComplete of the real turn that started
    /// after its slot was reserved.
    #[tokio::test]
    async fn the_prompt_resolves_on_its_own_turn() {
        let outcome = pump_scenario(vec![
            Event::TurnStarted {
                turn_id: "real-1".to_string(),
                synthesized: false,
            },
            completed_turn(),
        ])
        .await;
        let outcome = outcome.expect("the prompt's own turn resolves it");
        assert_eq!(outcome.status, TurnOutcomeStatus::Completed);
    }

    /// A real turn that was already running when the prompt arrived is not
    /// the prompt's either — only a turn started after the slot resolves it.
    #[tokio::test]
    async fn a_turn_started_before_the_prompt_does_not_resolve_it() {
        let events = vec![
            Event::TurnStarted {
                turn_id: "old-1".to_string(),
                synthesized: false,
            },
            completed_turn(),
            Event::TurnStarted {
                turn_id: "real-1".to_string(),
                synthesized: false,
            },
        ];
        let outcome = pump_scenario_with_slot_after(events, 1).await.0;
        assert!(
            outcome.is_none(),
            "a turn that started before the prompt is not the prompt's turn"
        );
    }

    // === protocol encode/decode and pure mapping ============================

    /// The negotiated version is the client's capped at ours; a client that
    /// omits the field hears our version.
    #[test]
    fn initialize_version_is_capped_at_the_server_version() {
        assert_eq!(initialize_result(None, false)["protocolVersion"], json!(1));
        assert_eq!(
            initialize_result(Some(5), false)["protocolVersion"],
            json!(1)
        );
        assert_eq!(
            initialize_result(Some(1), false)["protocolVersion"],
            json!(1)
        );
    }

    #[test]
    fn extract_prompt_text_accepts_string_and_rejects_empty_block_lists() {
        assert_eq!(
            extract_prompt_text(Some(&json!("plain text"))),
            Some("plain text".to_string())
        );
        // Blocks that carry no text produce no prompt text at all.
        assert_eq!(
            extract_prompt_text(Some(&json!([{ "type": "image", "data": "…" }]))),
            None
        );
        assert_eq!(extract_prompt_text(None), None);
        assert_eq!(extract_prompt_text(Some(&json!(42))), None);
    }

    #[test]
    fn content_blocks_read_both_resource_link_spellings() {
        // The v1 camelCase alias must resolve like the snake_case form.
        let camel = json!([{ "type": "resourceLink", "uri": "file:///tmp/a.rs" }]);
        assert_eq!(
            extract_prompt_text(Some(&camel)),
            Some("@file:///tmp/a.rs".to_string())
        );
        // A resource with no text falls back to its uri as a link.
        let bare = json!([{ "type": "resource", "resource": { "uri": "file:///tmp/b.rs" } }]);
        assert_eq!(
            extract_prompt_text(Some(&bare)),
            Some("@file:///tmp/b.rs".to_string())
        );
        // A resource's own uri is found through the `/resource/uri`
        // pointer shape when it carries no text of its own.
        let nested = json!([{ "type": "resource", "resource": { "uri": "file:///c.rs" } }]);
        assert_eq!(
            extract_prompt_text(Some(&nested)),
            Some("@file:///c.rs".to_string())
        );
    }

    #[tokio::test]
    async fn jsonrpc_response_ids_keep_strings_and_stringify_the_rest() {
        let mut out = Vec::new();
        write_jsonrpc_result(&mut out, json!("zed-1"), json!(null))
            .await
            .expect("write");
        let line = String::from_utf8(out).expect("utf8");
        let value: Value = serde_json::from_str(line.trim()).expect("json");
        assert_eq!(value["id"], "zed-1", "string ids stay strings");

        let mut out = Vec::new();
        write_jsonrpc_error(&mut out, Some(json!(true)), -1, "x")
            .await
            .expect("write");
        let line = String::from_utf8(out).expect("utf8");
        let value: Value = serde_json::from_str(line.trim()).expect("json");
        assert_eq!(value["id"], "true", "non-string ids are stringified");
    }

    /// The prompt is answered per outcome: success and interruption map to
    /// ACP stop reasons, a failure to a JSON-RPC error carrying the cause.
    #[tokio::test]
    async fn answer_completed_prompt_maps_every_outcome() {
        // No id (a notification-shaped prompt): nothing is written.
        answer_completed_prompt(
            &mut Vec::new(),
            None,
            &PromptOutcome {
                status: TurnOutcomeStatus::Completed,
                error: None,
                tokens: 0,
            },
        )
        .await
        .expect("no id, no reply");

        for (status, stop_reason) in [
            (TurnOutcomeStatus::Completed, "end_turn"),
            (TurnOutcomeStatus::Interrupted, "cancelled"),
        ] {
            let mut out = Vec::new();
            answer_completed_prompt(
                &mut out,
                Some(json!(9)),
                &PromptOutcome {
                    status,
                    error: None,
                    tokens: 7,
                },
            )
            .await
            .expect("write");
            let value: Value =
                serde_json::from_str(String::from_utf8(out).expect("utf8").trim()).expect("json");
            assert_eq!(value["id"], "9");
            assert_eq!(value["result"]["stopReason"], stop_reason);
        }

        let mut out = Vec::new();
        answer_completed_prompt(
            &mut out,
            Some(json!(10)),
            &PromptOutcome {
                status: TurnOutcomeStatus::Failed,
                error: Some("rate limited".to_string()),
                tokens: 0,
            },
        )
        .await
        .expect("write");
        let value: Value =
            serde_json::from_str(String::from_utf8(out).expect("utf8").trim()).expect("json");
        assert_eq!(value["error"]["code"], -32603);
        assert_eq!(value["error"]["message"], "rate limited");
    }

    #[tokio::test]
    async fn prompt_requests_validate_session_id_and_prompt_text() {
        let (_tmp, store) = temp_store();
        let mut server = server_over(store);
        let writer = sink();

        let missing_id = server
            .handle_request(
                "session/prompt",
                json!({ "prompt": "hi" }),
                Some(json!(1)),
                writer.clone(),
            )
            .await
            .unwrap_err();
        assert_eq!(missing_id.code, -32602);
        assert!(
            missing_id.message.contains("sessionId"),
            "{}",
            missing_id.message
        );

        let unknown = server
            .handle_request(
                "session/prompt",
                json!({ "sessionId": "ghost", "prompt": "hi" }),
                Some(json!(2)),
                writer.clone(),
            )
            .await
            .unwrap_err();
        assert!(
            unknown.message.contains("unknown sessionId"),
            "{}",
            unknown.message
        );

        let blank = server
            .handle_request(
                "session/prompt",
                json!({ "sessionId": "ghost", "prompt": "   " }),
                Some(json!(3)),
                writer,
            )
            .await
            .unwrap_err();
        assert!(
            blank.message.contains("text or an image"),
            "a whitespace-only prompt is empty: {}",
            blank.message
        );
    }

    #[tokio::test]
    async fn unknown_methods_and_missing_close_ids_are_protocol_errors() {
        let (_tmp, store) = temp_store();
        let mut server = server_over(store);
        let writer = sink();

        let unknown = server
            .handle_request("session/nothing", json!({}), Some(json!(1)), writer.clone())
            .await
            .unwrap_err();
        assert_eq!(unknown.code, -32601);
        assert!(unknown.message.contains("session/nothing"));

        let missing = server
            .handle_request("session/close", json!({}), Some(json!(2)), writer)
            .await
            .unwrap_err();
        assert_eq!(missing.code, -32602);
        assert!(missing.message.contains("sessionId is required"));
    }

    /// `session/cancel` reaches the live engine's cancel path; the saved
    /// record and the session entry are untouched.
    #[tokio::test]
    async fn cancel_session_cancels_the_live_engine_only() {
        let (tmp, store) = temp_store();
        let mut server = server_over(store);
        let cwd = tmp.path().join("proj");
        open_session(&mut server, "acp-cancel", &cwd);
        let mock = crate::core::engine::mock_engine_handle();
        {
            let mut sessions = lock_sessions(&server.shared.sessions);
            sessions.get_mut("acp-cancel").expect("session").engine = Some(mock.handle.clone());
        }

        server.cancel_session("acp-cancel");

        assert!(
            mock.cancel_token.is_cancelled(),
            "the engine's shared cancel token must fire"
        );
        assert!(
            lock_sessions(&server.shared.sessions).contains_key("acp-cancel"),
            "cancel is not close — the session stays live"
        );
    }

    /// `session/cancel` that arrives before the prompt's turn can start —
    /// the engine is created lazily at the first prompt — used to be a
    /// no-op answered with success, and the cancelled turn ran to the end.
    #[tokio::test]
    async fn a_cancel_before_the_turn_starts_is_honoured_at_the_send_point() {
        let (tmp, store) = temp_store();
        let mut server = server_over(store);
        open_session(&mut server, "acp-early", &tmp.path().join("proj"));
        let mut mock = crate::core::engine::mock_engine_handle();
        let (_tx, rx) = oneshot::channel::<PromptOutcome>();
        let generation = {
            let mut sessions = lock_sessions(&server.shared.sessions);
            let session = sessions.get_mut("acp-early").expect("session");
            session.engine = Some(mock.handle.clone());
            session.pending_prompt = Some(oneshot::channel().0);
            session.prompt_generation += 1;
            session.prompt_generation
        };

        server.cancel_session("acp-early");

        // Without the latch the turn was sent and ran to completion: bound
        // the wait, so that shape fails instead of hanging for the deadline.
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_turn(
                TurnRequest {
                    config: Config::default(),
                    settings: Settings::default(),
                    model: "test-model".to_string(),
                    store: server.store.clone(),
                    session_id: "acp-early".to_string(),
                    prompt: "hello".to_string(),
                    images: Vec::new(),
                    mode: AppMode::Agent,
                    generation,
                },
                rx,
                &server.shared,
                sink(),
            ),
        )
        .await
        .expect("the cancelled prompt resolves without running the turn")
        .expect("the cancelled prompt resolves");
        assert_eq!(outcome.status, TurnOutcomeStatus::Interrupted);
        assert!(
            matches!(
                mock.rx_op.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ),
            "the cancelled turn must not reach the engine"
        );
        assert!(
            lock_sessions(&server.shared.sessions)["acp-early"]
                .pending_prompt
                .is_none(),
            "the slot is released"
        );
    }

    /// A prompt against a session that is not live fails loud (and frees its
    /// slot) instead of hanging on the completion channel.
    #[tokio::test]
    async fn run_turn_fails_loud_on_an_unknown_session() {
        let (_tmp, store) = temp_store();
        let shared = AcpShared::default();
        let (_tx, rx) = oneshot::channel::<PromptOutcome>();
        let request = TurnRequest {
            config: Config::default(),
            settings: Settings::default(),
            model: "test-model".to_string(),
            store,
            session_id: "ghost".to_string(),
            prompt: "hello".to_string(),
            images: Vec::new(),
            mode: AppMode::Agent,
            generation: 1,
        };

        let err = match run_turn(request, rx, &shared, sink()).await {
            Err(err) => err,
            Ok(_) => panic!("a prompt against an unknown session must fail loud"),
        };
        assert!(
            err.to_string().contains("unknown sessionId"),
            "got: {err:#}"
        );
    }

    /// A writer that refuses every write, standing in for a closed pipe.
    struct FailingWriter;

    impl tokio::io::AsyncWrite for FailingWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> std::task::Poll<std::result::Result<usize, std::io::Error>> {
            std::task::Poll::Ready(Err(std::io::Error::other("pipe closed")))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::result::Result<(), std::io::Error>> {
            std::task::Poll::Ready(Err(std::io::Error::other("pipe closed")))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::result::Result<(), std::io::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Once stdout is gone the pump must say so and drop the pending prompt's
    /// slot (the waiter resolves as Interrupted instead of hanging).
    #[tokio::test]
    async fn pump_emit_reports_dead_writers_and_frees_the_prompt_slot() {
        let (tmp, _store) = temp_store();
        let mut server = server_over(FileSessionStore::new(tmp.path().join("s")).unwrap());
        open_session(&mut server, "acp-dead", tmp.path());
        let shared = server.shared.clone();
        let (slot_tx, _slot_rx) = oneshot::channel::<PromptOutcome>();
        lock_sessions(&shared.sessions)
            .get_mut("acp-dead")
            .expect("session")
            .pending_prompt = Some(slot_tx);

        let writer: SharedWriter<FailingWriter> = Arc::new(tokio::sync::Mutex::new(FailingWriter));
        let ok = pump_emit(
            &writer,
            &shared,
            "acp-dead",
            chunk_update("agent_message_chunk", "x".into()),
        )
        .await;
        assert!(!ok, "a failed write must report failure");
        assert!(
            lock_sessions(&shared.sessions)["acp-dead"]
                .pending_prompt
                .is_none(),
            "the pending prompt is released, not parked forever"
        );

        // A healthy writer reports success.
        let healthy: SharedWriter<Vec<u8>> = sink();
        assert!(
            pump_emit(
                &healthy,
                &shared,
                "acp-dead",
                chunk_update("agent_message_chunk", "x".into())
            )
            .await
        );
    }

    /// Tool calls stream as `tool_call` / `tool_call_update` chunks and both
    /// outcomes (ok, failed) reach the completion status.
    #[tokio::test]
    async fn pump_streams_tool_call_lifecycle_updates() {
        let (outcome, writer) = pump_scenario_with_slot_after(
            vec![
                Event::ToolCallStarted {
                    id: "c1".to_string(),
                    name: "read_file".to_string(),
                    input: json!({ "path": "a.rs" }),
                },
                Event::ToolCallProgress {
                    id: "c1".to_string(),
                    output: "halfway".to_string(),
                },
                Event::ToolCallComplete {
                    id: "c1".to_string(),
                    name: "read_file".to_string(),
                    result: Ok(codesmith_tools::ToolResult::success("body")),
                },
                Event::ToolCallComplete {
                    id: "c2".to_string(),
                    name: "exec_shell".to_string(),
                    result: Err(codesmith_tools::ToolError::execution_failed(
                        "exit 1".to_string(),
                    )),
                },
                // A tool that ran and reported a failure: the third outcome.
                Event::ToolCallComplete {
                    id: "c3".to_string(),
                    name: "read_file".to_string(),
                    result: Ok(codesmith_tools::ToolResult::error("enoent")),
                },
                Event::TurnStarted {
                    turn_id: "t".to_string(),
                    synthesized: false,
                },
                completed_turn(),
            ],
            0,
        )
        .await;
        assert_eq!(
            outcome.expect("the turn completes the prompt").status,
            TurnOutcomeStatus::Completed
        );

        // What the client saw, in order: (update, call, status, text block).
        // The writer is complete here: every notification precedes the
        // `TurnComplete` that resolved the outcome above.
        let lines = take_lines(&writer).await;
        assert!(
            lines.iter().all(|line| {
                line["method"] == "session/update" && line["params"]["sessionId"] == "acp-t74"
            }),
            "tool calls go out as this session's updates: {lines:?}"
        );
        let mut shapes = Vec::new();
        for line in &lines {
            let update = &line["params"]["update"];
            shapes.push((
                update["sessionUpdate"].as_str().unwrap(),
                update["toolCallId"].as_str().unwrap(),
                update["status"].as_str().unwrap(),
                update
                    .pointer("/content/0/content/text")
                    .and_then(Value::as_str),
            ));
        }
        // The failed call's text is the error's own rendering, unchanged.
        let failed = codesmith_tools::ToolError::execution_failed("exit 1").to_string();
        assert_eq!(
            shapes,
            [
                ("tool_call", "c1", "in_progress", None),
                ("tool_call_update", "c1", "in_progress", Some("halfway")),
                ("tool_call_update", "c1", "completed", Some("body")),
                ("tool_call_update", "c2", "failed", Some(failed.as_str())),
                ("tool_call_update", "c3", "failed", Some("enoent")),
            ]
        );
        assert_eq!(lines[0]["params"]["update"]["kind"], "read");
    }

    /// The live pump names reasoning `agent_thought_chunk` (the ACP update) and
    /// puts the tool input on the opening `tool_call`, not only on approvals.
    #[tokio::test]
    async fn pump_emits_the_acp_update_names_and_raw_input() {
        let (tmp, store) = temp_store();
        let mut server = server_over(store);
        let cwd = tmp.path().join("proj");
        open_session(&mut server, "acp-names", &cwd);
        let mock = crate::core::engine::mock_engine_handle();
        {
            let mut sessions = lock_sessions(&server.shared.sessions);
            sessions.get_mut("acp-names").expect("session").engine = Some(mock.handle.clone());
        }
        let writer = sink();
        let pump = tokio::spawn(pump_events(
            mock.handle.clone(),
            server.shared.clone(),
            "acp-names".to_string(),
            writer.clone(),
        ));

        mock.tx_event
            .send(Event::ThinkingDelta {
                index: 0,
                content: "considering".to_string(),
            })
            .await
            .expect("event");
        mock.tx_event
            .send(Event::ToolCallStarted {
                id: "c1".to_string(),
                name: "read_file".to_string(),
                input: json!({ "path": "a.rs" }),
            })
            .await
            .expect("event");

        let lines = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let lines = take_lines(&writer).await;
                if lines.len() >= 2 {
                    return lines;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("two updates");
        pump.abort();

        assert_eq!(
            lines[0]["params"]["update"]["sessionUpdate"],
            "agent_thought_chunk"
        );
        assert_eq!(
            lines[0]["params"]["update"]["content"]["text"],
            "considering"
        );
        assert_eq!(lines[1]["params"]["update"]["sessionUpdate"], "tool_call");
        assert_eq!(
            lines[1]["params"]["update"]["rawInput"],
            json!({ "path": "a.rs" })
        );
        assert_eq!(lines[1]["params"]["update"]["kind"], "read");
    }

    /// Read the next `session/request_permission` the pump wrote.
    async fn next_permission_request(writer: &SharedWriter<Vec<u8>>) -> Value {
        for _ in 0..400 {
            let lines = take_lines(writer).await;
            if let Some(line) = lines
                .into_iter()
                .find(|line| line["method"] == "session/request_permission")
            {
                return line;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the pump never asked the client for permission");
    }

    fn reject(request: &Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": request["id"].clone(),
            "result": {"outcome": {"outcome": "selected", "optionId": "reject_once"}},
        })
    }

    /// Path access and sandbox elevation are asked as permission requests;
    /// a rejection keeps the call denied. An ask-user gate without form
    /// elicitation is cancelled, never asked into a client that cannot
    /// render a form.
    #[tokio::test]
    async fn pump_asks_for_path_and_elevation_and_fails_closed() {
        let (tmp, _store) = temp_store();
        let mut server = server_over(FileSessionStore::new(tmp.path().join("s")).unwrap());
        open_session(&mut server, "acp-gates", tmp.path());
        let mut mock = crate::core::engine::mock_engine_handle();
        // The mock leaves no receiver on the engine's user-input channel; a
        // live one is what makes the ask-user refusal observable.
        let (tx_user_input, mut rx_user_input) = tokio::sync::mpsc::channel(32);
        let handle = crate::core::engine::EngineHandle {
            tx_user_input,
            ..mock.handle.clone()
        };
        {
            let mut sessions = lock_sessions(&server.shared.sessions);
            sessions.get_mut("acp-gates").expect("session").engine = Some(handle.clone());
        }
        let shared = server.shared.clone();
        let writer = sink();
        let pump = tokio::spawn(pump_events(
            handle,
            shared.clone(),
            "acp-gates".to_string(),
            writer.clone(),
        ));

        mock.tx_event
            .send(Event::PathAccessRequired {
                id: "p1".to_string(),
                tool_name: "read_file".to_string(),
                path: PathBuf::from("/etc/hosts"),
            })
            .await
            .expect("event");
        let request = next_permission_request(&writer).await;
        assert_eq!(request["params"]["toolCall"]["kind"], "read");
        assert_eq!(
            request["params"]["toolCall"]["locations"][0]["path"],
            "/etc/hosts"
        );
        assert!(route_client_response(&shared, &reject(&request)));

        mock.tx_event
            .send(Event::ElevationRequired {
                tool_id: "e1".to_string(),
                tool_name: "exec_shell".to_string(),
                command: Some("rm -rf /".to_string()),
                denial_reason: "sandbox denied write".to_string(),
                blocked_network: false,
                blocked_write: true,
            })
            .await
            .expect("event");
        let request = next_permission_request(&writer).await;
        assert_eq!(request["params"]["toolCall"]["kind"], "execute");
        assert_eq!(
            request["params"]["options"].as_array().unwrap().len(),
            2,
            "elevation offers a one-shot retry only"
        );
        assert!(route_client_response(&shared, &reject(&request)));

        mock.tx_event
            .send(Event::UserInputRequired {
                id: "u1".to_string(),
                request: codesmith_agent_runtime::user_input::UserInputRequest {
                    questions: vec![codesmith_agent_runtime::user_input::UserInputQuestion {
                        header: "pick".to_string(),
                        id: "q1".to_string(),
                        question: "which?".to_string(),
                        options: Vec::new(),
                    }],
                },
            })
            .await
            .expect("event");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let leftover = take_lines(&writer).await;
        assert!(
            !leftover
                .iter()
                .any(|line| line["method"] == "elicitation/create"),
            "no elicitation without the client capability"
        );

        // Both tool gates were denied through the engine's approval channel,
        // and the ask-user prompt was cancelled on the user-input channel:
        // with no protocol shape to ask it, the turn must not wait on it.
        let mut denials = 0;
        while let Ok(Some(event)) = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            mock.recv_approval_event(),
        )
        .await
        {
            if matches!(event, crate::core::engine::MockApprovalEvent::Denied { .. }) {
                denials += 1;
            }
        }
        assert_eq!(denials, 2, "path access and elevation must both be denied");
        let decision =
            tokio::time::timeout(std::time::Duration::from_secs(5), rx_user_input.recv())
                .await
                .expect("the pump must refuse the ask-user prompt")
                .expect("a user-input decision arrived");
        let crate::core::engine::UserInputDecision::Cancelled { id } = decision else {
            panic!("the ask-user prompt is refused by cancelling it, got {decision:?}");
        };
        assert_eq!(id, "u1", "the refusal names the prompt that was asked");
        pump.abort();
    }

    /// Allowing a path call approves it; allowing an elevated retry sends the
    /// engine the mode's sandbox policy.
    #[tokio::test]
    async fn pump_allows_path_access_and_retries_elevated_tools() {
        let (tmp, _store) = temp_store();
        let mut server = server_over(FileSessionStore::new(tmp.path().join("s")).unwrap());
        open_session(&mut server, "acp-allow", tmp.path());
        let mut mock = crate::core::engine::mock_engine_handle();
        {
            let mut sessions = lock_sessions(&server.shared.sessions);
            sessions.get_mut("acp-allow").expect("session").engine = Some(mock.handle.clone());
        }
        let shared = server.shared.clone();
        let writer = sink();
        let pump = tokio::spawn(pump_events(
            mock.handle.clone(),
            shared.clone(),
            "acp-allow".to_string(),
            writer.clone(),
        ));

        mock.tx_event
            .send(Event::PathAccessRequired {
                id: "p1".to_string(),
                tool_name: "read_file".to_string(),
                path: PathBuf::from("/etc/hosts"),
            })
            .await
            .expect("event");
        let request = next_permission_request(&writer).await;
        let allow = json!({
            "jsonrpc": "2.0",
            "id": request["id"].clone(),
            "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}},
        });
        assert!(route_client_response(&shared, &allow));
        assert!(matches!(
            mock.recv_approval_event().await,
            Some(crate::core::engine::MockApprovalEvent::Approved { .. })
        ));

        mock.tx_event
            .send(Event::ElevationRequired {
                tool_id: "e1".to_string(),
                tool_name: "exec_shell".to_string(),
                command: Some("cargo build".to_string()),
                denial_reason: "sandbox denied write".to_string(),
                blocked_network: false,
                blocked_write: true,
            })
            .await
            .expect("event");
        let request = next_permission_request(&writer).await;
        let allow = json!({
            "jsonrpc": "2.0",
            "id": request["id"].clone(),
            "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}},
        });
        assert!(route_client_response(&shared, &allow));
        assert!(matches!(
            mock.recv_approval_event().await,
            Some(crate::core::engine::MockApprovalEvent::RetryWithPolicy { .. })
        ));
        pump.abort();
    }

    /// A session "always" grant answers the approval without asking the
    /// client again.
    #[tokio::test]
    async fn a_session_always_grant_answers_the_gate_without_asking() {
        let (tmp, _store) = temp_store();
        let mut server = server_over(FileSessionStore::new(tmp.path().join("s")).unwrap());
        open_session(&mut server, "acp-always", tmp.path());
        let mut mock = crate::core::engine::mock_engine_handle();
        {
            let mut sessions = lock_sessions(&server.shared.sessions);
            let session = sessions.get_mut("acp-always").expect("session");
            session.engine = Some(mock.handle.clone());
            session
                .approved_keys
                .insert("shell:cargo build".to_string());
        }
        let shared = server.shared.clone();

        let pump = tokio::spawn(pump_events(
            mock.handle.clone(),
            shared,
            "acp-always".to_string(),
            sink(),
        ));
        mock.tx_event
            .send(Event::ApprovalRequired {
                id: "a1".to_string(),
                tool_name: "exec_shell".to_string(),
                description: "Run a shell command.".to_string(),
                input: json!({ "command": "cargo build" }),
                approval_key: "shell:exec_shell:deadbeef".to_string(),
                approval_grouping_key: "shell:cargo build".to_string(),
                intent_summary: None,
            })
            .await
            .expect("event");
        let approved = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            mock.recv_approval_event(),
        )
        .await
        .expect("the gate must be answered promptly")
        .expect("an approval decision arrived");
        pump.abort();
        assert!(matches!(
            approved,
            crate::core::engine::MockApprovalEvent::Approved { .. }
        ));
    }

    fn session_entry() -> AcpSession {
        AcpSession {
            created_at: Instant::now(),
            generation: 0,
            workspace: PathBuf::from("/tmp/w"),
            history: Arc::new(Vec::new()),
            system_prompt: None,
            model: "test-model".to_string(),
            mcp_config_path: None,
            mode: AppMode::Agent,
            engine: None,
            pump_task: None,
            pending_prompt: None,
            prompt_turn_live: false,
            compact_prompt_live: false,
            cancel_requested: false,
            prompt_generation: 0,
            approved_keys: HashSet::new(),
            live: None,
        }
    }

    /// The next op the mock engine receives. `release` sends its shutdown
    /// from a detached task, so the op lands a moment after the call.
    async fn next_op(mock: &mut crate::core::engine::MockEngineHandle) -> Op {
        tokio::time::timeout(std::time::Duration::from_millis(500), mock.rx_op.recv())
            .await
            .expect("the engine must receive an op")
            .expect("op channel open")
    }

    /// Beyond `MAX_ACP_SESSIONS` the oldest tracked session is evicted
    /// (engine shut down, pump aborted) before a new one is inserted.
    #[tokio::test]
    async fn evict_oldest_if_full_releases_the_oldest_session() {
        let mut sessions = HashMap::new();
        for index in 0..MAX_ACP_SESSIONS {
            sessions.insert(format!("s{index}"), session_entry());
        }
        // The oldest entry is identifiable by its creation stamp, and owns
        // a live engine so the release is observable.
        let mut oldest_engine = crate::core::engine::mock_engine_handle();
        sessions.insert(
            "oldest".to_string(),
            AcpSession {
                created_at: Instant::now() - std::time::Duration::from_secs(600),
                engine: Some(oldest_engine.handle.clone()),
                ..session_entry()
            },
        );

        evict_oldest_if_full(&mut sessions);
        assert_eq!(sessions.len(), MAX_ACP_SESSIONS);
        assert!(!sessions.contains_key("oldest"), "the oldest entry goes");
        // ...and it was released, not just forgotten: its engine is shut down.
        assert!(matches!(next_op(&mut oldest_engine).await, Op::Shutdown));

        // Below the cap nothing is evicted.
        let mut small = HashMap::new();
        small.insert("only".to_string(), session_entry());
        evict_oldest_if_full(&mut small);
        assert_eq!(small.len(), 1);
    }

    /// Releasing a session aborts its pump and shuts its engine down through
    /// the op channel (detached — the caller does not wait).
    #[tokio::test]
    async fn release_shuts_the_engine_down_and_aborts_the_pump() {
        let mut mock = crate::core::engine::mock_engine_handle();
        // A pump that never ends on its own: only the abort can finish it.
        let pump = tokio::spawn(std::future::pending::<()>());
        let session = AcpSession {
            pump_task: Some(pump.abort_handle()),
            engine: Some(mock.handle.clone()),
            ..session_entry()
        };

        release(session);

        let aborted = tokio::time::timeout(std::time::Duration::from_millis(500), pump)
            .await
            .expect("release must abort the pump: a pending task never ends by itself");
        assert!(
            aborted
                .expect_err("an aborted pump does not complete")
                .is_cancelled()
        );
        assert!(matches!(next_op(&mut mock).await, Op::Shutdown));
    }

    /// A store whose sessions directory is unusable surfaces as an internal
    /// error, not an empty list (a missing listing reads as "no sessions").
    #[tokio::test]
    async fn list_sessions_maps_a_broken_store_to_an_internal_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sessions_dir = tmp.path().join("sessions");
        let store = FileSessionStore::new(sessions_dir.clone()).expect("store");
        // Replace the directory with a plain file: every read of the store's
        // listing now fails.
        std::fs::remove_dir_all(&sessions_dir).expect("remove dir");
        std::fs::write(&sessions_dir, "not a directory").expect("plant file");

        let mut server = server_over(store);
        let err = server
            .handle_request("session/list", json!({}), Some(json!(1)), sink())
            .await
            .unwrap_err();
        assert_eq!(err.code, -32603, "an unreadable store is internal: {err:?}");
    }
}
