//! Persistent RLM session tools.
//!
//! The old one-shot `rlm` tool is replaced by a head/hands surface:
//! `rlm_open` creates a named Python kernel over a large context,
//! `rlm_eval` runs bounded probes against it, `rlm_configure` adjusts runtime
//! feedback, and `rlm_close` tears it down.

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::tools::fetch_url::FetchUrlTool;
use codesmith_agent_runtime::llm_client::LlmClientHandle;
use codesmith_agent_runtime::repl::PythonRuntime;
use codesmith_agent_runtime::rlm::RlmBridge;
use codesmith_agent_runtime::rlm::session::{
    ContextMeta, OutputFeedback, RlmSession, derive_session_name, write_context_file,
};
use codesmith_agent_runtime::tools::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec,
};

const MAX_INLINE_CONTENT_CHARS: usize = 200_000;
const FULL_STDOUT_HEAD_CHARS: usize = 4_096;
const FULL_STDOUT_TAIL_CHARS: usize = 1_024;

/// When `rlm_eval` stdout exceeds this many characters the full body is
/// stored as a `var_handle` instead of inlined into the parent transcript.
/// The model retrieves the body via `handle_read` using the returned handle.
const STDOUT_HANDLE_THRESHOLD_CHARS: usize = 1_000;
const HARD_SUB_RLM_DEPTH_CAP: u32 = 3;

/// Hard wall-clock bound for one RLM eval. The per-session mutex is held
/// across the eval and RLM-context rounds have NO round timeout by design,
/// so an infinite loop in user code would otherwise wedge the session
/// forever — `rlm_close` could not even reach `kernel.shutdown()` behind
/// the same mutex.
const RLM_EVAL_HARD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Timeout handler: tear the wedged kernel down (it is being killed, not
/// reused) and fail the eval with a clear message.
///
/// Dropping the timed-out `run` future neither kills the child nor poisons
/// the runtime: left in place, the kernel keeps executing the wedged code,
/// the next eval waits out the same deadline behind it, and `rlm_open`
/// refuses the name because the session still exists. Taking the kernel
/// here is what makes the context read as closed afterwards.
async fn rlm_eval_timeout(
    session: &mut RlmSession,
    name: &str,
    hard_timeout: std::time::Duration,
) -> ToolError {
    rlm_eval_drop_kernel(session).await;
    ToolError::execution_failed(format!(
        "rlm_eval: eval in context `{name}` exceeded the hard deadline of {hard_timeout:?} and was killed; \
         the context is now closed — rlm_close it, then rlm_open again to continue"
    ))
}

/// Take the session's kernel out and shut down what is left of it. Called
/// when the kernel can never run a round again: the eval hit its hard
/// deadline, or the interpreter exited mid-round and the runtime is poisoned.
async fn rlm_eval_drop_kernel(session: &mut RlmSession) {
    if let Some(kernel) = session.kernel.take() {
        kernel.shutdown().await;
    }
}

pub struct RlmSessionObjectsTool;

#[async_trait]
impl ToolSpec for RlmSessionObjectsTool {
    fn name(&self) -> &'static str {
        "rlm_session_objects"
    }

    fn description(&self) -> &'static str {
        "List active prompt/history/session symbolic objects as compact cards. \
         Pass one of the returned `id` values to `rlm_open` as \
         `session_object` to inspect it inside an RLM REPL without copying the \
         full prompt or transcript into the parent context."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {}
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    async fn execute(&self, _input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let snapshot = context.session_objects.as_ref().ok_or_else(|| {
            ToolError::not_available("rlm_session_objects: active session snapshot unavailable")
        })?;
        ToolResult::json(&json!({
            "objects": snapshot.object_cards(),
            "open_with": {
                "tool": "rlm_open",
                "field": "session_object",
                "example": {
                    "name": "active_prompt",
                    "session_object": "session://active/system_prompt"
                }
            },
            "redaction": "Large tool results and thinking blocks are represented by compact metadata in transcript objects; use returned handles and handle_read for bounded payload projections."
        }))
        .map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

pub struct RlmOpenTool;

#[async_trait]
impl ToolSpec for RlmOpenTool {
    fn name(&self) -> &'static str {
        "rlm_open"
    }

    fn description(&self) -> &'static str {
        "Open a persistent RLM context. Loads `file_path`, `content`, or `url` \
         into a named Python kernel and returns only metadata: name, length, \
         preview, and sha256. Use this for large or unfamiliar inputs so the \
         parent transcript holds a handle, not the body."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Caller-chosen context name, unique within this parent session. Defaults to a slug from the source."
                },
                "file_path": {
                    "type": "string",
                    "description": "Workspace-relative file to load."
                },
                "content": {
                    "type": "string",
                    "description": "Inline content to load. Capped at 200k chars."
                },
                "url": {
                    "type": "string",
                    "description": "HTTP/HTTPS URL to fetch through fetch_url and load."
                },
                "session_object": {
                    "type": "string",
                    "description": "Stable symbolic active-session ref from rlm_session_objects, for example session://active/system_prompt or session://active/messages/0."
                }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![
            ToolCapability::ReadOnly,
            ToolCapability::Network,
            ToolCapability::ExecutesCode,
        ]
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let source_count = rlm_open_source_count(&input);
        if source_count != 1 {
            return Err(ToolError::invalid_input(
                "rlm_open: provide exactly one of `file_path`, `content`, `url`, or `session_object`",
            ));
        }

        let (body, source_type, source_hint, truncated) = load_source(&input, context).await?;
        if body.trim().is_empty() {
            return Err(ToolError::invalid_input(
                "rlm_open: input is empty after loading",
            ));
        }

        let name = input
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| derive_session_name(source_hint.as_deref()));

        {
            let sessions = context.runtime.rlm_sessions.lock().await;
            if sessions.contains_key(&name) {
                return Err(ToolError::invalid_input(format!(
                    "rlm_open: context name `{name}` already exists"
                )));
            }
        }

        let context_path = write_context_file(&body).await.map_err(|e| {
            ToolError::execution_failed(format!("rlm_open: failed to stage context: {e}"))
        })?;
        let kernel = match PythonRuntime::spawn_with_context(&context_path).await {
            Ok(kernel) => kernel,
            Err(e) => {
                // On spawn failure no PythonRuntime exists to own the staged
                // file (neither shutdown() nor Drop runs): the dir is
                // per-call, so removing it keeps failed opens (e.g. no
                // Python on PATH) from leaking the sensitive context body.
                if let Some(dir) = context_path.parent() {
                    let _ = tokio::fs::remove_dir_all(dir).await;
                }
                return Err(ToolError::execution_failed(format!("rlm_open: {e}")));
            }
        };
        let context_meta = ContextMeta::from_body(&body, source_type);
        let session = RlmSession::new(name.clone(), kernel, context_meta.clone(), context_path);
        let id = session.id.clone();

        {
            let mut sessions = context.runtime.rlm_sessions.lock().await;
            // Re-check under the SAME lock scope as the insert: the earlier
            // contains_key runs before two long awaits (staging the context
            // file and spawning the Python kernel), so a concurrent
            // rlm_open with the same name can slip past it — and a blind
            // insert would then silently drop the first session's kernel.
            // Holding the lock across both the check and the insert closes
            // that check-then-act window.
            if sessions.contains_key(&name) {
                return Err(ToolError::invalid_input(format!(
                    "rlm_open: context name `{name}` already exists"
                )));
            }
            sessions.insert(name.clone(), Arc::new(tokio::sync::Mutex::new(session)));
        }

        let mut output = json!({
            "name": name,
            "id": id,
            "length": context_meta.length,
            "type": context_meta.type_name,
            "preview_500": context_meta.preview_500,
            "sha256": context_meta.sha256,
        });
        if truncated {
            output["truncated"] = json!(true);
        }
        ToolResult::json(&output).map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

pub struct RlmEvalTool {
    client: Option<LlmClientHandle>,
    /// Model the child helpers (`sub_query`, `llm_query`, …) call: the
    /// provider's light tier where the host resolved one.
    child_model: String,
    /// Wall-clock bound for one eval: [`RLM_EVAL_HARD_TIMEOUT`] outside tests.
    hard_timeout: std::time::Duration,
}

impl RlmEvalTool {
    #[must_use]
    pub fn new(client: Option<LlmClientHandle>, child_model: String) -> Self {
        Self {
            client,
            child_model,
            hard_timeout: RLM_EVAL_HARD_TIMEOUT,
        }
    }

    /// Tests drive the deadline path without waiting out the real one.
    #[cfg(test)]
    fn with_hard_timeout(mut self, hard_timeout: std::time::Duration) -> Self {
        self.hard_timeout = hard_timeout;
        self
    }
}

#[async_trait]
impl ToolSpec for RlmEvalTool {
    fn name(&self) -> &'static str {
        "rlm_eval"
    }

    fn description(&self) -> &'static str {
        "Run one Python REPL block against a named RLM context. Returns a \
         bounded projection of stdout/stderr plus metadata. If the code calls \
         FINAL/finalize, the final value is stored as a var_handle retrievable \
         with handle_read instead of copied unbounded into the parent context. \
         Large stdout/stderr payloads (>1k chars) are also stored as \
         var_handles (returned in stdout_handle / stderr_handle) to keep the \
         parent transcript lean. Batch child helpers require \
         dependency_mode='independent'; use sub_query_sequence or a \
         sequential loop for dependent work."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["name", "code"],
            "properties": {
                "name": { "type": "string", "description": "RLM context name from rlm_open." },
                "code": { "type": "string", "description": "Python code to execute. Do not include markdown fences." }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::Network, ToolCapability::ExecutesCode]
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let name = required_non_empty_str(&input, "name")?;
        let code = required_non_empty_str(&input, "code")?;
        let session = get_session(context, name).await?;
        let mut session = session.lock().await;
        let config = session.config.clone();

        let Some(kernel) = session.kernel.as_mut() else {
            return Err(ToolError::invalid_input(format!(
                "rlm_eval: context `{name}` is closed"
            )));
        };

        let started = Instant::now();
        // Each arm yields `Ok(round)` or the elapsed deadline. On the
        // deadline the `run` future is dropped mid-flight; the kernel is
        // torn down in the match below, once its borrow has ended.
        let (outcome, child_usage) = if let Some(client) = self.client.clone() {
            let bridge = RlmBridge::new(
                client,
                self.child_model.clone(),
                config.sub_rlm_max_depth.min(HARD_SUB_RLM_DEPTH_CAP),
            )
            .with_child_timeout_secs(config.sub_query_timeout_secs);
            let usage_handle = bridge.usage_handle();
            let outcome =
                tokio::time::timeout(self.hard_timeout, kernel.run(code, Some(&bridge))).await;
            let usage = usage_handle.lock().await.clone();
            (outcome, usage)
        } else {
            let outcome =
                tokio::time::timeout(self.hard_timeout, kernel.run(code, None::<&RlmBridge>)).await;
            (outcome, Default::default())
        };
        let round = match outcome {
            Ok(res) => match res {
                Ok(round) => round,
                Err(e) => {
                    // Kept in the session, a poisoned kernel answered every
                    // later eval with a write into its dead pipe.
                    if session
                        .kernel
                        .as_ref()
                        .is_some_and(PythonRuntime::is_poisoned)
                    {
                        rlm_eval_drop_kernel(&mut session).await;
                    }
                    return Err(ToolError::execution_failed(format!("rlm_eval: {e}")));
                }
            },
            Err(_elapsed) => {
                return Err(rlm_eval_timeout(&mut session, name, self.hard_timeout).await);
            }
        };

        session.rpc_count = session.rpc_count.saturating_add(round.rpc_count);
        session.total_duration += round.elapsed;
        session.last_used_at = Instant::now();

        let final_handle = if let Some(value_json) = round.final_json.clone() {
            session.final_count = session.final_count.saturating_add(1);
            let handle_name = format!("final_{}", session.final_count);
            let handle = {
                let mut store = context.runtime.handle_store.lock().await;
                match value_json {
                    Value::String(value) => {
                        store.insert_text(session.id.clone(), handle_name, value)
                    }
                    other => store.insert_json(session.id.clone(), handle_name, other),
                }
            };
            Some(handle)
        } else {
            None
        };

        let had_error = round.has_error;
        let rpc_count = round.rpc_count;
        let duration_ms = round.elapsed.as_millis() as u64;
        // Route large stdout/stderr into a var_handle to avoid bloat in
        // the parent transcript. The model calls handle_read for bounded
        // projections; a short inline note describes availability.
        fn route_output(
            text: &str,
            feedback: &OutputFeedback,
            store: &mut crate::tools::handle::HandleStore,
            session: &mut RlmSession,
            tag: &str,
        ) -> (Option<String>, Option<crate::tools::handle::VarHandle>) {
            let threshold = STDOUT_HANDLE_THRESHOLD_CHARS;
            match (feedback, text.len()) {
                (OutputFeedback::Full, len) if len <= threshold => {
                    (Some(preview_output(text)), None)
                }
                (OutputFeedback::Full, _) if !text.trim().is_empty() => {
                    // Per-session monotonic sequence (mirrors final_count):
                    // HandleStore is last-writer-wins on (session, name),
                    // so the fixed `_0` name invalidated every earlier
                    // issued handle after a second large-output eval.
                    session.output_count = session.output_count.saturating_add(1);
                    let name = format!("{tag}_{}", session.output_count);
                    let handle = store.insert_text(&session.id, name, text);
                    (
                        Some(format!("{} chars; retrieve via handle_read", text.len())),
                        Some(handle),
                    )
                }
                _ => (None, None),
            }
        }

        let (stdout_preview, stdout_handle) = route_output(
            &round.full_stdout,
            &config.output_feedback,
            &mut *context.runtime.handle_store.lock().await,
            &mut session,
            "stdout",
        );
        let (stderr_preview, stderr_handle) = route_output(
            &round.stderr,
            &config.output_feedback,
            &mut *context.runtime.handle_store.lock().await,
            &mut session,
            "stderr",
        );

        let mut output = json!({
            "name": session.name,
            "id": session.id,
            "duration_ms": duration_ms,
            "rpc_count": rpc_count,
            "had_error": had_error,
            "final": final_handle,
        });
        if let Some(ref stdout_preview) = stdout_preview {
            output["stdout_preview"] = json!(stdout_preview);
        }
        if let Some(ref stderr_preview) = stderr_preview {
            output["stderr_preview"] = json!(stderr_preview);
        }
        if let (Some(h), Some(_)) = (stdout_handle, &stdout_preview) {
            output["stdout_handle"] = json!(h);
        }
        if let (Some(h), Some(_)) = (stderr_handle, &stderr_preview) {
            output["stderr_handle"] = json!(h);
        }
        if let Some(confidence) = round.final_confidence.clone() {
            output["confidence"] = confidence;
        }

        let metadata = json!({
            "tool": "rlm_eval",
            "duration_ms": started.elapsed().as_millis() as u64,
            "child_input_tokens": child_usage.input_tokens,
            "child_output_tokens": child_usage.output_tokens,
            "child_prompt_cache_hit_tokens": child_usage.prompt_cache_hit_tokens,
            "child_prompt_cache_miss_tokens": child_usage.prompt_cache_miss_tokens,
            "child_model": self.child_model,
        });

        Ok(ToolResult::json(&output)
            .map_err(|e| ToolError::execution_failed(e.to_string()))?
            .with_metadata(metadata))
    }
}

pub struct RlmConfigureTool;

#[async_trait]
impl ToolSpec for RlmConfigureTool {
    fn name(&self) -> &'static str {
        "rlm_configure"
    }

    fn description(&self) -> &'static str {
        "Configure a named RLM context: output feedback, child query timeout, \
         and recursive sub-RLM depth."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string" },
                "output_feedback": { "type": "string", "enum": ["full", "metadata"] },
                "sub_query_timeout_secs": { "type": "integer" },
                "sub_rlm_max_depth": { "type": "integer", "minimum": 0, "maximum": 3 }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let name = required_non_empty_str(&input, "name")?;
        let session = get_session(context, name).await?;
        let mut session = session.lock().await;

        if let Some(value) = input.get("output_feedback").and_then(Value::as_str) {
            session.config.output_feedback = match value {
                "full" => OutputFeedback::Full,
                "metadata" => OutputFeedback::Metadata,
                other => {
                    return Err(ToolError::invalid_input(format!(
                        "rlm_configure: invalid output_feedback `{other}`"
                    )));
                }
            };
        }
        if let Some(value) = input.get("sub_query_timeout_secs") {
            session.config.sub_query_timeout_secs = configure_timeout(value)?;
        }
        if let Some(value) = input.get("sub_rlm_max_depth") {
            session.config.sub_rlm_max_depth = configure_depth(value)?;
        }

        ToolResult::json(&json!({
            "name": session.name,
            "current_config": session.config,
        }))
        .map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

pub struct RlmCloseTool;

#[async_trait]
impl ToolSpec for RlmCloseTool {
    fn name(&self) -> &'static str {
        "rlm_close"
    }

    fn description(&self) -> &'static str {
        "Close a named RLM context, tear down its Python kernel, and return \
         usage/lifecycle metadata."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string", "description": "RLM context name from rlm_open." }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let name = required_non_empty_str(&input, "name")?;
        let removed = {
            let mut sessions = context.runtime.rlm_sessions.lock().await;
            sessions.remove(name)
        };
        let Some(session) = removed else {
            return Err(ToolError::invalid_input(format!(
                "rlm_close: unknown context `{name}`"
            )));
        };

        let mut session = session.lock().await;
        let kernel = session.kernel.take();
        let context_path = session.context_path.clone();
        let output = json!({
            "name": session.name,
            "id": session.id,
            "rpc_count": session.rpc_count,
            "total_duration_ms": session.total_duration.as_millis() as u64,
            "created_ms_ago": session.created_at.elapsed().as_millis() as u64,
            "context_path": session.context_path,
        });
        drop(session);

        if let Some(kernel) = kernel {
            kernel.shutdown().await;
        }
        // `shutdown()` removed the staged context FILE; the per-call
        // staging DIRECTORY is `rlm_open`'s own creation
        // (`write_context_file`), so removing it here cannot touch anyone
        // else's files.
        if let Some(dir) = context_path.parent() {
            let _ = tokio::fs::remove_dir_all(dir).await;
        }

        ToolResult::json(&output).map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

/// `sub_query_timeout_secs`: a whole number of seconds, kept within 1..=600.
fn configure_timeout(value: &Value) -> Result<u64, ToolError> {
    value
        .as_u64()
        .map(|secs| secs.clamp(1, 600))
        .ok_or_else(|| invalid_configure_value("sub_query_timeout_secs", value))
}

/// `sub_rlm_max_depth`: a whole number, capped before it is narrowed to
/// `u32` — `as` alone truncated values above `u32::MAX` first.
fn configure_depth(value: &Value) -> Result<u32, ToolError> {
    value
        .as_u64()
        .map(|depth| depth.min(u64::from(HARD_SUB_RLM_DEPTH_CAP)) as u32)
        .ok_or_else(|| invalid_configure_value("sub_rlm_max_depth", value))
}

fn invalid_configure_value(field: &str, value: &Value) -> ToolError {
    ToolError::invalid_input(format!(
        "rlm_configure: invalid {field} value: {value} (expected a whole number)"
    ))
}

/// Load the one source the input names: `(body, type, hint, truncated)`.
async fn load_source(
    input: &Value,
    context: &ToolContext,
) -> Result<(String, String, Option<String>, bool), ToolError> {
    if let Some(path) = rlm_open_source_field(input, "file_path").map(str::trim) {
        let resolved = context.resolve_path(path)?;
        // Cap before reading: a multi-gigabyte file would otherwise be fully
        // buffered, hashed, staged, and injected into the kernel context —
        // resource exhaustion when the model picks the path. (The `url`
        // branch is already bounded by fetch_url's hard byte cap.)
        const MAX_FILE_SOURCE_BYTES: u64 = 8 * 1024 * 1024;
        let meta = tokio::fs::metadata(&resolved).await.map_err(|e| {
            ToolError::execution_failed(format!("rlm_open: stat {}: {e}", resolved.display()))
        })?;
        if meta.len() > MAX_FILE_SOURCE_BYTES {
            return Err(ToolError::invalid_input(format!(
                "rlm_open: file is {} bytes (cap {MAX_FILE_SOURCE_BYTES}): {}",
                meta.len(),
                resolved.display()
            )));
        }
        let body = tokio::fs::read_to_string(&resolved).await.map_err(|e| {
            ToolError::execution_failed(format!("rlm_open: read {}: {e}", resolved.display()))
        })?;
        return Ok((body, "file".to_string(), Some(path.to_string()), false));
    }

    if let Some(content) = rlm_open_source_field(input, "content") {
        if content.chars().count() > MAX_INLINE_CONTENT_CHARS {
            return Err(ToolError::invalid_input(format!(
                "rlm_open: inline content is {} chars (cap {MAX_INLINE_CONTENT_CHARS})",
                content.chars().count()
            )));
        }
        return Ok((content.to_string(), "content".to_string(), None, false));
    }

    if let Some(object_ref) = rlm_open_source_field(input, "session_object") {
        let snapshot = context.session_objects.as_ref().ok_or_else(|| {
            ToolError::not_available("rlm_open: active session snapshot unavailable")
        })?;
        let object = snapshot.resolve(object_ref).ok_or_else(|| {
            ToolError::invalid_input(format!("rlm_open: unknown session object `{object_ref}`"))
        })?;
        return Ok((
            object.body,
            format!("session_object:{}", object.kind),
            Some(object.id),
            false,
        ));
    }

    let url = rlm_open_source_field(input, "url")
        .map(str::trim)
        .ok_or_else(|| ToolError::invalid_input("rlm_open: missing source"))?;
    let mut result = FetchUrlTool
        .execute(json!({"url": url, "format": "raw"}), context)
        .await?;
    // `fetch_url` answers a non-2xx with `Ok` and `success: false` (the
    // body is the error page, for callers that want to show it). Loading
    // that page as the context told the model a context was opened.
    if !result.success {
        let status = result
            .canonical
            .as_ref()
            .and_then(|canonical| canonical.get("status"))
            .and_then(Value::as_u64);
        return Err(ToolError::execution_failed(format!(
            "rlm_open: fetching {url} failed (HTTP {})",
            status.map_or_else(|| "?".to_string(), |status| status.to_string())
        )));
    }
    // Program caller of a sibling tool: take the canonical value instead of
    // re-parsing the rendered content — the fetch body can be megabytes, so
    // move it rather than clone (Arc::unwrap_or_clone copies only if the
    // event fanout kept another holder alive).
    let parsed: Value = result
        .canonical
        .take()
        .map(std::sync::Arc::unwrap_or_clone)
        .ok_or_else(|| {
            ToolError::execution_failed("rlm_open: fetch_url returned no canonical value")
        })?;
    let body = parsed
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::execution_failed("rlm_open: fetched body missing content"))?
        .to_string();
    let source_type = parsed
        .get("content_type")
        .and_then(Value::as_str)
        .unwrap_or("url")
        .to_string();
    // `fetch_url` caps the body at its default `max_bytes`: a cut page is a
    // prefix of the document, and the caller is told so.
    let truncated = parsed
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok((body, source_type, Some(url.to_string()), truncated))
}

fn rlm_open_source_count(input: &Value) -> usize {
    ["file_path", "content", "url", "session_object"]
        .iter()
        .filter(|field| rlm_open_source_field(input, field).is_some())
        .count()
}

fn rlm_open_source_field<'a>(input: &'a Value, field: &str) -> Option<&'a str> {
    input
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
}

async fn get_session(
    context: &ToolContext,
    name: &str,
) -> Result<Arc<tokio::sync::Mutex<RlmSession>>, ToolError> {
    let sessions = context.runtime.rlm_sessions.lock().await;
    sessions.get(name).cloned().ok_or_else(|| {
        ToolError::invalid_input(format!("unknown RLM context `{name}`; call rlm_open first"))
    })
}

fn required_non_empty_str<'a>(input: &'a Value, field: &str) -> Result<&'a str, ToolError> {
    let value = input
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::missing_field(field))?
        .trim();
    if value.is_empty() {
        return Err(ToolError::invalid_input(format!(
            "rlm: `{field}` must not be empty"
        )));
    }
    Ok(value)
}

fn preview_output(text: &str) -> String {
    let total = text.chars().count();
    if total <= FULL_STDOUT_HEAD_CHARS + FULL_STDOUT_TAIL_CHARS {
        return text.to_string();
    }
    let head: String = text.chars().take(FULL_STDOUT_HEAD_CHARS).collect();
    let tail: String = text
        .chars()
        .skip(total.saturating_sub(FULL_STDOUT_TAIL_CHARS))
        .collect();
    format!(
        "{head}\n... [{} chars truncated, retrieve via handle_read when returned as a handle] ...\n{tail}",
        total.saturating_sub(FULL_STDOUT_HEAD_CHARS + FULL_STDOUT_TAIL_CHARS)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::handle::HandleReadTool;
    use codesmith_agent_runtime::models::{
        ContentBlock, Message, MessageResponse, SystemPrompt, Usage,
    };
    use codesmith_agent_runtime::rlm::session::SessionObjectSnapshot;
    use codesmith_agent_runtime::test_support::mock_llm::MockLlmClient;
    use codesmith_agent_runtime::tools::spec::ToolContext;
    use codesmith_agent_runtime::web_service::FetchOutcome;
    use codesmith_agent_runtime::web_service::mock::MockWebService;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    fn ctx() -> ToolContext {
        ToolContext::new(".")
    }

    fn eval_tool(client: Option<LlmClientHandle>, child_model: &str) -> RlmEvalTool {
        RlmEvalTool::new(client, child_model.to_string())
    }

    fn ctx_with_session_objects() -> ToolContext {
        ToolContext::new(".").with_session_objects(SessionObjectSnapshot::new(
            "session-1".to_string(),
            "deepseek-v4-pro".to_string(),
            PathBuf::from("."),
            Some(SystemPrompt::Text("You are CodeSmith.".to_string())),
            std::sync::Arc::new(vec![
                Message {
                    role: "user".to_string(),
                    content: vec![ContentBlock::Text {
                        text: "Please inspect the RLM surface.".to_string(),
                        cache_control: None,
                    }],
                },
                Message {
                    role: "assistant".to_string(),
                    content: vec![ContentBlock::Text {
                        text: "I will use symbolic session objects.".to_string(),
                        cache_control: None,
                    }],
                },
            ]),
        ))
    }

    #[test]
    fn schema_uses_new_tool_names() {
        assert_eq!(RlmSessionObjectsTool.name(), "rlm_session_objects");
        assert_eq!(RlmOpenTool.name(), "rlm_open");
        assert_eq!(eval_tool(None, "deepseek-v4-flash").name(), "rlm_eval");
        assert_eq!(RlmConfigureTool.name(), "rlm_configure");
        assert_eq!(RlmCloseTool.name(), "rlm_close");
    }

    /// `rlm_open` and `rlm_eval` run a Python kernel as a plain local
    /// interpreter — no sandbox — so they are gated like `exec_shell`
    /// (`ExecutesCode` ⇒ `Required`), never auto-approved. The read-only
    /// object listing stays `Auto`.
    #[test]
    fn kernel_tools_require_approval() {
        assert_eq!(
            RlmOpenTool.approval_requirement(),
            ApprovalRequirement::Required
        );
        assert_eq!(
            eval_tool(None, "deepseek-v4-flash").approval_requirement(),
            ApprovalRequirement::Required
        );
        assert_eq!(
            RlmSessionObjectsTool.approval_requirement(),
            ApprovalRequirement::Auto
        );
    }

    #[test]
    fn rlm_open_source_count_ignores_empty_string_defaults() {
        assert_eq!(
            rlm_open_source_count(
                &json!({"name": "url-doc", "file_path": "", "content": "", "url": "https://example.com/doc"})
            ),
            1
        );
        assert_eq!(
            rlm_open_source_count(
                &json!({"name": "inline-doc", "file_path": "", "content": "body", "url": ""})
            ),
            1
        );
        assert_eq!(
            rlm_open_source_count(&json!({"content": "body", "url": "https://example.com/doc"})),
            2
        );
        assert_eq!(
            rlm_open_source_count(
                &json!({"content": "body", "session_object": "session://active/system_prompt"})
            ),
            2
        );
    }

    fn fetched(status: u16, body: &str, truncated: bool) -> FetchOutcome {
        FetchOutcome {
            url: "https://example.com/final".to_string(),
            status,
            headers: BTreeMap::new(),
            content_type: "text/plain".to_string(),
            body: body.as_bytes().to_vec(),
            truncated,
        }
    }

    /// `fetch_url` hands a non-2xx back as `Ok` with `success: false`; the
    /// error page used to become the context and the open succeeded.
    #[tokio::test]
    async fn rlm_open_refuses_a_url_that_did_not_answer_2xx() {
        let service = MockWebService::ok().with_fetch(Ok(fetched(404, "Not found", false)));
        let ctx = ctx().with_web_service(Arc::new(service));
        let err = RlmOpenTool
            .execute(
                json!({"name": "gone", "url": "https://example.com/gone"}),
                &ctx,
            )
            .await
            .expect_err("a 404 is not a context");
        assert!(err.to_string().contains("404"), "{err}");
        assert!(
            ctx.runtime.rlm_sessions.lock().await.is_empty(),
            "no session was registered"
        );
    }

    /// A document cut by `fetch_url`'s byte cap is a prefix; the result
    /// says so instead of presenting it as the whole source.
    #[tokio::test]
    async fn rlm_open_reports_a_cut_fetch() {
        let service = MockWebService::ok().with_fetch(Ok(fetched(200, "half a doc", true)));
        let ctx = ctx().with_web_service(Arc::new(service));
        let opened = RlmOpenTool
            .execute(
                json!({"name": "cut", "url": "https://example.com/big"}),
                &ctx,
            )
            .await
            .expect("open a prefix");
        let value: Value = serde_json::from_str(&opened.content).expect("json");
        assert_eq!(value["truncated"], json!(true), "{value}");
        RlmCloseTool
            .execute(json!({"name": "cut"}), &ctx)
            .await
            .expect("close");
    }

    /// Child queries run on the model the host handed the tool — the
    /// provider's light tier — not on a hardcoded DeepSeek id that another
    /// provider does not serve.
    #[tokio::test]
    async fn rlm_eval_child_queries_run_on_the_configured_child_model() {
        let mock = Arc::new(MockLlmClient::new(Vec::new()));
        mock.push_message_response(MessageResponse {
            id: "mock_msg".to_string(),
            r#type: "message".to_string(),
            role: "assistant".to_string(),
            content: vec![ContentBlock::Text {
                text: "child answer".to_string(),
                cache_control: None,
            }],
            model: "mock-model".to_string(),
            stop_reason: Some("end_turn".to_string()),
            stop_sequence: None,
            container: None,
            usage: Usage::default(),
        });
        let ctx = ctx();
        RlmOpenTool
            .execute(json!({"name": "c", "content": "body"}), &ctx)
            .await
            .expect("open");
        let client: LlmClientHandle = mock.clone();
        eval_tool(Some(client), "provider-light-model")
            .execute(
                json!({"name": "c", "code": "print(sub_query('why?'))"}),
                &ctx,
            )
            .await
            .expect("eval");
        let captured = mock.captured_requests();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].model, "provider-light-model");
    }

    #[tokio::test]
    async fn rlm_session_objects_lists_active_session_prompt_object() {
        let ctx = ctx_with_session_objects();
        let result = RlmSessionObjectsTool
            .execute(json!({}), &ctx)
            .await
            .expect("list session objects");
        let body: Value = serde_json::from_str(&result.content).expect("json");
        let objects = body["objects"].as_array().expect("objects array");

        assert!(objects.iter().any(|object| {
            object["id"] == "session://active/system_prompt" && object["kind"] == "system_prompt"
        }));
        assert!(objects.iter().any(|object| {
            object["id"] == "session://active/messages/0" && object["kind"] == "message"
        }));
    }

    #[tokio::test]
    async fn rlm_open_loads_active_session_prompt_object() {
        let ctx = ctx_with_session_objects();
        let open = RlmOpenTool
            .execute(
                json!({"name": "active_prompt", "session_object": "session://active/system_prompt"}),
                &ctx,
            )
            .await
            .expect("open prompt object");
        let open_json: Value = serde_json::from_str(&open.content).expect("open json");
        assert_eq!(open_json["type"], "session_object:system_prompt");
        assert!(
            open_json["preview_500"]
                .as_str()
                .unwrap()
                .contains("CodeSmith")
        );

        RlmCloseTool
            .execute(json!({"name": "active_prompt"}), &ctx)
            .await
            .expect("close");
    }

    #[tokio::test]
    async fn rlm_open_loads_transcript_message_object() {
        let ctx = ctx_with_session_objects();
        let open = RlmOpenTool
            .execute(
                json!({"name": "first_message", "session_object": "session://active/messages/0"}),
                &ctx,
            )
            .await
            .expect("open transcript slice");
        let open_json: Value = serde_json::from_str(&open.content).expect("open json");
        assert_eq!(open_json["type"], "session_object:message");
        assert!(
            open_json["preview_500"]
                .as_str()
                .unwrap()
                .contains("RLM surface")
        );

        RlmCloseTool
            .execute(json!({"name": "first_message"}), &ctx)
            .await
            .expect("close");
    }

    #[tokio::test]
    async fn rlm_open_ignores_blank_source_defaults_from_schema_fillers() {
        let ctx = ctx();
        RlmOpenTool
            .execute(
                json!({"name": "blank-defaults", "file_path": "", "content": "body", "url": ""}),
                &ctx,
            )
            .await
            .expect("open with blank sibling source fields");

        RlmCloseTool
            .execute(json!({"name": "blank-defaults"}), &ctx)
            .await
            .expect("close");
    }

    #[tokio::test]
    async fn rlm_session_open_eval_close_lifecycle() {
        let ctx = ctx();
        RlmOpenTool
            .execute(
                json!({"name": "sample", "content": "alpha\nbeta\ngamma"}),
                &ctx,
            )
            .await
            .expect("open");

        let eval = eval_tool(None, "deepseek-v4-flash")
            .execute(json!({"name": "sample", "code": "print('ok')"}), &ctx)
            .await
            .expect("eval");
        let eval_json: Value = serde_json::from_str(&eval.content).expect("eval json");
        let stdout_preview = eval_json["stdout_preview"]
            .as_str()
            .expect("stdout_preview")
            .replace("\r\n", "\n");
        assert_eq!(stdout_preview, "ok\n");

        let close = RlmCloseTool
            .execute(json!({"name": "sample"}), &ctx)
            .await
            .expect("close");
        assert!(close.content.contains("sample"));
    }

    #[tokio::test]
    async fn rlm_eval_closes_the_context_when_the_interpreter_dies() {
        // The interpreter exits mid-round. The kernel kept in the session
        // could never run again, yet every later eval went to it and failed
        // on the dead pipe.
        let ctx = ctx();
        RlmOpenTool
            .execute(json!({"name": "dying", "content": "alpha\nbeta"}), &ctx)
            .await
            .expect("open");
        let eval = eval_tool(None, "deepseek-v4-flash");

        let first = eval
            .execute(
                json!({"name": "dying", "code": "import os; os._exit(1)"}),
                &ctx,
            )
            .await
            .expect_err("the interpreter exits before the round ends");
        assert!(
            first.to_string().contains("closed stdout mid-round"),
            "{first}"
        );

        let second = eval
            .execute(json!({"name": "dying", "code": "print('ok')"}), &ctx)
            .await
            .expect_err("the context is closed after the interpreter died");
        assert!(second.to_string().contains("is closed"), "{second}");

        RlmCloseTool
            .execute(json!({"name": "dying"}), &ctx)
            .await
            .expect("a closed context still closes");
    }

    #[tokio::test]
    async fn rlm_eval_hard_timeout_leaves_the_context_closed() {
        // The deadline drops the eval future mid-flight. The kernel used to
        // stay in the session, still running the wedged code: the next eval
        // waited out the same deadline again instead of reporting "closed".
        let ctx = ctx();
        RlmOpenTool
            .execute(json!({"name": "wedged", "content": "alpha\nbeta"}), &ctx)
            .await
            .expect("open");
        let eval = eval_tool(None, "deepseek-v4-flash")
            .with_hard_timeout(std::time::Duration::from_millis(300));

        let first = eval
            .execute(json!({"name": "wedged", "code": "while True: pass"}), &ctx)
            .await
            .expect_err("the infinite loop hits the deadline");
        assert!(
            first.to_string().contains("exceeded the hard deadline"),
            "{first}"
        );

        let second = eval
            .execute(json!({"name": "wedged", "code": "print('ok')"}), &ctx)
            .await
            .expect_err("the context is closed after the deadline");
        assert!(second.to_string().contains("is closed"), "{second}");

        RlmCloseTool
            .execute(json!({"name": "wedged"}), &ctx)
            .await
            .expect("a closed context still closes");
    }

    #[tokio::test]
    async fn rlm_eval_final_returns_handle() {
        let ctx = ctx();
        RlmOpenTool
            .execute(json!({"name": "finals", "content": "body"}), &ctx)
            .await
            .expect("open");

        let eval = eval_tool(None, "deepseek-v4-flash")
            .execute(
                json!({"name": "finals", "code": "finalize('done', confidence=0.8)"}),
                &ctx,
            )
            .await
            .expect("eval");
        let eval_json: Value = serde_json::from_str(&eval.content).expect("eval json");
        assert_eq!(eval_json["final"]["kind"], "var_handle");
        assert_eq!(eval_json["final"]["name"], "final_1");
        assert_eq!(eval_json["confidence"], 0.8);

        RlmCloseTool
            .execute(json!({"name": "finals"}), &ctx)
            .await
            .expect("close");
    }

    #[tokio::test]
    async fn rlm_eval_final_preserves_json_handle() {
        let ctx = ctx();
        RlmOpenTool
            .execute(json!({"name": "json-final", "content": "body"}), &ctx)
            .await
            .expect("open");

        let eval = eval_tool(None, "deepseek-v4-flash")
            .execute(
                json!({"name": "json-final", "code": "finalize({'answer': 42, 'items': ['a', 'b']})"}),
                &ctx,
            )
            .await
            .expect("eval");
        let eval_json: Value = serde_json::from_str(&eval.content).expect("eval json");
        assert_eq!(eval_json["final"]["kind"], "var_handle");
        assert_eq!(eval_json["final"]["type"], "dict");
        assert_eq!(eval_json["final"]["length"], 2);

        let read = HandleReadTool
            .execute(
                json!({"handle": eval_json["final"].clone(), "jsonpath": "$.items[*]"}),
                &ctx,
            )
            .await
            .expect("read final handle");
        let read_json: Value = serde_json::from_str(&read.content).expect("read json");
        assert_eq!(read_json["matches"], json!(["a", "b"]));

        RlmCloseTool
            .execute(json!({"name": "json-final"}), &ctx)
            .await
            .expect("close");
    }

    #[test]
    fn rlm_configure_numeric_fields_need_whole_numbers_and_cap_before_narrowing() {
        assert_eq!(configure_timeout(&json!(0)).ok(), Some(1));
        assert_eq!(configure_timeout(&json!(900)).ok(), Some(600));
        assert!(configure_timeout(&json!(1.5)).is_err());
        assert!(configure_timeout(&json!(-3)).is_err());
        assert_eq!(
            configure_depth(&json!(u64::from(u32::MAX) + 1)).ok(),
            Some(HARD_SUB_RLM_DEPTH_CAP)
        );
        assert!(configure_depth(&json!("2")).is_err());
    }

    #[tokio::test]
    async fn rlm_configure_metadata_omits_stdout() {
        let ctx = ctx();
        RlmOpenTool
            .execute(json!({"name": "quiet", "content": "body"}), &ctx)
            .await
            .expect("open");
        RlmConfigureTool
            .execute(
                json!({"name": "quiet", "output_feedback": "metadata", "sub_rlm_max_depth": 99}),
                &ctx,
            )
            .await
            .expect("configure");

        let eval = eval_tool(None, "deepseek-v4-flash")
            .execute(json!({"name": "quiet", "code": "print('hidden')"}), &ctx)
            .await
            .expect("eval");
        let eval_json: Value = serde_json::from_str(&eval.content).expect("eval json");
        assert!(eval_json.get("stdout_preview").is_none());

        RlmCloseTool
            .execute(json!({"name": "quiet"}), &ctx)
            .await
            .expect("close");
    }
}
