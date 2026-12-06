//! Host-side [`AgentExecutor`] — the home of the production turn loop.
//! It replaced the retired legacy turn handler (~2.4k lines) —
//! `Engine::handle_send_message` now routes through [`HostAgentExecutor`],
//! and the legacy handler is deleted. Provenance comments below that
//! attribute behavior to that retired fn; its full ~2.4k-line body is
//! viewable via `git show ab4f4fc5:crates/agent-runtime/src/engine/turn_loop.rs`
//! in the pre-fork history.
//!
//! The framework-core [`DefaultAgentExecutor`](codesmith_agent::executor::DefaultAgentExecutor)
//! is the minimal, host-agnostic reference loop. [`HostAgentExecutor`] is the
//! host-side [`AgentExecutor`] impl that absorbed the production guardrails
//! slice by slice (compaction / capacity / approval / steer /
//! transparent-retry / early-tool-start / subagent / LSP / loop-guard / cycle).
//! The three host→framework bridges compose it:
//!
//! - [`ToolSpecAdapter`](crate::tools::framework_adapter::ToolSpecAdapter) —
//!   production `ToolSpec`+`ToolContext` → framework `Tool` (the `run` path).
//! - [`CallbackBridge`](crate::callback_bridge::CallbackBridge) — `mpsc::Sender<Event>`
//!   + `HookHost` → framework `Callback` (tool-lifecycle hooks).
//! - [`SessionChatHistory`](crate::session_history::SessionChatHistory) —
//!   production `Session` → framework `ChatHistory` (the transcript).
//!
//! ## Absorbed guardrails
//!
//! [`HostAgentExecutor`] runs the LLM↔tool loop (with an inline stream reducer,
//! `reduce_stream`, that replaced the CORE `accumulate_stream` and emits
//! streaming deltas to `Callback::on_stream_delta` in real time) and absorbs
//! the production guardrails slice by slice. Ten are in:
//!
//! 1. **loop-guard** (`LoopGuard`) — the 3rd identical tool call in a turn is
//!    blocked (a `ToolResult` error is fed back instead of executing), and 3 / 8
//!    consecutive failures of the same tool warn / halt the turn. The guard state
//!    is a local `LoopGuard` that persists across steps within one `run` (matching
//!    the retired turn handler). This was the proof that local-state guardrails need no
//!    interior mutability: `&self` suffices, `LoopGuard` is local, and
//!    `mpsc::Sender::send` takes `&self`.
//! 2. **LSP flush** ([`LspProbe`]) — the **first guardrail needing interior
//!    mutability**. After a successful edit (`edit_file` / `write_file`), the
//!    configured [`LspManagerApi`] is probed for diagnostics and the resulting
//!    [`DiagnosticBlock`]s accumulate in `LspProbe.pending` — an
//!    `Arc<std::sync::Mutex<Vec<DiagnosticBlock>>>`, because [`AgentExecutor::run`]
//!    is `&self` while the accumulator is mutated (push on collect, `mem::take` on
//!    flush). The lock is never held across an `await` (collect awaits
//!    `diagnostics_for` outside the lock; flush takes+drops the lock before
//!    `history.push`) — matching the [`CallbackBridge`](crate::callback_bridge::CallbackBridge)
//!    state pattern. Because the `Mutex` lives on the executor struct, pending
//!    diagnostics persist across `run` invocations on the same executor — matching
//!    the production `Engine.pending_lsp_blocks` field semantics (an edit on a turn
//!    that ends before the next request — e.g. a `MaxSteps` halt — surfaces its
//!    diagnostics on the next turn's first pre-request flush).
//! 3. **transparent-retry** (`stream_with_transparent_retry`) — the **first
//!    seam-2 guardrail**. When the stream dies mid-flight before any content is
//!    committed (`reduce_stream` returns `StreamReduceOutcome::Empty`), the
//!    executor silently re-issues the SAME request up to
//!    `MAX_STREAM_RETRIES` (3) times before propagating the failure, mirroring
//!    the retired turn handler's outer "stream died with nothing" retry
//!    (the retired turn handler). A stream that dies *after* content was
//!    received returns `Partial` — the partial content is surfaced (not
//!    retried), mirroring production's `any_content_received` guard. A healthy
//!    round resets the budget. The retry counter is a local `u32` that
//!    persists across steps within one `run` (matching loop-guard's local-state
//!    pattern); the retry is transparent to the [`Callback`] (`on_llm_start` /
//!    `on_llm_end` fire once per step, a `Status` event is the only retry
//!    surfacing). See "Known gaps" below for reactive capacity recovery.
//! 4. **steer** (`drain_steers`) — lets a
//!    user inject additional text input into an in-flight turn: at the top of
//!    each step, queued steers are drained into the transcript as `user`
//!    messages (plus the mid-stream buffer flush and the sub-agent hold's
//!    steer arm). Full semantics, receiver rationale, and the drain-site map
//!    live in the `engine/turn/seams.rs` module docs.
//! 5. **approval** (`request_approval`)
//!    — gates write / code-execution tools behind user permission: emits
//!    `Event::ApprovalRequired` and blocks on the decision channel (denied ⇒
//!    `permission_denied` error, tool skipped). Full semantics and the
//!    by-design gap inventory live in the `engine/turn/approval.rs` module
//!    docs. The same channel carries the post-run sandbox gate
//!    (`request_elevation`): a call that came back sandbox-denied while the
//!    turn auto-approves is handed to the host as `Event::ElevationRequired`
//!    and either re-run with the host's policy or left refused.
//! 6. **compaction** (`run_compaction`) —
//!    keeps the transcript within the model's context window. At the top of
//!    each step (after steer drain, before the LSP flush), the executor runs a
//!    two-stage shrink mirroring the retired turn handler's pre-request
//!    compaction (the retired turn handler): (a) **micro-compaction** — if the
//!    accumulated tool-result bytes breach the `32KB` cache trigger,
//!    [`micro_compact_messages`] rewrites stale tool results to the cleared
//!    placeholder (no LLM call); then (b) **auto-compaction** — if
//!    [`should_compact`] passes (enough messages past the keep-recent window),
//!    [`compact_messages_safe`] calls the LLM for a summary and replaces the
//!    transcript with the compacted one. Both stages wholesale-replace the
//!    transcript via `ChatHistory::replace_all` (the audited bulk-replace
//!    hook the trait now exposes; it lands in the session's AppendLog
//!    rebuild record and emits `Event::TranscriptRebuilt`). The probe carries
//!    `micro_state: Arc<std::sync::Mutex<MicroCompactState>>` and
//!    `circuit_breaker: Arc<std::sync::Mutex<CompactionCircuitBreaker>>` —
//!    `std::sync::Mutex` like steer / LSP (no lock crosses an `await`: messages
//!    are cloned out before the async `compact_messages_safe` call), and
//!    because the `Mutex`es live on the executor struct the breaker / micro
//!    state persist across `run` invocations on the same executor (matching
//!    the production `Engine.micro_compact_state` / `.compaction_circuit_breaker`
//!    fields — a failed compaction on turn N still trips the breaker on turn
//!    N+1). A tripped breaker (3 consecutive failures) throttles further
//!    compaction attempts. See "Known gaps in compaction" below for the
//!    post-compact cleanup (25c) and enhancements deferrals (summary-prompt
//!    merge absorbed ✅ in slice 25a §E; attachment reinject absorbed ✅ in
//!    slice 25b §E).
//! 7. **capacity** (`run_capacity_preflight`)
//!    — the **always-on hard token-budget preflight** (Gate B). After
//!    compaction (so the estimate reflects the just-compacted transcript) and
//!    before the LSP flush, the executor estimates input tokens via
//!    [`estimate_input_tokens_conservative`] and, if the estimate exceeds the
//!    turn's input budget ([`context_input_budget_for_window`], fed the
//!    engine-resolved effective window),
//!    attempts emergency recovery via `recover_context_overflow`
//!    (mirrors the retired turn handler). The recovery cascade runs
//!    micro-compaction (best-effort, fresh state) → forced full LLM compaction
//!    (`compact_messages_safe` with `enabled = true`, lowered
//!    `token_threshold`, zeroed `auto_floor_tokens` — bypassing the
//!    cache-preservation floor) → hard trim of oldest messages (keeping
//!    `MIN_RECENT_MESSAGES_TO_KEEP`). On success, the step restarts so the
//!    request snapshot picks up the compacted transcript; on budget exhaustion
//!    (`MAX_CONTEXT_RECOVERY_ATTEMPTS = 2`), the turn hard-fails with
//!    `StopReason::Error`. The probe is stateless — the per-run recovery
//!    counter is a local `u8` (like the transparent-retry counter), resetting
//!    to 0 on a healthy stream round. The opt-in `CapacityController` (Gate A,
//!    off by default) is absorbed (slice 33 §E: probe + observe + decide +
//!    signal at seam-1/seam-4/error-escalation + post-`run` state-work
//!    application; slices 3a/3b/3c §E: the mid-loop transcript portions for
//!    `VerifyAndReplan` / `VerifyWithToolReplay` / `TargetedContextRefresh`
//!    respectively). The reactive seam-2 path (provider context-length
//!    rejection → recovery) is absorbed — `stream_with_transparent_retry`
//!    classifies a pre-stream `Err` and runs the same
//!    `recover_context_overflow`. See "Known gaps in capacity" below.
//! 8. **early-tool-start** (`early_start_safe` + `EarlyToolTask`) — the
//!    **second seam-2 guardrail**. When a tool block reaches
//!    `ContentBlockStop` mid-stream, `reduce_stream` finalizes its input and
//!    — if `early_start_safe` passes (read-only + no approval + no
//!    code-exec / file-write) — `tokio::spawn`s the tool immediately so its
//!    result is ready by the time the executor reaches the tool loop, mirroring
//!    the retired turn handler's `early_tool_start_safe` + `early_tool_tasks`
//!    map. The tool loop
//!    pops the task by wire `id`, re-verifies name + input (the model could in
//!    principle revise args after the block closed), and awaits the
//!    `JoinHandle` to reuse the result instead of re-running the tool; an
//!    args mismatch, a loop-guard block, a denied approval, or a
//!    `NotAvailable` pops + `Drop`-aborts the orphaned task. The map is a
//!    per-step local `HashMap` (not an executor field — unlike LSP / steer /
//!    approval / compaction / capacity, this guardrail has no cross-step state),
//!    so the constructor signature is unchanged; on a `continue` (capacity
//!    `RetryStep` / reactive `RecoveredContextOverflow`) the stream either
//!    never opened or died before any content ⇒ no `ContentBlockStop` ⇒ the
//!    map is empty. `EarlyToolTask::Drop` aborts the `JoinHandle` so an
//!    unreused task never leaks a background task (aborting a completed task is
//!    a no-op, so the reuse path's await-then-drop is safe). See "Known gaps in
//!    early-tool-start" below for the ToolCallStarted bridge dedup, the
//!    spawn-time loop-guard, and the per-input approval.
//! 9. **subagent post-stream drain** (`subagent` field) — the **third seam-2
//!    guardrail**. When the model finishes a step with no tool calls, any child
//!    sub-agent completions that arrived (queued during inference or between
//!    turns) are drained via `try_recv` and injected as
//!    `<codesmith:runtime_event kind="subagent_completion">` user messages
//!    (the sentinel contract in `prompts/base.md`), then the turn resumes —
//!    mirroring the retired turn handler's non-blocking completion drain.
//!    The executor
//!    has no goal-continuation / REPL resume branches (thinking-only is now
//!    handled as a terminal status — slice 39 §E — not a resume), so this single
//!    drain site (the `tool_uses.is_empty()` arm) covers both production drains.
//!    A second, pre-request drain
//!    (`drain_subagent_completions`,
//!    in the step-top seam) delivers completions parked between steps or
//!    between turns ahead of the next request, so a settled child is read on
//!    this request rather than after the model's next reply; the post-stream
//!    arm keeps completions that land during inference and the blocking hold.
//!    The receiver is
//!    `Option<Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<SubAgentCompletion>>>>` —
//!    `tokio::sync::Mutex` (not `std::sync::Mutex`) because the blocking hold's
//!    `biased select!` calls `recv().await` across the guard (same rationale as
//!    the steer receiver's migration), and it persists across `run` invocations
//!    (matching `Engine.rx_subagent_completion`). The **blocking hold** for
//!    still-running children (`should_hold_turn_for_subagents` + a `biased
//!    select!` over cancel / completion `recv().await` / steer `recv().await`)
//!    is **absorbed ✅** — it uses `SubAgentApi::running_count` (the
//!    `Self::subagent_api` field) and the `tokio::sync::Mutex` receiver; the
//!    hold's own `select!` cancel arm is **Checkpoint E** (the executor's
//!    `CancellationToken` is absorbed — see guardrail 10 — and the hold's cancel
//!    race is wired there). The steer arm of the same `select!` closes the steer
//!    post-stream resume gap (see below). `ContextPatch` apply
//!    (tighten-only `auto_approve`/`trust_mode`) is still deferred — it mutates
//!    `Session` state not reachable through `ChatHistory`, and production
//!    hardcodes `context_patch: None` today. See "Known gaps in subagent" below.
//! 10. **cancel-token** (`cancel_token` field +
//!     `is_cancelled`) — the
//!     **first cross-cutting guardrail**. An optional
//!     [`CancellationToken`] (`None` ⇒ all
//!     cancel checks are no-ops) mirrors production's seven turn-cancellation
//!     checkpoints; a cancelled turn surfaces
//!     [`StopReason::Interrupted`]
//!     (distinct from `Error`) so the host can show "cancelled" rather than
//!     "failed". The checkpoint map (A/B/C/D/G + the approval cancel race +
//!     the steer stale-drain + Checkpoint E) lives in the
//!     `engine/turn/seams.rs` module docs.
//!
//! Guardrail status (loop-guard warn/halt, transparent-retry "retrying n/3",
//! steer "Steer input accepted", compaction "Compaction completed/failed",
//! capacity "Emergency context compaction …", subagent "Resuming turn with N
//! sub-agent completion(s)") surfaces over the host's `Event` channel
//! (`event_tx`) — **not** via the framework `Callback`: guardrails are
//! host-side concerns and the `Callback` trait stays untouched per ROADMAP §E.
//!
//! It is **wired into `handle_send_message`** (slice 20 §E cutover) and is
//! the live production turn path; the retired turn handler is deleted. The
//! composition proof (the three bridges light up end-to-end inside a real
//! `AgentExecutor::run` driving a real `ToolSpec` over a real `Session`; see the
//! headline test) plus the guardrails absorbed at the seams below hold.
//!
//! ## Guardrail insertion points
//!
//! The loop has four seams where guardrails are absorbed incrementally:
//!
//! 1. **per-step pre-request** — ✅ **steer drain** (queued user inputs injected
//!    before the request snapshot) + ✅ **system-prompt refresh** (fold the
//!    accumulated compaction summary into the per-step snapshot at the top of
//!    the loop, mirroring production's per-step `Engine::refresh_system_prompt`
//!    at retired the retired turn handler which folds `session.compaction_summary_prompt`
//!    — slice 38 §E; the model thus sees a just-produced compaction summary on
//!    the next step's request within the same turn) + ✅ **compaction**
//!    (micro-compact stale tool results, then auto-compact via an LLM summary
//!    when over threshold) + ✅ **capacity preflight** (hard token-budget gate
//!    + emergency recovery via forced compaction / hard trim) + ✅ **LSP flush**
//!    (drain pending diagnostics into a synthetic `user` message).
//! 2. **per-step post-stream** — ✅ **inline stream reduction** (the
//!    `reduce_stream` reducer replaced `accumulate_stream`; it emits text /
//!    thinking deltas to `Callback::on_stream_delta` in real time and tracks
//!    `any_content_received` so a stream that dies after content surfaces the
//!    partial turn instead of retrying) + ✅ **transparent-retry** (re-issue the
//!    request when the stream dies before any content commits, up to 3 times) +
//!    ✅ **early-tool-start** (at `ContentBlockStop` for a tool block, finalize
//!    the input and `tokio::spawn` a read-only tool so its result is ready by
//!    the tool loop) + ✅ **subagent post-stream drain** (when the model returns
//!    no tool calls, `try_recv`-drain queued child completions, inject each as a
//!    sentinel `user` message, and resume the turn) + ✅ **subagent blocking
//!    hold** (when the non-blocking drain found nothing but children are still
//!    running, block on a `biased select!` over cancel / completion `recv().await`
//!    / steer `recv().await`, emitting "Waiting on N sub-agent(s)") + ✅
//!    **thinking-only handling** (issue #1727: when the stream yields only a
//!    `Thinking` block — no `Text`, no `ToolUse` — do not persist the
//!    thinking-only assistant message, since DeepSeek's chat API rejects
//!    assistant messages containing only a thinking block, and emit a single
//!    status at the clean no-tool-calls tail via
//!    `should_emit_thinking_only_status`, the decision deferred past the steer
//!    flush / sub-agent drain resume branches so a resume never shows a
//!    spurious "turn ended" notice — slice 39 §E) + ✅ **output-limit tail
//!    notice** (a response the provider cut at its output cap that carries no
//!    tool call ends the turn on an unfinished message, so the tail says so;
//!    it neither resumes the turn nor cuts the stream before the cap).
//! 3. **per-tool** — ✅ **loop-guard `record_attempt`** (block the 3rd identical
//!    call) + **`record_outcome`** (warn at 3 / halt at 8 consecutive failures) +
//!    ✅ **approval** (emit `ApprovalRequired` + block on the decision channel
//!    for write/code tools; denied ⇒ `permission_denied` error, tool skipped) +
//!    ✅ **early-tool-start reuse** (pop a speculatively-started task by id;
//!    reuse if name+input match, else `Drop`-abort + run fresh) +
//!    **LSP post-edit collect** (probe diagnostics after a successful edit);
//!    ✅ **parallel dispatch** (slice 40 §E: `plan_tool_execution_batches`
//!    batches consecutive read-only, no-approval `tool_uses` into `Parallel`
//!    batches run concurrently via `FuturesUnordered`; each unsafe tool is its
//!    own `Serial` batch; outcomes are index-preserving and `record_outcome` /
//!    LSP / read-file / error-escalation / push `ToolResult` run in a
//!    sequential post-batch pass; `on_tool_start`/`on_tool_end` fire per-batch
//!    LIFO. Deferred: `multi_tool_use.parallel` parsing (host concern),
//!    `tool_exec_lock` (unnecessary for single-loop dispatch)).
//! 4. **per-step post-tool** — ✅ **loop-guard halt short-circuit** (returns
//!    `StopReason::Error`); ✅ capacity post-tool checkpoint (opt-in
//!    `CapacityController` Gate A absorbed slice 33 §E + error-escalation
//!    absorbed slice 34 §E, both post-`run` application; the transcript portions
//!    for `VerifyAndReplan` / `VerifyWithToolReplay` run mid-loop here — slices
//!    3a/3b §E). The hard token-budget preflight (Gate B) is absorbed at seam 1.
//!
//! Streaming deltas (`MessageDelta` / `ThinkingDelta`) now flow through the
//! framework `Callback::on_stream_delta` seam — the inline stream reducer
//! (`reduce_stream`) replaced the CORE `accumulate_stream` call, emitting
//! each text/thinking delta to the callback in real time (§E inline-stream-
//! reduction slice). The `CallbackBridge` maps them onto the host's
//! `Event::MessageDelta` / `Event::ThinkingDelta` channel. Block-lifecycle
//! events (`MessageStarted` / `ThinkingStarted` / `ThinkingComplete` /
//! `MessageComplete`) **are** synthesized at `ContentBlockStart` /
//! `ContentBlockStop` for text/thinking blocks (§E block-lifecycle slice),
//! letting the host's UI frame a block before its first delta and mark it done
//! when its last delta lands. Tool-call-start events (`StreamDelta::ToolCallStarted`,
//! fired on `ContentBlockStop` for tool blocks) announce a tool call as soon as
//! its input is finalized — the `Callback::on_tool_start` trait carries the
//! wire id, so the `CallbackBridge` uses the real wire id (no `bridge-{n}`
//! synthesis) and deduplicates the stream-time emission against the
//! execute-time `on_tool_start`.
//!
//! The "known gaps in the LSP flush" inventory moved with the collect /
//! flush pair to the `engine/turn/postprocess.rs` module docs.
//!
//! ## Known gaps in the system-prompt refresh (by design)
//!
//! - **base re-assembly is host-side** — production's `Engine::refresh_system_prompt`
//!   (`mod.rs:2521`) re-assembles the base from `self.config` +
//!   `crate::memory`/`skills`/`slop_ledger` (incl. the SlopLedger completion-gate
//!   block) and is `&mut self` on `Engine`. The executor is `&self` during `run`
//!   (`&mut Engine` is borrowed to construct + drive it), so it cannot re-run the
//!   full re-assembly mid-loop. But the base is **stable during a turn** (the host
//!   re-assembles it once per turn pre-`run` at `mod.rs:1127`; config/memory/skills
//!   don't change mid-turn), so the executor folds *only* the accumulated
//!   compaction summary (the sole mid-turn-changing input) via
//!   `refresh_system_prompt_snapshot`. This narrows the slice-25a static-snapshot
//!   rationale ("base static; summary folded mid-loop"), closing the same-turn
//!   visibility gap: a compaction summary produced this turn now reaches the model
//!   on the next step's request, not next turn's.
//! - **mid-turn slop-ledger / memory / skills on-disk changes not reflected** —
//!   a tool that writes the slop ledger mid-turn won't surface its completion-gate
//!   block until the host's next pre-`run` re-assembly (the base is the per-turn
//!   snapshot). Niche (the slop ledger is rarely written mid-turn) and consistent
//!   with the stable-base assumption above; a future resolver-closure probe (like
//!   `TurnMetaProbe`) could re-invoke `Engine::refresh_system_prompt` if needed.
//!
//! ## Known gaps in thinking-only handling (by design)
//!
//! - **goal-continuation inside the turn: evaluated and dropped (round 11
//!   TODO-75)** — the retired turn handler injected a continuation prompt
//!   at the `tool_uses.is_empty()` tail and resumed the turn (capped at 3
//!   per turn). The goal round driver (`engine/idle_wake.rs`, round 10
//!   TODO-71) now provides that continuation for every `idle_wake` host —
//!   a clean turn end (including the thinking-only tail) drives the next
//!   round under the token budget and `MAX_GOAL_ROUNDS` — and hosts that
//!   keep `idle_wake` off (exec, embeds) exit or idle instead of driving,
//!   by the same decision that governs every synthesized turn. A second,
//!   in-turn mechanism would double-drive goals (its 3-per-turn cap
//!   counting beside the round cap) for no host that wants it; the
//!   `MAX_GOAL_CONTINUATIONS_PER_TURN` constant is retired.
//!   **inline REPL** (```repl fenced blocks executed via `PythonRuntime`,
//!   fed back as `<turn_meta>`) stays unwired: the infra is live
//!   (`repl/sandbox.rs` + `repl/runtime.rs`) but has no consumer — a
//!   larger slice with a real need.
//! - **placeholder thinking for tool-call turns not injected** — the *inverse*
//!   gap: when the model made tool calls but streamed no reasoning, production
//!   injected a `"(reasoning omitted)"` placeholder `Thinking` block because
//!   DeepSeek's thinking-mode API requires `reasoning_content` on every
//!   tool-call assistant message (the retired turn handler). The executor
//!   persists the finalized blocks verbatim (`finalize_blocks`), so it omits
//!   the placeholder. A separate gap, not part of thinking-only *handling*
//!   (which is about a thinking-*only* response), and not addressed here.
//!
//! The "known gaps in transparent-retry" inventory moved with the stream code
//! to the `engine/turn/stream.rs` module docs.
//! The "known gaps in approval" inventory moved with the approval code to
//! the `engine/turn/approval.rs` module docs.
//!
//! ## Known gaps in compaction (by design)
//!
//! - **summary-prompt merge absorbed ✅ (post-`run`, slice 25a §E)** —
//!   [`compact_messages_safe`] computes a `CompactionResult` carrying
//!   `summary_prompt: Option<SystemPrompt>` (the rolled-up summary meant to be
//!   merged into the system prompt). Production feeds it through
//!   `merge_compaction_summary`, which folds it into `session.system_prompt`.
//!   The framework [`ChatHistory`] exposes no system-prompt setter (the
//!   executor's system prompt is the static `config.system`), so the summary is
//!   recorded into the executor's
//!   [`pending_compaction_summary`](HostAgentExecutor::take_pending_compaction_summary)
//!   slot (accumulated across a turn's compactions via
//!   [`crate::compaction::merge_system_prompts`]) and the host folds it into
//!   `session.system_prompt` after `run` returns — behavior-equivalent to
//!   merging mid-`run` since the executor's system prompt is a static snapshot
//!   (the merged summary only matters for the *next* turn's re-snapshot). The
//!   LLM also still sees the summary in the rolled-up transcript body.
//! - **attachment reinject absorbed ✅ (during `run`, slice 25b §E)** —
//!   production's `reinject_compaction_attachments` re-inserts plan / todos /
//!   subagents / read-file snapshots that were compacted out, so the model
//!   keeps the working set. Those attachments are host-coupled
//!   (`session.plans` / `session.todos` / sub-agent state); the framework
//!   [`ChatHistory`] carries none of it, so the executor reaches them through a
//!   [`ReinjectProbe`] (`plan_state` / `todos` / `recent_read_files` `Arc`
//!   clones, the last mirroring slice 22's `working_set` Arc-ification) plus
//!   its own `subagent_api` (`live_running_snapshots`) and `turn_meta`
//!   (the `<turn_meta>` enrich block). It fires right after the transcript
//!   replace in both full-compact `Ok(result)` arms of `run_compaction` /
//!   `recover_context_overflow` — `None` budget for auto-compact (dedup +
//!   push only), `Some(target_budget)` for the hard-ceiling recovery (dedup +
//!   budget trial + push). The micro-compact arms are untouched (they clear
//!   tool-result content in place, not attachment messages). See
//!   `HostAgentExecutor::reinject_compaction_attachments`.
//!   - **read-file observe site absorbed ✅** — `recent_read_files` is now
//!     populated *during* `run` by the (3) per-tool seam: when a `read_file`
//!     tool succeeds, the executor feeds the compacted/sanitized output
//!     (`compact_tool_result_for_context` — strips hidden Unicode attacks via
//!     `partially_sanitize_unicode`, HackerOne #3086545) into
//!     [`ReinjectProbe::record_read_file_result`], which dedup-by-path + push +
//!     trim on the shared `Arc<VecDeque<RecentReadFile>>`. Mirrors the retired
//!     the retired turn handler. No-op when `reinject` is `None` (no probe ⇒ no
//!     `Arc` to write ⇒ the data would never be read by a reinject). The
//!     `run_compaction` reinject's provider-budget is absorbed ✅ (slice 31 §E)
//!     — `ReinjectProbe` carries `api_provider` (paired with `model`) and
//!     `run_compaction`'s Ok arm passes `ReinjectProbe::provider_input_budget()`
//!     instead of `None`, budget-trialing candidates against the turn's
//!     effective input budget so reinject doesn't push back over after
//!     auto-compaction (mirrors production's budget at `mod.rs:1465` /
//!     `:1620`).
//! - **post-compact cleanup absorbed ✅ (post-`run`, slice 25c §E)** — production's
//!   `post_compact_cleanup` force-rebuilds the working set and resets per-file
//!   cycle state (`micro_compact_state` / `circuit_breaker` /
//!   `last_system_prompt_hash`) after a compaction (the transcript the working
//!   set was derived from is now stale). The three plain `Session` fields are
//!   only reachable through `&mut Session`, which the executor can't hold
//!   during `run`; the reset only matters for the next turn anyway (like the
//!   25a summary merge), so the executor records a `signal_post_compact_cleanup`
//!   slot and the host runs the existing `post_compact_cleanup(&mut
//!   self.session)` free fn post-`run` (single source — no mid-run `CleanupProbe`
//!   or Arc-ification of the plain fields needed; the probe's
//!   `circuit_breaker` / `micro_state` are fresh-each-turn anyway since the
//!   executor is constructed per-turn, so resetting the session's vestigial
//!   fields is harmless and matches production intent). The signal fires on
//!   any *non-merge* compaction (pre-request micro / recovery micro /
//!   hard-trim) and NOT on the full-compact arms (which record a
//!   `summary_prompt` for the 25a merge), preserving the production XOR
//!   `full→merge`, `micro/partial→cleanup`. The host runs merge FIRST then
//!   cleanup (mirrors production's `partial→both` order at `mod.rs:1901` →
//!   `:1905`); when both fire, cleanup clears the `last_system_prompt_hash`
//!   merge just set → next turn re-assembles. Of the four resets, only two
//!   are live-meaningful (`last_system_prompt_hash = None` forces next-turn
//!   `refresh_system_prompt` re-assembly; `working_set.force_rebuild()` clears
//!   stale entries); the `micro_compact_state` / `circuit_breaker` resets hit
//!   vestigial session fields the live compaction path doesn't read (the live
//!   path uses the probe's divorced slots).
//! - **enhancements passed `None`** — production's
//!   `build_compaction_enhancements` supplies PreCompact hooks + a
//!   session-memory-first summary seed. None of that surfaces through the
//!   framework `Callback` / `ChatHistory` seam yet; `compact_messages_safe` is
//!   called with `enhancements = None`. Wires in with the PreCompact hook
//!   slice.
//! - **working-set pins/paths passed `None`** — production threads
//!   `external_pins` / `external_working_set_paths` (the host's derived
//!   working set) into `should_compact` / `compact_messages_safe` so the
//!   summarizer preserves pinned files. The executor has no working-set
//!   derivation here; both are `None` (compaction uses the internally-derived
//!   paths, matching `recover_context_overflow`'s forced path). Wires in with
//!   the working-set slice.
//! - **`emit_session_updated` on the post-`run` closure ✅ (slice 25a/25c §E)**
//!   — the host emits a `SessionUpdated` UI refresh alongside the post-`run`
//!   compaction closure (the 25a summary merge and/or the 25c cleanup, when
//!   either signal fired). The mid-`run` transcript replacements (`clear()` +
//!   `push()`) in `run_compaction` / `recover_context_overflow` / `reinject`
//!   still don't emit per-phase (they go through `ChatHistory::push`, which
//!   `SessionChatHistory` fans out as `SessionUpdated` in production but is a
//!   no-op in the executor's own tests); the post-`run` emit is the
//!   authoritative refresh.
//! - **no backoff delay in tests** — on a compaction failure the executor only
//!   records it with the breaker and surfaces a status event (no sleep);
//!   production adds an exponential backoff before retrying. Non-transient
//!   errors return immediately from `compact_messages_safe`, so the breaker's
//!   consecutive-failure trip (3) is the throttle. The backoff threads in at
//!   the wire-in step.
//!
//! ## Known gaps in capacity (by design)
//!
//! - **responsive compact cascade (Phase 1) deferred** — production's
//!   `recover_context_overflow` runs a four-step responsive cascade
//!   (micro → partial-from → partial-up-to → full) before falling back to
//!   forced full compaction. Partial compaction summarizes only a slice of the
//!   transcript (preserving the prefix cache) — an optimization, not a
//!   correctness path. This executor skips straight to forced full compaction
//!   + hard trim, which is more aggressive (full summary instead of partial)
//!   but always recovers (the hard trim is the ultimate fallback). The
//!   responsive cascade threads in with the inline-stream-reduction slice
//!   (partial compaction needs the responsive state machine, which is
//!   `Session`-internal).
//! - **reactive seam-2 path absorbed** ✅ — production also triggers
//!   `recover_context_overflow` when the provider rejects the request with a
//!   context-length error (the retired turn handler). This executor now does the
//!   same: `stream_with_transparent_retry` classifies a pre-stream `Err` via
//!   `is_context_length_error_message` and, on a context-length rejection with
//!   recovery budget remaining, runs `recover_context_overflow` and signals
//!   the caller to restart the step. A successful stream open resets the
//!   recovery budget (mirrors the retired turn handler). The budget is bounded by
//!   `MAX_CONTEXT_RECOVERY_ATTEMPTS` (2) — in practice a second reactive
//!   recovery in the same turn almost always fails (the first compaction
//!   leaves a short transcript; re-summarizing the single older summary is a
//!   no-op), so the cap is a safety net the preflight path is more likely to
//!   reach than this reactive path.
//! - **opt-in `CapacityController` (Gate A) absorbed** ✅ — the off-by-default
//!   soft controller is absorbed through the executor's `capacity_gate`
//!   probe: slice 33 §E wired its observe + decide + signal at seam-1
//!   (pre-request, `observe_pre_turn`) / seam-4 (post-tool,
//!   `observe_post_tool`) / error-escalation (`decide_error_escalation`) —
//!   the engine-side error-escalation checkpoint is gone, and the two
//!   remaining `run_capacity_*_checkpoint` entry points have no production
//!   caller — with the host
//!   applying the intervention cascade post-`run` (where `&mut self.session` is
//!   back in host hands); slices 3a/3b/3c §E moved each action's transcript
//!   portion mid-loop — `VerifyAndReplan` (seam-4 reset to
//!   `{latest_user, latest_verified}`), `VerifyWithToolReplay` (seam-4 replay +
//!   `[verification replay]` note), `TargetedContextRefresh` (seam-1 compaction
//!   + reinject + local-trim fallback) — so the model sees the mutated
//!   transcript in the same step's request. The post-`run` calls run only the
//!   state work (canonical persist, system-prompt fold, emit,
//!   `mark_intervention_applied`) via `skip_transcript = true` + a carried
//!   outcome. The hard preflight (Gate B) remains always-on (above).
//! - **same recovery closure as compaction** — `recover_context_overflow`
//!   shares `run_compaction`'s absorbed post-compact paths: the
//!   `merge_compaction_summary` slot (slice 25a §E — recorded into
//!   [`HostAgentExecutor::take_pending_compaction_summary`] for the host to
//!   fold post-`run`), the `reinject_compaction_attachments` path (slice 25b
//!   §E — fires right after the transcript replace with
//!   `Some(target_budget)`; dedup + budget trial + push), **and** the
//!   `post_compact_cleanup` signal (slice 25c §E — the recovery-micro and
//!   hard-trim arms set [`HostAgentExecutor::take_pending_post_compact_cleanup`]
//!   for the host to run the cleanup free fn post-`run`). Still deferred (see
//!   "Known gaps in compaction" above): `enhancements`, and working-set
//!   pins/paths.
//! - **cancel-token short-circuit** ✅ — production checks `!cancelled` before
//!   retrying after overflow recovery. This executor's `CancellationToken` is
//!   now absorbed: the reactive-recovery `continue` (restart step) is bounded
//!   by Checkpoint A (loop-top gate), so a cancel that landed during recovery
//!   is caught before the next step. The `recover_context_overflow` function
//!   itself has no internal cancel check (mirrors production); Checkpoint A is
//!   the bound. See guardrail 10 (cancel-token).
//!
//! The "known gaps in early-tool-start" inventory moved with the stream code
//! to the `engine/turn/stream.rs` module docs.
//! ## Known gaps in subagent (by design)
//!
//! - **blocking hold absorbed ✅** — production, when the model returns no
//!   tool calls *and* no completion is queued *but* children are still running
//!   (`should_hold_turn_for_subagents(0, running)`), blocks on a `biased
//!   select!` (the retired turn handler) over cancel / completion `recv().await`
//!   / steer `recv().await`, emitting "Waiting on N sub-agent(s)". This executor
//!   now mirrors that: the `subagent_api` field supplies `running_count().await`,
//!   and the steer + subagent receivers are `tokio::sync::Mutex` (matching
//!   approval), so the `biased select!` arms can `recv().await` across the guard.
//!   The hold's cancel arm is **Checkpoint E** (absorbed — guardrail 10). The
//!   steer arm resumes mid-turn with the steered text (closing the steer
//!   post-stream resume gap). Batched completions behind the first `recv()` are
//!   drained by a `try_recv` loop after the `select!` (mirrors
//!   the retired turn handler).
//! - **pre-request delivery absorbed ✅** — completions that land between
//!   steps (a child settling while a tool batch runs) or between turns (a
//!   cancelled / step-capped turn left children running) are delivered by
//!   `drain_subagent_completions`
//!   at the step-top seam, ahead of the request snapshot — the general agent's pre-step
//!   settlement delivery. Before this they waited for the post-stream
//!   no-tool-calls drain, so the model answered a new user message first and
//!   read the settled child only on the resume round. The post-stream drain
//!   and the blocking hold are unchanged: they cover completions that land
//!   during inference and children still running. A parent that is idle
//!   (no turn running) is still not woken — after a cancel that is the
//!   user's call, and after `MaxSteps` the cap is the point; the completion
//!   rides the next turn's first request instead.
//! - **`ContextPatch` apply deferred** — production drains each completion's
//!   `context_patch` and applies them **tighten-only** (`auto_approve` /
//!   `trust_mode` → `false`; loosen attempts rejected) to `Session` +
//!   `config.trust_mode` (the retired turn handler). `ChatHistory` exposes no
//!   `auto_approve` / `trust_mode` setter (host-coupled, same gap class as
//!   compaction's working-set / cycle-state reinject), so the patches are
//!   dropped. Production hardcodes `context_patch: None` at every
//!   `emit_parent_completion` site today, so this is a safe no-op; it matters
//!   only when a future child sets a by-value patch. Threads in at the wire-in
//!   step (`Session` reachable).
//! - **no `<turn_meta>` enrichment (by design)** — the synthetic sentinel message
//!   uses the plain `subagent_completion_runtime_message` (role `user`, no
//!   `user_text_message_with_turn_metadata` wrapper), matching production: the
//!   sentinel is a runtime-event marker, not user intent, so it carries no
//!   `<turn_meta>`. (The steer / LSP-flush pushes are now enriched ✅ when a
//!   [`TurnMetaProbe`] is present; the sentinel is deliberately not.)
//! - **steer mid-stream buffer + post-stream resume absorbed ✅** — production
//!   declares `pending_steers` before the stream loop (the retired turn handler),
//!   `try_recv`s into it after every polled event (`:721-731`, emitting "Steer
//!   input queued"), then flushes at two points: post-stream no-tools (`:1297-
//!   1307`, flush + resume) and post-tool (`:2632-2637`, flush + fall through).
//!   This executor now mirrors all three: `reduce_stream`
//!   buffers steers during streaming, the no-tool-calls arm flushes + resumes
//!   (before the sub-agent drain), the post-tool arm flushes, and the blocking
//!   hold's `biased select!` steer arm injects a steer arriving during the hold.
//!   Without the mid-stream buffer, steers arriving during the last step's
//!   streaming would be discarded by the next turn's stale drain.
//!
//! See `ARCHITECTURE.md` ("Framework-core agent seam") and `ROADMAP.md` §E.
#![allow(clippy::doc_lazy_continuation)]

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use anyhow::Result;
use tokio::sync::mpsc;

/// How often the sub-agent blocking hold re-checks `running_count()` while
/// waiting for completion sentinels. Bounds how long the turn can stay parked
/// when a child dies (panics or is aborted) without emitting its sentinel —
/// see the hold's re-check loop in [`HostAgentExecutor::run_inner`].
const SUBAGENT_HOLD_RECHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

use codesmith_agent::callback::{Callback, StopReason};
use codesmith_agent::executor::{AgentExecutor, AgentExecutorConfig};
use codesmith_agent::llm_client::LlmClientHandle;
use codesmith_agent::memory::ChatHistory;
use codesmith_agent::models::{ContentBlock, Message, SystemPrompt, Usage};
use codesmith_agent::tools::{ToolResult, ToolSet};

#[cfg(test)]
use super::approval::ApprovalDecision;
use super::capacity_flow::{
    CapacityGateProbe, replay_and_push_verification_note,
    reset_history_to_latest_user_and_verified, trim_oldest_messages_to_budget_history,
};
#[cfg(test)]
use super::context::MIN_RECENT_MESSAGES_TO_KEEP;
#[cfg(test)]
use super::context::context_input_budget_for_provider;
use super::context::{
    MAX_CONTEXT_RECOVERY_ATTEMPTS, compact_tool_result_for_context,
    context_input_budget_for_window, estimate_input_tokens_anchored,
    estimate_input_tokens_conservative,
};
use super::deliverables::DeliverablesProbe;
use super::executor_composition::TurnHarvest;
use super::loop_guard::LoopGuard;
use super::summarize_text;
use super::turn::seams::steer_preview;
use super::turn::{
    EarlyToolTask, StreamRoundOutcome, approval_intent_summary, completion_runtime_message,
    should_emit_thinking_only_status, should_hold_turn_for_subagents,
    stop_reason_indicates_output_truncation,
};
use super::{CapacityDecision, GuardrailAction, ReplayOutcome, SteerInput, TargetedRefreshOutcome};
use crate::compaction::circuit_breaker::CompactionCircuitBreaker;
use crate::compaction::micro_compact::{
    MicroCompactState, builtin_cadence_due, micro_compact_messages, should_trigger_micro_compact,
};
use crate::compaction::{
    CompactionConfig, CompactionEnhancements, compact_messages_safe, estimate_tokens, message_text,
    should_compact,
};
use crate::config_types::ApiProvider;
use crate::engine::runtime_event::{RuntimeEventKind, runtime_event_frame};
use crate::error_taxonomy::ErrorEnvelope;
use crate::events::Event;
use crate::host_services::{LspManagerApi, OpenTicketsNote};
use crate::lsp_diagnostics::DiagnosticBlock;
use crate::mode::AppMode;
use crate::subagent::SubAgentCompletion;
use crate::tool_dispatch::ToolDispatcher;
use crate::working_set::WorkingSet;
use codesmith_session::fact_ledger::FactLedger;
use tokio_util::sync::CancellationToken;

/// Bundles the LSP collaborators the executor needs for the post-edit collect /
/// pre-request flush guardrail (§E, mirroring `Engine`'s
/// `run_post_edit_lsp_hook` / `flush_pending_lsp_diagnostics`).
///
/// Carries the **interior-mutable** diagnostics accumulator —
/// `Arc<Mutex<Vec<DiagnosticBlock>>>` — because [`AgentExecutor::run`] takes
/// `&self` while the accumulator is mutated (push on collect, `mem::take` on
/// flush). This mirrors the [`CallbackBridge`](crate::callback_bridge::CallbackBridge)
/// state pattern: a `std::sync::Mutex` whose guard is never held across an
/// `await` (collect awaits `diagnostics_for` *outside* the lock; flush takes
/// and drops the lock before pushing). Because the `Mutex` lives on the
/// executor struct (via this `Option<LspProbe>` field), pending diagnostics
/// persist across `run` invocations on the same executor — matching the
/// production `Engine.pending_lsp_blocks` field semantics (an edit on a turn
/// that ends before the next request — e.g. a `MaxSteps` halt — surfaces its
/// diagnostics on the next turn's first pre-request flush). `None` on the
/// executor ⇒ LSP disabled for this run (collect + flush are no-ops). The
/// collect / flush impls live in `turn::postprocess` (codebase-health §1
/// split), which is why the fields are `pub(crate)`.
pub struct LspProbe {
    pub(crate) manager: Arc<dyn LspManagerApi>,
    /// Workspace root for relativizing edited paths (mirrors
    /// `session.workspace`, which `ChatHistory` does not expose).
    pub(crate) workspace: PathBuf,
    pub(crate) pending: Arc<std::sync::Mutex<Vec<DiagnosticBlock>>>,
}

impl LspProbe {
    /// Construct from the LSP manager + the session workspace. The pending
    /// accumulator starts empty (drained per-step on flush).
    #[must_use]
    pub fn new(manager: Arc<dyn LspManagerApi>, workspace: PathBuf) -> Self {
        Self {
            manager,
            workspace,
            pending: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }
}

/// Bundles the compaction collaborators the executor needs for the per-step
/// auto-compaction guardrail (§E, mirroring `Engine`'s seam-1 micro-compact +
/// `compact_messages_safe` auto-compaction at the top of
/// the retired turn handler's loop).
///
/// Carries two **interior-mutable** state slots —
/// `micro_state` and `circuit_breaker`, both `Arc<std::sync::Mutex<…>>` —
/// because [`AgentExecutor::run`] takes `&self` while compaction mutates them
/// (micro-compact accumulates `bytes_cleared`; the circuit breaker records
/// success/failure). This mirrors the `LspProbe::pending` /
/// `HostAgentExecutor::steer` pattern: a `std::sync::Mutex` whose guard is
/// never held across an `await` (the LLM summary call happens outside the
/// lock). Because the `Mutex`es live on the executor struct (via this
/// `Option<CompactionProbe>` field), both persist across `run` invocations on
/// the same executor — matching the production `Session.micro_compact_state`
/// / `Session.circuit_breaker` field semantics. `None` on the executor ⇒
/// compaction disabled for this run (micro-compact + auto-compact are no-ops).
/// The rapid-refill detector deliberately does **not** live here: emergency
/// recovery compacts even without a `CompactionProbe`, so its detector is a
/// [`HostAgentExecutor`] field shared by every compaction path.
///
/// The transcript itself is read/written through [`ChatHistory`]: the compacted
/// messages are applied via the trait's audited `replace_all` hook (landing
/// in the session's AppendLog rebuild record). Host-coupled follow-ups that **are**
/// absorbed: `merge_compaction_summary` (slice 25a §E —
/// [`HostAgentExecutor::take_pending_compaction_summary`]) and
/// `reinject_compaction_attachments` (slice 25b §E — [`ReinjectProbe`]).
/// Still deferred (see "Known gaps in compaction" in the module docs):
/// working-set pins/paths, `CompactionEnhancements`.
pub struct CompactionProbe {
    config: CompactionConfig,
    /// Workspace root for `plan_compaction`'s path normalization (mirrors
    /// `session.workspace`, which `ChatHistory` does not expose).
    workspace: PathBuf,
    micro_state: Arc<std::sync::Mutex<MicroCompactState>>,
    circuit_breaker: Arc<std::sync::Mutex<CompactionCircuitBreaker>>,
    /// Session fact ledger (`Session::fact_ledger`), attached by the host at
    /// wire-in so the mid-`run` compaction paths can accumulate facts from
    /// dropped messages and render the ledger section. `None` (tests) ⇒
    /// fact extraction is disabled on the executor path.
    fact_ledger: Option<Arc<std::sync::Mutex<FactLedger>>>,
    /// Snapshot of `session.compaction_summary_prompt` taken when the host
    /// assembled this executor (turn start). The auto-compaction path folds
    /// it into the next summary request (PRESERVE/ADD/UPDATE) so repeated
    /// compactions replace the carrier instead of growing it. `None` (tests,
    /// child turns) — no fold, the host keeps appending.
    previous_summary: Option<SystemPrompt>,
}

impl CompactionProbe {
    /// Construct from the compaction config + the session workspace. The
    /// micro-compact state and circuit breaker start fresh (default).
    #[must_use]
    pub fn new(config: CompactionConfig, workspace: PathBuf) -> Self {
        Self {
            config,
            workspace,
            micro_state: Arc::new(std::sync::Mutex::new(MicroCompactState::default())),
            circuit_breaker: Arc::new(std::sync::Mutex::new(CompactionCircuitBreaker::new())),
            fact_ledger: None,
            previous_summary: None,
        }
    }

    /// Attach the session's current compaction summary (the fold input).
    /// Builder precedent: `.with_fact_ledger`.
    #[must_use]
    pub fn with_previous_summary(mut self, previous: Option<SystemPrompt>) -> Self {
        self.previous_summary = previous;
        self
    }

    pub fn with_fact_ledger(mut self, ledger: Option<Arc<std::sync::Mutex<FactLedger>>>) -> Self {
        self.fact_ledger = ledger;
        self
    }

    /// Borrow the inner circuit breaker (test-only — proves cross-run
    /// persistence of failure tracking).
    #[cfg(test)]
    pub(crate) fn breaker(&self) -> &Arc<std::sync::Mutex<CompactionCircuitBreaker>> {
        &self.circuit_breaker
    }
}

/// Post-compaction attachment re-inject collaborator (slice 25b §E). Carries
/// `Arc` clones of the three host-state sources that [`HostAgentExecutor`]'s
/// mid-`run` reinject path needs but cannot reach through `&mut dyn
/// ChatHistory` (the executor has no `&mut Session` during `run`):
///
/// - `plan_state` — `SharedPlanState = Arc<tokio::sync::Mutex<PlanState>>`,
///   already `Arc` on `EngineConfig`; cloned at wire-in (before the `&mut
///   session` borrow).
/// - `todos` — `SharedTodoList = Arc<tokio::sync::Mutex<TodoList>>`, same.
/// - `recent_read_files` — `Arc<std::sync::Mutex<VecDeque<RecentReadFile>>>`,
///   Arc-ified on `Session` in slice 25b (mirroring `working_set` / slice 22).
/// - `recent_media` — `Arc<std::sync::Mutex<VecDeque<RecentMediaAttachment>>>`
///   (TODO-50), the same shape, feeding the post-compaction image re-send.
///
/// Sub-agent state needs **no probe** — the executor already holds a
/// `subagent_api: Option<Arc<dyn SubAgentApi>>` with `live_running_snapshots`.
/// The `<turn_meta>` enrich block is built via the existing [`TurnMetaProbe`].
///
/// Matches the established `LspProbe` / `CompactionProbe` / `CapacityProbe` /
/// [`TurnMetaProbe`] pattern: an `Option<…>` field on the executor, attached
/// via a `.with_reinject(Some(probe))` builder (precedent: `.with_turn_meta`).
pub struct ReinjectProbe {
    plan_state: crate::tool_state::plan::SharedPlanState,
    todos: crate::tool_state::todo::SharedTodoList,
    recent_read_files:
        Arc<std::sync::Mutex<std::collections::VecDeque<crate::session::RecentReadFile>>>,
    recent_media:
        Arc<std::sync::Mutex<std::collections::VecDeque<crate::session::RecentMediaAttachment>>>,
    /// Model id used by [`compact_tool_result_for_context`] (model-dependent
    /// context limits) when observing a `read_file` result into
    /// `recent_read_files`. Mirrors the retired the retired turn handler's call
    /// `compact_tool_result_for_context(&self.session.model, …)`.
    model: String,
    /// Provider kind used with [`model`](Self::model) to compute the
    /// input-side token budget for the reinject budget trial
    /// ([`provider_input_budget`]). Kept for the capability-derived output
    /// reservation; the window itself is the engine-resolved
    /// [`effective_window`](Self::effective_window). `ApiProvider` is `Copy`.
    api_provider: ApiProvider,
    /// The turn's one effective context window, resolved by the engine
    /// (config override → provider capability → static table → 128K). Every
    /// budget on this probe derives from it.
    effective_window: u32,
}

impl ReinjectProbe {
    /// Construct from `Arc` clones of the host-state sources. The host
    /// (`Engine::handle_send_message`) calls this *before* the
    /// `&mut self.session` borrow held by `SessionChatHistory`, snapshotting
    /// live handles (not values) so the executor reads current state at
    /// reinject time (plans / todos / subagents change during a turn). `model`
    /// is a point-in-time snapshot of `session.model` (immutable for a turn)
    /// feeding the read_file observe site (slice 25b §E follow-on).
    /// `api_provider` pairs with `model` to compute the reinject budget trial
    /// (slice 31 §E).
    #[must_use]
    pub fn new(
        plan_state: crate::tool_state::plan::SharedPlanState,
        todos: crate::tool_state::todo::SharedTodoList,
        recent_read_files: Arc<
            std::sync::Mutex<std::collections::VecDeque<crate::session::RecentReadFile>>,
        >,
        recent_media: Arc<
            std::sync::Mutex<std::collections::VecDeque<crate::session::RecentMediaAttachment>>,
        >,
        model: String,
        api_provider: ApiProvider,
        effective_window: u32,
    ) -> Self {
        Self {
            plan_state,
            todos,
            recent_read_files,
            recent_media,
            model,
            api_provider,
            effective_window,
        }
    }

    /// The model id carried by this probe (for
    /// [`compact_tool_result_for_context`]).
    pub(crate) fn model(&self) -> &str {
        &self.model
    }

    /// The input-side token budget for this provider/model pair (slice 31 §E).
    /// Used by `run_compaction`'s Ok arm to budget-trial reinjected candidates
    /// on the auto-compact path (previously `None` — dedup + push only).
    /// Budgets against the probe's engine-resolved effective window, so the
    /// trial shares the preflight's denominator.
    pub(crate) fn provider_input_budget(&self) -> Option<usize> {
        context_input_budget_for_window(self.effective_window, self.api_provider, &self.model)
    }

    /// Record a successful `read_file` output into the shared
    /// `recent_read_files` queue (mirrors `Session::record_read_file_result`
    /// via the shared `record_read_file_result_into`). Called by the
    /// executor's tool-result path when a `read_file` tool succeeds, so the
    /// data is live for the next compaction reinject.
    pub fn record_read_file_result(&self, input: &serde_json::Value, output_for_context: &str) {
        crate::session::record_read_file_result_into(
            &self.recent_read_files,
            input,
            output_for_context,
        );
    }
}

/// Capacity preflight collaborator (§E). Carries the provider + model and the
/// engine-resolved effective window needed to compute the input-side token
/// budget ([`context_input_budget_for_window`]), a [`CompactionConfig`] for
/// the forced-compaction recovery path, and the workspace root for
/// [`compact_messages_safe`].
///
/// The probe itself is stateless — the per-run recovery counter
/// (`context_recovery_attempts`) lives as a local in `HostAgentExecutor::run_inner`,
/// matching the production per-turn counter (the retired turn handler). The forced
/// compaction inside `HostAgentExecutor::recover_context_overflow` uses a
/// local [`MicroCompactState`] (best-effort pass; the persistent micro-compact
/// state lives on [`CompactionProbe`] if present).
pub struct CapacityProbe {
    pub(crate) api_provider: ApiProvider,
    pub(crate) model: String,
    /// The turn's one effective context window (config override → provider
    /// capability → static table → 128K), resolved by the engine. Preflight
    /// and reactive recovery both budget against it.
    pub(crate) effective_window: u32,
    compaction_config: CompactionConfig,
    workspace: PathBuf,
    /// Session fact ledger for the overflow-recovery drop paths (attached
    /// by the host, mirroring [`CompactionProbe`]'s field).
    fact_ledger: Option<Arc<std::sync::Mutex<FactLedger>>>,
}

impl CapacityProbe {
    /// Construct from the provider + model (for budget computation), the
    /// compaction config (cloned + forced during recovery), and the workspace
    /// root (for `compact_messages_safe` path normalization).
    #[must_use]
    pub fn new(
        api_provider: ApiProvider,
        model: String,
        effective_window: u32,
        compaction_config: CompactionConfig,
        workspace: PathBuf,
    ) -> Self {
        Self {
            api_provider,
            model,
            effective_window,
            compaction_config,
            workspace,
            fact_ledger: None,
        }
    }

    /// Attach the session fact ledger (builder precedent:
    /// [`CompactionProbe::with_fact_ledger`]).
    #[must_use]
    pub fn with_fact_ledger(mut self, ledger: Option<Arc<std::sync::Mutex<FactLedger>>>) -> Self {
        self.fact_ledger = ledger;
        self
    }

    /// The fact ledger carried by this probe, if attached.
    pub(crate) fn fact_ledger(&self) -> Option<&Arc<std::sync::Mutex<FactLedger>>> {
        self.fact_ledger.as_ref()
    }
}

/// Feed the fact ledger from tool-result bodies a micro-compaction just
/// replaced. `originals` is the pre-clear transcript, `cleared` the post-clear
/// copy; messages whose rendered text changed are accumulated whole (the
/// ledger's own rules pick facts out of them) before their content is lost
/// to the placeholder.
fn accumulate_cleared_facts(
    ledger: &Arc<std::sync::Mutex<FactLedger>>,
    workspace: &Path,
    originals: &[Message],
    cleared: &[Message],
) {
    let mut guard = ledger.lock().expect("fact ledger poisoned");
    let mut added = 0usize;
    for (orig, new) in originals.iter().zip(cleared.iter()) {
        if message_text(orig) != message_text(new) {
            added += guard.accumulate(std::iter::once(orig), Some(workspace));
        }
    }
    if added > 0 {
        tracing::info!(
            target: "compaction",
            added,
            "fact ledger extracted {added} facts from micro-compact cleared results"
        );
    }
}

/// `<turn_meta>` enrichment probe (§E). Carries an `Arc` clone of the
/// session's `WorkingSet` so it can observe + enrich messages pushed *during*
/// `executor.run` — the window in which `&mut self.session` is borrowed by
/// `SessionChatHistory` and the host cannot reach the live working set /
/// config directly. The probe is constructed at executor-build time (before
/// the borrow) and `Arc`-shared with `Session::working_set`, matching the
/// established `LspProbe` / `CompactionProbe` / `CapacityProbe` pattern.
///
/// Two enrichment responsibilities (faithful to the retired production
/// the retired turn handler push sites):
/// - `observe_user_message` — for **steer** pushes (records the steer text so
///   its paths enter the working set before the next `<turn_meta>` read).
/// - `enrich_user_text_message` — for **steer + LSP flush** pushes (wraps the
///   text in a `<turn_meta>` block + raw text `user` message).
///
/// The subagent-completion sentinel push is **not** enriched (plain user
/// text), matching production — see `HostAgentExecutor::run_inner`.
#[derive(Clone)]
pub struct TurnMetaProbe {
    working_set: Arc<std::sync::Mutex<WorkingSet>>,
    workspace: PathBuf,
    /// Session cwd at executor-build time. `Session::cwd` only changes at
    /// the post-turn fold / `Op::SyncSession` / creation — never during a
    /// run — so a snapshot is faithful for the life of the probe.
    cwd: PathBuf,
    skills_dir: PathBuf,
    model: String,
    auto_model: bool,
    reasoning_effort: Option<String>,
    reasoning_effort_auto: bool,
}

impl TurnMetaProbe {
    /// Construct from the session-shared working set `Arc` and the config /
    /// session model-routing fields. The model fields are snapshot values at
    /// executor-build time (set in `Engine::handle_send_message` and equal to
    /// the routed `model` param), matching production's session-model variant
    /// of `user_text_message_with_turn_metadata`.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        working_set: Arc<std::sync::Mutex<WorkingSet>>,
        workspace: PathBuf,
        cwd: PathBuf,
        skills_dir: PathBuf,
        model: String,
        auto_model: bool,
        reasoning_effort: Option<String>,
        reasoning_effort_auto: bool,
    ) -> Self {
        Self {
            working_set,
            workspace,
            cwd,
            skills_dir,
            model,
            auto_model,
            reasoning_effort,
            reasoning_effort_auto,
        }
    }

    /// Observe a steer's text against the shared working set (records the
    /// message turn + extracts path tokens so the next `<turn_meta>` read
    /// reflects them). Mirrors production's
    /// `WorkingSet::observe_user_message(text, &workspace)` call for steer
    /// pushes; deliberately **not** called for LSP flush or subagent
    /// sentinel pushes (no path/turn semantics for those).
    pub fn observe_user_message(&self, text: &str) {
        self.working_set
            .lock()
            .expect("working_set poisoned")
            .observe_user_message(text, &self.workspace);
    }

    /// Build a `user` message whose first content block is the `<turn_meta>`
    /// block (date / model route / working-set summary / matched conditional
    /// skills) and whose second is the raw `text`. The working set is locked
    /// only for the duration of the synchronous read (std `Mutex`, not held
    /// across `.await`); the `conditional_skills` fs walk is also sync, so the
    /// std mutex matches the `LspProbe` / `CompactionProbe` precedent.
    pub fn enrich_user_text_message(&self, text: String) -> Message {
        let working_set = self.working_set.lock().expect("working_set poisoned");
        super::turn_meta::user_text_message_with_turn_metadata(
            &working_set,
            &self.workspace,
            &self.cwd,
            &self.skills_dir,
            text,
            &self.model,
            self.auto_model,
            self.reasoning_effort.as_deref(),
            self.reasoning_effort_auto,
        )
    }

    /// [`Self::enrich_user_text_message`] for the executor's async paths
    /// (steer and LSP-flush pushes): the working-set read and the
    /// conditional-skills walk — a recursive filesystem scan — run on the
    /// blocking pool, so a slow workspace cannot stall the runtime worker.
    pub async fn enrich_user_text_message_offloaded(&self, text: String) -> Message {
        let probe = self.clone();
        tokio::task::spawn_blocking(move || probe.enrich_user_text_message(text))
            .await
            .expect("turn_meta build task")
    }

    /// [`Self::turn_metadata_block`] on the blocking pool, for the same
    /// reason as [`Self::enrich_user_text_message_offloaded`].
    pub async fn turn_metadata_block_offloaded(&self) -> ContentBlock {
        let probe = self.clone();
        tokio::task::spawn_blocking(move || probe.turn_metadata_block())
            .await
            .expect("turn_meta build task")
    }

    /// Build the standalone `<turn_meta>` [`ContentBlock`] (date / model route /
    /// working-set summary / matched conditional skills) from the probe's
    /// snapshotted state. Slice 25b §E: used by the mid-`run` reinject path to
    /// prepend a `<turn_meta>` block to each re-inject candidate (matching
    /// slice 24's host-side `[turn_meta, content]` shape). Same std `Mutex`
    /// lock-then-release precedent as `enrich_user_text_message`.
    pub fn turn_metadata_block(&self) -> ContentBlock {
        let working_set = self.working_set.lock().expect("working_set poisoned");
        super::turn_meta::turn_metadata_block(
            &working_set,
            &self.workspace,
            &self.cwd,
            &self.skills_dir,
            &self.model,
            self.auto_model,
            self.reasoning_effort.as_deref(),
            self.reasoning_effort_auto,
        )
    }
}

/// Outcome of the per-step capacity preflight (seam 1).
enum CapacityPreflight {
    /// Within budget (or no probe / unknown model) — proceed with the request.
    Proceed,
    /// Over budget, emergency recovery succeeded — restart the step so the
    /// request snapshot picks up the compacted transcript (mirrors
    /// the retired turn handler `continue`).
    RetryStep,
    /// Over budget, recovery budget exhausted — hard-fail the turn (mirrors
    /// the retired turn handler).
    Fail(String),
}

/// `Option<u32>` saturating add — mirrors `turn.rs::add_optional_usage`
/// (`Some` + `Some` → saturating add; `Some` + `None` → keep the `Some`;
/// `None` + `None` → `None`). Defined inline here rather than re-exported
/// from `turn.rs` to keep the slice self-contained; the two can be unified
/// into a shared `Usage::add` later.
fn add_optional_usage(total: Option<u32>, delta: Option<u32>) -> Option<u32> {
    match (total, delta) {
        (Some(t), Some(d)) => Some(t.saturating_add(d)),
        (Some(t), None) => Some(t),
        (None, Some(d)) => Some(d),
        (None, None) => None,
    }
}

/// Host-side [`AgentExecutor`] — the growing home for the production turn loop.
///
/// Construct from the four framework collaborators: an [`LlmClientHandle`], a
/// [`ToolSet`] (built via
/// [`ToolRegistry::to_framework_tool_set`](crate::tools::registry::ToolRegistry::to_framework_tool_set)
/// in production), a [`Callback`] (a [`CallbackBridge`](crate::callback_bridge::CallbackBridge)
/// in production), and an [`AgentExecutorConfig`]. The optional `event_tx`
/// surfaces guardrail status (e.g. loop-guard warn/halt) onto the host's UI
/// `Event` channel — distinct from the `Callback`, which carries the framework
/// loop's own tool-lifecycle hooks. Nothing is mutated on `self` per run; the
/// transcript is mutated in place through [`ChatHistory`].
pub struct HostAgentExecutor {
    /// `pub(crate)` for the turn-phase submodules (`turn::batches` reads the
    /// provider name for the P0-2 truncation exemptions) — same visibility
    /// convention as `tools` / `callback` / `lsp` below.
    pub(crate) client: LlmClientHandle,
    pub(crate) tools: Arc<ToolSet>,
    pub(crate) callback: Arc<dyn Callback>,
    config: AgentExecutorConfig,
    pub(crate) event_tx: Option<mpsc::Sender<Event>>,
    /// Optional LSP diagnostics probe (§E). `None` ⇒ collect/flush no-op.
    /// The collect / flush impls live in `turn::postprocess` (codebase-health
    /// §1 split); the probe type stays in this module (the wire-in in
    /// `engine::mod` constructs it), so its fields are `pub(crate)`.
    pub(crate) lsp: Option<LspProbe>,
    /// P3-8 pending result-verification verdicts. `None` (embeds/tests) ⇒
    /// the pre-request flush is a no-op. The Arc is engine-held
    /// (`Engine.pending_result_verifications`) so verdicts produced by the
    /// post-turn background claim check survive across the per-turn
    /// executors and surface on the next turn's first pre-request flush —
    /// the same cross-turn persistence the steer/approval receivers get,
    /// but over a plain buffer (`std::sync::Mutex`: push / `mem::take` are
    /// synchronous, the guard never crosses an await).
    pub(crate) result_verifications:
        Option<Arc<std::sync::Mutex<Vec<super::result_verifier::VerdictBlock>>>>,

    /// P3-8 replay cost bound: per-tool-call execution durations
    /// (`duration_ms` result metadata) keyed by tool-use id, recorded at the
    /// Phase-4 transcript chokepoint (`turn::batches`). The Arc is
    /// engine-held (`Engine.tool_durations`) and shared across the per-turn
    /// executors like `result_verifications` above; the post-turn claim
    /// verifier reads the selected command's duration to skip replaying
    /// originals that ran longer than
    /// `result_verifier::REPLAY_SOURCE_DURATION_LIMIT_MS`. `None`
    /// (embeds/tests) ⇒ nothing is recorded.
    pub(crate) tool_durations:
        Option<Arc<std::sync::Mutex<std::collections::HashMap<String, u64>>>>,

    /// Session id for spillover artifacts written at the Phase-4 transcript
    /// chokepoint (round-4 TODO-44). `None` (default; embeds/tests that skip
    /// [`Self::with_session_id`]) ⇒ an oversized successful tool result uses
    /// the legacy plain spill (`tool_outputs/<tool-id>.txt` + head/footer);
    /// `Some` (production wire-in passes `session.id`) ⇒ the full
    /// `apply_spillover_with_artifact` variant also writes the session
    /// artifact and the model sees an `[artifact: …]` reference block.
    pub(crate) session_id: Option<String>,

    /// The mode this turn was dispatched in (`TurnDispatchRequest::mode`, the
    /// same value the host built the registry from).
    ///
    /// Read by [`should_stop_after_plan_tool`] at the post-batch seam: a Plan
    /// turn carries no write tools, so approving its plan ends the turn rather
    /// than asking the model for a step it cannot take. Defaults to
    /// [`AppMode::Agent`] (embeds/tests skip the builder) — the truthful value
    /// for an executor whose host never said otherwise, and the conservative
    /// one for this decision (no stop).
    ///
    /// [`should_stop_after_plan_tool`]: crate::engine::dispatch::should_stop_after_plan_tool
    pub(crate) turn_mode: AppMode,

    /// The shared plan-session state (`EngineConfig::plan_mode_state`), when the
    /// host wired one in.
    ///
    /// Read live by [`plan_mode_refusal`] — the execution gate for the plan
    /// session a *model* opens with `enter_plan_mode` (the `AppMode::Plan` axis
    /// is already narrowed by the host's per-turn registry). `None`
    /// (embeds/tests) ⇒ that gate is a no-op, which is the truthful value for a
    /// host that never gave the executor a plan state.
    ///
    /// [`plan_mode_refusal`]: crate::engine::turn::approval::HostAgentExecutor::plan_mode_refusal
    pub(crate) plan_mode_state: Option<crate::tool_state::plan_mode::SharedPlanModeState>,

    /// The session's configured sub-agent cap (`[subagents].max_concurrent`,
    /// preset `max_subagents`) — the same number `SubAgentManager` enforces,
    /// passed in by the host so the plan reminder's Phase 1 advertises the
    /// real ceiling. `None` (default; embeds/tests that skip the builder, and
    /// hosts whose turn carries no `agent_open` in its request surface) ⇒ the
    /// reminder renders Phase 1 without the fan-out mandate.
    pub(crate) subagent_cap: Option<usize>,

    /// The host-built request catalog (`TurnDispatchPlan::tools`), when the
    /// host wired one in: the tool definitions the model receives for this
    /// turn, with the user/preset selection (`apply_tool_selection`) already
    /// applied. `None` (embeds/tests, and hosts that never built a catalog)
    /// ⇒ [`Self::run_inner`] falls back to the dispatch ToolSet's own
    /// definitions.
    ///
    /// The dispatch surface and the request surface are deliberately two
    /// things: a tool the allowlist removed must not be *sent*, while the
    /// registry still knows how to run it (that keeps in-flight calls and
    /// the `/tools` readout coherent).
    pub(crate) request_catalog: Option<Arc<Vec<crate::models::Tool>>>,

    /// Progressive disclosure is on for this turn: declared-deferred tools stay
    /// out of the request, `tool_search` answers discovery inline, and a
    /// withheld tool's *first* call gets the schema-hydration guidance. The
    /// production wire-in ORs `[tools].progressive_disclosure` with "the host's
    /// catalog actually withholds something", so a session with nothing to
    /// disclose pays nothing.
    pub(crate) progressive_disclosure: bool,

    /// Deliverables watchdog (W2 P1-1). `None` (default; embeds/tests) ⇒ no
    /// periodic disk checks. When `Some`, [`run_inner`]'s pre-request seam
    /// checks the deliverable paths every
    /// [`DELIVERABLES_CHECK_CADENCE_STEPS`](super::deliverables::DELIVERABLES_CHECK_CADENCE_STEPS)
    /// steps and pushes a `<codesmith:runtime_event
    /// kind="deliverables_check">` user message when one is missing, so a
    /// gap surfaces mid-run instead of at grading.
    pub(crate) deliverables: Option<super::deliverables::DeliverablesProbe>,
    /// Host-provided open-ticket digest (coordinator mode's Router board).
    /// `None` (default; embeds/tests/non-coordinator hosts) ⇒ no board note.
    /// When `Some`, the turn's FIRST request (step 0) asks for the digest
    /// and pushes it as a `<codesmith:runtime_event kind="ticket_board">`
    /// user message — append-only history, never the frozen prefix.
    pub(crate) open_tickets_note: Option<Arc<dyn OpenTicketsNote>>,
    /// Delivery announcement for a pushed steer — see
    /// [`TurnDeps::steer_delivered`](super::executor_composition::TurnDeps::steer_delivered).
    pub(crate) steer_delivered: Option<Arc<dyn Fn(String) + Send + Sync>>,
    /// Optional steer input receiver (§E). `None` ⇒ steer drain is a no-op.
    ///
    /// Interior-mutable because [`AgentExecutor::run`] takes `&self` while
    /// `mpsc::Receiver::try_recv`/`recv` takes `&mut self`. Uses
    /// `tokio::sync::Mutex` (not `std::sync::Mutex`) so the guard may cross the
    /// blocking `recv().await` in the sub-agent blocking hold's `biased select!`
    /// steer arm — the same rationale as the `approval` field. The pre-request
    /// drain (`try_recv`) is non-blocking and the lock is uncontended (single
    /// consumer), so the tokio mutex is a no-cost upgrade there. Steers are
    /// drained (consumed) each step, so unlike diagnostics they don't
    /// accumulate — the receiver merely persists across `run` invocations on
    /// the same executor so a steer queued between turns is picked up on the
    /// next turn's first pre-request drain.
    pub(crate) steer: Option<Arc<tokio::sync::Mutex<mpsc::Receiver<SteerInput>>>>,
    /// Optional approval-decision receiver (§E). `None` ⇒ approval gating is a
    /// no-op (all tools run ungated — for embeds/tests that never prompt).
    ///
    /// Interior-mutable because [`AgentExecutor::run`] takes `&self` while
    /// `mpsc::Receiver::recv` takes `&mut self`. Unlike the LSP field (which
    /// uses `std::sync::Mutex` because its access — push / `mem::take` — is
    /// synchronous), approval **blocks** on `recv().await`, so the guard must
    /// cross an `await` — a `std::sync::Mutex` guard isn't
    /// `Send` and can't. Hence `tokio::sync::Mutex`, whose guard is `Send` when
    /// the receiver is. The lock is held only by the single consumer (this
    /// executor's approval path); there is no contention. The receiver persists
    /// across `run` invocations on the same executor, matching the production
    /// `Engine.rx_approval` field — a decision queued between turns is matched
    /// on the next turn's per-tool approval await. The cancel race is absorbed
    /// ✅ (production's `await_tool_approval` also selects on
    /// `cancel_token.cancelled()` — see guardrail 10 / "Known gaps in
    /// approval" below).
    ///
    /// Routed rather than a bare receiver since sub-agents ask through the
    /// same channel: see [`super::approval::ApprovalRouter`].
    pub(crate) approval: Option<Arc<super::approval::ApprovalRouter>>,
    /// Optional `request_user_input` answer receiver. `None` (embeds/tests
    /// that skip [`Self::with_user_input`]) ⇒ the tool refuses with an
    /// actionable error instead of running. `tokio::sync::Mutex` for the same
    /// reason as `approval`: the guard must cross `recv().await`. A single
    /// consumer (the main turn; sub-agents cannot register the tool), and the
    /// receiver persists across `run` invocations like
    /// `Engine.rx_user_input`.
    pub(crate) user_input:
        Option<Arc<tokio::sync::Mutex<mpsc::Receiver<super::approval::UserInputDecision>>>>,
    /// Optional compaction probe (§E). `None` ⇒ micro-compact + auto-compact
    /// are no-ops. The probe carries interior-mutable `micro_state` +
    /// `circuit_breaker` (both `Arc<std::sync::Mutex<…>>`, matching the
    /// steer/LSP pattern); the transcript is read/written through `ChatHistory`
    /// (compacted messages applied via `replace_all`). Persists across
    /// `run` calls (matches `Session.micro_compact_state` / `.circuit_breaker`).
    compaction: Option<CompactionProbe>,
    /// Optional capacity probe (§E). `None` ⇒ token-budget preflight is a
    /// no-op. The probe carries the provider/model and effective window (for
    /// budget computation via [`context_input_budget_for_window`]), a
    /// [`CompactionConfig`]
    /// (cloned + forced during emergency recovery), and the workspace root
    /// (for [`compact_messages_safe`]). Unlike [`CompactionProbe`] the probe
    /// is stateless — the per-run recovery counter is a local in `run_inner`,
    /// and the forced-compaction micro-compact pass uses a fresh
    /// [`MicroCompactState`].
    pub(crate) capacity: Option<CapacityProbe>,
    /// Optional sub-agent completion receiver (§E). `None` ⇒ the post-stream
    /// completion drain is a no-op (the turn ends on the first no-tool-call
    /// round). When the model finishes a step with no tool calls, queued
    /// child completions are drained via `try_recv` and injected as
    /// `<codesmith:runtime_event kind="subagent_completion">` user messages
    /// (the sentinel contract documented in `prompts/base.md`), then the turn
    /// resumes — mirroring the retired turn handler's non-blocking completion
    /// drain (the retired turn handler). The **blocking hold** for
    /// still-running children (`should_hold_turn_for_subagents` + a `biased
    /// select!` over cancel / completion `recv().await` / steer `recv().await`)
    /// is absorbed ✅ — it needs [`SubAgentApi::running_count`] (the
    /// [`Self::subagent_api`] field) and a `tokio::sync::Mutex` receiver (the
    /// guard must cross the `recv().await`, same rationale as the `approval`
    /// field; the steer receiver migrated from `std::sync::Mutex` in this same
    /// slice). The `CancellationToken` is absorbed (guardrail 10); the hold's
    /// own `select!` cancel arm is Checkpoint E. Interior-mutable because
    /// [`AgentExecutor::run`] takes `&self` while
    /// `mpsc::Receiver::try_recv`/`recv` takes `&mut self`. The non-blocking
    /// drain holds the lock only for the synchronous `try_recv` (never across
    /// an `await`); the blocking hold holds it across `recv().await` (single
    /// consumer, no contention). The receiver persists across `run`
    /// invocations on the same executor, matching the production
    /// `Engine.rx_subagent_completion` field — a completion that arrives
    /// between steps or between turns is delivered by the next request's
    /// pre-request drain ([`Self::drain_subagent_completions`]); the
    /// post-stream drain covers completions that land during inference.
    /// `ContextPatch` apply (tighten-only `auto_approve`/`trust_mode`) is
    /// deferred — it mutates `Session` state not reachable through
    /// `ChatHistory`, and production hardcodes `context_patch: None` today.
    pub(crate) subagent:
        Option<Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<SubAgentCompletion>>>>,
    /// Optional sub-agent manager handle (§E). `None` ⇒ the blocking hold is
    /// disabled (no `running_count` to check). Injected as `Arc<dyn
    /// SubAgentApi>` — the minimal surface (mirrors [`LspProbe`]'s `Arc<dyn
    /// LspManagerApi>` pattern, not full [`HostServices`]). `SubAgentApi` is
    /// `#[async_trait]` + `Send + Sync`, already a dependency of this crate.
    /// Used only for `running_count().await` in the blocking-hold gate.
    subagent_api: Option<Arc<dyn crate::host_services::SubAgentApi>>,
    /// Optional cancel token (§E). `None` ⇒ cancel checks are no-ops
    /// (`is_cancelled()` returns `false`). When `Some`, mirrors production
    /// the retired turn handler's seven cancel checkpoints: (A) loop-top gate,
    /// (B) stream-open race, (C) transparent-retry `!cancelled` guard,
    /// (D) post-stream gate, (G) post-tool-loop final gate, plus the approval
    /// `select!` race and the steer stale-drain at `run_inner` start. The
    /// sub-agent blocking hold race (Checkpoint E) is absorbed ✅ — it lives
    /// in the hold's own `biased select!` cancel arm. Early-tool-start spawn
    /// has no production cancel guard (bounded by `early_tasks.clear()`/`Drop`).
    pub(crate) cancel_token: Option<CancellationToken>,
    /// Optional host tool-dispatcher (slice 20 §E) for per-input approval
    /// overrides. `None` (default; all embeds/tests) ⇒ `request_approval`
    /// falls back to the static `requires_approval` capability gate
    /// (`engine/turn/approval.rs`). When
    /// `Some` (production wire-in), consults
    /// [`ToolDispatcher::approval_requirement_for`] first — mirroring
    /// production's `registry.approval_requirement_for(..)` (the retired turn handler).
    /// A `Some(Auto)` answer downgrades an `ExecutesCode` tool to
    /// no-approval for a specific safe input.
    pub(crate) tool_dispatcher: Option<Arc<dyn ToolDispatcher>>,
    /// Optional `<turn_meta>` enrichment probe (slice 22 §E). `None` (default;
    /// all embeds/tests) ⇒ steer / LSP-flush pushes emit plain user text with
    /// no working-set observe, preserving the pre-slice-22 behavior. When
    /// `Some` (production wire-in), the probe — an `Arc` clone of the
    /// session's `WorkingSet` constructed before the `&mut self.session`
    /// borrow held by `SessionChatHistory` — observes steer text and wraps
    /// steer / LSP-flush pushes in `<turn_meta>` during `executor.run`,
    /// matching the retired production the retired turn handler push sites.
    /// The subagent-completion sentinel push is **never** enriched (plain
    /// text, matching production).
    pub(crate) turn_meta: Option<TurnMetaProbe>,
    /// Post-compaction attachment re-inject probe (slice 25b §E). Carries
    /// `Arc` clones of `config.plan_state` / `config.todos` /
    /// `session.recent_read_files` (snapshotted at wire-in before the
    /// `&mut session` borrow) so [`reinject_compaction_attachments`] can
    /// re-insert plan / todos / subagents / read_files candidates DURING
    /// `run`, right after [`run_compaction`] / [`recover_context_overflow`]
    /// replace the transcript. `None` ⇒ reinject is a no-op (embeds/tests
    /// that don't opt in — matches the absent-probe precedent for the other
    /// probes). Sub-agent state comes from the existing [`subagent_api`]
    /// field (no probe needed for it); the `<turn_meta>` enrich block comes
    /// from [`turn_meta`].
    reinject: Option<ReinjectProbe>,
    /// Per-turn token usage accumulated across streams (slice 21 §E). The
    /// inline stream reducer ([`reduce_stream`](Self::reduce_stream)) captures `MessageStart` +
    /// `MessageDelta` usage (replace-within-stream — the latest cumulative
    /// value wins, mirroring the retired the retired turn handler);
    /// `run_inner` adds each completed stream's usage here (mirrors
    /// the retired turn handler's `turn.add_usage(&usage)`). The host
    /// reads it back via [`HostAgentExecutor::take_usage`] after `run`
    /// returns — the executor is constructed fresh per turn, so there is
    /// no cross-turn leakage. `std::sync::Mutex` (not tokio): accumulation
    /// is synchronous field arithmetic, and the lock is never held across
    /// an `await` (matches the `LspProbe` / `CompactionProbe` precedent).
    usage: std::sync::Mutex<Usage>,

    /// Model name carried by this turn's stream `MessageStart` frames (the
    /// frame's `message.model`). Recorded by [`Self::reduce_stream`]; the host
    /// reads it back via [`HostAgentExecutor::take_reported_model`] after `run`
    /// returns and surfaces it on [`Event::TurnComplete`]. Providers currently
    /// synthesize that frame from the request id, so in practice this repeats
    /// the requested model — a gateway alias is labelled by the user-facing
    /// `[providers.<id>] display_model` instead. Last report wins across a
    /// turn's stream rounds. `std::sync::Mutex` for the same reason as
    /// [`Self::usage`]: a synchronous assignment, never held across an
    /// `await`.
    reported_model: std::sync::Mutex<Option<String>>,

    /// Failed-attempt bookkeeping (round-3 TODO-42): summary records of this
    /// turn's model rounds that died without usable content or surfaced
    /// billed partial content, written at the failure exits of
    /// [`stream_with_transparent_retry`](Self::stream_with_transparent_retry).
    /// The host reads them back via
    /// [`HostAgentExecutor::take_failed_attempts`] after `run` returns and
    /// surfaces them on [`Event::TurnComplete`]; the REPL persists them onto
    /// `SavedSession`. Log-only — never enters the transcript or a model
    /// request. `std::sync::Mutex` for the same reason as
    /// [`Self::usage`]: synchronous pushes, never held across an `await`.
    failed_attempts: std::sync::Mutex<Vec<codesmith_session::store::AttemptRecord>>,

    /// `result.summary_prompt` from `run_compaction` / `recover_context_overflow`
    /// (slice 25a §E) — accumulated across a turn's compactions via
    /// [`crate::compaction::merge_system_prompts`] (mirrors production's
    /// `merge_compaction_summary` folding each into
    /// `session.compaction_summary_prompt`). The host reads it back via
    /// [`HostAgentExecutor::take_pending_compaction_summary`] after `run`
    /// returns — the merge is deferred to post-`run` because the executor's
    /// system prompt is a static `config.system` snapshot (taken before the
    /// `&mut session` borrow), so any `session.system_prompt` mutation during
    /// `run` is invisible to the same turn's requests; the merged summary only
    /// matters for the next turn (which re-snapshots). `std::sync::Mutex` (not
    /// tokio): accumulation is a synchronous merge fn call, and the lock is
    /// never held across an `await` (matches the `usage` / `LspProbe` /
    /// `CompactionProbe` precedent).
    pending_compaction_summary: std::sync::Mutex<PendingCompactionSummary>,

    /// Signal that a *non-merge* compaction changed the transcript during
    /// `run` (slice 25c §E) — set by [`Self::signal_post_compact_cleanup`]
    /// from the micro-compact arms of [`run_compaction`] /
    /// [`recover_context_overflow`] and the hard-trim arm of
    /// [`recover_context_overflow`] (i.e. any compaction that does NOT
    /// produce a `summary_prompt` to merge). The host reads it back via
    /// [`HostAgentExecutor::take_pending_post_compact_cleanup`] after `run`
    /// returns and runs [`crate::compaction::post_compact_cleanup`] on
    /// `&mut self.session` — the production closure that force-rebuilds the
    /// working set + resets `last_system_prompt_hash` / `circuit_breaker` /
    /// `micro_compact_state` after a compaction (the transcript the working
    /// set was derived from is now stale). Deferred to post-`run` (like the
    /// 25a summary merge) because the three plain `Session` fields it resets
    /// are only reachable through `&mut Session`, which the executor can't
    /// hold during `run`; the reset only matters for the next turn anyway.
    /// Reuses the existing free fn (single source). The *full-compact* arms
    /// record a `summary_prompt` (merge path, 25a) and deliberately do NOT
    /// set this slot — preserving the production XOR `full→merge`,
    /// `micro/partial→cleanup`. `std::sync::Mutex<bool>` (sync, never held
    /// across an `await`; matches `usage` / `pending_compaction_summary`).
    pending_post_compact_cleanup: std::sync::Mutex<bool>,

    /// Optional opt-in `CapacityController` (Gate A) probe (slice 33 §E).
    /// `None` (default; all embeds/tests) ⇒ no capacity-gate observation or
    /// decisions during `run` — the hard token-budget preflight (Gate B) still
    /// runs (absorbed in slice 11). When `Some` (production wire-in), the
    /// probe — an `Arc` clone of `self.capacity_controller` + working set,
    /// constructed before the `&mut self.session` borrow held by
    /// `SessionChatHistory` — observes + decides at seam 1 (pre-request) and
    /// seam 4 (post-tool) mid-loop, and signals any non-`NoIntervention`
    /// decision via [`Self::pending_capacity_decision`] for the host to apply
    /// post-`run` (where `&mut self.session` is back in host hands).
    capacity_gate: Option<CapacityGateProbe>,

    /// One-shot capacity-decision slot (slice 33 §E). Set by the executor
    /// mid-loop when the `CapacityGateProbe` decides on a non-`NoIntervention`
    /// action at seam 1 or seam 4. The host reads it back via
    /// [`HostAgentExecutor::take_pending_capacity_decision`] after `run`
    /// returns and applies the full `impl Engine` intervention cascade
    /// (`apply_targeted_context_refresh` / `apply_verify_with_tool_replay` /
    /// `apply_verify_and_replan`). `std::sync::Mutex` (not tokio): the slot
    /// is written synchronously and read once post-`run`; the lock is never
    /// held across an `await` (matches `pending_compaction_summary` /
    /// `pending_post_compact_cleanup`). Drains on read (one-shot; executor is
    /// fresh per turn, so no cross-turn leakage). If seam 1 fires,
    /// `mark_intervention_applied` sets the cooldown so seam 4's `decide`
    /// returns `NoIntervention` — the slot retains seam 1's decision.
    pending_capacity_decision: std::sync::Mutex<Option<CapacityDecision>>,

    /// One-shot replay-outcome slot (slice 3b §E). Set by the executor mid-loop
    /// when seam 4 decides `VerifyWithToolReplay`: `replay_and_push_verification_note`
    /// re-executes the candidate + pushes the `[verification replay]` note via
    /// `ChatHistory` mid-loop, and the resulting `ReplayOutcome` (pass/fail +
    /// diff + note + candidate id/name) is stored here so the host's post-`run`
    /// `apply_verify_with_tool_replay(skip_transcript = true)` can run only the
    /// state work (canonical persist, system-prompt fold, emit, mark) using the
    /// carried outcome — its state work is outcome-dependent, unlike
    /// `VerifyAndReplan`'s (slice 3a). `None` when the mid-loop replay found no
    /// candidate (host then no-ops). Same `std::sync::Mutex` one-shot pattern as
    /// [`HostAgentExecutor::pending_capacity_decision`].
    pending_replay_outcome: std::sync::Mutex<Option<ReplayOutcome>>,

    /// The input-token estimate taken just before a mid-loop `VerifyAndReplan`
    /// reset (one-shot, same pattern as [`Self::pending_replay_outcome`]).
    /// The post-`run` intervention event reports it as `before_prompt_tokens`:
    /// its own sample would come after the reset and the replanning, making
    /// the reported reduction always 0.
    pending_replan_before_tokens: std::sync::Mutex<Option<usize>>,

    /// One-shot targeted-refresh-outcome slot (slice 3c §E). Set by the executor
    /// mid-loop when **seam 1** (pre-request) decides `TargetedContextRefresh`:
    /// `refresh_targeted_context_mid_loop` runs the transcript portion (LLM
    /// compaction + reinject + local-trim fallback) via `ChatHistory` and stores
    /// the resulting `TargetedRefreshOutcome` (`refreshed` + `before_tokens`)
    /// here, so the host's post-`run`
    /// `apply_targeted_context_refresh(skip_transcript = true, Some(outcome))`
    /// can run only the state work (canonical persist, system-prompt fold, emit,
    /// mark). `TargetedContextRefresh` is a pre-request action (the retired
    /// `run_capacity_pre_request_checkpoint` applied it; the post-tool checkpoint
    /// no-op'd it), so only seam 1 sets this slot. A
    /// `TargetedContextRefresh` that fires at seam 4 (risk grew mid-turn, seam 1
    /// was low) does **not** set this slot → `None` → the host runs the full
    /// post-`run` cascade (`skip_transcript = false`), faithful to the pre-3c
    /// path. Same `std::sync::Mutex` one-shot pattern as
    /// [`HostAgentExecutor::pending_replay_outcome`].
    pending_targeted_refresh_outcome: std::sync::Mutex<Option<TargetedRefreshOutcome>>,

    /// One-shot interrupted-response slot (TODO-57). Set by `run_inner` when
    /// a stream round ends `Interrupted` with text already shown to the
    /// user; the host reads it after `run` returns and commits it to the
    /// transcript with a reason-specific marker, so the next request carries
    /// what the user saw. Only the joined text blocks are kept — thinking is
    /// display-only and an unexecuted `tool_use` must not enter the history.
    pending_interrupted_text: std::sync::Mutex<Option<String>>,
    /// §F1 — extension runtime probe. `None` ⇒ extension events are no-ops
    /// (embeds/tests skip via `with_extension_runner`). When bound, `emit`
    /// calls fan out best-effort to registered `Handler`s at the lifecycle
    /// seams inside `run_inner` and the transparent-retry guard's
    /// `ProviderRequestError` question (turn/stream.rs).
    pub(crate) extension: Option<Arc<codesmith_extensions::ExtensionRunner>>,

    /// The registration scope every extension dispatch of this turn runs
    /// at — `Global` for the main turn, the agent type for a sub-agent turn
    /// (general agent: one scope per agent, the same loop for every agent). At an
    /// agent-type scope the runner skips dylib-origin handlers and around
    /// wrappers (§F5d unload safety), so a child's dispatch never runs
    /// dylib code. Defaults to `Global` (embeds/tests).
    pub(crate) dispatch_scope: codesmith_agent::extension::Scope,

    /// Per-turn request knobs (a sub-agent's routed model and reasoning
    /// effort ride the parent's client). `None` (default; the main turn)
    /// sends the client's own model and no reasoning-effort override.
    request_model: Option<String>,
    request_reasoning_effort: Option<String>,

    /// Idle watchdog for the streaming connection (P0-1). When `Some(d)`,
    /// [`reduce_stream`](Self::reduce_stream) aborts a stream that produces no
    /// event (not even a `Ping`) for `d` — the silent-stall failure mode where
    /// the connection stays open but the data flow stops, which no per-request
    /// timeout ever catches. The abort flows into the ordinary
    /// `Empty`/`Partial` outcomes so the existing transparent-retry /
    /// surface-partial machinery handles recovery. `None` (default; embeds and
    /// most tests) disables the watchdog — `stream.next()` waits forever, the
    /// pre-watchdog behavior. A **per-event idle** budget, not a total one: a
    /// long turn with a steadily-dribbling stream never trips it, matching the
    /// liveness requirement (only silence is fatal).
    pub(crate) stream_idle_timeout: Option<std::time::Duration>,

    /// Per-retry widening of the stream idle watchdog window (P0-1 adaptive
    /// retry). Each transparent retry's idle deadline grows by this amount
    /// times the retries already spent — a fixed window would have every
    /// retry die in the same provider silence gap that killed the first
    /// attempt. `Duration::ZERO` (default; embeds/tests) keeps the window
    /// fixed on every retry; the production wire-in passes the
    /// engine-configured increment (`stream_idle_retry_increment_secs`,
    /// default 30s). Only meaningful while `stream_idle_timeout` is `Some`.
    pub(crate) stream_idle_retry_increment: std::time::Duration,

    /// Shared prefix-cache stability manager (P0-3, shadow mode). `None`
    /// (default; embeds/tests) ⇒ no per-step fingerprint checks. When `Some`
    /// (production wire-in passes an `Arc` clone of
    /// `Session::prefix_stability`), each step's request assembly calls
    /// [`observe_prefix_stability`](Self::observe_prefix_stability) which
    /// fingerprints the system prompt + tool set and emits
    /// [`Event::PrefixCacheChange`] on drift. Observation only — no
    /// enforcement, no auto-recovery; the manager re-pins internally so the
    /// next drift is measured against the latest prefix.
    /// `std::sync::Mutex`-wrapped (sync fingerprint check; the lock is never
    /// held across an `await`).
    prefix_stability:
        Option<std::sync::Arc<std::sync::Mutex<crate::prefix_cache::PrefixStabilityManager>>>,

    /// Latest real provider usage reading, recorded after each committed
    /// assistant turn (P2-5): pins the absolute token level for the
    /// capacity preflight's estimate — real numbers beat estimates, so the
    /// anchor fixes the level and only messages appended since are
    /// estimated. `None` until the first successful stream of the run; the
    /// anchored estimate falls back to the pure estimate whenever history
    /// shrank past the anchor (compaction / rewind).
    usage_anchor: std::sync::Mutex<Option<crate::compaction::TokenUsageAnchor>>,

    /// Rapid-refill detector (P2-5), hoisted out of [`CompactionProbe`] so
    /// every compaction path records into one shared detector — auto
    /// (`run_compaction`), targeted mid-loop refresh, and emergency
    /// recovery (which runs even when the compaction probe is absent or
    /// compaction disabled). A compaction that is vetoed or fails never
    /// counts as a refill; see
    /// [`RapidRefillDetector::record_trigger`](crate::compaction::circuit_breaker::RapidRefillDetector::record_trigger).
    refill: std::sync::Mutex<crate::compaction::circuit_breaker::RapidRefillDetector>,
}

/// What [`HostAgentExecutor::take_pending_compaction_summary`] drains: the
/// accumulated summary prompt plus whether the last recorded summary folded
/// its predecessor into itself — the host then REPLACES
/// `session.compaction_summary_prompt` instead of appending, keeping the
/// pinned prefix bounded across repeated compactions.
#[derive(Debug, Default, Clone)]
pub struct PendingCompactionSummary {
    pub prompt: Option<SystemPrompt>,
    pub folded: bool,
}

impl HostAgentExecutor {
    /// Construct from the four collaborators + config + an optional guardrail
    /// status channel (`None` for embeds that don't surface guardrail status) +
    /// an optional [`LspProbe`] (`None` ⇒ LSP collect/flush disabled) + an
    /// optional steer input receiver (`None` ⇒ steer drain disabled) + an
    /// optional approval-decision receiver (`None` ⇒ approval gating disabled) +
    /// an optional [`CompactionProbe`] (`None` ⇒ compaction disabled) + an
    /// optional [`CapacityProbe`] (`None` ⇒ capacity preflight disabled) + an
    /// optional sub-agent completion receiver (`None` ⇒ the post-stream
    /// completion drain is disabled — the turn ends on the first no-tool-call
    /// round) + an optional [`CancellationToken`] (`None` ⇒ cancel checks are
    /// no-ops) + an optional sub-agent manager handle (`None` ⇒ the blocking hold
    /// for still-running children is disabled — no `running_count` to check).
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        client: LlmClientHandle,
        tools: Arc<ToolSet>,
        callback: Arc<dyn Callback>,
        config: AgentExecutorConfig,
        event_tx: Option<mpsc::Sender<Event>>,
        lsp: Option<LspProbe>,
        steer: Option<Arc<tokio::sync::Mutex<mpsc::Receiver<SteerInput>>>>,
        approval: Option<Arc<super::approval::ApprovalRouter>>,
        compaction: Option<CompactionProbe>,
        capacity: Option<CapacityProbe>,
        subagent: Option<Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<SubAgentCompletion>>>>,
        cancel_token: Option<CancellationToken>,
        subagent_api: Option<Arc<dyn crate::host_services::SubAgentApi>>,
    ) -> Self {
        Self {
            client,
            tools,
            callback,
            config,
            event_tx,
            lsp,
            steer,
            approval,
            user_input: None,
            compaction,
            capacity,
            subagent,
            cancel_token,
            subagent_api,
            tool_dispatcher: None,
            turn_meta: None,
            reinject: None,
            usage: std::sync::Mutex::new(Usage::default()),
            reported_model: std::sync::Mutex::new(None),
            failed_attempts: std::sync::Mutex::new(Vec::new()),
            pending_compaction_summary: std::sync::Mutex::new(PendingCompactionSummary::default()),
            pending_post_compact_cleanup: std::sync::Mutex::new(false),
            capacity_gate: None,
            pending_capacity_decision: std::sync::Mutex::new(None),
            pending_replay_outcome: std::sync::Mutex::new(None),
            pending_replan_before_tokens: std::sync::Mutex::new(None),
            pending_targeted_refresh_outcome: std::sync::Mutex::new(None),
            pending_interrupted_text: std::sync::Mutex::new(None),
            extension: None,
            dispatch_scope: codesmith_agent::extension::Scope::Global,
            request_model: None,
            request_reasoning_effort: None,
            stream_idle_timeout: None,
            stream_idle_retry_increment: std::time::Duration::ZERO,
            usage_anchor: std::sync::Mutex::new(None),
            refill: std::sync::Mutex::new(
                crate::compaction::circuit_breaker::RapidRefillDetector::new(),
            ),
            prefix_stability: None,
            result_verifications: None,
            tool_durations: None,
            session_id: None,
            turn_mode: AppMode::Agent,
            plan_mode_state: None,
            subagent_cap: None,
            request_catalog: None,
            progressive_disclosure: false,
            deliverables: None,
            open_tickets_note: None,
            steer_delivered: None,
        }
    }

    /// Opt into per-input approval consultation (slice 20 §E). The production
    /// wire-in calls this after `new` with `plan.tool_registry.clone()` so
    /// `request_approval` consults [`ToolDispatcher::approval_requirement_for`]
    /// before the static capability gate. Embeds/tests skip it — the field
    /// defaults to `None`. Consumes and returns `self` (builder).
    #[must_use]
    pub fn with_tool_dispatcher(
        mut self,
        tool_dispatcher: Option<Arc<dyn ToolDispatcher>>,
    ) -> Self {
        self.tool_dispatcher = tool_dispatcher;
        self
    }

    /// Attach the host's `request_user_input` answer receiver. The production
    /// wire-in passes `Engine.rx_user_input` (an `Arc` clone, so the receiver
    /// survives across turns); embeds/tests that skip it keep the tool's
    /// "no interactive prompt" refusal. Consumes and returns `self`.
    #[must_use]
    pub fn with_user_input(
        mut self,
        user_input: Option<
            Arc<tokio::sync::Mutex<mpsc::Receiver<super::approval::UserInputDecision>>>,
        >,
    ) -> Self {
        self.user_input = user_input;
        self
    }

    /// Opt into `<turn_meta>` enrichment for steer / LSP-flush pushes (slice
    /// 22 §E). The production wire-in calls this after `new` with a
    /// [`TurnMetaProbe`] built from an `Arc` clone of `session.working_set`
    /// plus the config / session model-routing fields (snapshotted before the
    /// `&mut self.session` borrow held by `SessionChatHistory`). Embeds /
    /// tests skip it — the field defaults to `None`, so push sites emit plain
    /// user text (the pre-slice-22 behavior) and all 78 existing tests stay
    /// unchanged. Consumes and returns `self` (builder).
    #[must_use]
    pub fn with_turn_meta(mut self, turn_meta: Option<TurnMetaProbe>) -> Self {
        self.turn_meta = turn_meta;
        self
    }

    /// Opt into post-compaction attachment re-inject (slice 25b §E). The
    /// production wire-in calls this after `new` with a [`ReinjectProbe`]
    /// built from `Arc` clones of `config.plan_state` / `config.todos` /
    /// `session.recent_read_files` (snapshotted before the `&mut self.session`
    /// borrow) so `Self::reinject_compaction_attachments` can re-insert plan /
    /// todos / subagents / read_files candidates during `run`, right after
    /// `run_compaction` / `recover_context_overflow` replace the
    /// transcript. Embeds / tests skip it — the field defaults to `None`, so
    /// the mid-`run` reinject is a no-op (the pre-slice-25b behavior) and
    /// existing tests stay unchanged. Consumes and returns `self` (builder).
    #[must_use]
    pub fn with_reinject(mut self, reinject: Option<ReinjectProbe>) -> Self {
        self.reinject = reinject;
        self
    }

    /// Opt into the deliverables watchdog (W2 P1-1). The production wire-in
    /// calls this after [`new`] with a [`DeliverablesProbe`] parsed from the
    /// task instruction, so the turn loop periodically re-checks the
    /// deliverable paths on disk and notes gaps in the transcript mid-run.
    /// Embeds / tests skip it — `None` keeps the loop unchanged.
    /// `pub(crate)` (like `with_result_verifications`): the probe type lives
    /// in the crate-private `deliverables` module and only the engine
    /// wire-in constructs this.
    #[must_use]
    pub(crate) fn with_deliverables(mut self, deliverables: Option<DeliverablesProbe>) -> Self {
        self.deliverables = deliverables;
        self
    }

    /// Bind the host's open-ticket digest (coordinator mode's Router
    /// board). At a coordinator turn's first request the loop asks it for
    /// the one-shot board digest and pushes it as a `ticket_board` runtime
    /// event. `None` (embeds / tests / non-coordinator hosts) keeps the
    /// seam inert. `pub(crate)`: the trait lives in this crate's
    /// `host_services` and only the engine wire-in constructs this.
    #[must_use]
    pub(crate) fn with_open_tickets_note(mut self, note: Option<Arc<dyn OpenTicketsNote>>) -> Self {
        self.open_tickets_note = note;
        self
    }

    /// Announce each pushed steer to `hook` — see
    /// [`TurnDeps::steer_delivered`](super::executor_composition::TurnDeps::steer_delivered).
    pub(crate) fn with_steer_delivered(
        mut self,
        hook: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ) -> Self {
        self.steer_delivered = hook;
        self
    }

    /// Opt into the opt-in `CapacityController` (Gate A) probe (slice 33 §E).
    /// The production wire-in calls this after `new` with a
    /// `CapacityGateProbe` built from an `Arc` clone of
    /// `self.capacity_controller` + `session.working_set` (snapshotted before
    /// the `&mut self.session` borrow held by `SessionChatHistory`). Embeds /
    /// tests skip it — the field defaults to `None`, so no capacity-gate
    /// observation or decisions run during `run` (the pre-slice-33 behavior)
    /// and all existing tests stay unchanged. Consumes and returns `self`
    /// (builder).
    #[must_use]
    pub fn with_capacity_gate(mut self, gate: Option<CapacityGateProbe>) -> Self {
        self.capacity_gate = gate;
        self
    }

    /// §F1 — bind the extension runtime. The runner must have had `bind_core`
    /// called (host context + flushed pending registrations) before the first
    /// `run_inner` iteration. `None` keeps extension events as no-ops
    /// (embeds/tests).
    #[must_use]
    pub fn with_extension_runner(
        mut self,
        runner: Option<Arc<codesmith_extensions::ExtensionRunner>>,
    ) -> Self {
        self.extension = runner;
        self
    }

    /// Dispatch this turn's extension events at `scope` (see
    /// `Self::dispatch_scope`). Consumes and returns `self` (builder).
    #[must_use]
    pub fn with_dispatch_scope(mut self, scope: codesmith_agent::extension::Scope) -> Self {
        self.dispatch_scope = scope;
        self
    }

    /// Send `model` / `reasoning_effort` on every request of this turn
    /// instead of the client's own model and no effort override (see
    /// `Self::request_model`). Consumes and returns `self` (builder).
    #[must_use]
    pub fn with_request_overrides(
        mut self,
        model: Option<String>,
        reasoning_effort: Option<String>,
    ) -> Self {
        self.request_model = model;
        self.request_reasoning_effort = reasoning_effort;
        self
    }

    /// Opt into the stream idle watchdog (P0-1). The production wire-in calls
    /// this with the engine-configured timeout (`[stream] idle_timeout_secs`,
    /// default 120s; `0` maps to `None` = disabled). Embeds/tests skip it —
    /// the field defaults to `None`, so `stream.next()` waits forever (the
    /// pre-watchdog behavior) and existing tests stay unchanged. Consumes and
    /// returns `self` (builder).
    #[must_use]
    pub fn with_stream_idle_timeout(
        mut self,
        stream_idle_timeout: Option<std::time::Duration>,
    ) -> Self {
        self.stream_idle_timeout = stream_idle_timeout;
        self
    }

    /// Set the per-retry widening of the stream idle watchdog window (P0-1
    /// adaptive retry). The production wire-in calls this with the
    /// engine-configured increment (`stream_idle_retry_increment_secs`,
    /// default 30s; `0` keeps the window fixed). Embeds/tests skip it — the
    /// field defaults to `Duration::ZERO`, so every retry uses the same
    /// window and existing watchdog tests stay time-bounded. Consumes and
    /// returns `self` (builder).
    #[must_use]
    pub fn with_stream_idle_retry_increment(
        mut self,
        stream_idle_retry_increment: std::time::Duration,
    ) -> Self {
        self.stream_idle_retry_increment = stream_idle_retry_increment;
        self
    }

    /// Opt into shadow-mode prefix-cache stability checks (P0-3). The
    /// production wire-in calls this with an `Arc` clone of
    /// `Session::prefix_stability` (cloned before the `&mut session` borrow
    /// held by `SessionChatHistory`), so per-step fingerprint state persists
    /// across turns on the session. `None` (embeds/tests) ⇒ no checks, the
    /// pre-P0-3 behavior. Consumes and returns `self` (builder).
    #[must_use]
    pub fn with_prefix_stability(
        mut self,
        prefix_stability: Option<
            std::sync::Arc<std::sync::Mutex<crate::prefix_cache::PrefixStabilityManager>>,
        >,
    ) -> Self {
        self.prefix_stability = prefix_stability;
        self
    }

    /// Opt into pending result-verification verdicts (P3-8). The production
    /// wire-in calls this with an `Arc` clone of
    /// `Engine.pending_result_verifications` so the post-turn background
    /// claim check's verdicts are flushed as a synthetic
    /// `<codesmith:runtime_event kind="result_verification">` user message
    /// before this turn's first API request. Embeds/tests skip it — the
    /// field defaults to `None`, so the flush is a no-op and existing tests
    /// stay unchanged. `pub(crate)` (not `pub` like the other builders):
    /// the buffer type lives in the crate-private `result_verifier` module
    /// and only the engine wire-in constructs this. Consumes and returns
    /// `self` (builder).
    #[must_use]
    pub(crate) fn with_result_verifications(
        mut self,
        result_verifications: Option<
            Arc<std::sync::Mutex<Vec<super::result_verifier::VerdictBlock>>>,
        >,
    ) -> Self {
        self.result_verifications = result_verifications;
        self
    }

    /// Opt into per-tool-call duration recording for the P3-8 replay cost
    /// bound (see the `tool_durations` field). The production wire-in calls
    /// this with an `Arc` clone of `Engine.tool_durations`. `pub(crate)`
    /// like [`Self::with_result_verifications`]. Consumes and returns
    /// `self` (builder).
    #[must_use]
    pub(crate) fn with_tool_durations(
        mut self,
        durations: Option<Arc<std::sync::Mutex<std::collections::HashMap<String, u64>>>>,
    ) -> Self {
        self.tool_durations = durations;
        self
    }

    /// Opt into session-scoped spillover artifacts (round-4 TODO-44). The
    /// production wire-in calls this with `Some(session.id.clone())` so an
    /// oversized successful tool result spilled at the Phase-4 transcript
    /// chokepoint (`turn::batches`) also lands under
    /// `~/.codesmith/sessions/<sid>/artifacts/` and the model sees an
    /// `[artifact: …]` reference block. `None` (embeds/tests that skip it)
    /// keeps the legacy plain variant — `tool_outputs/<tool-id>.txt` plus a
    /// head + retrieval footer; `retrieve_tool_result ref=<tool-id>` still
    /// works. Consumes and returns `self` (builder).
    #[must_use]
    pub fn with_session_id(mut self, session_id: Option<String>) -> Self {
        self.session_id = session_id;
        self
    }

    /// Tell the executor which mode this turn runs in. The production wire-in
    /// passes the same `mode` it built the tool registry with, so the
    /// post-batch seam can end a Plan turn once its plan is approved
    /// (`Self::turn_mode`). Embeds/tests skip it — the default is Agent.
    /// Consumes and returns `self` (builder).
    #[must_use]
    pub fn with_turn_mode(mut self, mode: AppMode) -> Self {
        self.turn_mode = mode;
        self
    }

    /// Attach the shared plan-session state, so the execution gate can refuse a
    /// call that a model-initiated plan session does not allow
    /// (`Self::plan_mode_refusal`). The production wire-in passes the same
    /// handle the plan-mode tools use; embeds/tests skip it (no gate).
    /// Consumes and returns `self` (builder).
    #[must_use]
    pub fn with_plan_mode_state(
        mut self,
        state: Option<crate::tool_state::plan_mode::SharedPlanModeState>,
    ) -> Self {
        self.plan_mode_state = state;
        self
    }

    /// Tell the executor the session's configured sub-agent cap
    /// (`[subagents].max_concurrent`, preset `max_subagents`), so the plan
    /// reminder's Phase 1 renders the real ceiling instead of a hard-coded
    /// one. The production wire-in passes `EngineConfig::max_subagents`; the
    /// pre-request seam still gates on the request surface carrying
    /// `agent_open`, so a host without the tool never gets the mandate.
    /// Embeds/tests skip it — the default is `None`. Consumes and returns
    /// `self` (builder).
    #[must_use]
    pub fn with_subagent_cap(mut self, cap: usize) -> Self {
        self.subagent_cap = Some(cap);
        self
    }

    /// Attach the host-built request catalog (`Self::request_catalog`): the
    /// per-turn `TurnDispatchPlan::tools` with selection applied and the
    /// deferral marks stripped. Progressive disclosure (tool search) is not
    /// wired to the request path, and an unknown `defer_loading` field on the
    /// wire is a provider risk for no gain — so the host clears it before
    /// handing the catalog over.
    /// Consumes and returns `self` (builder).
    #[must_use]
    pub fn with_request_catalog(mut self, catalog: Option<Arc<Vec<crate::models::Tool>>>) -> Self {
        self.request_catalog = catalog;
        self
    }

    /// Turn progressive disclosure on for this turn
    /// (`Self::progressive_disclosure`). Consumes and returns `self`.
    #[must_use]
    pub fn with_progressive_disclosure(mut self, on: bool) -> Self {
        self.progressive_disclosure = on;
        self
    }

    /// Progressive disclosure's execution gate (called from `turn::batches`,
    /// beside the plan-mode refusal): answer the discovery control tool inline,
    /// and answer a call to a *withheld* tool with the schema-hydration
    /// guidance instead of dispatching it.
    ///
    /// Both answers append a loaded-sentinel, and the sentinel is the whole
    /// activation record: the next request derives the active set from the
    /// transcript ([`crate::engine::activated_by_transcript`]), so nothing is
    /// mutated here and a resume replays the same visibility.
    pub(crate) fn deferred_tool_guard(
        &self,
        name: &str,
        input: &serde_json::Value,
        history: &dyn ChatHistory,
    ) -> Option<ToolResult> {
        if !self.progressive_disclosure {
            return None;
        }
        let catalog = self.request_catalog.as_ref()?;
        let mut active = crate::engine::initial_active_tools(catalog);
        active.extend(crate::engine::activated_by_transcript(&history.messages()));

        if crate::engine::is_tool_search_tool(name) {
            let before = active.clone();
            let mut result =
                crate::engine::execute_tool_search(input, catalog, &mut active).ok()?;
            append_loaded_sentinel(&mut result, &before, &active);
            return Some(result);
        }

        let withheld = catalog
            .iter()
            .any(|tool| tool.name == name && tool.defer_loading == Some(true));
        if !withheld || active.contains(name) {
            return None;
        }
        let before = active.clone();
        let mut result =
            crate::engine::preflight_requested_deferred_tool(name, input, catalog, &mut active)?;
        append_loaded_sentinel(&mut result, &before, &active);
        Some(result)
    }

    /// Read back the per-turn token usage accumulated by the inline stream
    /// reducer (slice 21 §E). The host calls this after `run` returns to
    /// populate `turn.usage` — the end-of-turn handoff the retired
    /// the retired turn handler (`turn.add_usage(&usage)`) used to do inline. The
    /// executor is constructed fresh each turn, so this starts at zero and
    /// reflects only the current turn's streams. Clones under the lock (cheap;
    /// read once).
    #[must_use]
    pub fn take_usage(&self) -> Usage {
        self.usage.lock().expect("usage mutex poisoned").clone()
    }

    /// Read back the model name recorded by the inline stream reducer's
    /// `MessageStart` arm. The host calls this after `run` returns to populate
    /// `turn.reported_model` → `Event::TurnComplete`. The executor is
    /// constructed fresh each turn, so no cross-turn leakage. Mirrors the
    /// [`take_usage`] read-back pattern.
    ///
    /// [`take_usage`]: HostAgentExecutor::take_usage
    #[must_use]
    pub fn take_reported_model(&self) -> Option<String> {
        self.reported_model
            .lock()
            .expect("reported_model mutex poisoned")
            .clone()
    }

    /// Record the `MessageStart` frame's model name. Called from
    /// [`reduce_stream`](Self::reduce_stream)'s `MessageStart` arm (the
    /// `turn/stream` submodule, hence `pub(crate)`); last report wins.
    pub(crate) fn record_reported_model(&self, model: String) {
        *self
            .reported_model
            .lock()
            .expect("reported_model mutex poisoned") = Some(model);
    }

    /// Read back the failed-attempt records accumulated by this turn's model
    /// rounds (round-3 TODO-42). The host calls this after `run` returns,
    /// stamps each record with the engine turn id, and surfaces them on
    /// [`Event::TurnComplete`]; the REPL persists them onto `SavedSession`.
    /// Mirrors the [`take_usage`] read-back pattern (fresh executor per turn,
    /// so no cross-turn leakage).
    ///
    /// [`take_usage`]: HostAgentExecutor::take_usage
    #[must_use]
    pub fn take_failed_attempts(&self) -> Vec<codesmith_session::store::AttemptRecord> {
        std::mem::take(
            &mut *self
                .failed_attempts
                .lock()
                .expect("failed_attempts mutex poisoned"),
        )
    }

    /// Record one failed model round (round-3 TODO-42). Called from the
    /// failure exits of [`stream_with_transparent_retry`](Self::stream_with_transparent_retry)
    /// (`turn/stream` submodule, hence `pub(crate)`). `turn_id` is left
    /// empty here — the engine stamps it at the end-of-turn harvest, so the
    /// record carries the id the UI saw in `Event::TurnStarted`.
    pub(crate) fn record_failed_attempt(
        &self,
        step: u32,
        category: &crate::error_taxonomy::ErrorCategory,
        message: String,
        transparent_retries: u32,
        partial_content: bool,
        started: std::time::Instant,
    ) {
        self.failed_attempts
            .lock()
            .expect("failed_attempts mutex poisoned")
            .push(codesmith_session::store::AttemptRecord {
                turn_id: String::new(),
                step,
                error_category: category.to_string(),
                error_message: message,
                transparent_retries,
                partial_content,
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            });
    }

    /// Read back the accumulated compaction `summary_prompt` recorded by
    /// `run_compaction` / `recover_context_overflow` (slice 25a §E). The host
    /// calls this after `run` returns to fold the summary into
    /// `session.system_prompt` via `Engine::merge_compaction_summary`
    /// (behavior-equivalent to merging mid-`run` since the executor's system
    /// prompt is a static snapshot — the merged summary only matters for the
    /// next turn's snapshot). Drains the slot; the executor is constructed
    /// fresh per turn, so no cross-turn leakage. Mirrors the `take_usage`
    /// read-back pattern.
    #[must_use]
    pub fn take_pending_compaction_summary(&self) -> PendingCompactionSummary {
        std::mem::take(
            &mut *self
                .pending_compaction_summary
                .lock()
                .expect("pending_compaction_summary mutex poisoned"),
        )
    }

    /// Accumulate a compaction `summary_prompt` into the pending slot (slice
    /// 25a §E). Called from the `Ok(result)` arms of `run_compaction` and
    /// `recover_context_overflow` instead of discarding `result.summary_prompt`.
    /// Folds via [`crate::compaction::merge_system_prompts`] so multiple
    /// compactions in one turn accumulate (mirrors production's
    /// `merge_compaction_summary` folding each into
    /// `session.compaction_summary_prompt`). Sync; the current value is read
    /// out, merged, and written back inside one synchronous critical section
    /// (no `await` crosses the guard).
    fn record_compaction_summary(&self, summary: Option<SystemPrompt>, folded: bool) {
        let mut guard = self
            .pending_compaction_summary
            .lock()
            .expect("pending_compaction_summary mutex poisoned");
        if folded {
            // The summary folded its predecessor into itself — the slot
            // REPLACES: the host will swap `session.compaction_summary_prompt`
            // instead of appending, so the carrier stays one block.
            *guard = PendingCompactionSummary {
                prompt: summary,
                folded: true,
            };
        } else {
            // `folded` stays as it is: a slot that already holds a fold
            // subsuming the session carrier keeps REPLACING it. Flipping it
            // back made the host append a summary the fold had absorbed —
            // the carrier growth the replace branch exists to prevent.
            let current = guard.prompt.take();
            guard.prompt = crate::compaction::merge_system_prompts(current.as_ref(), summary);
        }
    }

    /// Non-draining peek of the accumulated compaction `summary_prompt`
    /// (slice 38 §E). Mirrors [`take_pending_compaction_summary`] but `clone()`s
    /// the slot instead of draining it — the post-`run` host fold
    /// ([`take_pending_compaction_summary`] → `Engine::merge_compaction_summary`,
    /// `mod.rs`) still drains the full accumulated summary. Backs the mid-loop
    /// system-prompt refresh ([`Self::refresh_system_prompt_snapshot`]) so a
    /// just-produced compaction summary reaches the model on the next step's
    /// request within the same turn (mirrors production's per-step
    /// `Engine::refresh_system_prompt` at the retired the retired turn handler,
    /// which folds `session.compaction_summary_prompt`).
    fn peek_pending_compaction_summary(&self) -> PendingCompactionSummary {
        self.pending_compaction_summary
            .lock()
            .expect("pending_compaction_summary mutex poisoned")
            .clone()
    }

    /// Fold the accumulated compaction summary into the per-step system-prompt
    /// snapshot (slice 38 §E). Called at the top of the `run_inner` loop
    /// (seam 1, after `drain_steers` and before `run_compaction`) so the model
    /// sees a compaction summary produced on a prior step's request within the
    /// same turn — matching production's per-step `Engine::refresh_system_prompt`
    /// (retired the retired turn handler, "Ensure system prompt is up to date with
    /// latest session states"), which folds `session.compaction_summary_prompt`
    /// into the re-assembled base.
    ///
    /// **Scope (by design):** the full `Engine::refresh_system_prompt`
    /// (`mod.rs:2521`) is `&mut self` on `Engine` and re-assembles the base from
    /// `self.config` + `crate::memory`/`skills`/`slop_ledger` — none available
    /// mid-`run` (the executor is `&self`; `&mut Engine` is borrowed to
    /// construct + drive it). But the base is **stable during a turn** (the host
    /// re-assembles it once per turn pre-`run` at `mod.rs:1127`; config/memory/
    /// skills don't change mid-turn), so the only mid-turn-changing input is the
    /// accumulated compaction summary. This method folds *only* that summary
    /// (via [`crate::compaction::merge_system_prompts`], peeked non-draining so
    /// the host post-`run` fold still drains the slot).
    ///
    /// **No double-fold invariant:** `base` is a fresh stable local each loop
    /// iteration (never mutated), and the slot accumulates *only* summaries, so
    /// `merge(base, peek(cumulative))` recomputes `base + cumulative` each step
    /// — never `base + cumulative + cumulative`.
    fn refresh_system_prompt_snapshot(&self, base: Option<&SystemPrompt>) -> Option<SystemPrompt> {
        crate::compaction::merge_system_prompts(base, self.peek_pending_compaction_summary().prompt)
    }

    /// Read back whether a *non-merge* compaction changed the transcript
    /// during `run` (slice 25c §E). The host calls this after `run` returns
    /// to decide whether to run [`crate::compaction::post_compact_cleanup`]
    /// on `&mut self.session` (force-rebuild working set + reset
    /// `last_system_prompt_hash` / `circuit_breaker` / `micro_compact_state`).
    /// Drains the slot (one-shot); the executor is constructed fresh per turn,
    /// so no cross-turn leakage. Mirrors the `take_pending_compaction_summary`
    /// read-back pattern. Idempotent: multiple non-merge compactions in one
    /// turn collapse to a single cleanup.
    #[must_use]
    pub fn take_pending_post_compact_cleanup(&self) -> bool {
        std::mem::replace(
            &mut *self
                .pending_post_compact_cleanup
                .lock()
                .expect("pending_post_compact_cleanup mutex poisoned"),
            false,
        )
    }

    /// Signal that a *non-merge* compaction changed the transcript (slice
    /// 25c §E). Called from the micro-compact arms of `run_compaction` /
    /// `recover_context_overflow` and the hard-trim arm of
    /// `recover_context_overflow`. The *full-compact* arms do NOT call this
    /// — they record a `summary_prompt` (merge path, 25a) instead, so the
    /// host's post-`run` closure preserves the production XOR (`full→merge`,
    /// `micro/partial→cleanup`). Sync; the boolean is set inside one
    /// synchronous critical section (no `await` crosses the guard).
    fn signal_post_compact_cleanup(&self) {
        *self
            .pending_post_compact_cleanup
            .lock()
            .expect("pending_post_compact_cleanup mutex poisoned") = true;
    }

    /// Drop the usage anchor (P2-5): the transcript was just rewritten in
    /// place (micro-compaction cleared tool-result content, a compaction
    /// replaced the message list, a hard trim dropped messages), so the
    /// anchor's `input_tokens` — measured against the pre-rewrite request —
    /// no longer corresponds to its `messages_len`. Keeping it would skew
    /// the capacity preflight: stale-high after an in-place clear (micro
    /// compaction preserves `len`, so the anchored path stays active with
    /// the pre-clear level), or obsolete once history grows back past the
    /// old length after a full compaction. The next successful stream
    /// re-anchors. Sync; a one-word critical section, no `await` inside.
    fn invalidate_usage_anchor(&self) {
        *self.usage_anchor.lock().expect("poisoned") = None;
    }

    /// Read back the capacity-decision slot set by the `CapacityGateProbe`
    /// mid-loop (slice 33 §E). The host calls this after `run` returns to
    /// apply the full `impl Engine` intervention cascade
    /// (`apply_targeted_context_refresh` / `apply_verify_with_tool_replay` /
    /// `apply_verify_and_replan`). Drains the slot (one-shot); the executor is
    /// constructed fresh per turn, so no cross-turn leakage. Mirrors the
    /// `take_pending_compaction_summary` / `take_pending_post_compact_cleanup`
    /// read-back pattern.
    #[must_use]
    pub fn take_pending_capacity_decision(&self) -> Option<CapacityDecision> {
        self.pending_capacity_decision
            .lock()
            .expect("pending_capacity_decision mutex poisoned")
            .take()
    }

    /// Read back the replay-outcome slot set by seam 4 mid-loop (slice 3b §E).
    /// The host calls this after `run` returns to run the post-`run` state work
    /// of `apply_verify_with_tool_replay(skip_transcript = true)` using the
    /// carried `ReplayOutcome` (its state work is outcome-dependent: canonical
    /// note, `ReplayInfo`, emit label). Drains the slot (one-shot). `None` when
    /// the mid-loop replay found no candidate — the host then no-ops.
    #[must_use]
    pub fn take_pending_replay_outcome(&self) -> Option<ReplayOutcome> {
        self.pending_replay_outcome
            .lock()
            .expect("pending_replay_outcome mutex poisoned")
            .take()
    }

    /// The pre-reset token estimate a mid-loop `VerifyAndReplan` left behind.
    pub fn take_pending_replan_before_tokens(&self) -> Option<usize> {
        self.pending_replan_before_tokens
            .lock()
            .expect("pending_replan_before_tokens mutex poisoned")
            .take()
    }

    /// The mid-loop `VerifyAndReplan` reset: samples the input-token level
    /// just before the wipe, so the post-`run` intervention event reports an
    /// honest `before_prompt_tokens`.
    fn reset_history_for_replan(
        &self,
        history: &mut dyn ChatHistory,
        system: Option<&SystemPrompt>,
    ) {
        let before_reset = estimate_input_tokens_conservative(&history.messages(), system);
        reset_history_to_latest_user_and_verified(history);
        *self
            .pending_replan_before_tokens
            .lock()
            .expect("pending_replan_before_tokens mutex poisoned") = Some(before_reset);
    }

    /// Read back the targeted-refresh-outcome slot set by seam 1 mid-loop
    /// (slice 3c §E). The host calls this after `run` returns to run the
    /// post-`run` state work of
    /// `apply_targeted_context_refresh(skip_transcript = true, Some(outcome))`
    /// using the carried `TargetedRefreshOutcome` (`refreshed` + `before_tokens`
    /// — the latter feeds `emit_capacity_intervention`'s telemetry delta).
    /// Drains the slot (one-shot). `None` when the decision fired at seam 4
    /// (no mid-loop compaction) — the host then runs the full post-`run`
    /// cascade (`skip_transcript = false`). Only seam 1 sets this slot (a
    /// `TargetedContextRefresh` at seam 1 sets the cooldown so seam 4 returns
    /// `NoIntervention`).
    #[must_use]
    pub fn take_pending_targeted_refresh_outcome(&self) -> Option<TargetedRefreshOutcome> {
        self.pending_targeted_refresh_outcome
            .lock()
            .expect("pending_targeted_refresh_outcome mutex poisoned")
            .take()
    }

    /// Read back the interrupted-response slot (TODO-57): the text the user
    /// saw before an interrupt, `None` when nothing streamed.
    pub fn take_interrupted_text(&self) -> Option<String> {
        self.pending_interrupted_text
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

/// The dyn-safe harvest surface of the production loop — the engine reads
/// post-run state through [`TurnHarvest`] (see `executor_composition`)
/// instead of the concrete type, so a composed-in alternate executor owes
/// only the defaults. Every method delegates to the inherent one above;
/// `drain_stale_steers` delegates to the inherent method in `turn::seams`.
impl TurnHarvest for HostAgentExecutor {
    fn drain_stale_steers<'a>(&'a self) -> Pin<Box<dyn Future<Output = usize> + Send + 'a>> {
        Box::pin(HostAgentExecutor::drain_stale_steers(self))
    }
    fn take_usage(&self) -> Usage {
        HostAgentExecutor::take_usage(self)
    }
    fn take_reported_model(&self) -> Option<String> {
        HostAgentExecutor::take_reported_model(self)
    }
    fn take_failed_attempts(&self) -> Vec<codesmith_session::store::AttemptRecord> {
        HostAgentExecutor::take_failed_attempts(self)
    }
    fn take_pending_compaction_summary(&self) -> PendingCompactionSummary {
        HostAgentExecutor::take_pending_compaction_summary(self)
    }
    fn take_pending_post_compact_cleanup(&self) -> bool {
        HostAgentExecutor::take_pending_post_compact_cleanup(self)
    }
    fn take_pending_capacity_decision(&self) -> Option<CapacityDecision> {
        HostAgentExecutor::take_pending_capacity_decision(self)
    }
    fn take_pending_replay_outcome(&self) -> Option<ReplayOutcome> {
        HostAgentExecutor::take_pending_replay_outcome(self)
    }
    fn take_pending_replan_before_tokens(&self) -> Option<usize> {
        HostAgentExecutor::take_pending_replan_before_tokens(self)
    }
    fn take_pending_targeted_refresh_outcome(&self) -> Option<TargetedRefreshOutcome> {
        HostAgentExecutor::take_pending_targeted_refresh_outcome(self)
    }
    fn take_interrupted_text(&self) -> Option<String> {
        HostAgentExecutor::take_interrupted_text(self)
    }
}

impl HostAgentExecutor {
    /// Add one completed stream's usage to the per-turn total (slice 21 §E).
    /// Mirrors `TurnContext::add_usage` (`turn.rs:106`):
    /// `input_tokens` / `output_tokens` saturating-add, the optional cache /
    /// reasoning fields add when both sides are present. (`reasoning_replay_
    /// tokens` / `server_tool_use` are intentionally not accumulated —
    /// `add_usage` omits them too, so production's `turn.usage` never carried
    /// them; this stays faithful.) The `add_optional_usage` helper duplicates
    /// `turn.rs`'s private one — to be unified into a shared `Usage::add`
    /// later, same class of "lift later" duplication as
    /// `turn::approval::approval_intent_summary` / `block_tool_result`.
    fn accumulate_usage(&self, delta: &Usage) {
        let mut acc = self.usage.lock().expect("usage mutex poisoned");
        acc.input_tokens = acc.input_tokens.saturating_add(delta.input_tokens);
        acc.output_tokens = acc.output_tokens.saturating_add(delta.output_tokens);
        acc.prompt_cache_hit_tokens =
            add_optional_usage(acc.prompt_cache_hit_tokens, delta.prompt_cache_hit_tokens);
        acc.prompt_cache_miss_tokens =
            add_optional_usage(acc.prompt_cache_miss_tokens, delta.prompt_cache_miss_tokens);
        acc.reasoning_tokens = add_optional_usage(acc.reasoning_tokens, delta.reasoning_tokens);
    }

    /// Surface a guardrail status message onto the host's UI `Event` channel,
    /// if one was supplied. Guardrails emit here directly rather than through
    /// the framework `Callback` (see the module docs).
    pub(crate) async fn emit_status(&self, message: String) {
        if let Some(tx) = &self.event_tx {
            let _ = tx.send(Event::status(message)).await;
        }
    }

    /// Shadow-mode prefix-cache stability check (P0-3). Compares the step's
    /// frozen prefix (system prompt + tool set, hashed by
    /// `prompt_zones::PinnedPrefix::freeze`) against the session-pinned
    /// baseline; on drift, emits [`Event::PrefixCacheChange`] so the host UI
    /// can surface the cache invalidation. Observation only — the manager
    /// re-pins internally (measuring the *next* drift against the latest
    /// prefix), and nothing here blocks or rewrites the request: a detected
    /// drift is information, not a fault. No-op when
    /// [`Self::prefix_stability`] is `None` (embeds/tests). Synchronous
    /// fingerprint + mutex lock; the lock is released before the `send`
    /// `await` (the event payload is pre-extracted).
    pub(crate) async fn observe_prefix_stability(
        &self,
        frozen: &codesmith_session::zones::FrozenPrefix,
    ) {
        let Some(manager) = &self.prefix_stability else {
            return;
        };
        let change = {
            // Scope the lock: extracted (cloned) before the `send` await so
            // no guard crosses an `await` (matches the LspProbe precedent).
            let Ok(mut guard) = manager.lock() else {
                return;
            };
            match guard.check_and_update(frozen) {
                Err(change) => Some((
                    change.description(),
                    change.system_changed,
                    change.tools_changed,
                    change.new_sha256.clone(),
                    (guard.stability_ratio() * 100.0).round() as u32,
                )),
                // Stable — no event. Routine heartbeats would flood the
                // channel once per step; drift-only emission keeps the
                // signal where the cost is.
                Ok(_) => None,
            }
        };
        if let Some(tx) = &self.event_tx
            && let Some((
                description,
                system_prompt_changed,
                tools_changed,
                pinned_combined_hash,
                stability_pct,
            )) = change
        {
            let _ = tx
                .send(Event::PrefixCacheChange {
                    description,
                    system_prompt_changed,
                    tools_changed,
                    stability_pct,
                    changed: true,
                    pinned_combined_hash,
                })
                .await;
        }
    }

    /// (3) per-tool observe seam — record a successful `read_file` output into
    /// the shared `recent_read_files` queue so a later compaction can re-inject
    /// a concise reminder. Mirrors the retired the retired turn handler:
    ///
    /// ```text
    /// let output_for_context = compact_tool_result_for_context(&model, name, &output);
    /// if output.success && name == "read_file" {
    ///     self.session.record_read_file_result(&tool_input, &output_for_context);
    /// }
    /// ```
    ///
    /// Feeds the *compacted / sanitized* form (not raw content) so hidden
    /// Unicode-character attacks (HackerOne #3086545) are stripped before the
    /// preview is retained — a security property the raw-content path would
    /// lose. Synchronous; the lock is taken and dropped before returning,
    /// never held across an `await`. No-op when `reinject` is `None` (no
    /// probe ⇒ no `recent_read_files` Arc ⇒ the data would never be read by a
    /// reinject, so skipping is correct), when the tool isn't `read_file`, or
    /// when the result didn't succeed.
    pub(crate) fn record_read_file_result(
        &self,
        name: &str,
        input: &serde_json::Value,
        result: &ToolResult,
    ) {
        if name != "read_file" || !result.success {
            return;
        }
        let Some(probe) = &self.reinject else {
            return;
        };
        let output_for_context = compact_tool_result_for_context(probe.model(), name, result);
        probe.record_read_file_result(input, &output_for_context);
    }

    /// Re-inject post-compaction attachment messages (plan / todos /
    /// subagents / read_files) into the transcript DURING `run`, right after
    /// [`run_compaction`] / [`recover_context_overflow`] replace it via
    /// the audited `history.replace_all(...)` hook (slice 25b §E). Mirrors
    /// production's `Engine::reinject_compaction_attachments` but reads from
    /// the [`ReinjectProbe`] (`plan_state` / `todos` / `recent_read_files`
    /// `Arc` clones) + [`subagent_api`] (`live_running_snapshots`) +
    /// [`turn_meta`] (the `<turn_meta>` enrich block) + [`ChatHistory`] (the
    /// live transcript for dedup / budget trial / push) — the executor has no
    /// `&mut Session` during `run`.
    ///
    /// Per-candidate loop (matches production's slice-24 shape): enrich
    /// FIRST (prepend `<turn_meta>` so byte-stable equality makes dedup
    /// work), then dedup against `history.messages()`, then budget-trial (if
    /// `target_input_budget` is `Some`) against `history.messages()` + the
    /// static `config.system` snapshot (the same system prompt the request
    /// uses), then `history.push`. Each immutable `history.messages()` read
    /// ends (NLL) before the mutable `history.push`, and reads see prior
    /// pushes (live) — matching production's `session.messages` semantics.
    ///
    /// `target_input_budget`: the turn's input-side token budget
    /// ([`ReinjectProbe::provider_input_budget`]) for the auto-compact path
    /// (slice 31 §E — was `None` / dedup + push only; now budget-trials so
    /// reinject doesn't push back over the effective budget after
    /// auto-compaction, mirroring production's
    /// [`context_input_budget_for_window`] at `mod.rs:1465`); `Some(budget)`
    /// for the context-overflow recovery path (at the hard ceiling, mirror
    /// production's `Some(target_budget)`). `None` only when the window
    /// cannot yield a budget. Returns the count pushed.
    async fn reinject_compaction_attachments(
        &self,
        history: &mut dyn ChatHistory,
        target_input_budget: Option<usize>,
    ) -> usize {
        // No probe ⇒ no-op (embeds/tests that don't opt in — matches the
        // absent-probe precedent for the other probes).
        let Some(probe) = &self.reinject else {
            return 0;
        };
        // Plan (`Arc<tokio::Mutex<PlanState>>` — async lock, consistent with
        // production's `self.config.plan_state.lock().await.snapshot()`).
        let plan_snapshot = probe.plan_state.lock().await.snapshot();
        let plan_summary =
            crate::compaction::attachment_reinject::format_plan_reinject_summary(&plan_snapshot);
        // Todos (`Arc<tokio::Mutex<TodoList>>` — async lock).
        let todo_snapshot = probe.todos.lock().await.snapshot();
        let todo_summary =
            crate::compaction::attachment_reinject::format_todo_reinject_summary(&todo_snapshot);
        let mut candidates: Vec<Message> = Vec::new();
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
        // Subagents — the executor already holds a `SubAgentApi` (no probe);
        // `live_running_snapshots` is on the trait.
        if let Some(api) = &self.subagent_api {
            let snapshots = api.live_running_snapshots().await;
            let summaries = crate::compaction::attachment_reinject::summarize_subagents(&snapshots);
            if let Some(message) =
                crate::compaction::attachment_reinject::reinject_subagent_attachments(&summaries)
            {
                candidates.push(message);
            }
        }
        // Read files (`Arc<std::sync::Mutex<VecDeque<…>>>` — sync lock,
        // matching `working_set`; held only for the synchronous clone-out).
        let read_files = probe
            .recent_read_files
            .lock()
            .expect("recent_read_files poisoned")
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        if let Some(message) =
            crate::compaction::attachment_reinject::reinject_read_file_attachments(&read_files)
        {
            candidates.push(message);
        }
        // Media (TODO-50): re-send image attachments whose carrying message
        // was compacted away; skipped while the originals are still live.
        let recent_media = probe
            .recent_media
            .lock()
            .expect("recent_media poisoned")
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        if let Some(message) = crate::compaction::attachment_reinject::reinject_media_attachments(
            &recent_media,
            &history.messages(),
        ) {
            candidates.push(message);
        }
        // Enrich: prepend the `<turn_meta>` block (slice 24 shape) — built
        // from the TurnMetaProbe's snapshotted state. Absent probe ⇒ no
        // enrich (plain candidates, matching the pre-slice-24 behavior).
        let turn_meta_block = match self.turn_meta.as_ref() {
            Some(probe) => Some(probe.turn_metadata_block_offloaded().await),
            None => None,
        };
        let mut injected = 0usize;
        for mut candidate in candidates {
            if let Some(block) = &turn_meta_block {
                candidate.content.insert(0, block.clone());
            }
            // Dedup (live transcript).
            if history
                .messages()
                .iter()
                .any(|message| message == &candidate)
            {
                continue;
            }
            // Budget trial (only on the recovery path).
            if let Some(budget) = target_input_budget {
                let mut trial = history.messages().to_vec();
                trial.push(candidate.clone());
                if estimate_input_tokens_conservative(&trial, self.config.system.as_ref()) > budget
                {
                    continue;
                }
            }
            history.push(candidate);
            injected = injected.saturating_add(1);
        }
        injected
    }

    /// the retired turn handler's top-of-loop compaction
    /// (the retired turn handler): a cheap no-API micro-compact pass (clear old
    /// tool-result bytes) followed, when the token budget is exceeded, by an
    /// LLM summary compaction that replaces the transcript with the pinned
    /// recent tail + summary. Placed after the steer drain and before the LSP
    /// flush (production order: steer → compaction → … → LSP flush → request)
    /// so a fresh LSP diagnostic message survives compaction.
    ///
    /// The transcript is read/written through [`ChatHistory`]: the compacted
    /// messages are applied via the trait's audited `replace_all` hook. The
    /// `micro_state` /
    /// `circuit_breaker` live on [`CompactionProbe`] as
    /// `Arc<std::sync::Mutex<…>>` (interior-mutable because [`AgentExecutor::run`]
    /// is `&self`); the locks are never held across an `await` — the LLM
    /// summary call happens with the messages cloned out, so no `ChatHistory`
    /// borrow crosses the `await`. Both persist across `run` calls, matching
    /// `Session.micro_compact_state` / `.circuit_breaker`.
    ///
    /// Host-coupled follow-ups: `merge_compaction_summary` is absorbed (slice
    /// 25a §E — `result.summary_prompt` is recorded into the
    /// [`pending_compaction_summary`](Self::take_pending_compaction_summary)
    /// slot and the host folds it into `session.system_prompt` post-`run`,
    /// behavior-equivalent to merging mid-`run` since the executor's system
    /// prompt is a static snapshot) **and** `reinject_compaction_attachments`
    /// is absorbed (slice 25b §E — fires right after the transcript replace
    /// via [`Self::reinject_compaction_attachments`] with `None` budget; dedup
    /// + push only — auto-compact isn't at a hard ceiling). Of
    /// `CompactionEnhancements`, the fact ledger is wired (both the micro
    /// clear below and the full compaction feed it); PreCompact hooks /
    /// session-memory-first and working-set `external_pins` /
    /// `external_working_set_paths` remain deferred to the host paths (see
    /// "Known gaps in compaction" in the module docs).
    /// `pub(crate)` — the `rhai` turn executor's `compact_now()` capability
    /// native drives the same step service (one compaction chokepoint).
    pub(crate) async fn run_compaction(
        &self,
        client: &LlmClientHandle,
        history: &mut dyn ChatHistory,
        step: u32,
    ) {
        let Some(probe) = &self.compaction else {
            return;
        };
        if !probe.config.enabled {
            return;
        }
        // Circuit breaker: a tripped breaker (too many compaction failures)
        // throttles auto-compaction until the recovery timeout elapses. Mirrors
        // the retired turn handler (`session.circuit_breaker.should_attempt()`).
        {
            let mut breaker = probe.circuit_breaker.lock().expect("poisoned");
            if !breaker.should_attempt() {
                return;
            }
        }

        // Phase 1 — micro-compaction (no API call): clear content from old
        // tool results (file reads, shell output, …) when a time/byte trigger
        // fires. Mirrors the retired turn handler. `ChatHistory::messages()` is
        // `&[Message]` (immutable), so clone → mutate → audited
        // `replace_all` swap.
        {
            // Sweep rules resolved per pass from the loaded mods (a
            // `/mods reload` takes effect on the next pass); the compiled
            // builtin rule rides last.
            let sweep =
                crate::compaction::micro_compact::SweepRules::from_runner(self.extension.as_ref());
            let mut state = probe.micro_state.lock().expect("poisoned");
            if should_trigger_micro_compact(&history.messages(), &state, false, &sweep) {
                // A pass fired by a script rule's presence alone dispatches
                // script rules only: the builtin rule keeps its own
                // time/byte cadence instead of clearing every compactable
                // result (the live round included) on each such step.
                let sweep = if builtin_cadence_due(&history.messages(), &state) {
                    sweep
                } else {
                    sweep.without_builtin()
                };
                let mut msgs = history.messages().to_vec();
                let cleared = micro_compact_messages(&mut msgs, &mut state, &sweep);
                if cleared > 0 {
                    // Feed the fact ledger from the tool-result bodies this
                    // clear is about to erase (constraint docs read long ago
                    // live in exactly those bodies).
                    if let Some(ledger) = probe.fact_ledger.as_ref() {
                        accumulate_cleared_facts(
                            ledger,
                            &probe.workspace,
                            &history.messages(),
                            &msgs,
                        );
                    }
                    crate::engine::tool_catalog::replace_all_keeping_loaded(
                        history,
                        "micro-compact",
                        msgs,
                    );
                    tracing::info!(
                        "{cleared} bytes cleared by micro-compaction before the request"
                    );
                    // The in-place clear rewrote the transcript the anchor's
                    // `input_tokens` was measured against — drop it or this
                    // step's capacity preflight over-estimates by exactly
                    // the cleared bytes (P2-5).
                    self.invalidate_usage_anchor();
                    // Slice 25c §E: signal the host to run
                    // `post_compact_cleanup` post-`run` — a non-merge
                    // compaction just staled the transcript (tool-result
                    // content cleared to placeholders), so the working set
                    // + `last_system_prompt_hash` should be reset for the
                    // next turn. Micro-compact produces no `summary_prompt`,
                    // so this is the closure (NOT the merge path).
                    self.signal_post_compact_cleanup();
                }
            }
        }

        // Phase 2 — auto-compaction (LLM summary). ONE call path: resolve
        // the configured decision unit (`[compaction] strategy` → a
        // load-time-compiled script strategy, or the compiled builtin
        // unit), then ask it the same two questions every unit answers —
        // trigger over a host-built snapshot (host gates: floor, minimum
        // messages, still applied; immune zone enforced downstream), plan
        // for the boundary + summary directives. `compact_messages_safe`
        // does NOT early-return when under threshold, so the gate stays
        // here (mirrors the retired turn handler). Resolution failure is
        // loud and lands on the compiled builtin unit (compaction is a
        // safety mechanism; a config typo must not wedge it).
        let strategy =
            crate::compaction::strategy::resolve_configured(self.extension.as_ref(), &probe.config);
        if !crate::compaction::strategy::host_trigger_gates(&history.messages(), &probe.config) {
            return;
        }
        // Only a unit that reads the snapshot pays for it (a full-history
        // token pass, and this runs every loop step): the compiled builtin
        // unit decides from the messages.
        let snapshot = if strategy.reads_snapshot() {
            crate::compaction::strategy::snapshot(&history.messages(), &probe.config)
        } else {
            serde_json::Value::Null
        };
        let fired = strategy.trigger(
            &snapshot,
            &history.messages(),
            &probe.config,
            Some(&probe.workspace),
        );
        if !fired {
            return;
        }
        let directives = Arc::new(strategy.plan(&snapshot));
        // §F2b T3 — `SessionBeforeCompact` lets an extension veto
        // compaction (Cancel → skip the summary call entirely). The veto
        // runs BEFORE the refill detector records the trigger: a vetoed
        // compaction never ran, so it must not count as a refill (P2-5
        // counts compactions that actually happen).
        if let Some(runner) = &self.extension {
            let out = runner
                .emit_scoped(
                    self.dispatch_scope.clone(),
                    codesmith_agent::extension::ExtensionEvent::SessionBeforeCompact(
                        codesmith_agent::extension::SessionBeforeCompactEvent {
                            current_tokens: estimate_tokens(&history.messages()) as u64,
                            threshold: probe.config.token_threshold as u64,
                            // Emit-side the hints are empty; a transform
                            // chain may set them (v1 host-unconsumed — see
                            // the field doc).
                            pinned_hints: Vec::new(),
                        },
                    ),
                )
                .await;
            if matches!(
                out.outcome,
                codesmith_agent::extension::HandlerOutcome::Cancel { .. }
            ) {
                return;
            }
        }
        // Rapid-refill detector (P2-5): a trigger this close to the last
        // completed compaction means the context isn't drifting, it's
        // pouring in. When the streak trips, skip the compaction and
        // surface the actionable message instead of summarizing again.
        // (Guard dropped before the await — it isn't Send.)
        let tripped_message = {
            let mut refill = self.refill.lock().expect("poisoned");
            refill.record_trigger(step)
        };
        if let Some(message) = tripped_message {
            tracing::warn!("rapid context refill tripped: auto-compaction skipped");
            self.emit_status(message.to_string()).await;
            return;
        }
        // Clone the messages out so no `ChatHistory` borrow crosses the await
        // (the summary call is async — the compacted result is applied after).
        let messages = history.messages().to_vec();
        // The fold input: whatever summary already exists. A pending slot
        // that did NOT fold (responsive/recovery compaction this turn) sits
        // ON TOP of the turn-start session snapshot — merging both matters
        // because the engine's replace path drops the session carrier's
        // blocks from `session.system_prompt`; a pending-only fold would
        // drop them unfolded (silent loss of the oldest summary). A pending
        // slot that already folded (`folded`) subsumes the snapshot — fold
        // it alone. Folding keeps the carrier one block (see
        // `PendingCompactionSummary`).
        let pending = self.peek_pending_compaction_summary();
        let previous_summary = if pending.folded {
            pending.prompt
        } else {
            crate::compaction::merge_system_prompts(probe.previous_summary.as_ref(), pending.prompt)
        }
        .as_ref()
        .map(crate::compaction::prompt_summary_text);
        let enhancements = Some(CompactionEnhancements {
            fact_ledger: probe.fact_ledger.clone(),
            strategy: Some(directives),
            previous_summary,
            ..CompactionEnhancements::default()
        });
        match compact_messages_safe(
            client.as_ref(),
            &messages,
            &probe.config,
            Some(&probe.workspace),
            None,
            None,
            enhancements.as_ref(),
        )
        .await
        {
            Ok(result) => {
                // Apply the compacted transcript (wholesale replace, mirroring
                // `self.session.messages = result.messages`). Slice 25a §E:
                // `summary_prompt` is now recorded for the host to merge
                // post-`run` (the static `config.system` snapshot can't fold
                // it mid-run — the merge only matters for the next turn's
                // snapshot). Slice 25b §E: `reinject_compaction_attachments`
                // now fires DURING `run` (right here, after the transcript
                // replace) — effective budget from
                // `ReinjectProbe::provider_input_budget()` (slice 31 §E; was
                // `None` — dedup + push only; now budget-trials candidates so
                // reinject doesn't push back over the turn's input budget
                // after auto-compaction, mirroring production's
                // [`context_input_budget_for_window`] at `mod.rs:1465`).
                // `None` only when the window cannot yield a budget.
                // Slice 25c §E: this is the *merge* path, so the cleanup signal
                // is intentionally NOT set here (full→summary XOR:
                // `post_compact_cleanup` fires only on the non-merge arms —
                // pre-request micro / recovery micro / hard-trim).
                // `emit_session_updated` remains deferred until the host-side
                // post-`run` closure (fires alongside the merge).
                self.record_compaction_summary(
                    result.summary_prompt.clone(),
                    result.summary_folded_previous,
                );
                crate::engine::tool_catalog::replace_all_keeping_loaded(
                    history,
                    "full-compact",
                    result.messages,
                );
                // Wholesale transcript replace — the anchor's absolute level
                // was measured against the pre-compaction request (P2-5).
                self.invalidate_usage_anchor();
                let reinject_budget = self
                    .reinject
                    .as_ref()
                    .and_then(|p| p.provider_input_budget());
                self.reinject_compaction_attachments(history, reinject_budget)
                    .await;
                // §F2b T3 — `SessionCompact` fires after the compacted
                // transcript (summary + reinjected attachments) is applied.
                // The payload is an observation: the summary head
                // (truncated; the full prompt was recorded above for the
                // host's post-run merge) + the kept message count.
                if let Some(runner) = &self.extension {
                    use codesmith_agent::extension::{
                        SESSION_COMPACT_SUMMARY_HEAD_CHARS, SessionCompactEvent, head_chars,
                    };
                    let summary_head = result
                        .summary_prompt
                        .as_ref()
                        .map(crate::compaction::prompt_summary_text)
                        .map(|text| head_chars(&text, SESSION_COMPACT_SUMMARY_HEAD_CHARS))
                        .unwrap_or_default();
                    let _ = runner
                        .emit_scoped(
                            self.dispatch_scope.clone(),
                            codesmith_agent::extension::ExtensionEvent::SessionCompact(
                                SessionCompactEvent {
                                    summary: summary_head,
                                    kept_messages: history.len(),
                                },
                            ),
                        )
                        .await;
                }
                probe
                    .circuit_breaker
                    .lock()
                    .expect("poisoned")
                    .record_success();
                // Anchor the rapid-refill window at this step (P2-5).
                self.refill
                    .lock()
                    .expect("poisoned")
                    .record_compaction(step);
                self.emit_status(format!(
                    "Compaction completed ({} messages after, strategy {})",
                    history.len(),
                    strategy.label()
                ))
                .await;
            }
            Err(e) => {
                probe
                    .circuit_breaker
                    .lock()
                    .expect("poisoned")
                    .record_failure();
                // The trigger this step recorded led to no compaction —
                // roll it back so a persistently failing summarizer can't
                // trip the refill detector without a single refill (P2-5).
                self.refill.lock().expect("poisoned").discard_last_trigger();
                self.emit_status(format!("Compaction failed: {e}")).await;
            }
        }
    }

    /// Run the **transcript portion** of `TargetedContextRefresh` mid-loop at
    /// seam 1 (pre-request), §E slice 3c. Mirrors the transcript half of
    /// [`Engine::apply_targeted_context_refresh`] (capacity_flow.rs: the
    /// `should_compact` → `compact_messages_safe` → `reinject_compaction_attachments`
    /// → local-trim fallback cascade) but executed through `ChatHistory` so the
    /// model sees the compacted transcript in **this step's** request. The
    /// **state work** (canonical persist / system-prompt fold / emit /
    /// `mark_intervention_applied`) still runs post-`run` via
    /// `apply_targeted_context_refresh(skip_transcript = true, Some(outcome))`,
    /// which reads the `TargetedRefreshOutcome` this returns (carried across
    /// the [`pending_targeted_refresh_outcome`](Self::take_pending_targeted_refresh_outcome)
    /// slot).
    ///
    /// `TargetedContextRefresh` is a pre-request action — the retired
    /// `run_capacity_pre_request_checkpoint` applied it (the post-tool
    /// checkpoint explicitly no-op'd it) — so only seam 1 calls this. A
    /// `TargetedContextRefresh` that fires at seam 4 (risk grew mid-turn) does
    /// **not** call this; the host runs the full post-`run` cascade instead
    /// (`skip_transcript = false`).
    ///
    /// Returns `None` when either probe is absent (no `compaction` / no
    /// `capacity_gate` — embeds/tests that don't opt in), matching the
    /// absent-probe precedent. Otherwise returns `Some(outcome)` carrying
    /// `before_tokens` (captured before any mutation, feeds
    /// `emit_capacity_intervention`'s telemetry delta post-`run`) + `refreshed`
    /// (whether the transcript was actually reduced — `false` ⇒ the post-run
    /// cascade returns `false`, no state work, matching
    /// `apply_targeted_context_refresh`'s `if !refreshed { return false; }`).
    ///
    /// `&self` (not a free fn) — needs `self.record_compaction_summary` /
    /// `self.reinject_compaction_attachments` / `self.emit_status`, mirroring
    /// the [`run_compaction`](Self::run_compaction) `(&self, client, history)`
    /// precedent.
    ///
    /// **By-design gaps** (documented in the slice-37 plan, same class as
    /// 3a/3b): `compact_messages_safe` is called with `enhancements = None` —
    /// `build_compaction_enhancements` needs `&mut self` Engine state
    /// (`self.host.hooks()` / `self.session_memory_compaction_content()`)
    /// unreachable mid-loop; the auto-compaction path (`run_compaction`) also
    /// passes `None`. The `circuit_breaker` is not touched (faithful —
    /// `apply_targeted_context_refresh` doesn't go through the breaker; the
    /// `last_refresh_turn` cooldown throttles instead). The rapid-refill
    /// detector IS anchored on success (P2-5) — a completed targeted refresh
    /// is a compaction for window purposes, so a futile refill loop routed
    /// through this path still trips the detector.
    async fn refresh_targeted_context_mid_loop(
        &self,
        client: &LlmClientHandle,
        history: &mut dyn ChatHistory,
        system: Option<&SystemPrompt>,
        step: u32,
    ) -> Option<TargetedRefreshOutcome> {
        // Need both the compaction probe (config + workspace) and the capacity
        // gate probe (working set — `Arc`-shared with the session's, so reads
        // here see live state). Absent either ⇒ no-op (embeds/tests that don't
        // opt in), matching the absent-probe precedent.
        let (Some(compaction), Some(gate)) = (&self.compaction, &self.capacity_gate) else {
            return None;
        };

        let before_tokens = estimate_input_tokens_conservative(&history.messages(), system);

        // Working-set pins + paths mirror `Engine::apply_targeted_context_refresh`'s
        // `self.session.working_set` reads. The working set is `Arc`-shared with
        // the session's, so pins/paths computed here match the host-side view.
        // Scoped so the `MutexGuard` drops before the async `compact_messages_safe`
        // call (no lock held across an await).
        let (compaction_pins, compaction_paths) = {
            let ws = gate.working_set().lock().expect("working_set poisoned");
            (
                ws.pinned_message_indices(&history.messages(), gate.workspace()),
                ws.top_paths(24),
            )
        };

        let mut refreshed = false;
        let should_run_summary_compaction = compaction.config.enabled
            && should_compact(
                &history.messages(),
                &compaction.config,
                Some(gate.workspace()),
                Some(&compaction_pins),
                Some(&compaction_paths),
            );
        if should_run_summary_compaction {
            // Clone the messages out so no `ChatHistory` borrow crosses the
            // await (the summary call is async — the compacted result is
            // applied after, mirroring `run_compaction` Phase-2 at 2862-2873).
            let messages = history.messages().to_vec();
            // `enhancements = None` — `build_compaction_enhancements` needs
            // `&mut self` Engine state unreachable mid-loop. Unlike
            // `run_compaction` (which folds via the probe snapshot), this
            // path does not fold; its summary is recorded non-folded and a
            // later `run_compaction` folds it on top of the session carrier.
            match compact_messages_safe(
                client.as_ref(),
                &messages,
                &compaction.config,
                Some(gate.workspace()),
                Some(&compaction_pins),
                Some(&compaction_paths),
                None,
            )
            .await
            {
                Ok(result) => {
                    if !result.messages.is_empty() || messages.is_empty() {
                        // `merge_compaction_summary` is absorbed (slice 25a §E):
                        // record into the `pending_compaction_summary` slot for
                        // the host to fold into `session.system_prompt` post-`run`
                        // (the executor's system prompt is a static snapshot, so
                        // folding mid-run is invisible to this turn's requests).
                        self.record_compaction_summary(result.summary_prompt.clone(), false);
                        crate::engine::tool_catalog::replace_all_keeping_loaded(
                            history,
                            "responsive-compact",
                            result.messages,
                        );
                        // Wholesale transcript replace — the usage anchor's
                        // absolute level was measured against the
                        // pre-compaction request (P2-5).
                        self.invalidate_usage_anchor();
                        // `reinject_compaction_attachments` fires DURING `run`
                        // (slice 25b §E), right after the transcript replace —
                        // provider budget from `ReinjectProbe::provider_input_budget`
                        // (slice 31 §E), mirroring `run_compaction` at 2902-2907.
                        let budget = self
                            .reinject
                            .as_ref()
                            .and_then(|p| p.provider_input_budget());
                        self.reinject_compaction_attachments(history, budget).await;
                        refreshed = true;
                    }
                }
                Err(err) => {
                    self.emit_status(format!(
                        "Capacity refresh compaction failed: {err}. Falling back to local trim."
                    ))
                    .await;
                }
            }
        }

        // Local-trim fallback (mirrors `apply_targeted_context_refresh`
        // capacity_flow.rs: if the LLM compaction didn't run / didn't reduce
        // (under threshold or failed) and the transcript is still over the
        // provider budget, trim oldest messages until it fits).
        if !refreshed {
            let target_budget = self
                .reinject
                .as_ref()
                .and_then(|p| p.provider_input_budget())
                .unwrap_or(compaction.config.token_threshold.max(1));
            if estimate_input_tokens_conservative(&history.messages(), system) > target_budget {
                let trimmed =
                    trim_oldest_messages_to_budget_history(history, system, target_budget);
                refreshed = trimmed > 0;
                if refreshed {
                    // Oldest messages dropped — the anchored level no longer
                    // matches the transcript prefix it was measured against
                    // (P2-5).
                    self.invalidate_usage_anchor();
                    self.reinject_compaction_attachments(history, Some(target_budget))
                        .await;
                }
            }
        }

        if refreshed {
            // Anchor the rapid-refill window here too (P2-5): a completed
            // targeted refresh is a compaction for window purposes, so a
            // futile refill loop routed through this path still trips the
            // detector instead of resetting the streak as a "healthy
            // interval" against a stale anchor.
            self.refill
                .lock()
                .expect("poisoned")
                .record_compaction(step);
        }

        Some(TargetedRefreshOutcome {
            refreshed,
            before_tokens,
        })
    }

    /// (1) per-step capacity preflight (seam 1) — hard token-budget gate.
    ///
    /// Estimates input tokens and, if the estimate exceeds the provider's
    /// input budget, attempts emergency recovery (forced compaction + hard
    /// trim). Mirrors the retired turn handler's Gate B
    /// (the retired turn handler) — the always-on hard token-budget preflight,
    /// **not** the opt-in `CapacityController` (Gate A — absorbed ✅ slice 33
    /// §E, but off by default since v0.8.11).
    ///
    /// Returns [`CapacityPreflight::Proceed`] when within budget or when
    /// recovery failed but the budget isn't exhausted (the request goes out
    /// anyway, mirroring production's fall-through); [`CapacityPreflight::RetryStep`]
    /// when recovery succeeded (restart the step so the snapshot picks up the
    /// compacted transcript); [`CapacityPreflight::Fail`] when the recovery
    /// budget is exhausted.
    async fn run_capacity_preflight(
        &self,
        client: &LlmClientHandle,
        history: &mut dyn ChatHistory,
        system: Option<&SystemPrompt>,
        context_recovery_attempts: &mut u8,
        step: u32,
    ) -> CapacityPreflight {
        let Some(probe) = &self.capacity else {
            return CapacityPreflight::Proceed;
        };
        let Some(target_budget) = context_input_budget_for_window(
            probe.effective_window,
            probe.api_provider,
            &probe.model,
        ) else {
            // Unknown model ⇒ no budget ⇒ preflight silently disabled
            // (mirrors the retired turn handler — `None` budget skips the gate).
            return CapacityPreflight::Proceed;
        };
        // P2-5: anchor the estimate to the latest real provider usage when
        // available — the absolute level is real, only messages appended
        // since are estimated. Falls back to the pure estimate when no
        // anchor exists yet or history shrank past it.
        let anchor = *self.usage_anchor.lock().expect("poisoned");
        let estimated =
            estimate_input_tokens_anchored(&history.messages(), system, anchor.as_ref());
        if estimated <= target_budget {
            return CapacityPreflight::Proceed;
        }
        // Over budget — check the recovery budget before attempting.
        if *context_recovery_attempts >= MAX_CONTEXT_RECOVERY_ATTEMPTS {
            let msg = format!(
                "Context overflow: estimated ~{estimated} tokens exceeds budget \
                 ~{target_budget} after {MAX_CONTEXT_RECOVERY_ATTEMPTS} recovery attempts."
            );
            self.emit_status(msg.clone()).await;
            return CapacityPreflight::Fail(msg);
        }
        if self
            .recover_context_overflow(
                client,
                history,
                system,
                target_budget,
                "preflight token budget",
                step,
            )
            .await
        {
            *context_recovery_attempts = context_recovery_attempts.saturating_add(1);
            CapacityPreflight::RetryStep
        } else {
            // Recovery failed but budget not exhausted — fall through; the
            // request goes out and will likely be rejected by the provider
            // (mirrors production: `recover_context_overflow` returning false
            // falls through without `continue`). The reactive seam-2 path
            // (provider context-length rejection → recovery) now catches such
            // a rejection inside `stream_with_transparent_retry`.
            self.emit_status(format!(
                "Context overflow recovery failed; sending request anyway \
                 (~{estimated} vs ~{target_budget} tokens)."
            ))
            .await;
            CapacityPreflight::Proceed
        }
    }

    /// Emergency context-overflow recovery. Mirrors
    /// `Engine::recover_context_overflow` (`engine/mod.rs:1670-1893`),
    /// simplified to two of the production's three phases:
    ///
    /// - **Micro-compact** (best-effort, no API call): clear old tool-result
    ///   content with a fresh [`MicroCompactState`]. Production Phase 1
    ///   (responsive compact cascade: micro → partial-from → partial-up-to →
    ///   full) is deferred — the preflight runs after `run_compaction` in the
    ///   same step, so persistent-state micro-compact already ran; partial
    ///   compaction is a prefix-cache optimization, not a correctness path.
    /// - **Forced full compaction** (Phase 2): [`compact_messages_safe`] with a
    ///   forced config (`enabled = true`, `token_threshold = target - 1`,
    ///   `auto_floor_tokens = 0` — bypassing the cache-preservation floor
    ///   because we're at a hard ceiling).
    /// - **Hard trim** (Phase 3): drop oldest messages from the front while the
    ///   estimate exceeds the budget, always keeping
    ///   [`MIN_RECENT_MESSAGES_TO_KEEP`].
    ///
    /// Returns `true` only if the post-recovery estimate is within budget and
    /// the transcript actually shrank.
    ///
    /// Absorbed (mirroring `run_compaction`): `merge_compaction_summary` +
    /// `emit_session_updated` (slice 25a §E — `result.summary_prompt` is
    /// recorded into the
    /// [`pending_compaction_summary`](Self::take_pending_compaction_summary)
    /// slot; the host folds the summary into `session.system_prompt` and
    /// emits a UI refresh post-`run`, behavior-equivalent to merging mid-`run`
    /// since the executor's system prompt is a static snapshot) **and**
    /// `reinject_compaction_attachments` (slice 25b §E — fires right after
    /// the transcript replace with `Some(target_budget)`; dedup + budget
    /// trial + push). Still deferred (same gaps as the compaction slice):
    /// `CompactionEnhancements`.
    pub(crate) async fn recover_context_overflow(
        &self,
        client: &LlmClientHandle,
        history: &mut dyn ChatHistory,
        system: Option<&SystemPrompt>,
        target_budget: usize,
        reason: &str,
        step: u32,
    ) -> bool {
        let Some(probe) = &self.capacity else {
            return false;
        };
        self.emit_status(format!("Emergency context compaction started ({reason})"))
            .await;

        let before_tokens = estimate_input_tokens_conservative(&history.messages(), system);
        let before_count = history.len();

        // Phase 1 — best-effort micro-compact (no API call). Production's
        // responsive cascade uses persistent `MicroCompactState`; we use a
        // fresh default — the preflight runs after `run_compaction` (which
        // already micro-compacted with persistent state if a `CompactionProbe`
        // is present), so a second pass with fresh state re-examines all
        // messages but only clears content that hasn't been cleared yet.
        {
            let sweep =
                crate::compaction::micro_compact::SweepRules::from_runner(self.extension.as_ref());
            let mut msgs = history.messages().to_vec();
            let mut local_state = MicroCompactState::default();
            let cleared = micro_compact_messages(&mut msgs, &mut local_state, &sweep);
            if cleared > 0 {
                if let Some(ledger) = probe.fact_ledger() {
                    accumulate_cleared_facts(ledger, &probe.workspace, &history.messages(), &msgs);
                }
                crate::engine::tool_catalog::replace_all_keeping_loaded(
                    history,
                    "overflow-recovery: micro-compact",
                    msgs,
                );
                let after_micro = estimate_input_tokens_conservative(&history.messages(), system);
                if after_micro <= target_budget {
                    self.emit_status(
                        "Emergency recovery: micro-compaction cleared enough context".to_string(),
                    )
                    .await;
                    // In-place clear — drop the now-stale-high usage anchor
                    // (P2-5), then anchor the refill window: this was a
                    // completed compaction, so subsequent triggers measure
                    // their interval against it.
                    self.invalidate_usage_anchor();
                    self.refill
                        .lock()
                        .expect("poisoned")
                        .record_compaction(step);
                    // Slice 25c §E: signal the host to run
                    // `post_compact_cleanup` post-`run` — recovery micro
                    // changed the transcript (no `summary_prompt` produced),
                    // so this is the cleanup closure, NOT the merge path.
                    // Mirrors production's recovery-micro → `post_compact_cleanup`
                    // (the `#[allow(dead_code)]` `Engine::recover_context_overflow`
                    // micro arm at mod.rs:1850).
                    self.signal_post_compact_cleanup();
                    return true;
                }
            }
        }

        // Phase 2 — forced full LLM compaction (mirrors mod.rs:1802-1847).
        let mut forced_config = probe.compaction_config.clone();
        forced_config.enabled = true;
        forced_config.token_threshold = forced_config
            .token_threshold
            .min(target_budget.saturating_sub(1))
            .max(1);
        // Bypass the cache-preservation floor — at a hard ceiling we must
        // free budget regardless of cache cost (mirrors mod.rs:1813-1816).
        forced_config.auto_floor_tokens = 0;

        let messages = history.messages().to_vec();
        let enhancements = probe.fact_ledger().map(|ledger| CompactionEnhancements {
            fact_ledger: Some(Arc::clone(ledger)),
            ..CompactionEnhancements::default()
        });
        match compact_messages_safe(
            client.as_ref(),
            &messages,
            &forced_config,
            Some(&probe.workspace),
            None,
            None,
            enhancements.as_ref(),
        )
        .await
        {
            Ok(result) => {
                // Apply the compacted transcript (wholesale replace, mirroring
                // `self.session.messages = result.messages`). Slice 25a §E:
                // `summary_prompt` is now recorded for the host to merge
                // post-`run` (the static `config.system` snapshot can't fold
                // it mid-run — the merge only matters for the next turn's
                // snapshot). Slice 25b §E: `reinject_compaction_attachments`
                // now fires DURING `run` (right here) — `Some(target_budget)`
                // (at the hard ceiling, mirror production's
                // `Some(target_budget)`; dedup + budget trial + push). Slice
                // 25c §E: this is the *merge* path, so the cleanup signal is
                // intentionally NOT set here (full→summary XOR:
                // `post_compact_cleanup` fires only on the non-merge arms —
                // pre-request micro / recovery micro / hard-trim).
                // `emit_session_updated` remains deferred until the host-side
                // post-`run` closure (fires alongside the merge). A
                // compaction that returned the transcript unchanged (nothing
                // older than the keep-recent floor) rewrites nothing: an
                // identical replace would journal a full rebuild for no change.
                if (!result.messages.is_empty() || messages.is_empty())
                    && result.messages != messages
                {
                    crate::engine::tool_catalog::replace_all_keeping_loaded(
                        history,
                        "overflow-recovery: full-compact",
                        result.messages,
                    );
                    // Wholesale transcript replace — the usage anchor's
                    // absolute level was measured against the
                    // pre-compaction request (P2-5).
                    self.invalidate_usage_anchor();
                }
                // summary_prompt recorded for post-`run` merge — slice 25a §E.
                self.record_compaction_summary(result.summary_prompt.clone(), false);
                self.reinject_compaction_attachments(history, Some(target_budget))
                    .await;
            }
            Err(e) => {
                self.emit_status(format!(
                    "Emergency compaction API pass failed: {e}. Falling back to local trim."
                ))
                .await;
            }
        }

        // Phase 3 — hard trim oldest messages, through the helper the mid-loop
        // front trims use (clone → binary search → drain → orphan cleanup →
        // one audited replace). A trim that removes nothing — the transcript
        // is already at the keep-recent floor — leaves the transcript and its
        // journal untouched; the hand-rolled loop re-wrote a byte-identical
        // list.
        let after_compact = estimate_input_tokens_conservative(&history.messages(), system);
        if after_compact > target_budget {
            let trimmed =
                trim_oldest_messages_to_budget_history(history, system, target_budget) > 0;

            // Slice 25c §E: hard-trim is a non-merge compaction — it changes
            // the transcript (oldest messages removed) without producing a
            // `summary_prompt`, so signal the host to run
            // `post_compact_cleanup` post-`run` (force-rebuild working set +
            // reset `last_system_prompt_hash`). Only fires when the trim
            // actually removed messages (bounded by
            // `MIN_RECENT_MESSAGES_TO_KEEP`); a no-op trim (already at the
            // keep-recent floor) leaves the transcript untouched. If Phase
            // 2 full compaction also recorded a summary here (rare:
            // compaction succeeded but didn't free enough budget), both
            // signals fire — the host does merge THEN cleanup (the
            // production `partial→both` analog).
            if trimmed {
                // Oldest messages dropped — the anchored level no longer
                // matches the transcript prefix it was measured against
                // (P2-5).
                self.invalidate_usage_anchor();
                self.signal_post_compact_cleanup();
            }
        }

        let after_tokens = estimate_input_tokens_conservative(&history.messages(), system);
        let after_count = history.len();
        let recovered = after_tokens <= target_budget
            && (after_tokens < before_tokens || after_count < before_count);

        if recovered {
            // Anchor the rapid-refill window (P2-5): emergency recovery ran
            // a completed compaction, so a refill loop routed through this
            // path — the most futile-prone one, repeatedly at the hard
            // ceiling — still trips the detector instead of resetting the
            // streak against a stale anchor.
            self.refill
                .lock()
                .expect("poisoned")
                .record_compaction(step);
            let removed = before_count.saturating_sub(after_count);
            self.emit_status(format!(
                "Emergency compaction complete: {before_count} → {after_count} messages \
                 ({removed} removed), ~{before_tokens} → ~{after_tokens} tokens"
            ))
            .await;
        } else {
            self.emit_status(format!(
                "Emergency context compaction failed to reduce request below model limit \
                 (estimate ~{after_tokens} tokens, budget ~{target_budget})."
            ))
            .await;
        }
        recovered
    }
}

// === rhai-loop accessors ===================================================
//
// The minimal per-turn surface the script-driven loop's serve side
// (`engine::rhai_executor`) needs from the executor it wraps. pub(crate)
// methods here because the fields are module-private; the scripted loop
// reads state through these instead of reaching into the struct.
impl HostAgentExecutor {
    pub(crate) fn extension_runner(&self) -> Option<Arc<codesmith_extensions::ExtensionRunner>> {
        self.extension.clone()
    }

    pub(crate) fn dispatch_scope(&self) -> &codesmith_agent::extension::Scope {
        &self.dispatch_scope
    }

    pub(crate) fn base_system_prompt(&self) -> Option<codesmith_agent::models::SystemPrompt> {
        self.config.system.clone()
    }

    pub(crate) fn client_handle(&self) -> codesmith_agent::llm_client::LlmClientHandle {
        self.client.clone()
    }

    pub(crate) fn tool_set(&self) -> Arc<codesmith_agent::tools::ToolSet> {
        self.tools.clone()
    }

    pub(crate) fn callback_handle(&self) -> Arc<dyn codesmith_agent::callback::Callback> {
        self.callback.clone()
    }

    pub(crate) fn request_model_name(&self) -> String {
        self.request_model
            .clone()
            .unwrap_or_else(|| self.client.model().to_string())
    }

    pub(crate) fn refresh_system_prompt_for(
        &self,
        base: &Option<codesmith_agent::models::SystemPrompt>,
    ) -> Option<codesmith_agent::models::SystemPrompt> {
        self.refresh_system_prompt_snapshot(base.as_ref())
    }

    pub(crate) fn api_tools_for(
        &self,
        history: &mut dyn codesmith_agent::memory::ChatHistory,
    ) -> Vec<codesmith_agent::models::Tool> {
        match &self.request_catalog {
            Some(catalog) => {
                let mut catalog = catalog.as_ref().clone();
                if self.progressive_disclosure {
                    let mut active = crate::engine::initial_active_tools(&catalog);
                    active.extend(crate::engine::activated_by_transcript(&history.messages()));
                    catalog = crate::engine::active_tool_list_from_catalog(&catalog, &active);
                }
                for tool in &mut catalog {
                    tool.defer_loading = None;
                }
                catalog
            }
            None => self.tools.to_api_tools(),
        }
    }

    pub(crate) fn max_tokens(&self) -> u32 {
        self.config.max_tokens
    }

    pub(crate) fn reasoning_effort(&self) -> Option<String> {
        self.request_reasoning_effort.clone()
    }

    pub(crate) fn temperature(&self) -> Option<f32> {
        self.config.temperature
    }

    pub(crate) fn host_cancel_token(&self) -> Option<tokio_util::sync::CancellationToken> {
        self.cancel_token.clone()
    }

    pub(crate) fn accumulate_usage_external(&self, usage: &codesmith_agent::models::Usage) {
        self.accumulate_usage(usage);
    }

    pub(crate) fn set_interrupted_text(&self, shown: String) {
        *self
            .pending_interrupted_text
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(shown);
    }
}

impl AgentExecutor for HostAgentExecutor {
    fn run<'a>(
        &'a self,
        history: &'a mut dyn ChatHistory,
        user_text: String,
    ) -> Pin<Box<dyn Future<Output = Result<StopReason>> + Send + 'a>> {
        Box::pin(self.run_inner(history, user_text))
    }
}

impl HostAgentExecutor {
    /// The bare LLM↔tool loop. Mirrors `DefaultAgentExecutor::run_inner`; will
    /// grow guardrail seams at the four points noted in the module docs.
    async fn run_inner<'a>(
        &'a self,
        history: &'a mut dyn ChatHistory,
        user_text: String,
    ) -> Result<StopReason> {
        // Cheap Arc clones so the loop body borrows locals, not `&self` fields.
        let client = self.client.clone();
        let tools = self.tools.clone();
        let callback = self.callback.clone();
        let max_steps = self.config.max_steps;
        let max_tokens = self.config.max_tokens;
        // Stable base for the turn (the host re-assembles it once per turn
        // pre-`run` at `mod.rs:1127`; config/memory/skills don't change
        // mid-turn). The per-step `system` — which folds in any compaction
        // summary produced so far this turn — is recomputed at the top of the
        // loop via `refresh_system_prompt_snapshot` (slice 38 §E).
        let mut base = self.config.system.clone();
        let temperature = self.config.temperature;
        // §F1 — extension runtime probe + per-turn id. `extension` is `None`
        // unless `with_extension_runner` bound it; the seam emits below are
        // no-ops then. `turn_id` is shared by the TurnStart + TurnEnd emits.
        let extension = self.extension.clone();
        let turn_id = uuid::Uuid::new_v4().to_string();
        // The model every request of this turn names: a sub-agent's routed
        // model when the host set one, else the client's own.
        let request_model = self
            .request_model
            .clone()
            .unwrap_or_else(|| client.model().to_string());

        // Route B (systemPrompt sections) — append registered mod sections
        // to the base prompt BEFORE the BeforeAgentStart seam: sections are
        // the composition form, an explicit whole-prompt replacement by a
        // handler still wins. Sections register at mod load, so within a
        // session the prefix stays stable (mid-session activation shifts
        // it once — the same cost class as a whole-prompt replacement).
        if let Some(runner) = &extension
            && let Some(base_prompt) = &base
            && let Some(with_sections) = runner.append_prompt_sections(base_prompt.clone())
        {
            base = Some(with_sections);
        }
        // §F2b T2 — BeforeAgentStart (transform-capable): a handler may inject
        // a user message (pushed before the user turn) and/or override the
        // system prompt. AgentStart (observe) fires right after.
        if let Some(runner) = &extension {
            let out = runner
                .emit_scoped(
                    self.dispatch_scope.clone(),
                    codesmith_agent::extension::ExtensionEvent::BeforeAgentStart(
                        codesmith_agent::extension::AgentStartEvent {
                            system_prompt: None,
                            inject_message: None,
                        },
                    ),
                )
                .await;
            if let codesmith_agent::extension::ExtensionEvent::BeforeAgentStart(e) = out.event {
                if let Some(msg) = e.inject_message {
                    history.push(Message {
                        role: "user".to_string(),
                        content: vec![ContentBlock::Text {
                            text: msg,
                            cache_control: None,
                        }],
                    });
                }
                if let Some(sp) = e.system_prompt {
                    base = Some(SystemPrompt::Text(sp));
                }
            }
            let _ = runner
                .emit_scoped(
                    self.dispatch_scope.clone(),
                    codesmith_agent::extension::ExtensionEvent::AgentStart,
                )
                .await;
        }

        // §F2b T6 — `Input` (transform-capable): when the executor seeds the
        // transcript itself (embeds), a handler may rewrite the seed before
        // it reaches the provider. The engine runs with an empty seed and
        // applies the seam to the submitted text at turn assembly instead
        // (`Engine::handle_send_message`), so an empty seed emits nothing.
        let user_text = if user_text.is_empty() {
            user_text
        } else {
            crate::engine::input_through_extensions(
                extension.as_ref(),
                self.dispatch_scope.clone(),
                user_text,
            )
            .await
        };

        // Seed the transcript with the user turn. Empty `user_text` means
        // the host already pushed its own enriched user message (the engine
        // pre-pushes turn_meta + working-set context before invoking the
        // executor) — seeding here too would append an empty-text user
        // message to the transcript, the session file, and the next model
        // request.
        if !user_text.is_empty() {
            history.push(Message {
                role: "user".to_string(),
                content: vec![ContentBlock::Text {
                    text: user_text,
                    cache_control: None,
                }],
            });
        }
        if let Some(runner) = &extension {
            let _ = runner
                .emit_scoped(
                    self.dispatch_scope.clone(),
                    codesmith_agent::extension::ExtensionEvent::TurnStart {
                        turn_id: turn_id.clone(),
                    },
                )
                .await;
        }

        // Loop-guard state persists across steps within this run (one
        // `LoopGuard` per turn, matching the retired turn handler).
        let mut loop_guard = LoopGuard::default();
        // The coordinator's ticket-board digest is one shot per run: step 0
        // runs again after a reactive context recovery (`continue` without
        // `step += 1`), and a second digest landed right behind the first.
        let mut ticket_board_pushed = false;
        let mut step: u32 = 0;
        // Accumulate tool-call IDs issued this run (slice 33 §E) — feeds the
        // `CapacityGateProbe`'s `recent_tool_call_ids` observation input at
        // seam 1 (pre-request) and seam 4 (post-tool). Mirrors the Engine's
        // `TurnContext.tool_calls` (only `.id` is used by the observation).
        let mut tool_call_ids_this_run: Vec<String> = Vec::new();
        // Transparent stream-retry counter: re-issue the request when the
        // stream dies mid-flight before any content commits (mirrors
        // the retired turn handler). Persists across steps within one run;
        // resets to 0 on a healthy round.
        let mut stream_retry_attempts: u32 = 0;
        // Capacity recovery counter: per-turn, bounded by
        // `MAX_CONTEXT_RECOVERY_ATTEMPTS` (2). Increments on each successful
        // emergency compaction; resets to 0 on a healthy stream round
        // (mirrors the retired turn handler).
        let mut context_recovery_attempts: u8 = 0;
        // Error-escalation tracking (slice 34 §E): consecutive error steps
        // within one run (mirrors the retired turn handler). Persists across steps
        // within the turn; updated post-tool-loop (production `:2642-2645`).
        // `step_error_count` / `step_error_categories` are per-step (reset each
        // step) and declared inside the loop.
        let mut consecutive_tool_error_steps: u32 = 0;
        // NOTE: the steer stale-drain (`drain_stale_steers`) is a host-side
        // concern — production runs it in `handle_send_message` BEFORE
        // the retired turn handler. Calling it inside `run_inner` would discard
        // steers the host queued for THIS turn before calling `run`. It is a
        // `pub` method the host calls before `run` at the wire-in step.
        //
        // `'step` — labeled so the sub-agent hold's steer arm can `continue`
        // this loop from inside its own inner re-check loop.
        'step: loop {
            // Checkpoint A — loop-top cancel gate (mirrors
            // the retired turn handler). First thing every iteration: if the
            // turn was cancelled, surface `Interrupted` and bail. This also
            // bounds all `continue` loops (capacity `RetryStep`, reactive
            // `RecoveredContextOverflow`, subagent resume) — a cancel that
            // landed during recovery is caught here before the next step.
            if self.is_cancelled() {
                self.emit_status("Request cancelled".to_string()).await;
                callback.on_complete(&StopReason::Interrupted).await;
                if let Some(runner) = &extension {
                    // Bind before the emit so the usage mutex guard drops at
                    // the `;` — the guard is not `Send` across the await.
                    let usage = self.usage.lock().expect("usage mutex poisoned").clone();
                    let _ = runner
                        .emit_scoped(
                            self.dispatch_scope.clone(),
                            codesmith_agent::extension::ExtensionEvent::TurnEnd {
                                turn_id: turn_id.clone(),
                                reason: codesmith_agent::extension::TurnEndReason::Interrupted,
                                steps: step,
                                tool_calls: tool_call_ids_this_run.len() as u32,
                                usage,
                            },
                        )
                        .await;
                    // §F2b T2 — AgentEnd (observe) brackets the turn.
                    let _ = runner
                        .emit_scoped(
                            self.dispatch_scope.clone(),
                            codesmith_agent::extension::ExtensionEvent::AgentEnd,
                        )
                        .await;
                }
                return Ok(StopReason::Interrupted);
            }
            // (1) per-step pre-request seam — ✅ steer drain (queued user
            // inputs injected before the request snapshot); ✅ compaction
            // (micro-compact + LLM-summary auto-compact, runs after steer and
            // before the LSP flush so a fresh diagnostic message survives
            // compaction); ✅ capacity preflight (hard token-budget gate +
            // emergency recovery, runs after compaction and before the LSP
            // flush so the estimate reflects the just-compacted transcript);
            // ✅ LSP flush (drain pending diagnostics into a synthetic user
            // message); cycle (checkpoint-restart) is a post-turn Session-level
            // concern (lives in `handle_send_message` after the turn returns), so
            // it lands at the wire-in step, not in this in-loop seam.
            if step >= max_steps {
                callback.on_complete(&StopReason::MaxSteps).await;
                if let Some(runner) = &extension {
                    let _ = runner
                        .emit_scoped(
                            self.dispatch_scope.clone(),
                            codesmith_agent::extension::ExtensionEvent::AgentEnd,
                        )
                        .await;
                }
                return Ok(StopReason::MaxSteps);
            }
            // Steer drain sits at the very top of the loop (mirrors
            // the retired turn handler) — before compaction, the LSP flush, and the
            // request snapshot, so steered text reaches the model on this
            // step's request. Drains only what's already queued (`try_recv` is
            // non-blocking); never waits for input.
            self.drain_steers(history).await;
            // ✅ system-prompt refresh (slice 38 §E) — fold the accumulated
            // compaction summary into the per-step snapshot so the model sees a
            // just-produced compaction summary on THIS step's request (mirrors
            // production's per-step `Engine::refresh_system_prompt` at retired
            // the retired turn handler, "Ensure system prompt is up to date with
            // latest session states", which folds
            // `session.compaction_summary_prompt`). Sits after the steer drain
            // and before `run_compaction` — matching production's
            // steer → refresh → compaction order — so step N's request uses
            // the summary from step N-1's compaction (refresh-before-compaction:
            // the model sees a summary the step after it is produced, not the
            // same step). `base` is the stable per-turn snapshot; the fold is
            // non-draining (`peek`), so the post-`run` host fold still drains
            // the slot.
            let system = self.refresh_system_prompt_snapshot(base.as_ref());
            // Auto-compaction mirrors the retired turn handler (steer →
            // compaction → … → LSP flush → request). Runs before the LSP
            // flush so a freshly-collected diagnostic message (pushed by the
            // flush below) is not summarized away.
            self.run_compaction(&client, history, step).await;
            // Capacity preflight (Gate B — always-on hard token-budget check).
            // Mirrors the retired turn handler. Runs after compaction so the
            // estimate reflects the just-compacted transcript; before the LSP
            // flush (matching production order: compaction → capacity → LSP
            // flush → request). If recovery succeeds, `continue` restarts the
            // step so the request snapshot picks up the compacted transcript.
            // If the budget is exhausted, hard-fail the turn.
            match self
                .run_capacity_preflight(
                    &client,
                    history,
                    system.as_ref(),
                    &mut context_recovery_attempts,
                    step,
                )
                .await
            {
                CapacityPreflight::Proceed => {}
                CapacityPreflight::RetryStep => continue,
                CapacityPreflight::Fail(msg) => {
                    callback.on_complete(&StopReason::Error(msg.clone())).await;
                    if let Some(runner) = &extension {
                        let _ = runner
                            .emit_scoped(
                                self.dispatch_scope.clone(),
                                codesmith_agent::extension::ExtensionEvent::AgentEnd,
                            )
                            .await;
                    }
                    return Ok(StopReason::Error(msg));
                }
            }

            // Opt-in CapacityController (Gate A) — seam 1 pre-request checkpoint
            // (slice 33 §E). Observe + decide + signal; the host applies the
            // intervention cascade post-`run` via `take_pending_capacity_decision`.
            // `mark_intervention_applied` prevents double-intervention — seam 4's
            // `decide` will see the cooldown and return `NoIntervention`.
            //
            // `TargetedContextRefresh` additionally runs its transcript portion
            // mid-loop (slice 3c §E): `refresh_targeted_context_mid_loop`
            // compacts + reinjects (+ local-trim fallback) via `ChatHistory` so
            // the model sees the compacted transcript in THIS step's request
            // (mirroring the retired `run_capacity_pre_request_checkpoint`, which
            // applied it pre-request). The `TargetedRefreshOutcome` is stored for
            // the host's post-`run` state work (canonical persist, system-prompt
            // fold, emit, mark) which runs with `skip_transcript = true`. The
            // other actions (`VerifyAndReplan` / `VerifyWithToolReplay`) are
            // post-tool (seam 4) actions and don't fire here.
            if let Some(gate) = &self.capacity_gate
                && let Some(snapshot) = gate.observe_pre_turn(
                    &history.messages(),
                    step,
                    &tool_call_ids_this_run,
                    system.as_ref(),
                )
            {
                let decision = gate.decide(Some(&snapshot));
                if decision.action != GuardrailAction::NoIntervention {
                    gate.mark_intervention_applied(decision.action);
                    *self
                        .pending_capacity_decision
                        .lock()
                        .expect("pending_capacity_decision mutex poisoned") =
                        Some(decision.clone());
                    self.emit_status(format!(
                        "Capacity: {} — {}",
                        decision.action.as_str(),
                        decision.reason
                    ))
                    .await;
                    // §E slice 3c: mid-loop transcript refresh for
                    // `TargetedContextRefresh` — the transcript portion (LLM
                    // compaction + reinject + local-trim fallback) runs here
                    // via `ChatHistory` so the model sees the compacted
                    // transcript in THIS step's request (the retired
                    // `run_capacity_pre_request_checkpoint` applied it
                    // pre-request). The `TargetedRefreshOutcome` is stored
                    // for the host's post-`run` state work (canonical persist,
                    // system-prompt fold, emit, mark) with
                    // `skip_transcript = true`. NO `step += 1; continue;` —
                    // production's pre-request checkpoint fell through to the
                    // request (the model sees the compacted transcript in the
                    // same step), and the cooldown set above blocks seam 4.
                    if decision.action == GuardrailAction::TargetedContextRefresh {
                        let outcome = self
                            .refresh_targeted_context_mid_loop(
                                &client,
                                history,
                                system.as_ref(),
                                step,
                            )
                            .await;
                        *self
                            .pending_targeted_refresh_outcome
                            .lock()
                            .expect("pending_targeted_refresh_outcome mutex poisoned") = outcome;
                    }
                }
            }

            // LSP flush sits after the max_steps bail so a turn-ending step
            // (e.g. MaxSteps right after an edit) leaves pending diagnostics
            // on the executor for the next turn's first flush — matching the
            // production `Engine.pending_lsp_blocks` field semantics.
            if let Some(message) = self.take_pending_lsp_message().await {
                history.push(message);
            }
            // P3-8 result claim verifier: verdicts from a previous turn's
            // post-run background check flush at the same pre-request seam —
            // appended before the request snapshot so the model reconciles
            // its earlier claim with the re-run's exit code.
            self.flush_pending_result_verifications(history);
            // Sub-agent completions that landed since the last request —
            // between steps while a tool batch ran, or between turns after a
            // cancelled / step-capped turn left children running — ride THIS
            // request, so the model reads a settled child alongside the tool
            // results instead of after its next reply. Non-blocking; the
            // post-stream arm keeps completions that land during inference
            // and the blocking hold for children still running.
            self.drain_subagent_completions(history).await;
            // W2 P1-1: deliverables watchdog — cadence-gated disk check of
            // the output paths named in the task instruction; a gap is
            // pushed as a runtime note so the agent closes it before the
            // run ends.
            if let Some(probe) = &self.deliverables {
                probe.check_and_note(history, step).await;
            }
            // Plan-mode contract restatement: the mode prompt is pinned far
            // back in the prefix, so its binding rules (read-only, the
            // fan-out rule, turn discipline) ride a runtime note at this
            // same pre-request seam. Stateless — the transcript is the
            // schedule (see `plan_reminder`'s module doc).
            let plan_active = match &self.plan_mode_state {
                Some(state) => state.lock().await.active,
                None => false,
            };
            // The fan-out mandate needs the tool, not just the setting: a tier
            // without sub-agents, or an allowlist that removed `agent_open`,
            // leaves the model unable to comply — so the cap reaches the note
            // only when the request surface actually carries the tool.
            let plan_subagent_cap = self.subagent_cap.filter(|_| {
                self.request_catalog.as_ref().is_some_and(|catalog| {
                    catalog
                        .iter()
                        .any(|tool| tool.name == crate::engine::plan_reminder::AGENT_OPEN_TOOL_NAME)
                })
            });
            crate::engine::plan_reminder::note_plan_reminder(
                history,
                self.turn_mode,
                plan_active,
                plan_subagent_cap,
            );
            // Coordinator mode's Router board (open-ticket digest): one shot
            // at the turn's first request, so a follow-up about an open
            // ticket routes to its worker instead of a duplicate spawn.
            // Pushed as a runtime event on the append-only transcript —
            // never the frozen prefix — so the session journal records what
            // the model saw ("model-visible means logged").
            if step == 0
                && !ticket_board_pushed
                && self.turn_mode == AppMode::Coordinator
                && let Some(note) = &self.open_tickets_note
                && let Some(digest) = note.open_tickets_digest().await
            {
                history.push(Message {
                    role: "user".to_string(),
                    content: vec![ContentBlock::Text {
                        text: runtime_event_frame(
                            RuntimeEventKind::TicketBoard,
                            &format!(
                                " Open coordinator tickets (ticket_list for detail; route \
                                 follow-ups for an open ticket to its worker via agent_eval's \
                                 message parameter):\n\n{digest}"
                            ),
                        ),
                        cache_control: None,
                    }],
                });
                ticket_board_pushed = true;
            }

            // The host's catalog is the request's tool surface when it wired one
            // in (user/preset selection already applied); the dispatch
            // ToolSet's own definitions are the embed/test fallback. The
            // catalog also carries name-sorted order (MCP after built-ins),
            // replacing the ToolSet's HashMap-order output — the same tool
            // array across process launches, which is what the prefix cache
            // needs.
            let api_tools = match &self.request_catalog {
                Some(catalog) => {
                    let mut catalog = catalog.as_ref().clone();
                    if self.progressive_disclosure {
                        // Resident ∪ loaded-from-the-transcript: what the model
                        // may call right now.
                        let mut active = crate::engine::initial_active_tools(&catalog);
                        active.extend(crate::engine::activated_by_transcript(&history.messages()));
                        catalog = crate::engine::active_tool_list_from_catalog(&catalog, &active);
                    }
                    // The mark is the host's bookkeeping, never the provider's
                    // business: an unknown field on the wire is a risk for no
                    // gain.
                    for tool in &mut catalog {
                        tool.defer_loading = None;
                    }
                    catalog
                }
                None => tools.to_api_tools(),
            };
            // Three-zone assembly (#2264 Phase 2): freeze the step's prefix
            // identity once — the same frozen prefix feeds the stability
            // observer below AND the request, so what `/cache zones`
            // reports is exactly what the request path carries.
            let frozen_prefix =
                codesmith_session::zones::PinnedPrefix::new(system.as_ref(), api_tools.clone())
                    .freeze();
            // Shadow-mode prefix-cache stability check (P0-3): fingerprint
            // this step's system prompt + tool set against the session-pinned
            // fingerprint. Sits after the system-prompt refresh /
            // compaction seam so a mid-turn summary fold is observed on the
            // step that first carries it. Emits `Event::PrefixCacheChange`
            // on drift; no-op unless the production wire-in bound the probe.
            self.observe_prefix_stability(&frozen_prefix).await;
            // §F2b T2 — BeforeProviderHeaders (Emit-only) fires before the
            // request is assembled. The payload is the provider client's
            // extra HTTP headers with credential-bearing values masked
            // (the transport's auth headers never leave the client).
            if let Some(runner) = &extension {
                let headers: serde_json::Map<String, serde_json::Value> = client
                    .request_headers()
                    .into_iter()
                    .map(|(name, value)| {
                        let masked =
                            codesmith_agent::extension::mask_sensitive_header(&name, &value);
                        (name, serde_json::Value::String(masked))
                    })
                    .collect();
                let _ = runner
                    .emit_scoped(
                        self.dispatch_scope.clone(),
                        codesmith_agent::extension::ExtensionEvent::BeforeProviderHeaders(
                            codesmith_agent::extension::BeforeProviderHeadersEvent {
                                headers: serde_json::Value::Object(headers),
                            },
                        ),
                    )
                    .await;
            }
            // The per-step `MessageRequest` is assembled through the
            // three-zone contract: `messages` can only be the append-log
            // slice plus the scratch tail (`TurnScratch` is empty in
            // production — the current user message is committed to the log
            // before the run loop starts). Byte-identical to the legacy
            // direct `MessageRequest` construction; the zone types govern
            // how the request is *expressible*, not what it contains.
            let mut request = codesmith_session::zones::ThreeZoneRequest {
                prefix: &frozen_prefix,
                log: &history.messages(),
                scratch: codesmith_session::zones::TurnScratch::new(),
                model: request_model.clone(),
                max_tokens,
                system: system.clone(),
                tools: if api_tools.is_empty() {
                    None
                } else {
                    Some(api_tools)
                },
                tool_choice: None,
                metadata: None,
                thinking: None,
                reasoning_effort: self.request_reasoning_effort.clone(),
                stream: Some(true),
                temperature,
                top_p: None,
            }
            .into_message_request();
            // §F2b T2 — BeforeProviderRequest (transform): a handler may
            // rewrite `request.messages` before the stream call. The host
            // passes the current messages as JSON; a Transform returns the
            // rewritten messages, which replace `request.messages`.
            // A rewrite invalidates the messages↔history correspondence
            // the P2-5 usage anchor depends on — flagged so the anchor
            // update below keeps the previous anchor instead of pinning a
            // reading that indexes a different transcript.
            let mut request_messages_rewritten = false;
            if let Some(runner) = &extension {
                let out = runner
                    .emit_scoped(
                        self.dispatch_scope.clone(),
                        codesmith_agent::extension::ExtensionEvent::BeforeProviderRequest(
                            codesmith_agent::extension::BeforeProviderRequestEvent {
                                messages: serde_json::to_value(&request.messages)
                                    .unwrap_or(serde_json::Value::Null),
                            },
                        ),
                    )
                    .await;
                if let codesmith_agent::extension::ExtensionEvent::BeforeProviderRequest(e) =
                    out.event
                    && let Ok(rewritten) = serde_json::from_value::<Vec<Message>>(e.messages)
                {
                    request.messages = rewritten;
                    request_messages_rewritten = true;
                }
            }

            // Model-visible means logged (round-9 TODO-59): the request goes
            // on record, in order with the transcript, before it is sent.
            history.record_request(&request);
            callback.on_llm_start(&request).await;
            // (2) per-step post-stream seam — ✅ transparent-retry (re-issue
            // when the stream dies mid-flight before any content commits);
            // ✅ reactive capacity recovery (a pre-stream context-length
            // rejection triggers emergency compaction and restarts the step).
            // ✅ mid-stream steer buffer (`reduce_stream` `try_recv`s into
            // `pending_steers` during streaming; flushed post-stream / post-tool
            // below). `on_llm_start` fires once per step; retries and recovery
            // are transparent to the Callback. Subagent handoff / thinking-only
            // handling land here later.
            //
            // `early_tasks` is per-step: the inline reducer populates it during
            // streaming (spawning read-only tools at `ContentBlockStop`), and
            // the tool loop below consumes it (reusing / aborting the speculatively-
            // started tasks). On a `continue` (capacity `RetryStep` / reactive
            // `RecoveredContextOverflow`) the stream either never opened or died
            // before any content ⇒ no `ContentBlockStop` ⇒ the map is empty, so
            // dropping it leaks nothing.
            let mut early_tasks: HashMap<String, EarlyToolTask> = HashMap::new();
            // `pending_steers` is per-step: the inline reducer buffers steers
            // that arrive during streaming (mirrors the retired turn handler declaring
            // `pending_steers` before the stream loop). Flushed post-stream /
            // post-tool below. On a `continue` (capacity `RetryStep` / reactive
            // `RecoveredContextOverflow`) the stream either never opened or died
            // before any content ⇒ no `try_recv` ran in `reduce_stream` ⇒ the
            // vec is empty, so dropping it leaks nothing.
            let mut pending_steers: Vec<SteerInput> = Vec::new();
            // Error-escalation tracking (slice 34 §E): per-step tool-error
            // count + categories (mirrors the retired turn handler). Categorized
            // from `ToolError` via `ErrorEnvelope::from`.
            // Only `Err(ToolError)` counts — `Ok(ToolResult { success: false })`
            // is a failed result, not a dispatch error (faithful to production).
            let mut step_error_count: usize = 0;
            let mut step_error_envelopes: Vec<ErrorEnvelope> = Vec::new();
            // `usage` rides along (P2-5 anchor) — only the Content arm has
            // a real reading; every other arm carries a default.
            // `stop_reason` feeds the P0-2 truncation gate below (an
            // output-limit stop reason turns unparseable tool-call args
            // into a refused + re-send-feedback call).
            let (content, stop_reason, usage) = match self
                .stream_with_transparent_retry(
                    &client,
                    request,
                    &mut stream_retry_attempts,
                    &mut context_recovery_attempts,
                    history,
                    system.as_ref(),
                    &mut early_tasks,
                    &mut pending_steers,
                    step,
                )
                .await
            {
                Ok(StreamRoundOutcome::Content {
                    content,
                    stop_reason,
                    usage,
                }) => {
                    // Add this stream's usage to the per-turn total — the
                    // end-of-stream handoff the retired the retired turn handler
                    // (`turn.add_usage(&usage)`) used to do inline; the host
                    // now reads it back via `take_usage` after `run` returns.
                    self.accumulate_usage(&usage);
                    // §F2b T2 — AfterProviderResponse (Emit-only). The
                    // payload is the assembled `MessageResponse`. Known
                    // limitation: the streaming path has no wire response
                    // object, so `id` is empty and the fields come from the
                    // stream reduction (content / stop_reason / usage).
                    if let Some(runner) = &extension {
                        let response = codesmith_agent::models::MessageResponse {
                            id: String::new(),
                            r#type: "message".to_string(),
                            role: "assistant".to_string(),
                            content: content.clone(),
                            model: request_model.clone(),
                            stop_reason: stop_reason.clone(),
                            stop_sequence: None,
                            container: None,
                            usage: usage.clone(),
                        };
                        let _ = runner
                            .emit_scoped(
                                self.dispatch_scope.clone(),
                                codesmith_agent::extension::ExtensionEvent::AfterProviderResponse(
                                    codesmith_agent::extension::AfterProviderResponseEvent {
                                        response: serde_json::to_value(&response)
                                            .unwrap_or(serde_json::Value::Null),
                                    },
                                ),
                            )
                            .await;
                    }
                    // The reactive recovery budget is reset on a successful
                    // stream open inside `stream_with_transparent_retry`
                    // (mirrors the retired turn handler).
                    (content, stop_reason, usage)
                }
                Ok(StreamRoundOutcome::RecoveredContextOverflow) => {
                    // Emergency compaction succeeded on a context-length
                    // rejection — restart the step so the request snapshot
                    // picks up the compacted transcript (mirrors
                    // the retired turn handler).
                    continue;
                }
                Ok(StreamRoundOutcome::Interrupted { partial, usage }) => {
                    // The turn was cancelled during the stream phase
                    // (Checkpoint B/C/D or the mid-stream race inside
                    // `stream_with_transparent_retry`). The provider billed
                    // whatever streamed, so its usage counts; the text the
                    // user saw is handed to the host to commit. Surface
                    // `Interrupted` — mirrors production's
                    // `TurnOutcomeStatus::Interrupted`.
                    self.accumulate_usage(&usage);
                    let shown: String = partial
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text { text, .. } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect();
                    if !shown.trim().is_empty() {
                        *self
                            .pending_interrupted_text
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(shown);
                    }
                    self.emit_status("Request cancelled".to_string()).await;
                    callback.on_complete(&StopReason::Interrupted).await;
                    return Ok(StopReason::Interrupted);
                }
                Err(e) => return Err(e),
            };
            callback.on_llm_end(&content).await;

            // Issue #1727: did this turn produce ONLY a reasoning/thinking
            // block — empty sendable content, no tool calls (e.g. gpt-oss via
            // ollama's harmony→OpenAI shim mapping to `reasoning_content`)? We
            // capture the fact here (at the persist site) but defer the
            // status decision to the `tool_uses.is_empty()` tail below —
            // after the steer flush / sub-agent drain resume branches — so a
            // resume never shows a spurious "turn ended" notice (mirrors the
            // retired the retired turn handler deferred-decide). Keep thinking
            // for the UI stream events (already emitted during the stream),
            // but persist only sendable assistant turns — DeepSeek chat API
            // rejects assistant messages that contain only a thinking block
            // (the retired turn handler). slice 39 §E.
            let has_sendable_assistant_content = content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::Text { .. } | ContentBlock::ToolUse { .. }
                )
            });
            let thinking_only = !has_sendable_assistant_content;

            // Persist the assistant turn (only when sendable — see above).
            if has_sendable_assistant_content {
                // P2-5 usage anchor: pin the token level to what the
                // provider actually counted for THIS request — the message
                // snapshot cloned at `MessageRequest` assembly, i.e.
                // exactly `history.len()` BEFORE the push below. Capturing
                // the length pre-push keeps the just-committed assistant
                // message inside the incremental term of
                // `estimate_input_tokens_anchored`: assistant turns carry
                // tool-call payloads that can reach tens of thousands of
                // tokens, and they must not fall out of the estimate
                // (strictly more conservative for the budget gate). A
                // `BeforeProviderRequest` rewrite broke the
                // reading↔history correspondence, so that step keeps the
                // previous anchor and the pure estimate stands in.
                let anchored_len = history.len();
                history.push(Message {
                    role: "assistant".to_string(),
                    content: content.clone(),
                });
                if usage.input_tokens > 0 && !request_messages_rewritten {
                    *self.usage_anchor.lock().expect("poisoned") =
                        Some(crate::compaction::TokenUsageAnchor {
                            messages_len: anchored_len,
                            input_tokens: u64::from(usage.input_tokens),
                            boundary_digest: crate::compaction::TokenUsageAnchor::digest_boundary(
                                &history.messages()[..anchored_len],
                            ),
                        });
                }
            }

            // The model's preceding text this step — the "intent summary" the
            // approval view shows for write tools (extracted before `content`
            // is moved into `tool_uses`).
            let intent_summary = approval_intent_summary(&content);

            // Collect tool calls (preserve order).
            let tool_uses: Vec<(String, String, serde_json::Value)> = content
                .into_iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolUse {
                        id, name, input, ..
                    } => Some((id, name, input)),
                    _ => None,
                })
                .collect();

            // Track tool-call IDs for the capacity-gate probe (slice 33 §E).
            tool_call_ids_this_run.extend(tool_uses.iter().map(|(id, _, _)| id.clone()));

            if tool_uses.is_empty() {
                // Mid-stream steer flush (mirrors the retired turn handler):
                // if steers arrived during streaming, flush them and resume the
                // turn on a fresh step BEFORE checking for sub-agent
                // completions — production checks `pending_steers` first.
                let flushed = self
                    .flush_pending_steers(&mut pending_steers, history)
                    .await;
                if flushed > 0 {
                    step += 1;
                    continue;
                }
                // Sub-agent completion handoff (seam 2 post-stream resume).
                // Mirrors the retired turn handler's non-blocking completion drain
                // (main + late drain sites):
                // when the model finishes a step with no tool calls, surface any
                // child completions that arrived during inference (those parked
                // between steps or between turns were already delivered by the
                // step-top `drain_subagent_completions`) as `<codesmith:runtime_event
                // kind="subagent_completion">` user messages and resume the turn
                // instead of ending it — fulfilling the sentinel contract the
                // model was promised in `prompts/base.md`. The executor has no
                // goal-continuation / REPL resume branches (thinking-only is now
                // handled as a terminal status — slice 39 §E — not a resume), so
                // this single drain covers both production drain sites. The **blocking hold**
                // for still-running children (`should_hold_turn_for_subagents` +
                // a `biased select!` over cancel / completion `recv().await` /
                // steer `recv().await`) is absorbed ✅ — it fires when the
                // non-blocking drain found nothing but children are still
                // running (needs `subagent_api::running_count` + the
                // `subagent` receiver; absent either, the hold is skipped and
                // the turn ends on `NoToolCalls`).
                if let Some(probe) = &self.subagent {
                    let mut completions: Vec<SubAgentCompletion> = Vec::new();
                    // Non-blocking drain (`try_recv`). `tokio::sync::Mutex` —
                    // the lock is held only for the synchronous `try_recv`,
                    // never across the `history.push` `await` below (matches
                    // the steer drain pattern).
                    {
                        let mut rx = probe.lock().await;
                        while let Ok(c) = rx.try_recv() {
                            completions.push(c);
                        }
                    }
                    // Blocking hold (mirrors the retired turn handler): when
                    // the non-blocking drain found nothing but children are
                    // still running, block on a `biased select!` over cancel
                    // / completion `recv().await` / steer `recv().await` until
                    // a child completes, the turn is cancelled, or the user
                    // steers. Needs `subagent_api` (for `running_count`) and
                    // the subagent receiver; absent `subagent_api`, skip the
                    // hold and fall through to `NoToolCalls`.
                    if completions.is_empty()
                        && let Some(api) = &self.subagent_api
                    {
                        let running = api.running_count().await;
                        if should_hold_turn_for_subagents(0, running) {
                            // Re-check loop (P1 review fix): a child that
                            // panicked or was aborted never emits its
                            // completion sentinel, and `running_count()` can
                            // drop to 0 after this check — without the
                            // timeout arm the turn would park in
                            // `recv().await` forever ("Waiting on N
                            // sub-agent(s)" with nothing left to wait for).
                            // Clone the Arc so the lock guard borrows a
                            // local, leaving `self.steer` freely accessible
                            // in the steer arm (mirrors the approval race).
                            // The lock is uncontended (single consumer) and
                            // held across `recv().await` only inside the
                            // `select!` below.
                            let mut running_now = running;
                            loop {
                                self.emit_status(format!(
                                    "Waiting on {running_now} sub-agent(s) to complete..."
                                ))
                                .await;
                                let sub_arc = Arc::clone(probe);
                                let mut sub_guard = sub_arc.lock().await;
                                let cancel_token = self.cancel_token.clone();
                                // Checkpoint E — sub-agent blocking-hold cancel
                                // race (mirrors the retired turn handler).
                                // `biased` so cancel wins if both are ready. The
                                // cancel arm `return`s, the steer arm
                                // `continue 'step`s, the re-check arm
                                // `continue`s the inner loop — only the
                                // completion arm falls through to the
                                // `try_recv` drain below.
                                tokio::select! {
                                    biased;
                                    _ = async {
                                        match &cancel_token {
                                            Some(token) => token.cancelled().await,
                                            None => std::future::pending::<()>().await,
                                        }
                                    } => {
                                        self.emit_status(
                                            "Request cancelled while waiting for sub-agents"
                                                .to_string(),
                                        )
                                        .await;
                                        callback
                                            .on_complete(&StopReason::Interrupted)
                                            .await;
                                        return Ok(StopReason::Interrupted);
                                    }
                                    Some(c) = sub_guard.recv() => {
                                        completions.push(c);
                                    }
                                    Some(steer) = async {
                                        match &self.steer {
                                            Some(rx) => rx.lock().await.recv().await,
                                            None => {
                                                std::future::pending::<
                                                    Option<SteerInput>,
                                                >()
                                                .await
                                            }
                                        }
                                    } => {
                                        // Steer arm: inject the steered text
                                        // (plus any image paths) as a user
                                        // message and resume the turn on
                                        // a fresh step (mirrors the retired
                                        // turn handler). Closes the "steer
                                        // post-stream resume" gap — steers that
                                        // arrive during the hold are surfaced
                                        // immediately rather than waiting for
                                        // the next step's pre-request drain.
                                        let mut steer = steer;
                                        steer.text = steer.text.trim().to_string();
                                        if !steer.text.is_empty()
                                            || !steer.image_paths.is_empty()
                                        {
                                            let status = format!(
                                                "Steer input accepted: {}",
                                                summarize_text(
                                                    steer_preview(&steer),
                                                    120
                                                )
                                            );
                                            // Same observe + enrich as the
                                            // pre-request drain — a steer arriving
                                            // during the sub-agent hold is recorded
                                            // against the working set and wrapped in
                                            // `<turn_meta>` when the probe is present
                                            // (production); plain text otherwise.
                                            if self.push_steer_message(steer, history).await {
                                                self.emit_status(status).await;
                                            }
                                        }
                                        step += 1;
                                        continue 'step;
                                    }
                                    _ = tokio::time::sleep(SUBAGENT_HOLD_RECHECK_INTERVAL) => {
                                        let still_running = match &self.subagent_api {
                                            Some(api) => api.running_count().await,
                                            None => 0,
                                        };
                                        if still_running == 0 {
                                            tracing::warn!(
                                                "sub-agent hold re-check: no running \
                                                 sub-agents left but no completion \
                                                 sentinel arrived (child panicked or \
                                                 was aborted)"
                                            );
                                            break;
                                        }
                                        running_now = still_running;
                                        continue;
                                    }
                                }
                                // Only reached if the completion arm won
                                // (cancel `return`ed, steer `continue 'step`ed,
                                // re-check `continue`d). The `recv()` future was
                                // consumed, releasing the borrow on
                                // `sub_guard` — drain any completions batched
                                // behind the first (mirrors the retired turn
                                // handler).
                                while let Ok(extra) = sub_guard.try_recv() {
                                    completions.push(extra);
                                }
                                break;
                            }
                        }
                    }
                    if !completions.is_empty() {
                        let count = completions.len();
                        for c in completions {
                            history.push(completion_runtime_message(c.kind, &c.payload));
                            // `ContextPatch` apply (tighten-only
                            // `auto_approve`/`trust_mode`) is deferred — it
                            // mutates `Session` state not reachable through
                            // `ChatHistory`, and production hardcodes
                            // `context_patch: None` today (same gap class
                            // as compaction's working-set / cycle-state
                            // reinject).
                        }
                        self.emit_status(format!(
                            "Resuming turn with {count} sub-agent completion(s)"
                        ))
                        .await;
                        // A subagent resume is a new step (production's
                        // `turn.next_step()`), unlike the capacity/reactive
                        // `continue`s which retry the *same* step — so the
                        // `max_steps` bound still covers a chain of
                        // completions.
                        step += 1;
                        continue;
                    }
                }
                // TurnStopping (general-agent serial turn-steer): the turn is about to
                // end on `NoToolCalls` — ask the extensions first. The
                // question sits INSIDE the ending branch (same shape as the
                // iteration-2 retry guard): no handler bound, all-abstain,
                // or an out-of-place outcome degrades to exactly the
                // default terminal path below. Naming inversion: `Continue`
                // abstains (the turn stops), `Cancel { reason }` cancels the
                // STOP — a steer. The first `Cancel` short-circuits the
                // Serial chain, so the first non-abstaining handler decides;
                // its `reason` is appended verbatim as a `user`-role message
                // (plain push, like `BeforeAgentStart::inject_message` — NOT
                // `push_steer_message`, which would observe it into the
                // working set as user input) and the turn resumes on a fresh
                // step. Steers are capped by the loop guard; a capped steer
                // is dropped (logged) so an always-steer handler cannot spin
                // the turn.
                if let Some(runner) = &extension {
                    let out = runner
                        .emit_scoped(
                            self.dispatch_scope.clone(),
                            codesmith_agent::extension::ExtensionEvent::TurnStopping(
                                codesmith_agent::extension::TurnStoppingEvent {
                                    reason: codesmith_agent::extension::TurnEndReason::NoToolCalls,
                                },
                            ),
                        )
                        .await;
                    if let codesmith_agent::extension::HandlerOutcome::Cancel { reason } =
                        out.outcome
                    {
                        if loop_guard.record_turn_steer() {
                            let status =
                                format!("Extension steer: {}", summarize_text(&reason, 120));
                            history.push(Message {
                                role: "user".to_string(),
                                content: vec![ContentBlock::Text {
                                    text: reason,
                                    cache_control: None,
                                }],
                            });
                            self.emit_status(status).await;
                            step += 1;
                            continue 'step;
                        }
                        tracing::warn!(
                            target: "codesmith_agent_runtime::engine",
                            "extension turn steer dropped: per-turn cap of {} reached; \
                             the turn ends",
                            super::loop_guard::MAX_TURN_STEERS
                        );
                    }
                }
                // Thinking-only tail (issue #1727, slice 39 §E): the stream
                // produced only a `Thinking` block (no sendable content), the
                // steer flush / sub-agent drain resume branches did not fire,
                // and the turn is finishing on `NoToolCalls`. Surface a single
                // status — but only on a *clean* end. The four trivially-true
                // args reflect reaching this tail (steers just flushed by
                // `flush_pending_steers` → empty; no sub-agent hold → we didn't
                // `continue`/`return`); the one live check is cancellation (the
                // cancel status already covers it). Mirrors the retired
                // the retired turn handler. An output-limit cut gets its own
                // status below instead — the more specific of the two.
                let output_truncated = stop_reason_indicates_output_truncation(
                    stop_reason.as_deref(),
                    Some(self.client.provider_name()),
                );
                if thinking_only
                    && !output_truncated
                    && should_emit_thinking_only_status(
                        true,
                        true,
                        self.is_cancelled(),
                        !pending_steers.is_empty(),
                        false,
                    )
                {
                    self.emit_status(
                        "Model returned reasoning but no answer or tool call; \
                         turn ended without output. Send a follow-up to retry."
                            .to_string(),
                    )
                    .await;
                }
                // Output-limit tail: the provider stopped on its output cap
                // before this response carried a tool call, so the turn ends
                // on a message the model never finished — a final answer cut
                // mid-sentence, or a repetition loop that never reached the
                // tool call it announced. The P0-2 gate covers only tool-call
                // arguments cut by that cap; without this notice the turn is
                // indistinguishable from a completed one. Known limitation: it
                // reports the cut and ends the turn — it does not resume it,
                // and the stream still runs to the provider cap first.
                if output_truncated && !self.is_cancelled() {
                    self.emit_status(
                        "Model output was cut off by the output token limit before it made a \
                         tool call; the turn ended mid-response. Send a follow-up to continue."
                            .to_string(),
                    )
                    .await;
                }
                callback.on_complete(&StopReason::NoToolCalls).await;
                if let Some(runner) = &extension {
                    // Bind before the emit so the usage mutex guard drops at
                    // the `;` — the guard is not `Send` across the await.
                    let usage = self.usage.lock().expect("usage mutex poisoned").clone();
                    let _ = runner
                        .emit_scoped(
                            self.dispatch_scope.clone(),
                            codesmith_agent::extension::ExtensionEvent::TurnEnd {
                                turn_id: turn_id.clone(),
                                reason: codesmith_agent::extension::TurnEndReason::NoToolCalls,
                                steps: step,
                                tool_calls: tool_call_ids_this_run.len() as u32,
                                usage,
                            },
                        )
                        .await;
                    // §F2b T2 — AgentEnd (observe) brackets the turn.
                    let _ = runner
                        .emit_scoped(
                            self.dispatch_scope.clone(),
                            codesmith_agent::extension::ExtensionEvent::AgentEnd,
                        )
                        .await;
                }
                return Ok(StopReason::NoToolCalls);
            }

            // Execute the parsed tool calls and feed each result back as a
            // `role:"user"` `ToolResult` block (Anthropic/OpenAI-compat shape).
            // Planning + batch dispatch + the post-batch pass now live in
            // `turn::batches::execute_tool_batches` (codebase-health §1 split);
            // the parameters are exactly this step's locals.
            let batch = self
                .execute_tool_batches(
                    history,
                    tool_uses,
                    stop_reason.as_deref(),
                    &mut early_tasks,
                    &mut loop_guard,
                    &tools,
                    &callback,
                    &extension,
                    &intent_summary,
                    &mut step_error_count,
                    &mut step_error_envelopes,
                )
                .await;
            let plan_approved = batch.plan_approved;
            let loop_guard_halt = batch.loop_guard_halt;

            // Mid-stream steer flush (mirrors the retired turn handler): push
            // any steers that arrived during streaming into the transcript
            // before the next step. Steers that arrive during the last step
            // before `MaxSteps` would otherwise be discarded by the next turn's
            // stale drain.
            self.flush_pending_steers(&mut pending_steers, history)
                .await;

            // Opt-in CapacityController (Gate A) — seam 4 post-tool checkpoint
            // (slice 33 §E). Observe + decide + signal; the host applies the
            // intervention cascade post-`run` via `take_pending_capacity_decision`.
            // `mark_intervention_applied` from seam 1 (or this seam) prevents
            // double-intervention via the cooldown.
            //
            // `VerifyAndReplan` additionally resets the transcript mid-loop
            // (slice 3a §E): `reset_history_to_latest_user_and_verified` wipes
            // the transcript to `{latest_user, latest_verified}` via
            // `ChatHistory` (in-place on `session.messages`), then `continue`s
            // so the model replans from the clean slate within the same turn.
            // The slot is still set so the host's post-`run` call runs the
            // state work (system-prompt fold, canonical persist, emit, mark)
            // with `skip_transcript = true` (no re-wipe). `VerifyWithToolReplay`
            // additionally re-executes its replay candidate + pushes the
            // `[verification replay]` note mid-loop (slice 3b §E) — see the arm
            // below; its state work still runs post-`run` with
            // `skip_transcript = true` via the carried `ReplayOutcome` (its
            // state work is outcome-dependent, unlike `VerifyAndReplan`'s).
            // `TargetedContextRefresh` does NOT fire here — seam 1 (pre-request)
            // already ran its transcript portion (slice 3c §E) and set the
            // cooldown, so `decide` returns `NoIntervention` for it at seam 4.
            // If risk grew mid-turn so that seam 1 was Low but seam 4 is Medium,
            // `decide` returns `TargetedContextRefresh` here; the slot stays
            // `None` → the host's post-`run` arm runs the full cascade
            // (`skip_transcript = false`), faithful to the pre-3c path.
            if let Some(gate) = &self.capacity_gate
                && let Some(snapshot) = gate.observe_post_tool(
                    &history.messages(),
                    step,
                    &tool_call_ids_this_run,
                    system.as_ref(),
                )
            {
                let decision = gate.decide(Some(&snapshot));
                if decision.action != GuardrailAction::NoIntervention {
                    gate.mark_intervention_applied(decision.action);
                    *self
                        .pending_capacity_decision
                        .lock()
                        .expect("pending_capacity_decision mutex poisoned") =
                        Some(decision.clone());
                    self.emit_status(format!(
                        "Capacity: {} — {}",
                        decision.action.as_str(),
                        decision.reason
                    ))
                    .await;
                    // §E slice 3a: mid-loop transcript reset for
                    // `VerifyAndReplan`. Mirror production's
                    // `turn.next_step(); continue;` (handle_deepseek_turn) —
                    // skip the per-step (4) seam + error-escalation +
                    // `on_step`; the loop-top cancel gate (Checkpoint A)
                    // catches cancellations next iteration, and the
                    // cooldown blocks error-escalation anyway.
                    if decision.action == GuardrailAction::VerifyAndReplan {
                        self.reset_history_for_replan(history, system.as_ref());
                        step += 1;
                        continue;
                    } else if decision.action == GuardrailAction::VerifyWithToolReplay {
                        // §E slice 3b: mid-loop replay + `[verification
                        // replay]` note injection. Re-execute the most
                        // recent successful read-only tool-use via
                        // `tool_dispatcher.execute` (the legacy dispatch
                        // surface, minus the `ToolExecGuard` lock + mcp_pool)
                        // and push the `[verification replay]` `ToolResult`
                        // onto the transcript via `ChatHistory` so the model
                        // sees it within the same turn. The outcome is stored
                        // for the host's post-`run` state work (canonical
                        // persist, system-prompt fold, emit, mark) which runs
                        // with `skip_transcript = true`.
                        //
                        // NO `step += 1; continue;` — production's
                        // `run_capacity_post_tool_checkpoint` returns `false`
                        // for `VerifyWithToolReplay` (it falls through to the
                        // normal step advance + (4) seam), unlike
                        // `VerifyAndReplan` (which returns `true` →
                        // `next_step(); continue;`).
                        let outcome = replay_and_push_verification_note(
                            history,
                            self.tool_dispatcher.as_deref(),
                            system.as_ref(),
                        )
                        .await;
                        *self
                            .pending_replay_outcome
                            .lock()
                            .expect("pending_replay_outcome mutex poisoned") = outcome;
                    }
                }
            }

            // (4) per-step post-tool seam — ✅ cancel-token (Checkpoint G:
            // post-loop final gate — cancel takes priority over loop-guard
            // halt, mirroring the retired turn handler where cancel is
            // checked before `turn_error`); ✅ loop-guard halt; ✅ capacity
            // post-tool checkpoint (opt-in `CapacityController` Gate A
            // absorbed slice 33 §E, post-run application); ✅ error-escalation
            // (sub-slice 2 absorbed slice 34 §E, post-run application); cycle
            // (checkpoint-restart) is a post-turn concern deferred to the
            // wire-in step. The hard token-budget preflight (Gate B) is
            // absorbed at seam (1).
            if self.is_cancelled() {
                self.emit_status("Request cancelled".to_string()).await;
                callback.on_complete(&StopReason::Interrupted).await;
                return Ok(StopReason::Interrupted);
            }
            if let Some(message) = loop_guard_halt {
                tracing::warn!("{}", message);
                self.emit_status(message.clone()).await;
                callback
                    .on_complete(&StopReason::Error(message.clone()))
                    .await;
                return Ok(StopReason::Error(message));
            }
            // The user approved the plan (see `should_stop_after_plan_tool`):
            // this is a Plan turn, so its registry has no write tools and the
            // only thing left in it is more read-only work on a plan the user
            // already answered. Return the handoff instead — the next turn is
            // dispatched with the restored toolset (the REPL submits that
            // kickoff itself when it approves) and the model implements there.
            // Skipped while children are still running: their completion
            // sentinels belong to a live turn (the hold path above owns that
            // tail), and ending here would strand them.
            if plan_approved {
                let running = match &self.subagent_api {
                    Some(api) => api.running_count().await,
                    None => 0,
                };
                if running == 0 {
                    self.emit_status(
                        "Plan approved — the turn ends here; implementation continues in \
                         the next turn with the restored toolset"
                            .to_string(),
                    )
                    .await;
                    callback.on_complete(&StopReason::PlanApproved).await;
                    return Ok(StopReason::PlanApproved);
                }
            }

            // Opt-in CapacityController (Gate A) — error-escalation checkpoint
            // (sub-slice 2, slice 34 §E). Update the turn-level consecutive-error
            // counter (production `:2642-2645`: a step with errors bumps it, a
            // clean step resets to 0), then probe + decide + signal. The
            // controller's per-turn cooldown (set by seam 1/4's
            // `mark_intervention_applied`) naturally blocks this when an earlier
            // checkpoint already intervened — `decide` returns `NoIntervention`
            // at the cooldown check (capacity.rs:228) before reaching
            // `decide_policy`, mirroring production's "seam 4 fires → `continue`
            // → error-escalation skipped". No explicit seam-4 guard is needed.
            //
            // `decide_error_escalation` only ever returns `VerifyAndReplan`;
            // slice 3a §E resets the transcript mid-loop here (same
            // `reset_history_to_latest_user_and_verified` + `step += 1; continue;`
            // as seam 4), mirroring production's `turn.next_step(); continue;`
            // (handle_deepseek_turn). The slot stays set so post-`run` state work
            // runs with `skip_transcript = true`.
            consecutive_tool_error_steps = if step_error_count > 0 {
                consecutive_tool_error_steps.saturating_add(1)
            } else {
                0
            };
            if let Some(gate) = &self.capacity_gate
                && let Some(decision) = gate.decide_error_escalation(
                    &history.messages(),
                    step,
                    &tool_call_ids_this_run,
                    system.as_ref(),
                    step_error_count,
                    consecutive_tool_error_steps,
                    &step_error_envelopes,
                )
            {
                gate.mark_intervention_applied(decision.action);
                *self
                    .pending_capacity_decision
                    .lock()
                    .expect("pending_capacity_decision mutex poisoned") = Some(decision.clone());
                self.emit_status(format!(
                    "Capacity: {} — {}",
                    decision.action.as_str(),
                    decision.reason
                ))
                .await;
                // §E slice 3a: mid-loop transcript reset (always
                // `VerifyAndReplan` from this checkpoint).
                self.reset_history_for_replan(history, system.as_ref());
                step += 1;
                continue;
            }

            callback.on_step(step).await;
            step += 1;
        }
    }
}

/// Record the names a discovery answer turned from withheld to callable, for
/// [`crate::engine::activated_by_transcript`] to pick up.
fn append_loaded_sentinel(
    result: &mut ToolResult,
    before: &std::collections::HashSet<String>,
    after: &std::collections::HashSet<String>,
) {
    let mut loaded: Vec<String> = after.difference(before).cloned().collect();
    if loaded.is_empty() {
        return;
    }
    loaded.sort();
    result.content.push_str("\n\n");
    result
        .content
        .push_str(&crate::engine::tool_search_loaded_sentinel(&loaded));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::callback_bridge::CallbackBridge;
    use crate::events::Event;
    use crate::hooks::{HookContext, HookEvent, HookHost, HookResult, MessageSubmitOutcome};
    use crate::host_services::LspManagerApi;
    use crate::host_services::SubAgentApi;
    use crate::lsp_config::LspConfig;
    use crate::lsp_diagnostics::{Diagnostic, DiagnosticBlock, Severity};
    use crate::session::Session;
    use crate::session_history::SessionChatHistory;
    use crate::subagent::SubAgentResult;
    use crate::tool_state::plan::{
        PlanItemArg, SharedPlanState, StepStatus, UpdatePlanArgs, new_shared_plan_state,
    };
    use crate::tool_state::todo::{SharedTodoList, TodoStatus, new_shared_todo_list};
    use crate::tools::registry::ToolRegistry;
    use crate::tools::spec::{ApprovalRequirement, ToolContext, ToolSpec};
    use codesmith_agent::callback::StreamDelta;
    use codesmith_agent::llm_client::{LlmClient, StreamEventBox};
    use codesmith_agent::models::MessageRequest;
    use codesmith_agent::models::{
        ContentBlockStart, Delta, MessageDelta, MessageResponse, StreamEvent, SystemBlock, Usage,
    };
    use codesmith_agent::tools::{ToolCapability, ToolError, ToolResult};
    use std::collections::{HashMap, VecDeque};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use tempfile::tempdir;
    use tokio::sync::mpsc;
    // §F1 — extension seam test imports.
    use async_trait::async_trait;
    use codesmith_agent::extension::{
        AroundToolHandler, Extension, ExtensionApi, ExtensionContext, ExtensionError,
        ExtensionEvent, ExtensionMetadata, ExtensionMode, Handler, HandlerOutcome, ToolCallEvent,
        ToolCallNext, TrustReason,
    };
    use codesmith_extensions::{ExtensionRunner, HostExtensionContext};

    // === test doubles =======================================================

    /// A `ToolSpec` that echoes its `text` input, stamped with the captured
    /// workspace path so tests can prove the context flowed through the adapter.
    /// (Mirrors `framework_adapter` tests' `EchoSpec`.)
    struct EchoSpec;

    #[async_trait::async_trait]
    impl ToolSpec for EchoSpec {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "Echoes input, stamped with the workspace path."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "text": { "type": "string" } }
            })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            input: serde_json::Value,
            context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            let text = input
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Ok(ToolResult {
                canonical: None,
                content: format!("{}|{text}", context.workspace.display()),
                success: true,
                metadata: None,
            })
        }
    }

    /// An `EchoSpec` variant that counts `execute` invocations — lets the
    /// P0-2 truncation-gate tests prove whether a (possibly truncated) call
    /// actually reached the tool, not just what the transcript claims.
    struct CountingEchoSpec {
        runs: Arc<Mutex<usize>>,
    }

    #[async_trait::async_trait]
    impl ToolSpec for CountingEchoSpec {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "Echoes input, stamped with the workspace path."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "text": { "type": "string" } }
            })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            input: serde_json::Value,
            context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            *self.runs.lock().unwrap() += 1;
            let text = input
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Ok(ToolResult {
                canonical: None,
                content: format!("{}|{text}", context.workspace.display()),
                success: true,
                metadata: None,
            })
        }
    }

    /// A `ToolSpec` that declares `WritesFiles` (so the §E approval gate fires),
    /// echoes its `path` input, and returns success — lets approval tests prove
    /// the gate runs the tool on approve / skips it with a `permission_denied`
    /// error on deny. Distinct from `EditSpec` (used for the LSP collect seam)
    /// so approval assertions stay decoupled.
    struct WriteSpec;

    #[async_trait::async_trait]
    impl ToolSpec for WriteSpec {
        fn name(&self) -> &str {
            "write_file"
        }
        fn description(&self) -> &str {
            "Writes a file (requires approval)."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } }
            })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::WritesFiles]
        }
        async fn execute(
            &self,
            input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            let path = input
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("?")
                .to_string();
            Ok(ToolResult {
                canonical: None,
                content: format!("wrote:{path}"),
                success: true,
                metadata: None,
            })
        }
    }

    /// A `ToolSpec` standing in for a code-execution tool (`exec_shell`): it
    /// declares `ExecutesCode`, so the static `requires_approval` gate fires
    /// for it — used to exercise the slice 20 §E per-input approval override
    /// (override-downgrade: dispatcher `Auto` ⇒ skip gating despite
    /// `ExecutesCode`; override-upgrade / none-opinion ⇒ gating fires).
    struct ExecSpec;

    #[async_trait::async_trait]
    impl ToolSpec for ExecSpec {
        fn name(&self) -> &str {
            "exec_shell"
        }
        fn description(&self) -> &str {
            "Executes a shell command (requires approval)."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "command": { "type": "string" } }
            })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ExecutesCode]
        }
        async fn execute(
            &self,
            input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            let cmd = input
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("?")
                .to_string();
            Ok(ToolResult {
                canonical: None,
                content: format!("ran:{cmd}"),
                success: true,
                metadata: None,
            })
        }
    }

    /// A `ToolSpec` standing in for `edit_file` / `write_file`: it succeeds and
    /// reports the edited `path` back in its content, so the §E LSP collect seam
    /// (keyed on tool name `edit_file`/`write_file` + the `path` input field)
    /// fires and the post-edit probe runs.
    struct EditSpec;

    #[async_trait::async_trait]
    impl ToolSpec for EditSpec {
        fn name(&self) -> &str {
            "edit_file"
        }
        fn description(&self) -> &str {
            "Edits a file at `path`; used to drive the LSP post-edit collect seam."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } }
            })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            let path = input
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Ok(ToolResult {
                canonical: None,
                content: format!("edited:{path}"),
                success: true,
                metadata: None,
            })
        }
    }

    /// Like `EditSpec` (name `edit_file`, reads `path`) but reports a *failed*
    /// edit (`success: false`) so tests can prove the LSP collect seam is gated
    /// on a successful edit (mirrors production `output.success`).
    struct FailingEditSpec;

    #[async_trait::async_trait]
    impl ToolSpec for FailingEditSpec {
        fn name(&self) -> &str {
            "edit_file"
        }
        fn description(&self) -> &str {
            "An edit that fails; the LSP collect seam must skip it."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } }
            })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            let path = input
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Ok(ToolResult {
                canonical: None,
                content: format!("edit failed:{path}"),
                success: false,
                metadata: None,
            })
        }
    }

    /// A `ToolSpec` standing in for `read_file`: returns a configurable content
    /// + success flag so the §E read_file observe seam (keyed on tool name
    /// `read_file` + `output.success`) can be exercised. The `path` input field
    /// flows through to `record_read_file_result` (the observe dedup key).
    struct ReadFileSpec {
        content: String,
        success: bool,
        /// An input field whose value is appended to the content
        /// (`"{content} {field}={value}"`), so two calls in one round return
        /// distinguishable output. `None` ⇒ the fixed `content`.
        stamp_field: Option<&'static str>,
    }

    impl ReadFileSpec {
        fn new(content: &str) -> Self {
            Self {
                content: content.to_string(),
                success: true,
                stamp_field: None,
            }
        }
        fn failing(content: &str) -> Self {
            Self {
                content: content.to_string(),
                success: false,
                stamp_field: None,
            }
        }
        /// A successful read whose content is stamped with the call's `field`.
        fn stamping(field: &'static str) -> Self {
            Self {
                content: "read".to_string(),
                success: true,
                stamp_field: Some(field),
            }
        }
    }

    #[async_trait::async_trait]
    impl ToolSpec for ReadFileSpec {
        fn name(&self) -> &str {
            "read_file"
        }
        fn description(&self) -> &str {
            "Reads a file at `path`; used to drive the read_file observe seam."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } }
            })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            let mut content = self.content.clone();
            if let Some(field) = self.stamp_field {
                let value = input
                    .get(field)
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "?".to_string());
                content.push_str(&format!(" {field}={value}"));
            }
            Ok(ToolResult {
                canonical: None,
                content,
                success: self.success,
                metadata: None,
            })
        }
    }

    /// A `LlmClient` that pops canned `StreamEvent` lists from a queue, one
    /// per `create_message_stream` call. (Mirrors the bridge tests' `MockLlm`.)
    /// Also records the `messages` of every received request, so tests can
    /// prove the model saw a specific synthetic message (e.g. flushed LSP
    /// diagnostics) before a given call.
    /// A canned response for one `create_message_stream` call.
    ///
    /// - `Events` streams a list of `StreamEvent`s (all `Ok`) — the normal path.
    /// - `StreamErr` yields a single `Err` item, so `reduce_stream` sees an
    ///   error before any content — simulating a mid-flight stream death with no
    ///   content (the #103 "stream died with nothing" case) for the
    ///   transparent-retry tests. Returns `StreamReduceOutcome::Empty`.
    /// - `EventsThenErr` streams the events (all `Ok`) then a trailing `Err` —
    ///   simulates a mid-flight stream death *after* content was produced.
    ///   Returns `StreamReduceOutcome::Partial` (the bail-on-error gap closure:
    ///   partial content is surfaced, not retried).
    /// - `StreamOpenErr` makes `create_message_stream` itself return `Err` —
    /// simulates a pre-stream provider rejection (e.g. a context-length
    /// error), the seam-2 reactive-recovery trigger. Distinct from
    /// `StreamErr`, which opens the stream successfully then yields a
    /// mid-flight `Err` item (drives transparent retry, not recovery).
    /// - `Stall` opens the stream but never yields any item — the silent
    /// stall (connection open, data flow stopped) the P0-1 idle watchdog
    /// exists to catch. Without a watchdog bound via
    /// `with_stream_idle_timeout`, `reduce_stream` would await forever.
    /// - `StallAfter` streams the events (all `Ok`) then stalls forever —
    /// a stall *after* content was produced, so the watchdog abort lands in
    /// the `Partial` arm (surface, don't retry).
    /// - `EventsAwaiting(head, wait, tail)` yields `head`, then awaits
    ///   `wait`, then yields `tail` — an explicit scheduling point
    ///   mid-stream, where the runtime runs whatever else is ready (a
    ///   speculatively started tool, for instance). Returns
    ///   `StreamReduceOutcome::Complete`.
    enum MockRound {
        Events(Vec<StreamEvent>),
        StreamErr(String),
        EventsThenErr(Vec<StreamEvent>, String),
        StreamOpenErr(String),
        Stall,
        StallAfter(Vec<StreamEvent>),
        EventsAwaiting(
            Vec<StreamEvent>,
            Pin<Box<dyn Future<Output = ()> + Send>>,
            Vec<StreamEvent>,
        ),
    }

    struct MockLlm {
        rounds: Mutex<VecDeque<MockRound>>,
        requests: Mutex<Vec<Vec<Message>>>,
        /// The `system` prompt of each `create_message_stream` call, in call
        /// order (slice 38 §E) — lets tests prove the model saw a folded
        /// compaction summary on a given step's request. Mirrors `requests`.
        systems: Mutex<Vec<Option<SystemPrompt>>>,
        /// Canned reply for a non-streaming `create_message` call (used by the
        /// compaction summary path). `None` ⇒ `create_message` bails (the
        /// pre-compaction default, so non-compaction tests are unaffected).
        compaction_reply: Mutex<Option<MessageResponse>>,
        /// When set, `create_message` returns this error instead of the reply
        /// — drives the compaction-failure / circuit-breaker tests.
        compaction_error: Mutex<Option<String>>,
        /// Count of `create_message` calls (compaction summary attempts).
        compaction_calls: Mutex<u32>,
        /// Serialized `messages` of each `create_message` call, in call order
        /// — lets tests assert what the compaction summary request carried
        /// (e.g. the `<previous-summary>` fold payload).
        compaction_requests: Mutex<Vec<String>>,
        /// §E cancel-token test hook: when set, `create_message_stream`
        /// cancels this token as a side-effect when the stream opens. Taken
        /// (fired once) so only the first stream call triggers it. This lets
        /// cancel-checkpoint tests (C/D) fire deterministically — the token
        /// is cancelled by the time `reduce_stream` runs, but the stream
        /// still opened (so Checkpoint B's stream-open race doesn't win).
        cancel_on_stream: Mutex<Option<CancellationToken>>,
        /// §E mid-stream-steer test hook: when set, `create_message_stream`
        /// pushes this steer text to the channel as a side-effect when the
        /// stream opens (inside the async block, after the pre-request
        /// `drain_steers` has already run). The first `try_recv` in
        /// `reduce_stream` catches it — simulating a steer arriving *during*
        /// streaming. Taken (fired once) so only the first stream call triggers
        /// it. Uses `try_send` (sync, non-blocking) so no `.await` is needed in
        /// the async block.
        steer_on_stream: Mutex<Option<(mpsc::Sender<SteerInput>, String)>>,
    }

    impl MockLlm {
        /// Convenience: each `Vec<StreamEvent>` becomes a `MockRound::Events`,
        /// popped one per `create_message_stream` call (front first).
        fn new(calls: Vec<Vec<StreamEvent>>) -> Self {
            Self::with_rounds(calls.into_iter().map(MockRound::Events).collect())
        }

        /// Full control: one `MockRound` per `create_message_stream` call, popped
        /// in order (front first). Use this to inject `StreamErr` rounds.
        fn with_rounds(rounds: Vec<MockRound>) -> Self {
            Self {
                rounds: Mutex::new(rounds.into_iter().collect()),
                requests: Mutex::new(Vec::new()),
                systems: Mutex::new(Vec::new()),
                compaction_reply: Mutex::new(None),
                compaction_error: Mutex::new(None),
                compaction_calls: Mutex::new(0),
                compaction_requests: Mutex::new(Vec::new()),
                cancel_on_stream: Mutex::new(None),
                steer_on_stream: Mutex::new(None),
            }
        }

        /// The `messages` snapshot of each `create_message_stream` call, in call
        /// order.
        fn requests(&self) -> Vec<Vec<Message>> {
            self.requests.lock().unwrap().clone()
        }

        /// The `system` prompt of each `create_message_stream` call, in call
        /// order (slice 38 §E) — proves which system-prompt snapshot a given
        /// step's request carried (e.g. whether a compaction summary had been
        /// folded in yet).
        fn systems(&self) -> Vec<Option<SystemPrompt>> {
            self.systems.lock().unwrap().clone()
        }

        /// Make `create_message` (the compaction summary call) return a canned
        /// `MessageResponse` whose text is `summary`. The summary is what
        /// `compact_messages` writes back as the compaction result. The
        /// layered-section headers are appended so the P0-2 section gate
        /// accepts the canned reply without a retry — call-count assertions
        /// keep measuring one compaction, not the gate.
        fn with_compaction_summary(self, summary: &str) -> Self {
            let layered = format!(
                "{summary}\n### Decisions & Confirmed Facts\n### Failed Approaches\n### Brief Process\n### Refuted Assumptions & Invariants"
            );
            *self.compaction_reply.lock().unwrap() = Some(MessageResponse {
                id: "compaction".to_string(),
                r#type: "message".to_string(),
                role: "assistant".to_string(),
                content: vec![ContentBlock::Text {
                    text: layered,
                    cache_control: None,
                }],
                model: "mock-v0".to_string(),
                stop_reason: Some("end_turn".to_string()),
                stop_sequence: None,
                container: None,
                usage: Usage::default(),
            });
            self
        }

        /// Make `create_message` (the compaction summary call) return a
        /// non-transient error — drives the circuit-breaker failure path.
        fn with_compaction_error(self, message: &str) -> Self {
            *self.compaction_error.lock().unwrap() = Some(message.to_string());
            self
        }

        /// How many `create_message` (compaction summary) calls were made.
        fn compaction_calls(&self) -> u32 {
            *self.compaction_calls.lock().unwrap()
        }

        /// Serialized `messages` of each `create_message` call, in order —
        /// the compaction summary request bodies.
        fn compaction_request_texts(&self) -> Vec<String> {
            self.compaction_requests.lock().unwrap().clone()
        }

        /// §E cancel-token test hook: cancel `token` as a side-effect when the
        /// next `create_message_stream` opens. Fired once (taken). Lets
        /// cancel-checkpoint tests prove the token is cancelled by the time
        /// `reduce_stream` runs — Checkpoint C (Empty arm) or D (Complete arm)
        /// catches it — without Checkpoint B winning the stream-open race.
        fn with_cancel_on_stream(self, token: CancellationToken) -> Self {
            *self.cancel_on_stream.lock().unwrap() = Some(token);
            self
        }

        /// §E mid-stream-steer test hook: push `text` to `tx` as a side-effect
        /// when the next `create_message_stream` opens (inside the async block,
        /// after the pre-request `drain_steers` has already drained the channel).
        /// Fired once (taken). Lets mid-stream-steer tests prove the steer is
        /// buffered by `reduce_stream`'s `try_recv` and flushed post-stream /
        /// post-tool — not caught by the pre-request drain.
        fn with_steer_on_stream(self, tx: mpsc::Sender<SteerInput>, text: String) -> Self {
            *self.steer_on_stream.lock().unwrap() = Some((tx, text));
            self
        }
    }

    impl LlmClient for MockLlm {
        fn provider_name(&self) -> &'static str {
            "mock"
        }
        fn model(&self) -> &str {
            "mock-v0"
        }
        fn create_message(
            &self,
            request: MessageRequest,
        ) -> Pin<Box<dyn Future<Output = Result<MessageResponse>> + Send + '_>> {
            // Locks are taken and dropped here (sync, before the async block) so
            // no guard crosses an `await` — the returned future captures only
            // owned data (`reply` / `error`).
            *self.compaction_calls.lock().unwrap() += 1;
            self.compaction_requests
                .lock()
                .unwrap()
                .push(serde_json::to_string(&request.messages).unwrap_or_default());
            let reply = self.compaction_reply.lock().unwrap().clone();
            let error = self.compaction_error.lock().unwrap().clone();
            Box::pin(async move {
                if let Some(msg) = error {
                    anyhow::bail!("{msg}");
                }
                reply.ok_or_else(|| anyhow::anyhow!("mock does not implement create_message"))
            })
        }
        fn create_message_stream(
            &self,
            request: MessageRequest,
        ) -> Pin<Box<dyn Future<Output = Result<StreamEventBox>> + Send + '_>> {
            self.requests.lock().unwrap().push(request.messages.clone());
            self.systems.lock().unwrap().push(request.system.clone());
            let next = self.rounds.lock().unwrap().pop_front();
            // §E cancel-token test hook: take the token (if set) here so the
            // lock doesn't cross an await, but cancel it INSIDE the async
            // block. The cancel future (Checkpoint B) is polled first (biased)
            // and found pending — the token isn't cancelled yet. Then this
            // async block runs, cancels the token, and returns the stream.
            // Checkpoint B doesn't win the race; the cancel is caught at
            // Checkpoint C (Empty arm) or D (Complete arm) in `reduce_stream`'s
            // outcome — which is what these tests prove.
            let cancel_token = self.cancel_on_stream.lock().unwrap().take();
            // §E mid-stream-steer test hook: take the pair here so the lock
            // doesn't cross an await, but push the steer INSIDE the async block
            // (after the pre-request `drain_steers` has already run, so the
            // steer is not caught by it — the first `try_recv` in
            // `reduce_stream` catches it instead).
            let steer_pair = self.steer_on_stream.lock().unwrap().take();
            Box::pin(async move {
                if let Some(token) = cancel_token {
                    token.cancel();
                }
                if let Some((tx, text)) = steer_pair {
                    let _ = tx.try_send(SteerInput::from(text));
                }
                // Exhausted-round default: a PROVEN empty completion. P0-3
                // made a proof-less stream end an interrupted connection
                // (Empty → transparent retry), so the old `vec![]` default
                // would turn every unscripted follow-up request into a
                // retry-then-fail. Real clients always send `MessageStop`,
                // even for empty completions — this matches them.
                let round = next.unwrap_or(MockRound::Events(vec![StreamEvent::MessageStop]));
                match round {
                    MockRound::Events(events) => Ok(Box::pin(futures_util::stream::iter(
                        events.into_iter().map(Ok),
                    )) as StreamEventBox),
                    MockRound::StreamErr(msg) => Ok(Box::pin(futures_util::stream::iter(vec![Err(
                        anyhow::anyhow!(msg),
                    )])) as StreamEventBox),
                    MockRound::EventsThenErr(events, msg) => {
                        let mut items: Vec<Result<StreamEvent>> =
                            events.into_iter().map(Ok).collect();
                        items.push(Err(anyhow::anyhow!(msg)));
                        Ok(Box::pin(futures_util::stream::iter(items)) as StreamEventBox)
                    }
                    // Pre-stream rejection: `create_message_stream` itself
                    // returns `Err` (the stream never opens). Drives the
                    // seam-2 reactive-recovery tests. The request was already
                    // recorded above, so `requests()` still sees this call.
                    MockRound::StreamOpenErr(msg) => Err(anyhow::anyhow!(msg)),
                    // Silent stall: a stream that never yields. With the
                    // idle watchdog bound, `stream.next()` times out into the
                    // `Empty` arm (transparent retry). Without a watchdog
                    // this would hang the test forever — stall tests must
                    // always bind `with_stream_idle_timeout`.
                    MockRound::Stall => {
                        Ok(Box::pin(futures_util::stream::pending()) as StreamEventBox)
                    }
                    // Content, then silence: the watchdog abort lands in the
                    // `Partial` arm (surface what was received, no retry).
                    MockRound::StallAfter(events) => {
                        use futures_util::StreamExt as _;
                        let items: Vec<Result<StreamEvent>> = events.into_iter().map(Ok).collect();
                        Ok(Box::pin(
                            futures_util::stream::iter(items)
                                .chain(futures_util::stream::pending()),
                        ) as StreamEventBox)
                    }
                    // The wait produces no stream item: it only holds the
                    // tail back until it completes.
                    MockRound::EventsAwaiting(head, wait, tail) => {
                        use futures_util::StreamExt as _;
                        let head: Vec<Result<StreamEvent>> = head.into_iter().map(Ok).collect();
                        let tail: Vec<Result<StreamEvent>> = tail.into_iter().map(Ok).collect();
                        Ok(Box::pin(
                            futures_util::stream::iter(head).chain(
                                futures_util::stream::once(async move {
                                    wait.await;
                                    tail
                                })
                                .flat_map(futures_util::stream::iter),
                            ),
                        ) as StreamEventBox)
                    }
                }
            })
        }
    }

    /// A `LspManagerApi` test double. Owns an `LspConfig` (lent via `config()`)
    /// and returns a canned `DiagnosticBlock` per `diagnostics_for` call, while
    /// recording every (file, edit_seq) it was probed with. `enabled(false)`
    /// short-circuits the collect seam at the master switch before any probe.
    struct FakeLsp {
        config: LspConfig,
        diagnostics: Option<DiagnosticBlock>,
        calls: Mutex<Vec<(PathBuf, u64)>>,
    }

    impl FakeLsp {
        /// Enabled LSP that returns `block` for every probed file.
        fn returning(block: DiagnosticBlock) -> Arc<Self> {
            Arc::new(Self {
                config: LspConfig {
                    enabled: true,
                    ..LspConfig::default()
                },
                diagnostics: Some(block),
                calls: Mutex::new(Vec::new()),
            })
        }

        /// Disabled LSP — `config().enabled == false`, so the collect seam
        /// early-returns before probing.
        fn disabled() -> Arc<Self> {
            Arc::new(Self {
                config: LspConfig {
                    enabled: false,
                    ..LspConfig::default()
                },
                diagnostics: None,
                calls: Mutex::new(Vec::new()),
            })
        }

        /// The `(file, edit_seq)` pairs `diagnostics_for` was probed with.
        fn calls(&self) -> Vec<(PathBuf, u64)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl LspManagerApi for FakeLsp {
        fn config(&self) -> &LspConfig {
            &self.config
        }
        async fn diagnostics_for(&self, file: &Path, edit_seq: u64) -> Option<DiagnosticBlock> {
            self.calls
                .lock()
                .unwrap()
                .push((file.to_path_buf(), edit_seq));
            self.diagnostics.clone()
        }
        async fn navigation_request(
            &self,
            _file: &Path,
            _method: crate::host_services::LspNavigationMethod,
            _params: serde_json::Value,
        ) -> Option<serde_json::Value> {
            None
        }
    }

    /// A `SubAgentApi` test double with a configurable sequence of
    /// `running_count` values (all other methods are no-ops). Each call to
    /// `running_count` pops the front of the sequence; when empty it returns 0.
    /// This lets a test say "one running child on the first poll (hold fires),
    /// then zero on the next (hold skipped)" — e.g. `FakeSubAgentApi::new(vec![1])`
    /// fires the hold once then stops, simulating a child completing.
    struct FakeSubAgentApi {
        counts: std::sync::Mutex<VecDeque<usize>>,
    }

    impl FakeSubAgentApi {
        fn new(counts: Vec<usize>) -> Arc<Self> {
            Arc::new(Self {
                counts: std::sync::Mutex::new(counts.into_iter().collect()),
            })
        }
    }

    #[async_trait::async_trait]
    impl SubAgentApi for FakeSubAgentApi {
        async fn running_count(&self) -> usize {
            self.counts.lock().unwrap().pop_front().unwrap_or(0)
        }
        async fn list(&self) -> Vec<SubAgentResult> {
            Vec::new()
        }
        async fn cleanup(&self, _max_age: std::time::Duration) {}
        async fn live_running_snapshots(&self) -> Vec<SubAgentResult> {
            Vec::new()
        }
    }

    /// A `HookHost` test double that records every `execute` call.
    /// (Mirrors `callback_bridge` tests' `RecordingHookHost`.)
    #[derive(Default)]
    struct RecordingHookHost {
        calls: std::sync::Arc<Mutex<Vec<(HookEvent, HookContext)>>>,
    }

    impl RecordingHookHost {
        fn calls(&self) -> Vec<(HookEvent, HookContext)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl HookHost for RecordingHookHost {
        fn execute(&self, event: HookEvent, context: &HookContext) -> Vec<HookResult> {
            self.calls.lock().unwrap().push((event, context.clone()));
            Vec::new()
        }
        fn execute_pre_compact_hook(&self, _context: &HookContext) -> Option<String> {
            None
        }
        fn execute_message_submit_transform(
            &self,
            _context: &HookContext,
            _original_text: &str,
        ) -> MessageSubmitOutcome {
            MessageSubmitOutcome::unchanged()
        }
        fn has_hooks_for_event(&self, _event: HookEvent) -> bool {
            true
        }
        fn is_enabled(&self) -> bool {
            true
        }
        fn session_id(&self) -> &str {
            "test"
        }
        fn collect_shell_env(&self, _context: &HookContext) -> HashMap<String, String> {
            HashMap::new()
        }
    }

    fn test_template() -> HookContext {
        HookContext::new()
            .with_session_id("test")
            .with_workspace(PathBuf::from("/tmp/codesmith-test"))
            .with_model("mock-v0")
    }

    // === stream-event builders (mirroring the bridge tests) =================

    fn text_block(idx: u32, body: &str) -> Vec<StreamEvent> {
        vec![
            StreamEvent::ContentBlockStart {
                index: idx,
                content_block: ContentBlockStart::Text {
                    text: String::new(),
                },
            },
            StreamEvent::ContentBlockDelta {
                index: idx,
                delta: Delta::TextDelta {
                    text: body.to_string(),
                },
            },
            StreamEvent::ContentBlockStop { index: idx },
        ]
    }

    fn tool_use_block(idx: u32, id: &str, name: &str, input_json: &str) -> Vec<StreamEvent> {
        vec![
            StreamEvent::ContentBlockStart {
                index: idx,
                content_block: ContentBlockStart::ToolUse {
                    id: id.to_string(),
                    name: name.to_string(),
                    input: serde_json::Value::Null,
                    caller: None,
                },
            },
            StreamEvent::ContentBlockDelta {
                index: idx,
                delta: Delta::InputJsonDelta {
                    partial_json: input_json.to_string(),
                },
            },
            StreamEvent::ContentBlockStop { index: idx },
        ]
    }

    /// A tool block that was cut off by the provider output limit: argument
    /// deltas arrived, then the stream ended (`finish("length")` supplies the
    /// message-level stop) — the block never gets a `ContentBlockStop`, so no
    /// speculative early-start fires and the partial buffer is finalized at
    /// stream end (the real truncation shape; see the P0-2 gate tests).
    fn truncated_tool_use_block(
        idx: u32,
        id: &str,
        name: &str,
        partial_json: &str,
    ) -> Vec<StreamEvent> {
        vec![
            StreamEvent::ContentBlockStart {
                index: idx,
                content_block: ContentBlockStart::ToolUse {
                    id: id.to_string(),
                    name: name.to_string(),
                    input: serde_json::Value::Null,
                    caller: None,
                },
            },
            StreamEvent::ContentBlockDelta {
                index: idx,
                delta: Delta::InputJsonDelta {
                    partial_json: partial_json.to_string(),
                },
            },
        ]
    }

    fn finish(stop: &str) -> Vec<StreamEvent> {
        vec![
            StreamEvent::MessageDelta {
                delta: MessageDelta {
                    stop_reason: Some(stop.to_string()),
                    stop_sequence: None,
                },
                usage: None,
            },
            StreamEvent::MessageStop,
        ]
    }

    /// A `MessageStart` carrying `input_tokens` — mirrors production, where the
    /// stream's first event seeds per-stream usage (`reduce_stream`'s
    /// `MessageStart` arm does `usage = message.usage;`, a REPLACE). Other
    /// `MessageResponse` fields are canned; only `usage` flows into
    /// `reduce_stream`. (slice 21 §E usage-tracking tests.)
    fn message_start_with_usage(input_tokens: u32) -> StreamEvent {
        StreamEvent::MessageStart {
            message: MessageResponse {
                id: "usage-start".to_string(),
                r#type: "message".to_string(),
                role: "assistant".to_string(),
                content: Vec::new(),
                model: "mock-v0".to_string(),
                stop_reason: None,
                stop_sequence: None,
                container: None,
                usage: Usage {
                    input_tokens,
                    output_tokens: 0,
                    ..Usage::default()
                },
            },
        }
    }

    /// Like `finish` but the trailing `MessageDelta` carries cumulative usage
    /// — the per-stream usage the provider sends at stream end (`reduce_stream`'s
    /// `MessageDelta` arm REPLACE: the whole `Usage` is replaced, latest wins).
    /// The `input_tokens` is cumulative (re-sent by the provider alongside
    /// `output_tokens`), so a stream that opened with `MessageStart(input)`
    /// still reports that input after the delta replaces it. (slice 21 §E.)
    fn finish_with_usage(stop: &str, input_tokens: u32, output_tokens: u32) -> Vec<StreamEvent> {
        vec![
            StreamEvent::MessageDelta {
                delta: MessageDelta {
                    stop_reason: Some(stop.to_string()),
                    stop_sequence: None,
                },
                usage: Some(Usage {
                    input_tokens,
                    output_tokens,
                    ..Usage::default()
                }),
            },
            StreamEvent::MessageStop,
        ]
    }

    /// A clean single-stream round carrying usage: `MessageStart(input)` + a
    /// text block + `MessageDelta(usage input,output)` + `MessageStop`. Composes
    /// [`message_start_with_usage`] + [`text_block`] + [`finish_with_usage`].
    /// The delta repeats `input` (cumulative) so the round reports
    /// `{input_tokens: input, output_tokens: output}` after reduction.
    /// (slice 21 §E usage-tracking tests.)
    fn usage_round(input: u32, output: u32) -> Vec<StreamEvent> {
        let mut call = vec![message_start_with_usage(input)];
        call.extend(text_block(0, "answer"));
        call.extend(finish_with_usage("end_turn", input, output));
        call
    }

    /// One-file `DiagnosticBlock` with a single ERROR line, the canned payload
    /// `FakeLsp::returning` hands back per probe.
    fn error_diag_block(file: &str, line: u32, column: u32, message: &str) -> DiagnosticBlock {
        DiagnosticBlock {
            file: PathBuf::from(file),
            items: vec![Diagnostic {
                line,
                column,
                severity: Severity::Error,
                message: message.to_string(),
            }],
        }
    }

    /// Drain all events currently buffered in `rx` into a `Vec`.
    fn drain(rx: &mut mpsc::Receiver<Event>) -> Vec<Event> {
        let mut out = Vec::new();
        while let Ok(event) = rx.try_recv() {
            out.push(event);
        }
        out
    }

    fn fresh_session() -> Session {
        Session::new(
            "mock-v0".to_string(),
            PathBuf::from("/tmp/codesmith-test"),
            false,
            false,
            PathBuf::from("/tmp/codesmith-test/notes.md"),
            PathBuf::from("/tmp/codesmith-test/mcp.json"),
        )
    }

    // === tests ==============================================================

    #[tokio::test]
    async fn host_executor_drives_full_bridge_trio() {
        // Registry with a real ToolSpec → framework ToolSet via the adapter.
        let tmp = tempdir().expect("tempdir");
        let workspace_stamp = tmp.path().display().to_string();
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        // Real Session → framework ChatHistory.
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);

        // CallbackBridge: mock Event channel + RecordingHookHost.
        let (tx, mut rx) = mpsc::channel(256);
        let hooks = Arc::new(RecordingHookHost::default());
        let callback: Arc<dyn Callback> = Arc::new(CallbackBridge::new(
            Some(tx),
            Some(hooks.clone()),
            test_template(),
        ));

        // Call 1: text + tool_use(echo). Call 2: text-only -> NoToolCalls.
        let mut call1 = text_block(0, "let me echo");
        call1.extend(tool_use_block(1, "t1", "echo", r#"{"text":"world"}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call1, call2])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "echo world".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // [user, assistant(text+tooluse), user(toolresult), assistant(text)]
        assert_eq!(history.len(), 4);
        // The same bytes live on the underlying Session.
        assert_eq!(sess.messages.len(), 4);

        // The ToolResult carries the captured context's workspace path —
        // proof the ToolSpec flowed through ToolSpecAdapter into the loop.
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(
                    content.starts_with(&workspace_stamp),
                    "context stamped: {content}"
                );
                assert!(content.ends_with("|world"));
                assert_eq!(*is_error, Some(false));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }

        // Event channel: ToolCallStarted + ToolCallComplete with matching ids.
        let events = drain(&mut rx);
        let started = events
            .iter()
            .find_map(|e| match e {
                Event::ToolCallStarted { id, name, input } => {
                    Some((id.clone(), name.clone(), input.clone()))
                }
                _ => None,
            })
            .expect("ToolCallStarted emitted");
        let complete = events
            .iter()
            .find_map(|e| match e {
                Event::ToolCallComplete { id, name, result } => {
                    Some((id.clone(), name.clone(), result.clone()))
                }
                _ => None,
            })
            .expect("ToolCallComplete emitted");
        assert_eq!(started.0, complete.0, "bridge ids correlate");
        assert_eq!(started.1, "echo");
        assert_eq!(started.2, serde_json::json!({"text":"world"}));
        assert_eq!(complete.1, "echo");
        match complete.2 {
            Ok(r) => {
                assert!(r.content.ends_with("|world"));
                assert!(r.success);
            }
            Err(e) => panic!("expected Ok ToolResult, got Err: {e}"),
        }

        // HookHost: ToolCallBefore + ToolCallAfter with full context.
        let calls = hooks.calls();
        assert_eq!(calls.len(), 2, "one Before + one After");
        assert_eq!(calls[0].0, HookEvent::ToolCallBefore);
        assert_eq!(calls[1].0, HookEvent::ToolCallAfter);
        assert_eq!(calls[0].1.tool_name.as_deref(), Some("echo"));
        assert_eq!(calls[0].1.session_id.as_deref(), Some("test"));
        assert_eq!(calls[1].1.tool_name.as_deref(), Some("echo"));
        assert!(
            calls[1]
                .1
                .tool_result
                .as_deref()
                .unwrap()
                .ends_with("|world")
        );
        assert_eq!(calls[1].1.tool_success, Some(true));
    }

    /// #2264 Phase 2 regression: the per-step request is assembled through
    /// `ThreeZoneRequest` — its `messages` must stay byte-identical to the
    /// legacy direct `MessageRequest { messages: history.messages().to_vec() }`
    /// construction (prior log + the seeded user turn, verbatim). The zone
    /// wiring changes how the request is *expressible*, never the bytes on
    /// the wire.
    #[tokio::test]
    async fn three_zone_assembly_sends_verbatim_log_snapshot() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        // Prior-turn history so the log slice is non-trivial.
        sess.add_message(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: "earlier question".to_string(),
                cache_control: None,
            }],
        });
        sess.add_message(Message {
            role: "assistant".to_string(),
            content: vec![ContentBlock::Text {
                text: "earlier answer".to_string(),
                cache_control: None,
            }],
        });
        let log_before = sess.messages.to_vec();
        let mut history = SessionChatHistory::new(&mut sess);

        let callback: Arc<dyn Callback> =
            Arc::new(CallbackBridge::new(None, None, test_template()));
        let mut call = text_block(0, "done");
        call.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "current question".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let requests = mock.requests();
        assert_eq!(requests.len(), 1, "one text-only round = one request");
        // The exact bytes the legacy construction sent: prior log + the
        // seeded plain-text user turn.
        let mut legacy = log_before;
        legacy.push(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: "current question".to_string(),
                cache_control: None,
            }],
        });
        crate::test_support::assert_byte_identical(
            "three-zone request messages vs legacy direct assembly",
            &serde_json::to_string(&requests[0]).unwrap(),
            &serde_json::to_string(&legacy).unwrap(),
        );
        // The log grew append-only: prefix intact, assistant reply at tail.
        assert_eq!(sess.messages.len(), legacy.len() + 1);
        assert_eq!(sess.messages.as_slice()[..legacy.len()], legacy[..]);
    }

    #[tokio::test]
    async fn host_executor_missing_tool_records_error_result() {
        // Empty ToolSet -> "ghost" lookup fails with NotAvailable.
        let tools = Arc::new(ToolSet::new());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let mut call = text_block(0, "calling ghost");
        call.extend(tool_use_block(1, "t1", "ghost", r#"{}"#));
        call.extend(finish("tool_use"));
        let mut finish_call = text_block(0, "ok");
        finish_call.extend(finish("end_turn"));

        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call, finish_call])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(content.starts_with("Error:"));
                assert_eq!(*is_error, Some(true));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    // === plan approval ends a Plan turn ====================================

    /// Stand-in for `exit_plan_mode`: the real tool lives in
    /// `codesmith-tool-impls`, which this crate cannot reach (it depends on the
    /// reverse direction). The stop decision reads only the call's name and its
    /// result, so a success-returning spec of the same name exercises the
    /// wiring exactly.
    struct PlanExitSpec;

    #[async_trait::async_trait]
    impl ToolSpec for PlanExitSpec {
        fn name(&self) -> &str {
            "exit_plan_mode"
        }
        fn description(&self) -> &str {
            "Stand-in for the plan-mode exit tool."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult::success("Exited plan mode."))
        }
    }

    /// An approved plan ends a Plan turn — the harness returns
    /// `PlanApproved` instead of asking the model for another step, whose
    /// registry (Plan) has no write tools to take it with. The Agent turn is
    /// the control: the same call there keeps its step, because that turn's
    /// toolset already has the write tools a plan approval is asking for.
    #[tokio::test]
    async fn approved_plan_stops_a_plan_turn() {
        /// One scripted round that calls the tool, then a second that must
        /// only run when the turn did not stop.
        fn rounds() -> Vec<Vec<StreamEvent>> {
            let mut call = text_block(0, "plan ready");
            call.extend(tool_use_block(1, "t1", "exit_plan_mode", r#"{}"#));
            call.extend(finish("tool_use"));
            let mut next = text_block(0, "implementing");
            next.extend(finish("end_turn"));
            vec![call, next]
        }

        async fn run_turn(mode: AppMode) -> (StopReason, Vec<Message>) {
            let tmp = tempdir().expect("tempdir");
            let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
            registry.register(Arc::new(PlanExitSpec));
            let tools = Arc::new(registry.to_framework_tool_set());
            let mut sess = fresh_session();
            let mut history = SessionChatHistory::new(&mut sess);
            let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
            let executor = HostAgentExecutor::new(
                Arc::new(MockLlm::new(rounds())),
                tools,
                callback,
                AgentExecutorConfig::default(),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .with_turn_mode(mode);
            let reason = executor
                .run(&mut history, "go".to_string())
                .await
                .expect("run");
            drop(history);
            (reason, sess.messages.to_vec())
        }

        let (plan_reason, plan_messages) = run_turn(AppMode::Plan).await;
        assert_eq!(plan_reason, StopReason::PlanApproved);
        assert!(
            !plan_messages.iter().any(|message| message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Text { text, .. } if text == "implementing"))),
            "the second model step must not run: {:?}",
            plan_messages
        );

        let (agent_reason, agent_messages) = run_turn(AppMode::Agent).await;
        assert_eq!(
            agent_reason,
            StopReason::NoToolCalls,
            "an Agent turn keeps its step — it already has the write tools"
        );
        assert!(
            agent_messages.iter().any(|message| message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Text { text, .. } if text == "implementing"))),
            "the Agent turn continues to the next model step"
        );
    }

    /// Plan mode's execution gate, for the axis the registry cannot cover: a
    /// plan session a *model* opens by itself. While it is active a
    /// workspace-writing tool is refused **without running**, and the refusal
    /// names the rule; clearing the flag (which `exit_plan_mode` does) makes the
    /// same call run again — the per-call read that lets an approved plan keep
    /// using the turn it was approved in.
    #[tokio::test]
    async fn plan_session_refuses_writes_without_running_them() {
        fn rounds() -> Vec<Vec<StreamEvent>> {
            let call = || {
                let mut call = text_block(0, "writing");
                call.extend(tool_use_block(1, "t1", "write_file", r#"{"path":"a.txt"}"#));
                call.extend(finish("tool_use"));
                let mut next = text_block(0, "done");
                next.extend(finish("end_turn"));
                vec![call, next]
            };
            // Three turns: one outside plan mode, one inside it, one after it
            // was cleared.
            [call(), call(), call()].concat()
        }

        let tmp = tempdir().expect("tempdir");
        let count = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(CountingWriteSpec {
            count: count.clone(),
        }));
        let tools = Arc::new(registry.to_framework_tool_set());
        let plan_state = crate::tool_state::plan_mode::new_shared_plan_mode_state();
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_approval, rx_approval) = approval_channel();
        // Turn 1 and turn 3 run the write (turn 2 is refused by the plan
        // gate before approval); one pre-sent approval per execution.
        for _ in 0..2 {
            tx_approval
                .send(ApprovalDecision::Approved {
                    id: "t1".to_string(),
                })
                .await
                .unwrap();
        }
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(rounds())),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            Some(rx_approval),
            None,
            None,
            None,
            None,
            None,
        )
        .with_plan_mode_state(Some(plan_state.clone()));
        let runs = |count: &Arc<std::sync::atomic::AtomicU32>| {
            count.load(std::sync::atomic::Ordering::SeqCst)
        };

        // No plan session: the write runs — the control that the gate is not
        // simply refusing every call.
        assert!(!plan_state.lock().await.active);
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(runs(&count), 1, "the write must run outside plan mode");

        // A plan session is open: the same call is refused and the tool never
        // sees it.
        plan_state.lock().await.active = true;
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(runs(&count), 1, "a refused write must not reach the tool");
        let refusal = sess
            .messages
            .to_vec()
            .iter()
            .find_map(|message| {
                message.content.iter().find_map(|block| match block {
                    ContentBlock::ToolResult {
                        content, is_error, ..
                    } => Some((content.clone(), *is_error)),
                    _ => None,
                })
            })
            .expect("the refusal is fed back to the model");
        assert_eq!(refusal.1, Some(true), "the model must see a failed call");
        assert!(refusal.0.contains("Plan mode is active"), "{}", refusal.0);

        // Cleared (as `exit_plan_mode` does): the write runs again, in the same
        // executor — the gate is read per call, not per turn.
        plan_state.lock().await.active = false;
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let _ = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(
            runs(&count),
            2,
            "an exited plan session restores the tool inside the same turn loop"
        );
    }

    // === Plan-mode runtime reminder (seam 1) ===============================

    /// Helper: does any transcript message carry `kind="<kind>"`?
    fn has_runtime_note(sess: &Session, kind: &str) -> bool {
        let needle = format!("kind=\"{kind}\"");
        sess.messages.iter().any(|message| {
            message.content.iter().any(
                |block| matches!(block, ContentBlock::Text { text, .. } if text.contains(&needle)),
            )
        })
    }

    fn count_runtime_notes(sess: &Session, kind: &str) -> usize {
        let needle = format!("kind=\"{kind}\"");
        sess.messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter(
                |block| matches!(block, ContentBlock::Text { text, .. } if text.contains(&needle)),
            )
            .count()
    }

    /// The plan contract has to be in recent context, not only in the pinned
    /// mode prompt: a Plan turn carries the full reminder as a runtime note
    /// before its first request, and the model actually sees it there.
    #[tokio::test]
    async fn plan_turn_injects_the_reminder_before_its_first_request() {
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mut call = text_block(0, "mapping the repo");
        call.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_turn_mode(AppMode::Plan);

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let reason = executor
            .run(&mut history, "investigate three modules".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // [user prompt, plan reminder, assistant]
        assert_eq!(history.len(), 3);
        assert_eq!(sess.messages[1].role.as_str(), "user");
        let ContentBlock::Text { text, .. } = &sess.messages[1].content[0] else {
            panic!("expected a text block, got {:?}", sess.messages[1]);
        };
        assert!(text.contains("kind=\"plan_mode\""), "{text}");
        assert!(
            text.contains("### Phase 1: Initial Understanding"),
            "{text}"
        );
        // No request catalog is wired in this harness, so the surface cannot
        // carry `agent_open` — the note must not mandate a call the model
        // cannot make.
        assert!(!text.contains("agent_open"), "{text}");

        // The first request carried it — the note is not merely in the store.
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        let seen = requests[0].iter().any(|message| {
            message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Text { text, .. } if text.contains("kind=\"plan_mode\"")))
        });
        assert!(seen, "request 1 must carry the reminder: {requests:?}");
    }

    /// The fan-out mandate renders the configured cap, and only when the
    /// request surface carries `agent_open` — the setting alone must not
    /// promise children the model cannot open.
    #[tokio::test]
    async fn plan_reminder_renders_the_configured_cap_when_the_surface_carries_agent_open() {
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mut call = text_block(0, "mapping the repo");
        call.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_turn_mode(AppMode::Plan)
        .with_subagent_cap(10)
        .with_request_catalog(Some(Arc::new(vec![crate::models::Tool {
            tool_type: Some("custom".to_string()),
            name: crate::engine::plan_reminder::AGENT_OPEN_TOOL_NAME.to_string(),
            description: String::new(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: None,
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
            cache_control: None,
        }])));

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let reason = executor
            .run(&mut history, "investigate three modules".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let ContentBlock::Text { text, .. } = &sess.messages[1].content[0] else {
            panic!("expected a text block, got {:?}", sess.messages[1]);
        };
        assert!(text.contains("kind=\"plan_mode\""), "{text}");
        assert!(
            text.contains("up to 10 `explore` agents IN PARALLEL"),
            "{text}"
        );
        assert!(
            text.contains("Critical: in this phase you should only use the `explore`"),
            "{text}"
        );
        assert!(text.contains("do not fan it out"), "{text}");
    }

    /// The reminder is plan-scoped: an Agent turn owes nothing, and a live
    /// model-opened plan session (`enter_plan_mode`) is enough to bind it
    /// even while the mode is still Agent.
    #[tokio::test]
    async fn agent_turn_carries_no_plan_reminder_and_a_live_session_does() {
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let rounds = || {
            let mut call = text_block(0, "ok");
            call.extend(finish("end_turn"));
            call
        };
        let mock = Arc::new(MockLlm::new(vec![rounds(), rounds()]));
        let plan_state = crate::tool_state::plan_mode::new_shared_plan_mode_state();
        let executor = HostAgentExecutor::new(
            mock,
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_turn_mode(AppMode::Agent)
        .with_plan_mode_state(Some(plan_state.clone()));

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        executor
            .run(&mut history, "ordinary work".to_string())
            .await
            .expect("run");
        assert!(
            !has_runtime_note(&sess, "plan_mode"),
            "an Agent turn must not carry the plan reminder"
        );

        plan_state.lock().await.active = true;
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        executor
            .run(&mut history, "opened a plan session".to_string())
            .await
            .expect("run");
        assert!(
            has_runtime_note(&sess, "plan_mode"),
            "a live plan session binds the reminder inside an Agent-mode turn"
        );
    }

    /// Leaving plan mode gets one exit note — the user-switch route has no
    /// other signal — and never a second.
    #[tokio::test]
    async fn leaving_plan_mode_notes_the_exit_once() {
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let rounds = || {
            let mut call = text_block(0, "ok");
            call.extend(finish("end_turn"));
            call
        };
        let mock = Arc::new(MockLlm::new(vec![rounds(), rounds()]));
        let executor = HostAgentExecutor::new(
            mock,
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_turn_mode(AppMode::Agent);

        // A transcript that ran under plan mode: user turn + the reminder.
        let mut sess = fresh_session();
        sess.add_message(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: "plan the migration".to_string(),
                cache_control: None,
            }],
        });
        sess.add_message(crate::engine::plan_reminder::plan_reminder_runtime_message(
            crate::engine::plan_reminder::PlanReminder::Full,
            None,
        ));
        {
            let mut history = SessionChatHistory::new(&mut sess);
            executor
                .run(&mut history, "now implement it".to_string())
                .await
                .expect("run");
        }
        assert_eq!(
            count_runtime_notes(&sess, "plan_mode_exit"),
            1,
            "leaving plan mode owes exactly one exit note"
        );

        {
            let mut history = SessionChatHistory::new(&mut sess);
            executor
                .run(&mut history, "continue".to_string())
                .await
                .expect("run");
        }
        assert_eq!(
            count_runtime_notes(&sess, "plan_mode_exit"),
            1,
            "the exit note is one-shot"
        );
    }

    // === P0-2: tool calls truncated by the output limit ====================

    /// Helper: executor wiring with a counting echo tool — returns the
    /// executor, the run counter, and the workspace stamp for result
    /// assertions.
    fn executor_with_counting_echo(
        rounds: Vec<Vec<StreamEvent>>,
    ) -> (HostAgentExecutor, Arc<Mutex<usize>>, String) {
        let tmp = tempdir().expect("tempdir");
        let workspace_stamp = tmp.path().display().to_string();
        let runs = Arc::new(Mutex::new(0usize));
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(CountingEchoSpec { runs: runs.clone() }));
        let tools = Arc::new(registry.to_framework_tool_set());
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(rounds)),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        (executor, runs, workspace_stamp)
    }

    /// P0-2: a tool call whose argument JSON was cut off by the output limit
    /// (`stop_reason=length`, buffer unparseable) must NOT execute — not via
    /// the repair ladder, not with a null/empty stand-in. It is refused with
    /// an explicit re-send feedback, and a re-sent complete call on the next
    /// step executes normally (upstream v0.9.13 #5986 semantics).
    #[tokio::test]
    async fn host_executor_truncated_tool_call_refused_with_resend_feedback() {
        // Round 1: cut off mid-argument + output-limit stop.
        let mut truncated = text_block(0, "cut off");
        truncated.extend(truncated_tool_use_block(
            1,
            "t1",
            "echo",
            r#"{"text": "hel"#,
        ));
        truncated.extend(finish("length"));
        // Round 2: the model re-sends the call complete; Round 3 ends the run.
        let mut resent = text_block(0, "again");
        resent.extend(tool_use_block(1, "t2", "echo", r#"{"text": "hello"}"#));
        resent.extend(finish("tool_use"));
        let mut done = text_block(0, "done");
        done.extend(finish("end_turn"));

        let (executor, runs, _stamp) = executor_with_counting_echo(vec![truncated, resent, done]);
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The truncated fragment never reached the tool — only the re-send ran.
        assert_eq!(
            *runs.lock().unwrap(),
            1,
            "truncated call must not execute; only the re-sent call may"
        );

        // The feedback for t1 is an explicit refusal + re-send request.
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert_eq!(*is_error, Some(true));
                assert!(
                    content.contains("NOT executed"),
                    "refusal must say the call was not executed: {content}"
                );
                assert!(
                    content.contains("stop_reason=length"),
                    "refusal must name the stop reason: {content}"
                );
                assert!(
                    content.contains("re-send the complete tool call"),
                    "refusal must ask for a complete re-send: {content}"
                );
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
        // The re-sent call executed normally.
        match &sess.messages[4].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert_eq!(*is_error, Some(false));
                assert!(
                    content.ends_with("|hello"),
                    "re-sent call should have echoed: {content}"
                );
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    /// P0-2 scope check: only the *truncated* call is refused. A call whose
    /// arguments parsed completely was fully received, so it executes
    /// normally even on a turn that ended at the output limit.
    #[tokio::test]
    async fn host_executor_complete_call_in_truncated_turn_still_executes() {
        let mut call = text_block(0, "complete call");
        call.extend(tool_use_block(1, "t1", "echo", r#"{"text": "hello"}"#));
        call.extend(finish("length"));
        let mut done = text_block(0, "done");
        done.extend(finish("end_turn"));

        let (executor, runs, _stamp) = executor_with_counting_echo(vec![call, done]);
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        assert_eq!(*runs.lock().unwrap(), 1, "complete call must execute");
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert_eq!(*is_error, Some(false));
                assert!(
                    content.ends_with("|hello"),
                    "complete call should have echoed: {content}"
                );
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    /// P0-2 regression pin: without an output-limit stop reason, an
    /// unparseable argument buffer keeps its legacy dispatch (the tool runs
    /// with whatever the strict parse produced — here `null`, so the lenient
    /// echo executes with no fields). The truncation gate must not widen
    /// beyond `length`/`max_tokens` turns.
    #[tokio::test]
    async fn host_executor_unparseable_args_without_length_stop_keeps_legacy_dispatch() {
        let mut call = text_block(0, "garbage args, normal stop");
        call.extend(truncated_tool_use_block(
            1,
            "t1",
            "echo",
            r#"{"text": "hel"#,
        ));
        call.extend(finish("end_turn"));

        let (executor, runs, stamp) = executor_with_counting_echo(vec![call]);
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        assert_eq!(*runs.lock().unwrap(), 1, "legacy path still dispatches");
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert_eq!(*is_error, Some(false));
                assert_eq!(
                    content,
                    &format!("{stamp}|"),
                    "legacy dispatch runs the tool with the null-input stand-in"
                );
                assert!(
                    !content.contains("NOT executed"),
                    "no truncation refusal without an output-limit stop reason"
                );
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn host_executor_exhausts_steps() {
        // Mock always returns a tool call -> hits MaxSteps.
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let make_call = || {
            let mut c = text_block(0, "looping");
            c.extend(tool_use_block(1, "t1", "echo", r#"{"text":"x"}"#));
            c.extend(finish("tool_use"));
            c
        };

        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![make_call(), make_call(), make_call()])),
            tools,
            callback,
            AgentExecutorConfig {
                max_steps: 2,
                ..AgentExecutorConfig::default()
            },
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::MaxSteps);
        // user + (assistant + toolresult) x2 = 1 + 2*2 = 5
        assert_eq!(history.len(), 5);
    }

    // === loop-guard (seam 3 + 4) ===========================================

    #[tokio::test]
    async fn loop_guard_blocks_third_identical_call() {
        let tmp = tempdir().expect("tempdir");
        let workspace_stamp = tmp.path().display().to_string();
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Three identical echo calls, then a text-only turn that ends the run.
        let call = || {
            let mut c = text_block(0, "again");
            c.extend(tool_use_block(1, "t1", "echo", r#"{"text":"x"}"#));
            c.extend(finish("tool_use"));
            c
        };
        let mut done = text_block(0, "done");
        done.extend(finish("end_turn"));

        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call(), call(), call(), done])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // [user, asst, tr(echo), asst, tr(echo), asst, tr(block), asst] = 8.
        assert_eq!(history.len(), 8);

        // First two tool results are real echo output (workspace-stamped) —
        // proof the tool actually ran twice.
        for &idx in &[2usize, 4] {
            match &sess.messages[idx].content[0] {
                ContentBlock::ToolResult {
                    content, is_error, ..
                } => {
                    assert!(
                        content.starts_with(&workspace_stamp),
                        "echo ran at msg[{idx}]: {content}"
                    );
                    assert_eq!(*is_error, Some(false));
                }
                other => panic!("msg[{idx}] not ToolResult: {other:?}"),
            }
        }
        // Third is the loop-guard block — echo did NOT run, error, block message.
        match &sess.messages[6].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(
                    !content.starts_with(&workspace_stamp),
                    "echo must not run on the blocked call: {content}"
                );
                assert!(
                    content.contains("already been made 3 times"),
                    "block message: {content}"
                );
                assert_eq!(*is_error, Some(true));
            }
            other => panic!("msg[6] not ToolResult: {other:?}"),
        }
    }

    #[tokio::test]
    async fn loop_guard_warns_at_three_failures() {
        // No tools registered — every tool call hits "ghost" (NotAvailable),
        // which counts as a failure for the loop-guard.
        let tools = Arc::new(ToolSet::new());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Vary the args each call so `record_attempt` (keyed on name+args) never
        // blocks; `record_outcome` is keyed on name only, so failures still
        // accumulate toward the warn threshold (3).
        let failing = |n: u64| {
            let mut c = text_block(0, "trying");
            c.extend(tool_use_block(1, "t1", "ghost", &format!(r#"{{"n":{n}}}"#)));
            c.extend(finish("tool_use"));
            c
        };
        let mut done = text_block(0, "done");
        done.extend(finish("end_turn"));

        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![failing(1), failing(2), failing(3), done])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let events = drain(&mut rx);
        let warned = events.iter().any(|e| {
            matches!(
                e,
                Event::Status { message } if message.contains("failed 3 consecutive times")
            )
        });
        assert!(warned, "expected a warn status event, got: {events:?}");
    }

    #[tokio::test]
    async fn loop_guard_halts_after_eight_failures() {
        let tools = Arc::new(ToolSet::new()); // ghost

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let failing = |n: u64| {
            let mut c = text_block(0, "trying");
            c.extend(tool_use_block(1, "t1", "ghost", &format!(r#"{{"n":{n}}}"#)));
            c.extend(finish("tool_use"));
            c
        };
        // 8 distinct-arg failures → the 8th triggers Halt.
        let calls: Vec<Vec<StreamEvent>> = (1..=8).map(failing).collect();

        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(calls)),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        let msg = match reason {
            StopReason::Error(m) => m,
            other => panic!("expected Error, got {other:?}"),
        };
        assert!(
            msg.contains("failed 8 consecutive times"),
            "halt message: {msg}"
        );

        let events = drain(&mut rx);
        let halted = events.iter().any(|e| {
            matches!(
                e,
                Event::Status { message } if message.contains("failed 8 consecutive times")
            )
        });
        assert!(halted, "expected a halt status event, got: {events:?}");
    }

    // === LSP flush (seam 1 + 3) ==========================================

    /// Helper: does any message in `sess` carry a `<diagnostics` text block?
    fn has_diagnostics_msg(sess: &Session) -> bool {
        sess.messages.iter().any(|m| {
            m.content.iter().any(
                |b| matches!(b, ContentBlock::Text { text, .. } if text.contains("<diagnostics")),
            )
        })
    }

    #[tokio::test]
    async fn lsp_collect_then_flush_feeds_model() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EditSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let fake = FakeLsp::returning(error_diag_block("foo.rs", 12, 8, "missing semicolon"));
        let probe = LspProbe::new(fake.clone(), tmp.path().to_path_buf());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Call 1: edit_file -> tool_use (collect probes LSP). Call 2: text -> end.
        let mut call1 = text_block(0, "editing");
        call1.extend(tool_use_block(1, "t1", "edit_file", r#"{"path":"foo.rs"}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let mock = Arc::new(MockLlm::new(vec![call1, call2]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            Some(probe),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "edit foo.rs".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // [user, asst(text+tooluse), user(toolresult), user(<diagnostics>), asst]
        assert_eq!(history.len(), 5);
        assert_eq!(sess.messages[3].role.as_str(), "user");
        match &sess.messages[3].content[0] {
            ContentBlock::Text { text, .. } => {
                assert!(text.contains("<diagnostics"), "rendered block: {text}");
                assert!(text.contains("missing semicolon"));
                assert!(text.contains("foo.rs"));
            }
            other => panic!("expected diagnostics Text block, got {other:?}"),
        }

        // The model actually saw it — call2's request snapshot included it.
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 2);
        let saw_diag = reqs[1].iter().any(|m| {
            m.content.iter().any(
                |b| matches!(b, ContentBlock::Text { text, .. } if text.contains("<diagnostics")),
            )
        });
        assert!(saw_diag, "call2 request must include diagnostics: {reqs:?}");

        // Probed once, for the edited file (relativized to the workspace).
        assert_eq!(fake.calls().len(), 1);
        assert!(
            fake.calls()[0].0.ends_with("foo.rs"),
            "probed path: {:?}",
            fake.calls()[0].0
        );
    }

    #[tokio::test]
    async fn lsp_disabled_skips_collect() {
        // Unit check of the master-switch gate inside `collect_lsp_diagnostics`.
        let fake = FakeLsp::disabled();
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![])),
            Arc::new(ToolSet::new()),
            Arc::new(codesmith_agent::callback::NoopCallback),
            AgentExecutorConfig::default(),
            None,
            Some(LspProbe::new(fake.clone(), PathBuf::from("/tmp/ws"))),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        executor
            .collect_lsp_diagnostics("edit_file", &serde_json::json!({"path":"foo.rs"}))
            .await;
        assert!(
            fake.calls().is_empty(),
            "disabled LSP must not be probed: {:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn lsp_skips_non_edit_tool() {
        // Non-edit tool name → no path derivation → no probe.
        let fake = FakeLsp::returning(error_diag_block("foo.rs", 1, 1, "x"));
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![])),
            Arc::new(ToolSet::new()),
            Arc::new(codesmith_agent::callback::NoopCallback),
            AgentExecutorConfig::default(),
            None,
            Some(LspProbe::new(fake.clone(), PathBuf::from("/tmp/ws"))),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        executor
            .collect_lsp_diagnostics("echo", &serde_json::json!({"text":"hi"}))
            .await;
        assert!(
            fake.calls().is_empty(),
            "non-edit tool must not probe LSP: {:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn lsp_skips_failed_edit() {
        // The loop's success gate (r.success) must skip collect on a failed edit.
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(FailingEditSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let fake = FakeLsp::returning(error_diag_block("foo.rs", 1, 1, "stale"));
        let probe = LspProbe::new(fake.clone(), tmp.path().to_path_buf());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let mut call1 = text_block(0, "editing");
        call1.extend(tool_use_block(1, "t1", "edit_file", r#"{"path":"foo.rs"}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call1, call2])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            Some(probe),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "edit foo.rs".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert!(
            fake.calls().is_empty(),
            "failed edit must not probe LSP: {:?}",
            fake.calls()
        );
        assert!(
            !has_diagnostics_msg(&sess),
            "no diagnostics message expected"
        );
    }

    #[tokio::test]
    async fn lsp_apply_patch_paths_deferred() {
        // apply_patch path derivation is deferred (needs HostServices) — collect
        // must not probe even though config is enabled. Pins the gap; flips when
        // the executor later wires a real HostServices.
        let fake = FakeLsp::returning(error_diag_block("a.rs", 1, 1, "x"));
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![])),
            Arc::new(ToolSet::new()),
            Arc::new(codesmith_agent::callback::NoopCallback),
            AgentExecutorConfig::default(),
            None,
            Some(LspProbe::new(fake.clone(), PathBuf::from("/tmp/ws"))),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        executor
            .collect_lsp_diagnostics("apply_patch", &serde_json::json!({"patch":"x"}))
            .await;
        assert!(
            fake.calls().is_empty(),
            "apply_patch must not probe LSP yet: {:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn lsp_cross_turn_persistence_via_shared_state() {
        // THE interior-mutability proof: `pending_lsp_blocks` (Arc<Mutex<Vec>>)
        // persists across `run()` calls on the SAME executor. run1 edits then hits
        // MaxSteps (max_steps:1) before flushing, leaving pending non-empty; run2
        // on a fresh session flushes those leftovers into its first request.
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EditSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let fake = FakeLsp::returning(error_diag_block("foo.rs", 12, 8, "missing semicolon"));
        let probe = LspProbe::new(fake.clone(), tmp.path().to_path_buf());

        let mock = Arc::new(MockLlm::new(vec![
            // run1: edit -> tool_use (then MaxSteps halts before a 2nd request).
            {
                let mut c = text_block(0, "editing");
                c.extend(tool_use_block(1, "t1", "edit_file", r#"{"path":"foo.rs"}"#));
                c.extend(finish("tool_use"));
                c
            },
            // run2: text-only -> end (NoToolCalls).
            {
                let mut c = text_block(0, "ok");
                c.extend(finish("end_turn"));
                c
            },
        ]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            Arc::new(codesmith_agent::callback::NoopCallback),
            AgentExecutorConfig {
                max_steps: 1,
                ..AgentExecutorConfig::default()
            },
            None,
            Some(probe),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        // Run 1: edits foo.rs (collect pushes to pending), then MaxSteps halts
        // before the next step's flush (the max_steps bail precedes the flush
        // seam), so pending carries over.
        let mut sess_a = fresh_session();
        let mut history_a = SessionChatHistory::new(&mut sess_a);
        let reason = executor
            .run(&mut history_a, "edit foo.rs".to_string())
            .await
            .expect("run1");
        assert_eq!(reason, StopReason::MaxSteps);
        assert!(
            !has_diagnostics_msg(&sess_a),
            "run1 must not flush before MaxSteps"
        );

        // Run 2: SAME executor, FRESH session. The first pre-request flush must
        // drain run1's leftover pending into run2's transcript — impossible with
        // a per-run local Vec; proves the Arc<Mutex<Vec>> persists across runs.
        let mut sess_b = fresh_session();
        let mut history_b = SessionChatHistory::new(&mut sess_b);
        let reason = executor
            .run(&mut history_b, "next turn".to_string())
            .await
            .expect("run2");
        assert_eq!(reason, StopReason::NoToolCalls);

        // sess_b: [user_text, <diagnostics flush>, asst] — from run1's edit.
        assert_eq!(history_b.len(), 3);
        assert_eq!(sess_b.messages[1].role.as_str(), "user");
        match &sess_b.messages[1].content[0] {
            ContentBlock::Text { text, .. } => {
                assert!(text.contains("<diagnostics"), "flush block: {text}");
                assert!(text.contains("missing semicolon"));
            }
            other => panic!("expected diagnostics flush msg, got {other:?}"),
        }
        // And the model saw it in run2's (only) request.
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 2, "run1 + run2 each fired one request");
        let saw = reqs[1].iter().any(|m| {
            m.content.iter().any(
                |b| matches!(b, ContentBlock::Text { text, .. } if text.contains("<diagnostics")),
            )
        });
        assert!(
            saw,
            "run2 request must include leftover diagnostics: {reqs:?}"
        );
    }

    // === transparent-retry (seam 2) =======================================
    //
    // The production the retired turn handler silently re-issues a request when
    // the chunked-transfer stream dies mid-flight before any content was
    // committed (the #103 "stream died with nothing" retry).
    // `HostAgentExecutor` absorbs that at the (2) post-stream seam:
    // `accumulate_stream` returns `Err` on the first erroring stream item
    // (dropping any partial blocks — so an `Err` means "no actionable content
    // committed"), and the executor re-sends the same request up to
    // `MAX_STREAM_RETRIES` (3) times before propagating the failure. A healthy
    // round resets the budget. (Cancel-token short-circuit is absorbed ✅ —
    // Checkpoints B/C/D wired per the module doc; the bounded budget can't
    // loop forever.)

    /// All `Event::Status` messages drained from `rx`, in arrival order.
    fn statuses(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::Status { message } => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn transparent_retry_recovers_after_stream_error() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // First round: stream dies mid-flight (no content). Second round: a
        // clean text+end_turn turn that ends the run.
        let mut ok = text_block(0, "recovered");
        ok.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::with_rounds(vec![
            MockRound::StreamErr("connection reset".into()),
            MockRound::Events(ok),
        ]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run should recover via transparent retry");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The request was issued twice: the failed attempt + the retry.
        assert_eq!(mock.requests().len(), 2, "initial attempt + one retry");

        // A status surfaced the retry, and no partial assistant message was
        // committed before the retry (only the seed user + the recovered turn).
        let msgs = statuses(&drain(&mut rx));
        assert!(
            msgs.iter().any(|m| m.contains("retrying (1/3")),
            "expected a retry status, got: {msgs:?}"
        );
        assert_eq!(history.len(), 2, "[user, assistant(text recovered)]");
    }

    #[tokio::test]
    async fn transparent_retry_exhausts_budget_then_fails() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Four consecutive stream deaths — budget is 3 retries (4 attempts).
        let mock = Arc::new(MockLlm::with_rounds(vec![
            MockRound::StreamErr("die 1".into()),
            MockRound::StreamErr("die 2".into()),
            MockRound::StreamErr("die 3".into()),
            MockRound::StreamErr("die 4".into()),
        ]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let err = executor
            .run(&mut history, "go".to_string())
            .await
            .expect_err("budget exhausted should surface the failure");

        // 1 initial attempt + 3 retries = 4 create_message_stream calls.
        assert_eq!(mock.requests().len(), 4, "initial + 3 retries");
        assert!(
            err.to_string().contains("die 4"),
            "last attempt's error should propagate: {err}"
        );

        // Three retry statuses (1/3, 2/3, 3/3) — the 4th attempt fails outright.
        let msgs = statuses(&drain(&mut rx));
        assert_eq!(msgs.len(), 3, "one status per retry: {msgs:?}");
        assert!(msgs[0].contains("1/3"), "{}", msgs[0]);
        assert!(msgs[1].contains("2/3"), "{}", msgs[1]);
        assert!(msgs[2].contains("3/3"), "{}", msgs[2]);
        // No assistant turn was committed — only the seed user message.
        assert_eq!(history.len(), 1);
    }

    #[tokio::test]
    async fn transparent_retry_resets_budget_across_steps() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Step 1: die then recover (text + tool_use(echo)); Step 2: die then
        // recover (text + end_turn). Both steps retry exactly once — proving
        // the budget reset between steps (else step 2's retry would be 2/3).
        let mut step1 = text_block(0, "step one");
        step1.extend(tool_use_block(1, "t1", "echo", r#"{"text":"a"}"#));
        step1.extend(finish("tool_use"));
        let mut step2 = text_block(0, "done");
        step2.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::with_rounds(vec![
            MockRound::StreamErr("die s1".into()),
            MockRound::Events(step1),
            MockRound::StreamErr("die s2".into()),
            MockRound::Events(step2),
        ]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // 2 calls per step (die + retry) = 4 total.
        assert_eq!(mock.requests().len(), 4, "die+recover per step");

        // Both retry statuses numbered 1/3 — the budget reset between steps.
        let msgs = statuses(&drain(&mut rx));
        assert_eq!(msgs.len(), 2, "one retry per step: {msgs:?}");
        assert!(
            msgs.iter().all(|m| m.contains("retrying (1/3")),
            "both steps' first retry must be 1/3 (budget reset): {msgs:?}"
        );
    }

    #[tokio::test]
    async fn transparent_retry_skips_clean_empty_stream() {
        // A stream that completes cleanly (P0-3: WITH a termination proof —
        // `MessageStop`) but produced no content blocks is NOT a "stream
        // died" situation. The executor must not retry it — it surfaces
        // NoToolCalls. (A proof-less empty stream, by contrast, now retries —
        // see `unproven_stream_end_without_message_stop_is_retried` in
        // `turn::stream`.)
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let mock = Arc::new(MockLlm::with_rounds(vec![MockRound::Events(vec![
            StreamEvent::MessageStop,
        ])]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Exactly one request — no retry on a clean (error-free) empty stream.
        assert_eq!(
            mock.requests().len(),
            1,
            "clean empty stream must not retry"
        );
        // An empty stream is `!has_sendable` → the thinking-only guardrail
        // (issue #1727, slice 39 §E) emits its status at the clean tail
        // (faithful to production's `thinking_only_no_sendable =
        // !has_sendable_assistant_content`, whose comment explicitly covers
        // "empty content, no tool calls"). No *retry* status is emitted —
        // the single status is the thinking-only one.
        let status_msgs = statuses(&drain(&mut rx));
        assert_eq!(
            status_msgs.len(),
            1,
            "one thinking-only status (no retry status): {status_msgs:?}"
        );
        assert!(
            status_msgs[0].contains("reasoning but no answer"),
            "the status is the thinking-only one: {status_msgs:?}"
        );
    }

    // === P0-1: stream idle watchdog ======================================
    //
    // A silent stall (connection open, data flow stopped) is the one stream
    // failure no per-request timeout catches. With the watchdog bound, the
    // stall aborts into the ordinary `Empty` (retry) / `Partial` (surface)
    // arms — recovery flows through the existing transparent-retry machinery.

    /// A never-yielding stall with the watchdog bound retries transparently
    /// (the `Empty` arm: no content billed, nothing shown) and the follow-up
    /// round completes the turn.
    #[tokio::test]
    async fn idle_watchdog_recovers_after_silent_stall() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Round 1: the stream opens then never yields. Round 2: a clean
        // text+end_turn turn that ends the run.
        let mut ok = text_block(0, "recovered from stall");
        ok.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::with_rounds(vec![
            MockRound::Stall,
            MockRound::Events(ok),
        ]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_stream_idle_timeout(Some(std::time::Duration::from_millis(50)));

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run should recover via transparent retry");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The stalled attempt + the retry.
        assert_eq!(mock.requests().len(), 2, "stall + one retry");

        // The retry surfaced as a status (transparent to the transcript).
        let msgs = statuses(&drain(&mut rx));
        assert!(
            msgs.iter().any(|m| m.contains("retrying (1/3")),
            "expected a retry status, got: {msgs:?}"
        );
        assert_eq!(history.len(), 2, "[user, assistant(text recovered)]");
    }

    /// A stall *after* content was produced aborts into the `Partial` arm:
    /// the received text is surfaced, no retry (the model has billed for
    /// output; retrying would double-bill).
    #[tokio::test]
    async fn idle_watchdog_surfaces_partial_after_stall() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Text deltas arrive, then the stream falls silent mid-flight (no
        // MessageStop).
        let partial = text_block(0, "half an answer");
        let mock = Arc::new(MockLlm::with_rounds(vec![MockRound::StallAfter(partial)]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_stream_idle_timeout(Some(std::time::Duration::from_millis(50)));

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run should surface the partial content");
        assert_eq!(reason, StopReason::NoToolCalls);

        // No retry — exactly one request, and the partial assistant message
        // was committed.
        assert_eq!(mock.requests().len(), 1, "partial content is not retried");
        assert_eq!(history.len(), 2, "[user, assistant(text half an answer)]");
        let msgs = statuses(&drain(&mut rx));
        assert!(
            msgs.iter()
                .any(|m| m.contains("Stream interrupted after partial content")),
            "expected a partial-surfacing status, got: {msgs:?}"
        );
    }

    /// Budget exhaustion on repeated stalls surfaces the stall error (with
    /// the classifier-matching "timeout" wording), not a hang.
    #[tokio::test]
    async fn idle_watchdog_exhausts_budget_then_fails() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, _rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Four consecutive stalls — budget is 3 retries (4 attempts).
        let mock = Arc::new(MockLlm::with_rounds(vec![
            MockRound::Stall,
            MockRound::Stall,
            MockRound::Stall,
            MockRound::Stall,
        ]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_stream_idle_timeout(Some(std::time::Duration::from_millis(30)));

        let err = executor
            .run(&mut history, "go".to_string())
            .await
            .expect_err("budget exhausted should surface the stall");
        assert!(
            err.to_string().contains("stream idle timeout"),
            "error should name the idle timeout: {err}"
        );
        assert_eq!(mock.requests().len(), 4, "initial + 3 retries");
    }

    /// Commit boundary (P0-1 adaptive-retry hardening): a stream that opens
    /// a text block but dies before any non-empty delta has committed nothing
    /// user-visible — the abort lands in the `Empty` arm and the round is
    /// retried transparently. (The old boundary flipped on the first
    /// non-`MessageStart` event, so a bare `ContentBlockStart` followed by
    /// silence surfaced as `Partial`: an empty block, never retried.)
    #[tokio::test]
    async fn idle_watchdog_retries_after_block_start_only_stall() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Round 1: a text block starts, then the stream falls silent before
        // any delta arrives. Round 2: a healthy answer.
        let stalled = vec![StreamEvent::ContentBlockStart {
            index: 0,
            content_block: ContentBlockStart::Text {
                text: String::new(),
            },
        }];
        let mut healthy = text_block(0, "recovered");
        healthy.extend(finish("end"));
        let mock = Arc::new(MockLlm::with_rounds(vec![
            MockRound::StallAfter(stalled),
            MockRound::Events(healthy),
        ]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_stream_idle_timeout(Some(std::time::Duration::from_millis(50)));

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("block-start-only stall is retried, not surfaced");
        assert_eq!(reason, StopReason::NoToolCalls);

        assert_eq!(mock.requests().len(), 2, "stall + one retry");
        let msgs = statuses(&drain(&mut rx));
        assert!(
            msgs.iter().any(|m| m.contains("retrying (1/3")),
            "expected a retry status, got: {msgs:?}"
        );
        assert_eq!(history.len(), 2, "[user, assistant(text recovered)]");
    }

    /// The `Empty` arm classifies before spending retry budget: an auth
    /// failure is deterministic — every retry re-fails identically — so it
    /// surfaces immediately with exactly one request (previously it burned
    /// all 3 retries before failing).
    #[tokio::test]
    async fn auth_rejected_empty_stream_is_not_retried() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, _rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let mock = Arc::new(MockLlm::with_rounds(vec![MockRound::StreamErr(
            "401 Unauthorized: invalid API key".to_string(),
        )]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let err = executor
            .run(&mut history, "go".to_string())
            .await
            .expect_err("auth failure must surface");
        assert!(
            err.to_string().contains("Unauthorized"),
            "error should carry the provider message: {err}"
        );
        assert_eq!(
            mock.requests().len(),
            1,
            "auth failures must not be retried"
        );
    }

    /// Adaptive idle window: with a nonzero increment, retry #2's watchdog
    /// window is `base + increment`, so the second stall must wait out the
    /// widened window — the total elapsed time betrays a fixed window.
    #[tokio::test]
    async fn idle_watchdog_widens_window_per_retry() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, _rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let base = std::time::Duration::from_millis(20);
        let increment = std::time::Duration::from_millis(150);
        let mut healthy = text_block(0, "recovered");
        healthy.extend(finish("end"));
        let mock = Arc::new(MockLlm::with_rounds(vec![
            MockRound::Stall,
            MockRound::Stall,
            MockRound::Events(healthy),
        ]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_stream_idle_timeout(Some(base))
        .with_stream_idle_retry_increment(increment);

        let start = std::time::Instant::now();
        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("third attempt recovers");
        let elapsed = start.elapsed();
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.requests().len(), 3, "two stalls + one recovery");
        // Stall #1 waits out `base` (20ms); stall #2 waits out
        // `base + increment` (170ms). A fixed window would finish near 40ms.
        assert!(
            elapsed >= base + increment,
            "second stall must use the widened window: {elapsed:?}"
        );
    }

    // === P0-3: shadow-mode prefix stability ==============================

    /// `observe_prefix_stability` pins silently on first sight and emits
    /// `Event::PrefixCacheChange` on drift — no event on stable steps.
    #[tokio::test]
    async fn prefix_stability_observation_pins_then_emits_on_drift() {
        let tools = Arc::new(ToolSet::new());
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx, mut rx) = mpsc::channel(256);
        // The observation path never calls the LLM — a mock with no rounds
        // stands in for the client slot.
        let mock = Arc::new(MockLlm::with_rounds(vec![]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_prefix_stability(Some(std::sync::Arc::new(std::sync::Mutex::new(
            crate::prefix_cache::PrefixStabilityManager::new_unpinned(),
        ))));

        let freeze = |text: &str| {
            codesmith_session::zones::PinnedPrefix::new(
                Some(&SystemPrompt::Text(text.to_string())),
                vec![],
            )
            .freeze()
        };

        // Step 1: first check pins the baseline — no drift event.
        executor
            .observe_prefix_stability(&freeze("system v1"))
            .await;
        assert!(drain(&mut rx).is_empty(), "first check pins, no event");

        // Step 2: same prefix — stable, still no event.
        executor
            .observe_prefix_stability(&freeze("system v1"))
            .await;
        assert!(drain(&mut rx).is_empty(), "stable check emits nothing");

        // Step 3: drifted system prompt — one PrefixCacheChange event.
        executor
            .observe_prefix_stability(&freeze("system v2"))
            .await;
        let events = drain(&mut rx);
        let drift = events
            .iter()
            .find_map(|e| match e {
                Event::PrefixCacheChange {
                    description,
                    system_prompt_changed,
                    tools_changed,
                    changed,
                    ..
                } => Some((
                    description.clone(),
                    *system_prompt_changed,
                    *tools_changed,
                    *changed,
                )),
                _ => None,
            })
            .expect("drift should emit PrefixCacheChange");
        assert!(drift.0.contains("system prompt"), "{}", drift.0);
        assert!(drift.1, "system component changed");
        assert!(!drift.2, "tool set unchanged");
        assert!(drift.3, "changed = true");

        // Step 4: the manager re-pinned — the new prefix is the new baseline.
        executor
            .observe_prefix_stability(&freeze("system v2"))
            .await;
        assert!(
            drain(&mut rx).is_empty(),
            "re-pinned baseline emits nothing"
        );
    }

    /// Without the probe bound (embeds/tests default), the observation is a
    /// no-op — no events even on wild drift.
    #[tokio::test]
    async fn prefix_stability_observation_noop_without_probe() {
        let tools = Arc::new(ToolSet::new());
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx, mut rx) = mpsc::channel(256);
        let mock = Arc::new(MockLlm::with_rounds(vec![]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let freeze = |text: &str| {
            codesmith_session::zones::PinnedPrefix::new(
                Some(&SystemPrompt::Text(text.to_string())),
                vec![],
            )
            .freeze()
        };
        executor.observe_prefix_stability(&freeze("a")).await;
        executor.observe_prefix_stability(&freeze("b")).await;
        assert!(drain(&mut rx).is_empty(), "no probe ⇒ no events");
    }

    // === steer (seam 1) ==================================================
    //
    // The production the retired turn handler drains queued steer inputs at the
    // very top of each step (the retired turn handler) — before the LLM request
    // snapshot — so the user's in-flight text reaches the model this step.
    // `HostAgentExecutor` absorbs that at the (1) pre-request seam:
    // `drain_steers` does a non-blocking `try_recv` loop, trimming and pushing
    // each as a `user` message, emitting a status per accepted input. The
    // receiver is `Option<Arc<tokio::sync::Mutex<mpsc::Receiver<String>>>>` —
    // interior-mutable because `AgentExecutor::run` is `&self` while
    // `try_recv`/`recv` takes `&mut self`. The pre-request drain is absorbed
    // (seam 1, non-blocking `try_recv`); the post-stream resume / blocking
    // `recv().await` during the sub-agent hold are absorbed in the blocking-hold
    // slice (the `biased select!` steer arm).

    /// Create a steer channel pair: the sender for tests to enqueue steers, and
    /// the interior-mutable receiver the executor expects. Uses
    /// `tokio::sync::Mutex` (matching `approval_channel`) so the guard may
    /// cross the blocking `recv().await` in the sub-agent blocking hold's
    /// `biased select!` steer arm.
    fn steer_channel() -> (
        mpsc::Sender<SteerInput>,
        Arc<tokio::sync::Mutex<mpsc::Receiver<SteerInput>>>,
    ) {
        let (tx, rx) = mpsc::channel::<SteerInput>(64);
        (tx, Arc::new(tokio::sync::Mutex::new(rx)))
    }

    /// Create an approval channel pair: the sender for tests to push
    /// `ApprovalDecision`s (matched by wire tool id), and the router the
    /// executor expects (see [`super::approval::ApprovalRouter`]).
    fn approval_channel() -> (
        mpsc::Sender<ApprovalDecision>,
        Arc<crate::engine::approval::ApprovalRouter>,
    ) {
        let (tx, rx) = mpsc::channel::<ApprovalDecision>(64);
        (
            tx,
            Arc::new(crate::engine::approval::ApprovalRouter::new(rx)),
        )
    }

    /// Create a sub-agent completion channel pair: the sender for tests to push
    /// [`SubAgentCompletion`]s, and the interior-mutable receiver the executor
    /// expects. Uses `tokio::sync::Mutex` (matching `steer_channel` /
    /// `approval_channel`) so the guard may cross the blocking `recv().await`
    /// in the blocking hold's `biased select!` completion arm. The
    /// non-blocking `try_recv` drain holds the lock only synchronously
    /// (uncontended single consumer).
    fn subagent_channel() -> (
        mpsc::UnboundedSender<SubAgentCompletion>,
        Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<SubAgentCompletion>>>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel::<SubAgentCompletion>();
        (tx, Arc::new(tokio::sync::Mutex::new(rx)))
    }

    /// Build a `SubAgentCompletion` with a sentinel payload mirroring the
    /// `emit_parent_completion` wire shape (human summary line 1, sentinel
    /// line 2). `context_patch` is `None` — matching production today.
    fn completion(summary: &str) -> SubAgentCompletion {
        SubAgentCompletion {
            agent_id: "test-agent".to_string(),
            kind: crate::subagent::CompletionKind::Subagent,
            payload: format!(
                "{summary}\n<codesmith:subagent.done>{{\"agent_id\":\"test-agent\"}}</codesmith:subagent.done>"
            ),
            context_patch: None,
        }
    }

    /// True if any block of any message is a `Text` block containing the
    /// sub-agent completion sentinel (`<codesmith:runtime_event kind="subagent_completion">`).
    fn has_subagent_completion_msg(messages: &[Message]) -> bool {
        messages.iter().any(|m| {
            m.content.iter().any(|b| {
                matches!(b, ContentBlock::Text { text, .. } if text
                    .contains("kind=\"subagent_completion\""))
            })
        })
    }

    /// A `ToolSpec` that emits a sub-agent completion on the executor's
    /// completion channel while it runs — stands in for a background child
    /// settling while the parent is busy with a tool batch.
    struct SettlingSpec {
        tx: mpsc::UnboundedSender<SubAgentCompletion>,
    }

    #[async_trait::async_trait]
    impl ToolSpec for SettlingSpec {
        fn name(&self) -> &str {
            "settle"
        }
        fn description(&self) -> &str {
            "Emits a sub-agent completion while running."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object", "properties": {} })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            let _ = self
                .tx
                .send(completion("child settled during the tool batch"));
            Ok(ToolResult {
                canonical: None,
                content: "settled".to_string(),
                success: true,
                metadata: None,
            })
        }
    }

    #[tokio::test]
    async fn steer_with_images_lands_text_then_image_blocks() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let (tx_steer, rx_steer) = steer_channel();
        // One text+image steer, one image-only steer (the intake's
        // `[image]` placeholder case).
        let image = PathBuf::from("/tmp/cs-verify/attachments/fake.png");
        tx_steer
            .send(SteerInput {
                text: "look at this".to_string(),
                image_paths: vec![image.clone()],
            })
            .await
            .unwrap();
        tx_steer
            .send(SteerInput {
                text: String::new(),
                image_paths: vec![image.clone()],
            })
            .await
            .unwrap();

        let mut ok = text_block(0, "acknowledged");
        ok.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![ok]));

        let executor = HostAgentExecutor::new(
            mock,
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            Some(rx_steer),
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "start".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // [user(seed), user(text+image steer), user(image-only steer),
        // assistant]
        assert_eq!(history.len(), 4);
        match &sess.messages[1].content[..] {
            [
                ContentBlock::Text { text, .. },
                ContentBlock::Image { source, .. },
            ] => {
                assert_eq!(text, "look at this");
                assert!(
                    matches!(source,
                        codesmith_agent::models::ImageSource::File { path, .. } if *path == image),
                    "the image rides as a file-sourced block: {source:?}"
                );
            }
            other => panic!("expected [text, image] steer, got {other:?}"),
        }
        match &sess.messages[2].content[..] {
            [ContentBlock::Text { text, .. }, ContentBlock::Image { .. }] => {
                assert_eq!(text, "[image]", "an image-only steer keeps a text block");
            }
            other => panic!("expected [placeholder, image] steer, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn steer_drain_injects_queued_input_before_request() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let (tx_steer, rx_steer) = steer_channel();
        // Pre-queue two steers before run starts.
        tx_steer.send("remember this".into()).await.unwrap();
        tx_steer.send("and also this".into()).await.unwrap();

        let mut ok = text_block(0, "acknowledged");
        ok.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![ok]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            Some(rx_steer),
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "start".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // [user(seed), user(steer1), user(steer2), assistant]
        assert_eq!(history.len(), 4);
        assert_eq!(sess.messages[1].role.as_str(), "user");
        assert_eq!(sess.messages[2].role.as_str(), "user");
        match &sess.messages[1].content[0] {
            ContentBlock::Text { text, .. } => assert_eq!(text, "remember this"),
            other => panic!("expected steer Text, got {other:?}"),
        }
        match &sess.messages[2].content[0] {
            ContentBlock::Text { text, .. } => assert_eq!(text, "and also this"),
            other => panic!("expected steer Text, got {other:?}"),
        }

        // The model saw both steers in its (only) request.
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 1);
        let saw1 = reqs[0].iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text, .. } if text == "remember this"))
        });
        let saw2 = reqs[0].iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text, .. } if text == "and also this"))
        });
        assert!(saw1, "request must include first steer: {reqs:?}");
        assert!(saw2, "request must include second steer: {reqs:?}");
    }

    #[tokio::test]
    async fn steer_none_is_noop() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let mut call = text_block(0, "hello");
        call.extend(finish("end_turn"));

        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None, // no steer receiver
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // [user(seed), assistant] — no extra steer messages.
        assert_eq!(history.len(), 2);
    }

    #[tokio::test]
    async fn steer_skips_empty_and_whitespace() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let (tx_steer, rx_steer) = steer_channel();
        // Empty / whitespace-only strings must all be skipped (trimmed to "").
        tx_steer.send(String::new().into()).await.unwrap();
        tx_steer.send("   ".into()).await.unwrap();
        tx_steer.send("\t\n".into()).await.unwrap();

        let mut ok = text_block(0, "nothing steered");
        ok.extend(finish("end_turn"));

        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![ok])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            Some(rx_steer),
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // [user(seed), assistant] — no steer messages (all were empty).
        assert_eq!(history.len(), 2);
    }

    #[tokio::test]
    async fn steer_emits_status_per_accepted_input() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let (tx_steer, rx_steer) = steer_channel();
        tx_steer.send("first steer".into()).await.unwrap();
        tx_steer.send("second steer".into()).await.unwrap();

        let mut ok = text_block(0, "ok");
        ok.extend(finish("end_turn"));

        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![ok])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            Some(rx_steer),
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let accepted: Vec<_> = statuses(&drain(&mut rx))
            .iter()
            .filter(|s| s.contains("Steer input accepted"))
            .cloned()
            .collect();
        assert_eq!(
            accepted.len(),
            2,
            "one status per accepted steer: {accepted:?}"
        );
    }

    #[tokio::test]
    async fn steer_picks_up_input_queued_between_runs() {
        // THE receiver-persistence proof: the steer receiver lives on the
        // executor struct (Arc<Mutex<Receiver>>), not as a per-run local — so a
        // steer queued between two runs on the SAME executor is picked up on
        // the second run's first pre-request drain (mirrors the LSP
        // cross-turn persistence test pattern).
        let tools = Arc::new(ToolSet::new());
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let (tx_steer, rx_steer) = steer_channel();

        // Run 1: text-only "first" + end_turn. Run 2: text-only "second" + end_turn.
        let mut run1 = text_block(0, "first turn");
        run1.extend(finish("end_turn"));
        let mut run2 = text_block(0, "second turn");
        run2.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![run1, run2]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            Some(rx_steer),
            None,
            None,
            None,
            None,
            None,
            None,
        );

        // Run 1: no steers queued — clean text-only turn.
        let mut sess_a = fresh_session();
        let mut history_a = SessionChatHistory::new(&mut sess_a);
        let reason = executor
            .run(&mut history_a, "start".to_string())
            .await
            .expect("run1");
        assert_eq!(reason, StopReason::NoToolCalls);
        // [user(seed), assistant] — no steer messages.
        assert_eq!(history_a.len(), 2);

        // Queue a steer between runs.
        tx_steer.send("steered between runs".into()).await.unwrap();

        // Run 2: SAME executor, FRESH session — the steer is picked up on the
        // first pre-request drain. A per-run local receiver couldn't do this.
        let mut sess_b = fresh_session();
        let mut history_b = SessionChatHistory::new(&mut sess_b);
        let reason = executor
            .run(&mut history_b, "next".to_string())
            .await
            .expect("run2");
        assert_eq!(reason, StopReason::NoToolCalls);

        // sess_b: [user(seed), user(steer), assistant]
        assert_eq!(history_b.len(), 3);
        assert_eq!(sess_b.messages[1].role.as_str(), "user");
        match &sess_b.messages[1].content[0] {
            ContentBlock::Text { text, .. } => assert_eq!(text, "steered between runs"),
            other => panic!("expected steer Text, got {other:?}"),
        }
        // And the model saw it in run2's request.
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 2, "run1 + run2 each fired one request");
        let saw = reqs[1].iter().any(|m| {
            m.content.iter().any(
                |b| matches!(b, ContentBlock::Text { text, .. } if text == "steered between runs"),
            )
        });
        assert!(saw, "run2 request must include the steer: {reqs:?}");
    }

    // === approval ===========================================================

    /// Build a `WriteSpec` tool registry → framework `ToolSet`. `WriteSpec`
    /// declares `WritesFiles`, so the §E approval gate fires for it.
    fn write_tools() -> Arc<ToolSet> {
        let mut registry = ToolRegistry::new(ToolContext::new(PathBuf::from("/tmp/ws")));
        registry.register(Arc::new(WriteSpec));
        Arc::new(registry.to_framework_tool_set())
    }

    /// Round 1: the model explains intent then calls `write_file` (id `call_1`).
    fn write_call() -> Vec<StreamEvent> {
        let mut call = text_block(0, "writing the file now");
        call.extend(tool_use_block(
            1,
            "call_1",
            "write_file",
            r#"{"path":"/tmp/x"}"#,
        ));
        call.extend(finish("tool_use"));
        call
    }

    /// Build an `ExecSpec` tool registry → framework `ToolSet`. `ExecSpec`
    /// declares `ExecutesCode`, so the static `requires_approval` gate fires
    /// for it — used by the per-input override tests.
    fn exec_tools() -> Arc<ToolSet> {
        let mut registry = ToolRegistry::new(ToolContext::new(PathBuf::from("/tmp/ws")));
        registry.register(Arc::new(ExecSpec));
        Arc::new(registry.to_framework_tool_set())
    }

    /// Round 1: the model calls `exec_shell` (id `call_1`) with a `command` input.
    fn exec_call() -> Vec<StreamEvent> {
        let mut call = text_block(0, "running the command now");
        call.extend(tool_use_block(
            1,
            "call_1",
            "exec_shell",
            r#"{"command":"ls"}"#,
        ));
        call.extend(finish("tool_use"));
        call
    }

    /// A `ToolDispatcher` test double for the slice 20 §E per-input approval
    /// override path. [`ToolDispatcher::approval_requirement_for`] returns a
    /// single configurable answer for every (name, input) pair, exercising the
    /// three arms of `request_approval`'s override match:
    /// - `Some(Auto)` ⇒ override-**downgrade** (skip gating despite a static
    ///   `ExecutesCode`/`WritesFiles` capability);
    /// - `Some(Required)` / `Some(Suggest)` ⇒ override-**upgrade** (gate
    ///   despite a static read-only capability, since `req != Auto`);
    /// - `None` ⇒ the dispatcher has no opinion ⇒ fall back to the static
    ///   `requires_approval` capability gate.
    /// All other trait methods are stubbed: the executor's tool path goes
    /// through `Tool::run` (via `ToolSpecAdapter`), not `ToolDispatcher::execute`.
    struct FakeDispatcher {
        approval: Mutex<Option<ApprovalRequirement>>,
        /// Path this dispatcher reports as escaped (`None` for the §E
        /// override tests, which are about approval requirements only).
        escaped: Option<PathBuf>,
        /// Paths the executor granted, so a test can prove an approval
        /// reached `grant_external_path` (and a denial did not).
        granted: Arc<Mutex<Vec<PathBuf>>>,
    }

    impl FakeDispatcher {
        /// `Some(req)` ⇒ the dispatcher opines on every (name, input) with
        /// `req`; `None` ⇒ no opinion (falls back to the static gate).
        fn new(approval: Option<ApprovalRequirement>) -> Self {
            Self {
                approval: Mutex::new(approval),
                escaped: None,
                granted: Arc::new(Mutex::new(Vec::new())),
            }
        }

        /// Report `path` as the escaped, untrusted path for every input, and
        /// hand back the grant log to inspect after the run.
        fn with_escaped_path(self, path: &str) -> (Self, Arc<Mutex<Vec<PathBuf>>>) {
            let granted = Arc::clone(&self.granted);
            (
                Self {
                    escaped: Some(PathBuf::from(path)),
                    ..self
                },
                granted,
            )
        }
    }

    #[async_trait::async_trait]
    impl ToolDispatcher for FakeDispatcher {
        fn has_tool(&self, _name: &str) -> bool {
            true
        }
        fn resolve(&self, requested: &str) -> Option<String> {
            Some(requested.to_string())
        }
        fn metadata(&self, _name: &str) -> Option<crate::tool_dispatch::ToolMetadata> {
            None
        }
        fn is_destructive(&self, _name: &str, _input: &serde_json::Value) -> bool {
            false
        }
        fn is_interactive(&self, _name: &str, _input: &serde_json::Value) -> bool {
            false
        }
        fn approval_requirement_for(
            &self,
            _name: &str,
            _input: &serde_json::Value,
        ) -> Option<ApprovalRequirement> {
            *self
                .approval
                .lock()
                .expect("FakeDispatcher approval poisoned")
        }
        fn escaped_path_for(&self, _name: &str, _input: &serde_json::Value) -> Option<PathBuf> {
            self.escaped.clone()
        }
        fn grant_external_path(&self, path: PathBuf) {
            self.granted
                .lock()
                .expect("FakeDispatcher grants poisoned")
                .push(path);
        }
        fn validate_input(&self, _name: &str, _input: &serde_json::Value) -> Result<(), ToolError> {
            Ok(())
        }
        fn to_api_tools(&self) -> Vec<crate::models::Tool> {
            Vec::new()
        }
        fn to_api_tools_with_cache(&self, _enable_cache: bool) -> Vec<crate::models::Tool> {
            Vec::new()
        }
        async fn execute(
            &self,
            _name: &str,
            _input: serde_json::Value,
            _sandbox_override: Option<serde_json::Value>,
        ) -> Result<ToolResult, ToolError> {
            unreachable!("FakeDispatcher::execute is never called — the executor uses Tool::run")
        }
        fn hook_host(&self) -> Option<Arc<dyn HookHost>> {
            None
        }
    }

    /// Build a `ReadFileSpec` tool registry → framework `ToolSet`. The spec is
    /// configured with the given content + success flag so the observe seam can
    /// test both happy and failed paths.
    fn read_file_tools(spec: ReadFileSpec) -> Arc<ToolSet> {
        let mut registry = ToolRegistry::new(ToolContext::new(PathBuf::from("/tmp/ws")));
        registry.register(Arc::new(spec));
        Arc::new(registry.to_framework_tool_set())
    }

    /// Round 1: the model calls `read_file` (id `call_1`) with a `path` input.
    fn read_file_call(path: &str) -> Vec<StreamEvent> {
        let input = format!(r#"{{"path":"{path}"}}"#);
        let mut call = text_block(0, "reading the file now");
        call.extend(tool_use_block(1, "call_1", "read_file", &input));
        call.extend(finish("tool_use"));
        call
    }

    /// Round 2: a clean text turn ending the loop.
    fn end_call() -> Vec<StreamEvent> {
        let mut call = text_block(0, "done");
        call.extend(finish("end_turn"));
        call
    }

    /// A round that calls the `echo` tool (`call_1`) so the loop continues to a
    /// next step — used by multi-step system-prompt-refresh tests (slice 38 §E).
    fn echo_call() -> Vec<StreamEvent> {
        let mut call = text_block(0, "ok");
        call.extend(tool_use_block(1, "call_1", "echo", r#"{"text":"hi"}"#));
        call.extend(finish("tool_use"));
        call
    }

    #[tokio::test]
    async fn approval_approved_runs_tool() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_approval, rx_approval) = approval_channel();
        // Pre-push an Approved decision matching the tool_use id.
        tx_approval
            .send(ApprovalDecision::Approved {
                id: "call_1".to_string(),
            })
            .await
            .unwrap();

        let mock = Arc::new(MockLlm::new(vec![write_call(), end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            write_tools(),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            Some(rx_approval),
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "please write the file".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // [user(seed), assistant(text+tool_use), user(tool_result), assistant]
        assert_eq!(history.len(), 4);
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert_eq!(content, "wrote:/tmp/x", "approved tool must run");
                assert_eq!(*is_error, Some(false));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn approval_denied_skips_tool_with_permission_error() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_approval, rx_approval) = approval_channel();
        tx_approval
            .send(ApprovalDecision::Denied {
                id: "call_1".to_string(),
            })
            .await
            .unwrap();

        let mock = Arc::new(MockLlm::new(vec![write_call(), end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            write_tools(),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            Some(rx_approval),
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "please write the file".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The tool never ran: the result is a permission-denied error fed back
        // to the model (turn continues).
        assert_eq!(history.len(), 4);
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(
                    !content.contains("wrote:"),
                    "tool must not have run: {content}"
                );
                assert!(content.contains("denied"), "must be a denial: {content}");
                assert_eq!(*is_error, Some(true));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn approval_none_denies_gated_tool() {
        // No approval channel + a gated tool ⇒ fail-closed: the call is
        // denied, never silently run unapproved (the old Ok(None) path).
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let mock = Arc::new(MockLlm::new(vec![write_call(), end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            write_tools(),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None, // no approval channel
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "please write the file".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(
                    content.contains("requires approval but no approval channel"),
                    "expected fail-closed denial, got: {content}"
                );
                assert_eq!(*is_error, Some(true));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn approval_readonly_tool_skips_gating() {
        // EchoSpec (ReadOnly) + an approval channel with NO decision pushed: a
        // read-only tool must not hit the gate (else `recv()` would block).
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (_tx_approval, rx_approval) = approval_channel(); // no decision pushed

        let tmp = tempdir().expect("tempdir");
        let workspace_stamp = tmp.path().display().to_string();
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut call1 = text_block(0, "echoing");
        call1.extend(tool_use_block(1, "call_1", "echo", r#"{"text":"hi"}"#));
        call1.extend(finish("tool_use"));
        let mock = Arc::new(MockLlm::new(vec![call1, end_call()]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            Some(rx_approval),
            None,
            None,
            None,
            None,
            None,
        );

        // If the gate wrongly fires, recv() blocks → the timeout fails the test.
        let reason = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            executor.run(&mut history, "echo hi".to_string()),
        )
        .await
        .expect("read-only tool must skip the approval gate (no hang)")
        .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Echo ran, stamped with the workspace path (context flowed through).
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(
                    content.starts_with(&workspace_stamp),
                    "echo ran ungated: {content}"
                );
                assert_eq!(*is_error, Some(false));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn approval_emits_approval_required_event() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_event, mut rx_event) = mpsc::channel(256);
        let (tx_approval, rx_approval) = approval_channel();
        tx_approval
            .send(ApprovalDecision::Approved {
                id: "call_1".to_string(),
            })
            .await
            .unwrap();

        let mock = Arc::new(MockLlm::new(vec![write_call(), end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            write_tools(),
            callback,
            AgentExecutorConfig::default(),
            Some(tx_event),
            None,
            None,
            Some(rx_approval),
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "please write the file".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Drain the event channel; find the ApprovalRequired.
        let mut found: Option<Event> = None;
        while let Ok(ev) = rx_event.try_recv() {
            if matches!(ev, Event::ApprovalRequired { .. }) {
                found = Some(ev);
            }
        }
        let ev = found.expect("an ApprovalRequired event was emitted");
        match ev {
            Event::ApprovalRequired {
                id,
                tool_name,
                description,
                approval_key,
                approval_grouping_key,
                intent_summary,
                ..
            } => {
                assert_eq!(id, "call_1");
                assert_eq!(tool_name, "write_file");
                assert_eq!(description, "Writes a file (requires approval).");
                assert!(!approval_key.is_empty(), "fingerprint must be built");
                assert!(!approval_grouping_key.is_empty());
                // write tool (not read-only) → the model's preceding text is attached.
                assert!(
                    intent_summary
                        .as_ref()
                        .is_some_and(|s| s.contains("writing")),
                    "intent summary must carry the model's text: {intent_summary:?}"
                );
            }
            _ => unreachable!("matched ApprovalRequired above"),
        }
    }

    #[tokio::test]
    async fn approval_retry_without_dispatcher_runs_with_unchanged_context() {
        // `RetryWithPolicy` carries a sandbox policy that only the
        // dispatcher's override wire-in can apply. With no dispatcher
        // attached (embeds/tests), the elevation cannot thread in and the
        // decision degrades to a plain approval: the tool runs with its
        // fixed context. The wired path is covered by
        // `approval_retry_with_policy_dispatches_via_wire_in_with_override`.
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_approval, rx_approval) = approval_channel();
        tx_approval
            .send(ApprovalDecision::RetryWithPolicy {
                id: "call_1".to_string(),
                policy: codesmith_sandbox::runtime::SandboxPolicy::default(),
            })
            .await
            .unwrap();

        let mock = Arc::new(MockLlm::new(vec![write_call(), end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            write_tools(),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            Some(rx_approval),
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "please write the file".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert_eq!(content, "wrote:/tmp/x", "tool ran on RetryWithPolicy");
                assert_eq!(*is_error, Some(false));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    // === per-input approval override (slice 20 §E) ========================

    /// Dispatcher double for the one-shot sandbox-elevation wire-in: records
    /// the `sandbox_override` it was executed with and returns a marker
    /// result, so a test can prove an approved `RetryWithPolicy` decision
    /// reached the dispatcher's override wire-in — the only path that can
    /// apply a wider sandbox policy — and with exactly which policy.
    struct ElevationRecordingDispatcher {
        overrides: Arc<std::sync::Mutex<Vec<Option<serde_json::Value>>>>,
    }

    #[async_trait::async_trait]
    impl ToolDispatcher for ElevationRecordingDispatcher {
        fn has_tool(&self, _name: &str) -> bool {
            true
        }
        fn resolve(&self, requested: &str) -> Option<String> {
            Some(requested.to_string())
        }
        fn metadata(&self, _name: &str) -> Option<crate::tool_dispatch::ToolMetadata> {
            None
        }
        fn is_destructive(&self, _name: &str, _input: &serde_json::Value) -> bool {
            false
        }
        fn is_interactive(&self, _name: &str, _input: &serde_json::Value) -> bool {
            false
        }
        fn approval_requirement_for(
            &self,
            _name: &str,
            _input: &serde_json::Value,
        ) -> Option<ApprovalRequirement> {
            // No per-input opinion: the static WritesFiles capability gate
            // fires, so the call reaches the approval channel.
            None
        }
        fn escaped_path_for(
            &self,
            _name: &str,
            _input: &serde_json::Value,
        ) -> Option<std::path::PathBuf> {
            None
        }
        fn grant_external_path(&self, _path: std::path::PathBuf) {}
        fn validate_input(&self, _name: &str, _input: &serde_json::Value) -> Result<(), ToolError> {
            Ok(())
        }
        fn to_api_tools(&self) -> Vec<crate::models::Tool> {
            Vec::new()
        }
        fn to_api_tools_with_cache(&self, _enable_cache: bool) -> Vec<crate::models::Tool> {
            Vec::new()
        }
        async fn execute(
            &self,
            _name: &str,
            _input: serde_json::Value,
            sandbox_override: Option<serde_json::Value>,
        ) -> Result<ToolResult, ToolError> {
            self.overrides
                .lock()
                .expect("elevation overrides poisoned")
                .push(sandbox_override);
            Ok(ToolResult::success("dispatched-via-wire-in"))
        }
        fn hook_host(&self) -> Option<Arc<dyn HookHost>> {
            None
        }
    }

    /// An approved one-shot sandbox elevation must reach the tool through the
    /// dispatcher's `sandbox_override` wire-in, carrying exactly the approved
    /// policy. Before the wire-in landed, `RetryWithPolicy` was treated as a
    /// plain approval and the elevation silently never took effect.
    #[tokio::test]
    async fn approval_retry_with_policy_dispatches_via_wire_in_with_override() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_approval, rx_approval) = approval_channel();
        tx_approval
            .send(ApprovalDecision::RetryWithPolicy {
                id: "call_1".to_string(),
                policy: codesmith_sandbox::runtime::SandboxPolicy::DangerFullAccess,
            })
            .await
            .unwrap();

        let overrides = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mock = Arc::new(MockLlm::new(vec![write_call(), end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            write_tools(),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            Some(rx_approval),
            None,
            None,
            None,
            None,
            None,
        )
        .with_tool_dispatcher(Some(Arc::new(ElevationRecordingDispatcher {
            overrides: Arc::clone(&overrides),
        })));

        let reason = executor
            .run(&mut history, "please write the file".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let recorded = overrides.lock().expect("overrides poisoned").clone();
        assert_eq!(
            recorded.len(),
            1,
            "the elevated retry must dispatch through the override wire-in exactly once"
        );
        let expected =
            serde_json::to_value(codesmith_sandbox::runtime::SandboxPolicy::DangerFullAccess)
                .expect("serialize approved policy");
        assert_eq!(
            recorded[0],
            Some(expected),
            "the override carried must be exactly the approved policy"
        );
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert_eq!(content, "dispatched-via-wire-in");
                assert_eq!(*is_error, Some(false));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    // === post-run sandbox gate (auto-approve) ==============================

    /// A `ToolSpec` standing in for a shell tool whose run the sandbox
    /// refused: the result shape `exec_shell` returns for a denied command —
    /// `sandbox_denied` in the metadata, the hint as the first paragraph, the
    /// raw failure after it.
    struct SandboxDeniedSpec;

    #[async_trait::async_trait]
    impl ToolSpec for SandboxDeniedSpec {
        fn name(&self) -> &str {
            "exec_shell"
        }
        fn description(&self) -> &str {
            "Runs a command the sandbox denies."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "command": { "type": "string" } }
            })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ExecutesCode]
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult {
                canonical: None,
                content: "[sandbox: the code sandbox denied this operation — the block is \
                          sandbox policy, not file permissions.]\n\nCommand failed (exit \
                          code: Some(1))\n\nSTDERR:\nOperation not permitted"
                    .to_string(),
                success: false,
                metadata: Some(serde_json::json!({ "sandbox_denied": true, "exit_code": 1 })),
            })
        }
    }

    fn sandbox_denied_tools() -> Arc<ToolSet> {
        let mut registry = ToolRegistry::new(ToolContext::new(PathBuf::from("/tmp/ws")));
        registry.register(Arc::new(SandboxDeniedSpec));
        Arc::new(registry.to_framework_tool_set())
    }

    /// Dispatcher double for a turn's approval posture. `auto_approve` is what
    /// [`ToolDispatcher::auto_approve`] answers, and the per-input approval
    /// answer follows it the way the production registry's does: `Auto` under
    /// auto-approve (the pre-run gate is skipped), `Required` otherwise (the
    /// user approves the run first). `execute` records the `sandbox_override`
    /// it was called with, so a test can prove whether an elevated re-run
    /// happened and with which policy.
    struct PostureDispatcher {
        auto_approve: bool,
        overrides: Arc<std::sync::Mutex<Vec<Option<serde_json::Value>>>>,
    }

    #[async_trait::async_trait]
    impl ToolDispatcher for PostureDispatcher {
        fn has_tool(&self, _name: &str) -> bool {
            true
        }
        fn resolve(&self, requested: &str) -> Option<String> {
            Some(requested.to_string())
        }
        fn metadata(&self, _name: &str) -> Option<crate::tool_dispatch::ToolMetadata> {
            None
        }
        fn is_destructive(&self, _name: &str, _input: &serde_json::Value) -> bool {
            false
        }
        fn is_interactive(&self, _name: &str, _input: &serde_json::Value) -> bool {
            false
        }
        fn approval_requirement_for(
            &self,
            _name: &str,
            _input: &serde_json::Value,
        ) -> Option<ApprovalRequirement> {
            Some(if self.auto_approve {
                ApprovalRequirement::Auto
            } else {
                ApprovalRequirement::Required
            })
        }
        fn escaped_path_for(
            &self,
            _name: &str,
            _input: &serde_json::Value,
        ) -> Option<std::path::PathBuf> {
            None
        }
        fn grant_external_path(&self, _path: std::path::PathBuf) {}
        fn validate_input(&self, _name: &str, _input: &serde_json::Value) -> Result<(), ToolError> {
            Ok(())
        }
        fn to_api_tools(&self) -> Vec<crate::models::Tool> {
            Vec::new()
        }
        fn to_api_tools_with_cache(&self, _enable_cache: bool) -> Vec<crate::models::Tool> {
            Vec::new()
        }
        fn auto_approve(&self) -> bool {
            self.auto_approve
        }
        async fn execute(
            &self,
            _name: &str,
            _input: serde_json::Value,
            sandbox_override: Option<serde_json::Value>,
        ) -> Result<ToolResult, ToolError> {
            self.overrides
                .lock()
                .expect("posture overrides poisoned")
                .push(sandbox_override);
            Ok(ToolResult::success("dispatched-via-wire-in"))
        }
        fn hook_host(&self) -> Option<Arc<dyn HookHost>> {
            None
        }
    }

    /// An executor over the sandbox-denied `exec_shell` double, with an event
    /// channel, an approval channel and a dispatcher reporting `auto_approve`.
    fn sandbox_denial_executor(
        auto_approve: bool,
        tx_event: mpsc::Sender<Event>,
        rx_approval: Arc<crate::engine::approval::ApprovalRouter>,
        overrides: &Arc<std::sync::Mutex<Vec<Option<serde_json::Value>>>>,
    ) -> HostAgentExecutor {
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![exec_call(), end_call()])),
            sandbox_denied_tools(),
            callback,
            AgentExecutorConfig::default(),
            Some(tx_event),
            None,
            None,
            Some(rx_approval),
            None,
            None,
            None,
            None,
            None,
        )
        .with_tool_dispatcher(Some(Arc::new(PostureDispatcher {
            auto_approve,
            overrides: Arc::clone(overrides),
        })))
    }

    /// Whether an `ElevationRequired` is waiting on `rx_event`.
    fn elevation_asked(rx_event: &mut mpsc::Receiver<Event>) -> bool {
        let mut asked = false;
        while let Ok(ev) = rx_event.try_recv() {
            if matches!(ev, Event::ElevationRequired { .. }) {
                asked = true;
            }
        }
        asked
    }

    /// A call that came back sandbox-denied while the turn auto-approves is
    /// handed to the host: `ElevationRequired` names the call and carries the
    /// tool's own denial line, and the call parks until the host answers. A
    /// `deny_tool_call` leaves it refused — an error result that keeps the
    /// denial line for the model — and the turn goes on.
    #[tokio::test]
    async fn elevation_gate_under_auto_approve_asks_the_host_and_parks_on_a_denial() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx_event, mut rx_event) = mpsc::channel(256);
        let (tx_approval, rx_approval) = approval_channel(); // nothing pushed yet
        let overrides = Arc::new(std::sync::Mutex::new(Vec::new()));
        let executor = sandbox_denial_executor(true, tx_event, rx_approval, &overrides);

        let mut run = Box::pin(executor.run(&mut history, "run ls".to_string()));
        let ask = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                tokio::select! {
                    event = rx_event.recv() => {
                        if let Some(Event::ElevationRequired {
                            tool_id,
                            tool_name,
                            command,
                            denial_reason,
                            blocked_network,
                            blocked_write,
                        }) = event
                        {
                            break (
                                tool_id,
                                tool_name,
                                command,
                                denial_reason,
                                blocked_network,
                                blocked_write,
                            );
                        }
                    }
                    _ = &mut run => {
                        panic!("the turn ended without asking the host about the sandbox denial")
                    }
                }
            }
        })
        .await
        .expect("ElevationRequired must be emitted");
        assert_eq!(ask.0, "call_1", "the ask names the call it is about");
        assert_eq!(ask.1, "exec_shell");
        assert_eq!(
            ask.2.as_deref(),
            Some("ls"),
            "the command is the call's own input"
        );
        assert!(
            ask.3.starts_with("[sandbox: the code sandbox denied"),
            "the tool's denial line rides along: {}",
            ask.3
        );
        assert!(
            !ask.3.contains("Command failed"),
            "only the first paragraph: {}",
            ask.3
        );
        assert!(!ask.4, "not flagged as a network restriction");
        assert!(ask.5);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), run.as_mut())
                .await
                .is_err(),
            "the call waits for the host's decision"
        );

        tx_approval
            .send(ApprovalDecision::Denied {
                id: "call_1".to_string(),
            })
            .await
            .unwrap();
        let reason = run.await.expect("run");
        assert_eq!(reason, StopReason::NoToolCalls, "the turn continues");
        assert!(
            overrides.lock().expect("overrides poisoned").is_empty(),
            "a denial re-runs nothing"
        );
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert_eq!(*is_error, Some(true));
                assert!(content.contains("denied"), "a refusal: {content}");
                assert!(
                    content.contains("the code sandbox denied this operation"),
                    "the tool's own denial line is kept for the model: {content}"
                );
                assert!(
                    !content.contains("Operation not permitted"),
                    "the refused run's raw output is not the result: {content}"
                );
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    /// A host that answers `retry_tool_with_policy` gets the call re-run
    /// through the dispatcher's override wire-in, carrying exactly that
    /// policy — the only path a wider sandbox can take effect.
    #[tokio::test]
    async fn elevation_gate_under_auto_approve_re_runs_through_the_override_wire_in() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx_event, mut rx_event) = mpsc::channel(256);
        let (tx_approval, rx_approval) = approval_channel();
        tx_approval
            .send(ApprovalDecision::RetryWithPolicy {
                id: "call_1".to_string(),
                policy: codesmith_sandbox::runtime::SandboxPolicy::DangerFullAccess,
            })
            .await
            .unwrap();
        let overrides = Arc::new(std::sync::Mutex::new(Vec::new()));
        let executor = sandbox_denial_executor(true, tx_event, rx_approval, &overrides);

        let reason = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            executor.run(&mut history, "run ls".to_string()),
        )
        .await
        .expect("an answered ask must not park the turn (no hang)")
        .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert!(
            elevation_asked(&mut rx_event),
            "the re-run follows the host's answer to the ask"
        );
        let recorded = overrides.lock().expect("overrides poisoned").clone();
        assert_eq!(
            recorded.len(),
            1,
            "the elevated retry goes through the override wire-in exactly once"
        );
        let expected =
            serde_json::to_value(codesmith_sandbox::runtime::SandboxPolicy::DangerFullAccess)
                .expect("serialize the host's policy");
        assert_eq!(recorded[0], Some(expected));
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert_eq!(
                    content, "dispatched-via-wire-in",
                    "the re-run is the result"
                );
                assert_eq!(*is_error, Some(false));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    /// Outside auto-approve the gate never opens: the user approved the run,
    /// the sandbox refused part of it, and the model reads the tool's own
    /// result — no event, no wait, nothing re-run. A 2 s timeout guards the
    /// wait: the only decision on the channel is the run's approval.
    #[tokio::test]
    async fn elevation_gate_outside_auto_approve_is_just_the_tool_result() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx_event, mut rx_event) = mpsc::channel(256);
        let (tx_approval, rx_approval) = approval_channel();
        tx_approval
            .send(ApprovalDecision::Approved {
                id: "call_1".to_string(),
            })
            .await
            .unwrap();
        let overrides = Arc::new(std::sync::Mutex::new(Vec::new()));
        let executor = sandbox_denial_executor(false, tx_event, rx_approval, &overrides);

        let reason = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            executor.run(&mut history, "run ls".to_string()),
        )
        .await
        .expect("a turn that does not auto-approve must not park on the host (no hang)")
        .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert!(
            !elevation_asked(&mut rx_event),
            "no ElevationRequired outside auto-approve"
        );
        assert!(overrides.lock().expect("overrides poisoned").is_empty());
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(
                    content.starts_with("[sandbox: the code sandbox denied"),
                    "the tool's own result is the result: {content}"
                );
                assert!(
                    content.contains("Operation not permitted"),
                    "nothing is replaced or reworded: {content}"
                );
                assert_eq!(*is_error, Some(true));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    /// Override-**downgrade**: `ExecSpec` declares `ExecutesCode` (static gate
    /// ⇒ needs approval), but the dispatcher opines `Auto` for the (name, input)
    /// pair. The executor must skip the gate entirely — no `ApprovalRequired`
    /// event, no blocking on the (empty) approval channel, and the tool runs
    /// directly. A 2 s timeout guard fails the test if the gate wrongly fires
    /// (the approval channel has no decision pushed, so `recv()` would hang).
    #[tokio::test]
    async fn per_input_approval_downgrade_skips_gating() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_event, mut rx_event) = mpsc::channel(256);
        let (_tx_approval, rx_approval) = approval_channel(); // no decision pushed

        let mock = Arc::new(MockLlm::new(vec![exec_call(), end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            exec_tools(),
            callback,
            AgentExecutorConfig::default(),
            Some(tx_event),
            None,
            None,
            Some(rx_approval),
            None,
            None,
            None,
            None,
            None,
        )
        .with_tool_dispatcher(Some(Arc::new(FakeDispatcher::new(Some(
            ApprovalRequirement::Auto,
        )))));

        let reason = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            executor.run(&mut history, "run ls".to_string()),
        )
        .await
        .expect("downgrade must skip the approval gate (no hang)")
        .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The exec tool ran ungated.
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert_eq!(content, "ran:ls", "exec tool must run ungated: {content}");
                assert_eq!(*is_error, Some(false));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }

        // No ApprovalRequired event was emitted (downgrade suppressed the gate).
        let mut found_approval = false;
        while let Ok(ev) = rx_event.try_recv() {
            if matches!(ev, Event::ApprovalRequired { .. }) {
                found_approval = true;
            }
        }
        assert!(
            !found_approval,
            "downgrade must not emit ApprovalRequired: gate was suppressed"
        );
    }

    /// Override-**upgrade**: `EchoSpec` declares `ReadOnly` (static gate ⇒ no
    /// approval), but the dispatcher opines `Required` for the (name, input)
    /// pair. The executor must fire the gate — emit `ApprovalRequired` and block
    /// on the decision channel. After `Approved`, the (early-started read-only)
    /// tool's result is reused and surfaced.
    #[tokio::test]
    async fn per_input_approval_upgrade_fires_gating() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_event, mut rx_event) = mpsc::channel(256);
        let (tx_approval, rx_approval) = approval_channel();
        tx_approval
            .send(ApprovalDecision::Approved {
                id: "call_1".to_string(),
            })
            .await
            .unwrap();

        let tmp = tempdir().expect("tempdir");
        let workspace_stamp = tmp.path().display().to_string();
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut call1 = text_block(0, "echoing");
        call1.extend(tool_use_block(1, "call_1", "echo", r#"{"text":"hi"}"#));
        call1.extend(finish("tool_use"));
        let mock = Arc::new(MockLlm::new(vec![call1, end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx_event),
            None,
            None,
            Some(rx_approval),
            None,
            None,
            None,
            None,
            None,
        )
        .with_tool_dispatcher(Some(Arc::new(FakeDispatcher::new(Some(
            ApprovalRequirement::Required,
        )))));

        let reason = executor
            .run(&mut history, "echo hi".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The upgrade fired the gate: an ApprovalRequired event was emitted.
        let mut found: Option<Event> = None;
        while let Ok(ev) = rx_event.try_recv() {
            if matches!(ev, Event::ApprovalRequired { .. }) {
                found = Some(ev);
            }
        }
        match found.expect("upgrade must emit ApprovalRequired") {
            Event::ApprovalRequired {
                id,
                tool_name,
                approval_key,
                ..
            } => {
                assert_eq!(id, "call_1");
                assert_eq!(tool_name, "echo");
                assert!(!approval_key.is_empty(), "fingerprint must be built");
            }
            _ => unreachable!("matched ApprovalRequired above"),
        }

        // After approval, the read-only tool ran (early-started + reused).
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(
                    content.starts_with(&workspace_stamp),
                    "echo ran after approval: {content}"
                );
                assert_eq!(*is_error, Some(false));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    /// No-opinion fallback: `ExecSpec` (static gate ⇒ needs approval) + a
    /// dispatcher with **no opinion** (`None`). The executor must fall back to
    /// the static `requires_approval` capability gate and fire gating —
    /// proving the `None` arm of the override match doesn't silently disable
    /// approval for a tool the static gate would gate.
    #[tokio::test]
    async fn per_input_approval_none_opinion_falls_back_to_static_gate() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_event, mut rx_event) = mpsc::channel(256);
        let (tx_approval, rx_approval) = approval_channel();
        tx_approval
            .send(ApprovalDecision::Approved {
                id: "call_1".to_string(),
            })
            .await
            .unwrap();

        let mock = Arc::new(MockLlm::new(vec![exec_call(), end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            exec_tools(),
            callback,
            AgentExecutorConfig::default(),
            Some(tx_event),
            None,
            None,
            Some(rx_approval),
            None,
            None,
            None,
            None,
            None,
        )
        // Dispatcher has no opinion (None) ⇒ falls back to the static gate.
        .with_tool_dispatcher(Some(Arc::new(FakeDispatcher::new(None))));

        let reason = executor
            .run(&mut history, "run ls".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The static gate fired (fallback): an ApprovalRequired event emitted.
        let mut found_approval = false;
        while let Ok(ev) = rx_event.try_recv() {
            if matches!(ev, Event::ApprovalRequired { .. }) {
                found_approval = true;
            }
        }
        assert!(
            found_approval,
            "no-opinion dispatcher must fall back to the static gate and emit ApprovalRequired"
        );

        // After approval, the exec tool ran.
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert_eq!(content, "ran:ls", "exec tool ran after approval: {content}");
                assert_eq!(*is_error, Some(false));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    // === path access (out-of-workspace ask) ================================

    /// An out-of-workspace path is a separate question, not a generic tool
    /// approval: the executor must emit `Event::PathAccessRequired` (naming
    /// the path) and, on approval, grant that path so the call's own path
    /// check passes. The dispatcher here answers `Auto` for the requirement —
    /// only the escaped path makes the gate fire, which is exactly the rule
    /// that keeps a read-only tool from slipping through with an
    /// out-of-workspace path.
    #[tokio::test]
    async fn path_access_asks_and_grants_on_approval() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_event, mut rx_event) = mpsc::channel(256);
        let (tx_approval, rx_approval) = approval_channel();
        tx_approval
            .send(ApprovalDecision::Approved {
                id: "call_1".to_string(),
            })
            .await
            .unwrap();

        let (dispatcher, granted) =
            FakeDispatcher::new(Some(ApprovalRequirement::Auto)).with_escaped_path("/sibling");

        let mock = Arc::new(MockLlm::new(vec![read_file_call("notes.md"), end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            read_file_tools(ReadFileSpec::new("sibling contents")),
            callback,
            AgentExecutorConfig::default(),
            Some(tx_event),
            None,
            None,
            Some(rx_approval),
            None,
            None,
            None,
            None,
            None,
        )
        .with_tool_dispatcher(Some(Arc::new(dispatcher)));

        let reason = executor
            .run(&mut history, "read the sibling repo".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let mut asked: Option<(String, String, PathBuf)> = None;
        let mut generic_approval = false;
        while let Ok(ev) = rx_event.try_recv() {
            match ev {
                Event::PathAccessRequired {
                    id,
                    tool_name,
                    path,
                } => asked = Some((id, tool_name, path)),
                Event::ApprovalRequired { .. } => generic_approval = true,
                _ => {}
            }
        }
        let (id, tool_name, path) = asked.expect("a PathAccessRequired event was emitted");
        assert_eq!(id, "call_1");
        assert_eq!(tool_name, "read_file");
        assert_eq!(path, PathBuf::from("/sibling"));
        assert!(
            !generic_approval,
            "the path question replaces the generic tool approval, not joins it"
        );

        // Approval granted the path, and the call then ran.
        assert_eq!(
            granted.lock().unwrap().clone(),
            vec![PathBuf::from("/sibling")],
            "an approval must reach grant_external_path"
        );
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert_eq!(content, "sibling contents");
                assert_eq!(*is_error, Some(false));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    /// A refusal must not grant anything, and the model must be told the path
    /// was declined for that directory — not handed back the old "run
    /// `/trust add`" hint, which is what the user just refused.
    #[tokio::test]
    async fn path_access_denial_refuses_without_granting() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_event, mut rx_event) = mpsc::channel(256);
        let (tx_approval, rx_approval) = approval_channel();
        tx_approval
            .send(ApprovalDecision::Denied {
                id: "call_1".to_string(),
            })
            .await
            .unwrap();

        let (dispatcher, granted) =
            FakeDispatcher::new(Some(ApprovalRequirement::Auto)).with_escaped_path("/sibling");

        let mock = Arc::new(MockLlm::new(vec![read_file_call("notes.md"), end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            read_file_tools(ReadFileSpec::new("sibling contents")),
            callback,
            AgentExecutorConfig::default(),
            Some(tx_event),
            None,
            None,
            Some(rx_approval),
            None,
            None,
            None,
            None,
            None,
        )
        .with_tool_dispatcher(Some(Arc::new(dispatcher)));

        let reason = executor
            .run(&mut history, "read the sibling repo".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let mut asked = false;
        while let Ok(ev) = rx_event.try_recv() {
            if matches!(ev, Event::PathAccessRequired { .. }) {
                asked = true;
            }
        }
        assert!(asked, "the question must be asked before any refusal");
        assert!(
            granted.lock().unwrap().is_empty(),
            "a denied path must never be granted"
        );
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert_eq!(*is_error, Some(true));
                assert!(
                    content.contains("declined access to '/sibling'"),
                    "the refusal must name the declined path: {content}"
                );
                assert!(
                    !content.contains("/trust add"),
                    "a declined path must not be re-offered as a `/trust add` hint: {content}"
                );
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    // === compaction helpers ===============================================

    fn compaction_config_low_threshold() -> CompactionConfig {
        CompactionConfig {
            enabled: true,
            token_threshold: 100,
            model: "mock-v0".to_string(),
            context_window: None,
            output_cap: None,
            summary_model: None,
            cache_summary: false,
            auto_floor_tokens: 0,
            strategy: crate::compaction::strategy::BUILTIN_COMPACTION_STRATEGY.to_string(),
        }
    }

    fn compaction_config_high_threshold() -> CompactionConfig {
        CompactionConfig {
            enabled: true,
            token_threshold: 967_000,
            ..CompactionConfig::default()
        }
    }

    fn compaction_config_disabled() -> CompactionConfig {
        CompactionConfig {
            enabled: false,
            ..CompactionConfig::default()
        }
    }

    /// Seed `n` alternating user/assistant text messages (~200 chars each) so
    /// the transcript exceeds a low compaction threshold.
    fn seed_text_messages(sess: &mut Session, n: usize) {
        let body = "x".repeat(200);
        for i in 0..n {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            sess.add_message(Message {
                role: role.to_string(),
                content: vec![ContentBlock::Text {
                    text: format!("{i}: {body}"),
                    cache_control: None,
                }],
            });
        }
    }

    /// Seed a `file_read` tool call + a >32 KB tool result so micro-compaction's
    /// byte trigger fires (`estimate_compactable_bytes >= 32 KB`).
    fn seed_large_file_read(sess: &mut Session) {
        sess.add_message(Message {
            role: "assistant".to_string(),
            content: vec![ContentBlock::ToolUse {
                id: "fr1".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "a.rs"}),
                caller: None,
            }],
        });
        sess.add_message(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "fr1".to_string(),
                content: "x".repeat(33_000),
                is_error: None,
                content_blocks: None,
            }],
        });
    }

    // === compaction tests =================================================

    #[tokio::test]
    async fn compaction_none_is_noop() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // No probe ⇒ no create_message call at all.
        assert_eq!(mock.compaction_calls(), 0);
    }

    #[tokio::test]
    async fn compaction_disabled_skips_even_when_over_threshold() {
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 12);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            Some(CompactionProbe::new(
                compaction_config_disabled(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // enabled=false ⇒ run_compaction bails before any LLM call, even though
        // the transcript (13 seeded + user text) would exceed a low threshold.
        assert_eq!(mock.compaction_calls(), 0);
        // Transcript untouched by compaction: 12 seeded + user text + assistant.
        assert_eq!(history.len(), 14);
    }

    #[tokio::test]
    async fn micro_compact_clears_old_tool_results() {
        let mut sess = fresh_session();
        seed_large_file_read(&mut sess);
        // A couple of trailing text messages so the transcript is well-formed.
        sess.add_message(Message {
            role: "assistant".to_string(),
            content: vec![ContentBlock::Text {
                text: "analysis done".to_string(),
                cache_control: None,
            }],
        });
        sess.add_message(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: "follow up".to_string(),
                cache_control: None,
            }],
        });
        let transcript_len_before = sess.messages.len();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            // High threshold ⇒ auto-compaction won't fire; only micro-compact.
            Some(CompactionProbe::new(
                compaction_config_high_threshold(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        );
        // Seed a stale anchor (P2-5): the in-place clear rewrites the
        // transcript the anchor's level was measured against, so it must
        // be dropped — otherwise this step's capacity preflight
        // over-estimates by exactly the cleared bytes.
        *executor.usage_anchor.lock().unwrap() = Some(crate::compaction::TokenUsageAnchor {
            messages_len: 3,
            input_tokens: 50_000,
            // Digest of the pre-run boundary; micro-compaction rewrites it,
            // which (with the rewrite guard) invalidates the anchor even at
            // unchanged length.
            boundary_digest: crate::compaction::TokenUsageAnchor::digest_boundary(
                &history.messages()[..3],
            ),
        });
        let reason = executor
            .run(&mut history, "what did the file say".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // Micro-compact is a no-API pass — no LLM call.
        assert_eq!(mock.compaction_calls(), 0);
        // The 33 KB file_read result is now the cleared placeholder. Mirrors
        // `micro_compact::CLEARED_PLACEHOLDER` (private in that module). Read
        // via `history.messages()` (not `sess.messages`) — `history` holds the
        // `&mut Session` borrow, so `sess` can't be borrowed again here.
        let placeholder = "[tool result cleared for context economy]";
        match &history.messages()[1].content[0] {
            ContentBlock::ToolResult { content, .. } => {
                assert_eq!(content, placeholder, "tool result was micro-compacted");
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
        // Message count is unchanged — micro-compact clears content in place,
        // it doesn't drop messages (unlike the LLM-summary auto-compact).
        assert_eq!(history.len(), transcript_len_before + 2);
        // The seeded anchor was invalidated by the in-place clear (P2-5):
        // keeping it would over-estimate this step's capacity preflight by
        // exactly the cleared bytes. `end_call` reports no usage, so the
        // run cannot have re-recorded it.
        assert!(
            executor.usage_anchor.lock().unwrap().is_none(),
            "micro-compaction must invalidate the usage anchor"
        );
    }

    #[tokio::test]
    async fn auto_compact_summarizes_when_over_threshold() {
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 12);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(
            MockLlm::new(vec![end_call()]).with_compaction_summary("Conversation summary."),
        );
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            Some(CompactionProbe::new(
                compaction_config_low_threshold(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        );
        // Seed a stale anchor (P2-5): the wholesale transcript replace must
        // drop it — its absolute level was measured against the
        // pre-compaction request. `end_call` reports no usage, so the run
        // cannot have re-recorded it.
        *executor.usage_anchor.lock().unwrap() = Some(crate::compaction::TokenUsageAnchor {
            messages_len: 13,
            input_tokens: 90_000,
            boundary_digest: 1, // stale on purpose: full-compact rewrites history
        });
        let reason = executor
            .run(&mut history, "continue".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // One create_message call for the compaction summary.
        assert_eq!(mock.compaction_calls(), 1);
        // The transcript shrank: 12 seeded + user text (13) → compacted
        // (recent tail + summary), well under 13.
        assert!(
            history.len() < 13,
            "transcript compacted: {} < 13",
            history.len()
        );
        assert!(
            executor.usage_anchor.lock().unwrap().is_none(),
            "full compaction must invalidate the usage anchor"
        );
        // The stream request saw the *compacted* transcript, not the 13-message
        // original — proof the summary was applied before the request snapshot.
        assert!(
            mock.requests()[0].len() < 13,
            "stream request used compacted transcript: {} < 13",
            mock.requests()[0].len()
        );
    }

    // === pluggable compaction strategy (docs/MODS.md seam) ===================

    /// A runner retaining one strategy mod (no `configure` needed —
    /// strategy resolution reads the retained mod's registrations).
    fn strategy_runner(source: &str) -> Arc<codesmith_extensions::ExtensionRunner> {
        let m = codesmith_extensions::script::RhaiMod::load_source(
            "strategy-mod",
            "Strategy",
            "0.1.0",
            source.to_string(),
            codesmith_extensions::script::ModKvStore::ephemeral(),
            codesmith_agent::extension::MessageProjectionHubArc::new(
                codesmith_agent::extension::MessageProjectionHub::new(),
            ),
        )
        .expect("strategy mod loads");
        let runner = codesmith_extensions::ExtensionRunner::new();
        runner.retain_mod(std::sync::Arc::new(m));
        std::sync::Arc::new(runner)
    }

    async fn run_with_strategy(
        runner: Option<Arc<codesmith_extensions::ExtensionRunner>>,
        strategy: &str,
    ) -> (Arc<MockLlm>, usize) {
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 12);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock =
            Arc::new(MockLlm::new(vec![end_call()]).with_compaction_summary("Strategy summary."));
        let mut config = compaction_config_low_threshold();
        config.strategy = strategy.to_string();
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            Some(CompactionProbe::new(
                config,
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        )
        .with_extension_runner(runner);
        let reason = executor
            .run(&mut history, "continue".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        let len = history.len();
        (mock, len)
    }

    /// The plan closure owns the boundary: `keep_recent_messages: 100`
    /// pins the whole transcript as the kept tail, so nothing is
    /// summarizable — no LLM summary call and no shrink, where the builtin
    /// (`auto_compact_summarizes_when_over_threshold`) compacts to a short
    /// tail with exactly one summary call. Same config, same history:
    /// the only difference is the strategy's plan.
    #[tokio::test]
    async fn compaction_strategy_plan_controls_the_kept_boundary() {
        let runner = strategy_runner(
            r#"
                register_compaction_strategy("keep-all", #{
                    trigger: |snap| true,
                    plan: |snap| #{ keep_recent_messages: 100 },
                });
            "#,
        );
        let (mock, len) = run_with_strategy(Some(runner), "keep-all").await;
        assert_eq!(
            mock.compaction_calls(),
            0,
            "nothing summarizable under a keep-everything boundary"
        );
        assert_eq!(
            len, 14,
            "transcript untouched (12 + input + reply, no shrink)"
        );
    }

    /// The trigger closure can veto what the builtin formula would compact
    /// (same low-threshold config that fires in the builtin test).
    #[tokio::test]
    async fn compaction_strategy_trigger_can_veto_compaction() {
        let runner = strategy_runner(
            r#"
                register_compaction_strategy("never", #{
                    trigger: |snap| false,
                    plan: |snap| #{ keep_recent_rounds: 1 },
                });
            "#,
        );
        let (mock, len) = run_with_strategy(Some(runner), "never").await;
        assert_eq!(mock.compaction_calls(), 0, "vetoed trigger ⇒ no summary");
        assert_eq!(len, 14, "vetoed trigger leaves the transcript intact");
    }

    /// A configured name no loaded mod registered falls back to the builtin
    /// algorithm (loudly) — compaction still runs; a config typo must not
    /// wedge the safety mechanism.
    #[tokio::test]
    async fn unknown_compaction_strategy_falls_back_to_builtin() {
        let runner = strategy_runner(
            r#"
                register_compaction_strategy("other", #{
                    trigger: |snap| false,
                    plan: |snap| #{ keep_recent_rounds: 1 },
                });
            "#,
        );
        let (mock, len) = run_with_strategy(Some(runner), "ghost-name").await;
        assert_eq!(
            mock.compaction_calls(),
            1,
            "builtin fallback still compacts over the low threshold"
        );
        assert!(
            len < 13,
            "builtin fallback shrinks the transcript: {len} < 13"
        );
    }

    #[tokio::test]
    async fn compaction_circuit_breaker_records_failure() {
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 12);
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(
            MockLlm::new(vec![end_call()]).with_compaction_error("mock compaction failure"),
        );
        let probe = CompactionProbe::new(
            compaction_config_low_threshold(),
            PathBuf::from("/tmp/codesmith-test"),
        );
        let breaker = probe.breaker().clone();
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            Some(probe),
            None,
            None,
            None,
            None,
        );
        // Seed the refill window so this run's trigger lands inside it
        // (P2-5): the failed compaction must roll the trigger back — no
        // refill happened.
        executor.refill.lock().unwrap().record_compaction(0);
        let reason = executor
            .run(&mut history, "continue".to_string())
            .await
            .expect("run");
        // The turn still completes — a failed compaction is caught, not fatal.
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.compaction_calls(), 1);
        assert_eq!(breaker.lock().unwrap().consecutive_failures(), 1);
        assert_eq!(
            executor.refill.lock().unwrap().streak(),
            0,
            "a failed compaction must not count as a refill"
        );
        let statuses = statuses(&drain(&mut rx));
        assert!(
            statuses.iter().any(|s| s.contains("Compaction failed")),
            "compaction-failure status emitted: {statuses:?}"
        );
    }

    #[tokio::test]
    async fn compaction_cross_turn_circuit_breaker_persistence() {
        // Interior-mutability proof: the Arc<Mutex<CompactionCircuitBreaker>>
        // on the executor persists across `run` calls (matching
        // `Session.circuit_breaker`). A per-run local breaker would reset to 0
        // each run; here run1 records failure #1 and run2 (same executor, new
        // session) records failure #2.
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(
            MockLlm::new(vec![end_call(), end_call()])
                .with_compaction_error("mock compaction failure"),
        );
        let probe = CompactionProbe::new(
            compaction_config_low_threshold(),
            PathBuf::from("/tmp/codesmith-test"),
        );
        let breaker = probe.breaker().clone();
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            Some(probe),
            None,
            None,
            None,
            None,
        );

        // run1: seed an over-threshold transcript → compaction attempted → fails.
        let mut sess1 = fresh_session();
        seed_text_messages(&mut sess1, 12);
        let mut history1 = SessionChatHistory::new(&mut sess1);
        let reason1 = executor
            .run(&mut history1, "turn one".to_string())
            .await
            .expect("run");
        assert_eq!(reason1, StopReason::NoToolCalls);
        assert_eq!(breaker.lock().unwrap().consecutive_failures(), 1);

        // run2: SAME executor (same probe → same breaker), NEW session.
        let mut sess2 = fresh_session();
        seed_text_messages(&mut sess2, 12);
        let mut history2 = SessionChatHistory::new(&mut sess2);
        let reason2 = executor
            .run(&mut history2, "turn two".to_string())
            .await
            .expect("run");
        assert_eq!(reason2, StopReason::NoToolCalls);
        // A per-run-local breaker would be 1 here; persistence ⇒ 2.
        assert_eq!(breaker.lock().unwrap().consecutive_failures(), 2);
        assert_eq!(mock.compaction_calls(), 2);
    }

    // === compaction summary_prompt slot (slice 25a §E) ====================

    /// Flatten a [`SystemPrompt`] to its concatenated text so the
    /// summary-prompt-slot tests can assert on the LLM summary content without
    /// caring whether `compact_messages_safe` produced `Text` or `Blocks`.
    fn system_prompt_text(sp: &SystemPrompt) -> String {
        match sp {
            SystemPrompt::Text(t) => t.clone(),
            SystemPrompt::Blocks(blocks) => blocks
                .iter()
                .map(|b| b.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    /// Slice 25a §E: a `run` that triggers Phase-2 auto-compaction records
    /// `result.summary_prompt` into the `pending_compaction_summary` slot (the
    /// host reads it via [`HostAgentExecutor::take_pending_compaction_summary`]
    /// post-`run`). Mirrors `auto_compact_summarizes_when_over_threshold` but
    /// asserts the seam hand-off (not just `compaction_calls()`).
    #[tokio::test]
    async fn run_compaction_records_summary_prompt() {
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 12);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(
            MockLlm::new(vec![end_call()]).with_compaction_summary("Conversation summary."),
        );
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            Some(CompactionProbe::new(
                compaction_config_low_threshold(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "continue".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.compaction_calls(), 1);
        // Slice 25a §E: the summary_prompt is recorded for the host to merge
        // post-`run` (no longer discarded — the "Known gaps" closure).
        let summary = executor
            .take_pending_compaction_summary()
            .prompt
            .expect("summary_prompt recorded by run_compaction");
        assert!(
            system_prompt_text(&summary).contains("Conversation summary."),
            "recorded summary reflects the LLM compaction summary"
        );
        // One-shot drain (mirrors `take_usage`): a second read yields `None`.
        assert!(executor.take_pending_compaction_summary().prompt.is_none());
    }

    /// The auto-compaction fold input MERGES the turn-start session carrier
    /// with this turn's pending (non-folding) summary — a pending slot must
    /// not shadow the session carrier. The engine's replace path drops the
    /// carrier's blocks from `session.system_prompt` after a folded
    /// compaction, so a pending-only fold would drop the carrier's facts
    /// unfolded (silent loss of the oldest summary). A pending slot that
    /// already folded subsumes the carrier and folds alone (no double fold).
    #[tokio::test]
    async fn run_compaction_folds_the_session_carrier_under_a_pending_summary() {
        let marker = |text: &str| {
            SystemPrompt::Blocks(vec![SystemBlock {
                block_type: "text".to_string(),
                text: text.to_string(),
                cache_control: None,
            }])
        };
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 12);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![]).with_compaction_summary("Conversation summary."));
        let client: LlmClientHandle = mock.clone();
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            Some(
                CompactionProbe::new(
                    compaction_config_low_threshold(),
                    PathBuf::from("/tmp/codesmith-test"),
                )
                .with_previous_summary(Some(marker("SESSION-CARRIER-FACTS"))),
            ),
            None,
            None,
            None,
            None,
        );
        // An earlier in-turn compaction (responsive/recovery — non-folding)
        // recorded a pending summary on top of the session carrier.
        executor.record_compaction_summary(Some(marker("PENDING-TURN-FACTS")), false);

        executor.run_compaction(&client, &mut history, 0).await;

        assert_eq!(mock.compaction_calls(), 1);
        let bodies = mock.compaction_request_texts();
        assert!(
            bodies.iter().any(|body| {
                body.contains("<previous-summary>")
                    && body.contains("SESSION-CARRIER-FACTS")
                    && body.contains("PENDING-TURN-FACTS")
            }),
            "the fold payload must carry BOTH the session carrier and the \
             pending summary: {bodies:?}"
        );
        let pending = executor.take_pending_compaction_summary();
        assert!(pending.folded, "the result replaces the carrier");
    }

    /// A pending slot that already folded (`folded == true`) subsumes the
    /// turn-start session carrier — a second compaction this turn folds the
    /// pending summary alone, not the carrier twice.
    #[tokio::test]
    async fn run_compaction_does_not_refold_the_carrier_behind_a_folded_pending() {
        let marker = |text: &str| {
            SystemPrompt::Blocks(vec![SystemBlock {
                block_type: "text".to_string(),
                text: text.to_string(),
                cache_control: None,
            }])
        };
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 12);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![]).with_compaction_summary("Conversation summary."));
        let client: LlmClientHandle = mock.clone();
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            Some(
                CompactionProbe::new(
                    compaction_config_low_threshold(),
                    PathBuf::from("/tmp/codesmith-test"),
                )
                .with_previous_summary(Some(marker("SESSION-CARRIER-FACTS"))),
            ),
            None,
            None,
            None,
            None,
        );
        // The pending summary already folded the carrier in an earlier
        // compaction this turn.
        executor.record_compaction_summary(Some(marker("FOLDED-THIS-TURN")), true);

        executor.run_compaction(&client, &mut history, 0).await;

        assert_eq!(mock.compaction_calls(), 1);
        let bodies = mock.compaction_request_texts();
        assert!(
            bodies.iter().any(|body| {
                body.contains("<previous-summary>")
                    && body.contains("FOLDED-THIS-TURN")
                    && !body.contains("SESSION-CARRIER-FACTS")
            }),
            "the fold payload must not repeat the already-folded carrier: \
             {bodies:?}"
        );
    }

    /// A non-folded summary recorded after a folded one keeps the slot in
    /// "replaces" mode: the fold already subsumes the session carrier, and
    /// the host would otherwise re-append what the fold absorbed.
    #[test]
    fn a_later_summary_does_not_unfold_the_pending_slot() {
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![])),
            Arc::new(ToolSet::new()),
            Arc::new(codesmith_agent::callback::NoopCallback),
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        executor.record_compaction_summary(Some(SystemPrompt::Text("FOLDED".to_string())), true);
        // The recovery path records its summary unconditionally — even `None`.
        executor.record_compaction_summary(None, false);
        assert!(
            executor.take_pending_compaction_summary().folded,
            "the slot still replaces the carrier"
        );
    }

    /// Slice 25a §E: a `run` that triggers `recover_context_overflow`
    /// (reactive context-length recovery) records the summary_prompt too — the
    /// same slot covers both `run_compaction` and `recover` paths. The slot
    /// being non-`None` is exactly the hand-off the host's post-`run` merge
    /// reads (`mod.rs`, after `take_usage`); the fold itself lives on `Engine`
    /// (`merge_compaction_summary`), so this test asserts the seam, not the fold.
    #[tokio::test]
    async fn compaction_summary_flows_to_host_merge_post_run() {
        let mut sess = fresh_session();
        // 10 text messages (~750 tokens) ≪ the 2991 Ollama/llama2 budget, so
        // the preflight (seam 1) proceeds; the provider "rejects" with a
        // context-length error, exercising the reactive seam-2 path.
        seed_text_messages(&mut sess, 10);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let ctx_len_msg = "This model's maximum context length is 128000 tokens, \
                           however you requested 200000 tokens.";
        let mock = Arc::new(
            MockLlm::with_rounds(vec![
                MockRound::StreamOpenErr(ctx_len_msg.to_string()),
                MockRound::Events(end_call()),
            ])
            .with_compaction_summary("SUMMARY"),
        );
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            Some(capacity_probe(ApiProvider::Ollama, "llama2")),
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run should succeed after reactive recovery");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.compaction_calls(), 1);
        // The recover path recorded the summary_prompt — the host's post-`run`
        // `take_pending_compaction_summary` + `merge_compaction_summary` wiring
        // will fold it into `session.system_prompt`.
        let summary = executor
            .take_pending_compaction_summary()
            .prompt
            .expect("summary_prompt recorded by recover_context_overflow");
        assert!(
            system_prompt_text(&summary).contains("SUMMARY"),
            "recorded summary reflects the LLM compaction summary"
        );
    }

    /// Slice 25a §E: a turn may compact multiple times; the slot accumulates
    /// (folds each via `crate::compaction::merge_system_prompts`, mirroring
    /// production's `merge_compaction_summary` folding each into
    /// `session.compaction_summary_prompt`) rather than last-wins. Coaxing two
    /// real compactions in one `run` is fragile, so this drives
    /// `record_compaction_summary` twice directly to guard the fold.
    #[tokio::test]
    async fn multiple_compactions_accumulate_summary() {
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        // Two `summary_prompt`s as `compact_messages_safe` produces them
        // (`SystemPrompt::Blocks` with one summary block each).
        let summary_a = SystemPrompt::Blocks(vec![SystemBlock {
            block_type: "text".to_string(),
            text: "first compaction summary".to_string(),
            cache_control: None,
        }]);
        let summary_b = SystemPrompt::Blocks(vec![SystemBlock {
            block_type: "text".to_string(),
            text: "second compaction summary".to_string(),
            cache_control: None,
        }]);
        executor.record_compaction_summary(Some(summary_a), false);
        executor.record_compaction_summary(Some(summary_b), false);
        let merged = executor
            .take_pending_compaction_summary()
            .prompt
            .expect("accumulated merge present");
        let text = system_prompt_text(&merged);
        // Both summaries survive the in-slot fold (not last-wins).
        assert!(
            text.contains("first compaction summary"),
            "first summary preserved by accumulation: {text}"
        );
        assert!(
            text.contains("second compaction summary"),
            "second summary folded in by accumulation: {text}"
        );
    }

    /// Slice 25a §E: a clean run (no compaction) leaves the slot `None`, so the
    /// host's post-`run` `take_pending_compaction_summary` is a no-op (the
    /// `if let Some(summary)` branch in `mod.rs` is skipped — no spurious
    /// `merge_compaction_summary` / `emit_session_updated`).
    #[tokio::test]
    async fn no_compaction_yields_none_summary() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            // High threshold ⇒ no Phase-2 auto-compact; micro-compact produces
            // no `summary_prompt` (only the LLM-summary path does).
            Some(CompactionProbe::new(
                compaction_config_high_threshold(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.compaction_calls(), 0);
        assert!(executor.take_pending_compaction_summary().prompt.is_none());
    }

    // === mid-loop system-prompt refresh (slice 38 §E) ===================

    /// §E slice 38 — **headline**: a compaction summary produced on step 0
    /// reaches the model on step 1's request within the **same turn**, folded
    /// into the per-step system-prompt snapshot at the top of the loop. Step 0's
    /// request still carries the base snapshot (the refresh sits before
    /// `run_compaction`, so the summary produced during step 0 isn't folded
    /// until step 1) — matching production's per-step `Engine::refresh_system_prompt`
    /// (retired the retired turn handler, refresh-before-compaction ⇒ the model sees a
    /// summary the step *after* it is produced, not the same step).
    #[tokio::test]
    async fn system_prompt_refresh_folds_compaction_summary_next_step() {
        let mut sess = fresh_session();
        // 12 messages ≫ the 100-token low threshold ⇒ step-0 auto-compact.
        seed_text_messages(&mut sess, 12);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(
            MockLlm::new(vec![echo_call(), end_call()]).with_compaction_summary("CONVO SUMMARY"),
        );
        // Register `echo` so the step-0 tool call runs cleanly and the loop
        // continues to step 1, where the folded summary is observed.
        let mut registry =
            ToolRegistry::new(ToolContext::new(PathBuf::from("/tmp/codesmith-test")));
        registry.register(Arc::new(EchoSpec));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(registry.to_framework_tool_set()),
            callback,
            AgentExecutorConfig {
                system: Some(SystemPrompt::Text("BASE PROMPT".to_string())),
                ..AgentExecutorConfig::default()
            },
            None,
            None,
            None,
            None,
            Some(CompactionProbe::new(
                compaction_config_low_threshold(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "continue".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(
            mock.compaction_calls(),
            1,
            "exactly one auto-compact (on step 0)"
        );
        let systems = mock.systems();
        assert_eq!(
            systems.len(),
            2,
            "two create_message_stream calls (step 0 + step 1)"
        );
        // Step 0: refresh ran before the compaction ⇒ base snapshot, no summary.
        let step0 = system_prompt_text(systems[0].as_ref().expect("step 0 system"));
        assert!(
            step0.contains("BASE PROMPT"),
            "step 0 carries the base: {step0}"
        );
        assert!(
            !step0.contains("CONVO SUMMARY"),
            "step 0 must not yet see the summary (refresh is before compaction): {step0}"
        );
        // Step 1: the top-of-loop refresh folded step 0's summary into the base.
        let step1 = system_prompt_text(systems[1].as_ref().expect("step 1 system"));
        assert!(
            step1.contains("BASE PROMPT"),
            "step 1 still carries the base: {step1}"
        );
        assert!(
            step1.contains("CONVO SUMMARY"),
            "step 1 sees the folded compaction summary (same turn): {step1}"
        );
    }

    /// §E slice 38 — with no compaction, every step's request carries the base
    /// construction snapshot unchanged (the top-of-loop refresh is a no-op fold
    /// when the pending-summary slot is empty).
    #[tokio::test]
    async fn system_prompt_refresh_no_summary_is_base_snapshot() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![echo_call(), end_call()]));
        let mut registry =
            ToolRegistry::new(ToolContext::new(PathBuf::from("/tmp/codesmith-test")));
        registry.register(Arc::new(EchoSpec));
        let base = SystemPrompt::Text("BASE PROMPT".to_string());
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(registry.to_framework_tool_set()),
            callback,
            AgentExecutorConfig {
                system: Some(base.clone()),
                ..AgentExecutorConfig::default()
            },
            None,
            None,
            None,
            None,
            None, // no CompactionProbe ⇒ run_compaction is a no-op
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "continue".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.compaction_calls(), 0);
        let systems = mock.systems();
        assert_eq!(systems.len(), 2);
        // Both steps carry the base snapshot unchanged (nothing to fold).
        for (i, sys) in systems.iter().enumerate() {
            let text = system_prompt_text(sys.as_ref().expect("system present"));
            assert_eq!(
                text, "BASE PROMPT",
                "step {i} carries the unmodified base snapshot: {text}"
            );
        }
    }

    /// §E slice 38 — the mid-loop refresh peeks (non-draining) the
    /// compaction-summary slot, so the host's post-`run` fold still drains the
    /// full summary. Guards against the refresh accidentally `take`-ing the
    /// slot (which would starve the host fold at `mod.rs:1333`).
    #[tokio::test]
    async fn system_prompt_refresh_peek_does_not_drain_slot() {
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 12);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(
            MockLlm::new(vec![echo_call(), end_call()]).with_compaction_summary("CONVO SUMMARY"),
        );
        let mut registry =
            ToolRegistry::new(ToolContext::new(PathBuf::from("/tmp/codesmith-test")));
        registry.register(Arc::new(EchoSpec));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(registry.to_framework_tool_set()),
            callback,
            AgentExecutorConfig {
                system: Some(SystemPrompt::Text("BASE PROMPT".to_string())),
                ..AgentExecutorConfig::default()
            },
            None,
            None,
            None,
            None,
            Some(CompactionProbe::new(
                compaction_config_low_threshold(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "continue".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.compaction_calls(), 1);
        // The slot still drains post-`run` (the mid-loop peek didn't take it).
        let summary = executor
            .take_pending_compaction_summary()
            .prompt
            .expect("slot survived the mid-loop peek");
        assert!(
            system_prompt_text(&summary).contains("CONVO SUMMARY"),
            "host fold still receives the full summary: drained = {:?}",
            system_prompt_text(&summary)
        );
        // One-shot drain (mirrors slice 25a): a second read yields `None`.
        assert!(executor.take_pending_compaction_summary().prompt.is_none());
    }

    /// §E slice 38 — two summaries recorded this turn both fold into the
    /// per-step snapshot (not last-wins). Guards accumulation via
    /// `merge_system_prompts` (mirrors slice 25a's
    /// `multiple_compactions_accumulate_summary` for the fold side).
    #[tokio::test]
    async fn system_prompt_refresh_accumulates_multiple_summaries() {
        // Unit-level: drives `record_compaction_summary` + the fold directly
        // (no `.run()`), so no session/history is needed.
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let base = SystemPrompt::Text("BASE PROMPT".to_string());
        let summary_a = SystemPrompt::Blocks(vec![SystemBlock {
            block_type: "text".to_string(),
            text: "first compaction summary".to_string(),
            cache_control: None,
        }]);
        let summary_b = SystemPrompt::Blocks(vec![SystemBlock {
            block_type: "text".to_string(),
            text: "second compaction summary".to_string(),
            cache_control: None,
        }]);
        executor.record_compaction_summary(Some(summary_a), false);
        executor.record_compaction_summary(Some(summary_b), false);
        let folded = executor
            .refresh_system_prompt_snapshot(Some(&base))
            .expect("folded snapshot present");
        let text = system_prompt_text(&folded);
        assert!(
            text.contains("BASE PROMPT"),
            "base preserved by the fold: {text}"
        );
        assert!(
            text.contains("first compaction summary"),
            "first summary folded in (not last-wins): {text}"
        );
        assert!(
            text.contains("second compaction summary"),
            "second summary folded in: {text}"
        );
    }

    /// §E slice 38 — the first step's request carries the construction
    /// snapshot (base, no fold), since the refresh runs before any compaction
    /// has produced a summary this turn. A focused 1-step version of the
    /// headline's step-0 assertion.
    #[tokio::test]
    async fn system_prompt_refresh_first_step_uses_construction_snapshot() {
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 12);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        // Single round (end) — the loop runs exactly one step.
        let mock =
            Arc::new(MockLlm::new(vec![end_call()]).with_compaction_summary("CONVO SUMMARY"));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig {
                system: Some(SystemPrompt::Text("BASE PROMPT".to_string())),
                ..AgentExecutorConfig::default()
            },
            None,
            None,
            None,
            None,
            Some(CompactionProbe::new(
                compaction_config_low_threshold(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "continue".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.compaction_calls(), 1, "step 0 did auto-compact");
        let systems = mock.systems();
        assert_eq!(systems.len(), 1, "one create_message_stream call (step 0)");
        // Step 0: the compaction fired *after* the refresh (refresh-before-
        // compaction), so the request still carried the base construction
        // snapshot — the model has not yet seen the summary.
        let step0 = system_prompt_text(systems[0].as_ref().expect("step 0 system"));
        assert_eq!(
            step0, "BASE PROMPT",
            "step 0 carries the construction snapshot, not the folded summary: {step0}"
        );
    }

    /// §E slice 38 — no double-fold: calling the refresh across consecutive
    /// steps (the same accumulated summary) folds it exactly once each step.
    /// Guards the fresh-`base`-per-step invariant — if `base` were mutated to
    /// the prior fold's result, the second step would fold the summary twice.
    #[tokio::test]
    async fn system_prompt_refresh_no_double_fold() {
        // Unit-level: drives `record_compaction_summary` + two consecutive
        // refreshes directly (no `.run()`), so no session/history is needed.
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let base = SystemPrompt::Text("BASE".to_string());
        executor.record_compaction_summary(Some(SystemPrompt::Text("MARKER".to_string())), false);
        // Two consecutive per-step refreshes (simulating step 1 and step 2 of a
        // run where step 0 compacted once; the slot is unchanged across them).
        let step1 = executor
            .refresh_system_prompt_snapshot(Some(&base))
            .expect("step 1 folded");
        let step2 = executor
            .refresh_system_prompt_snapshot(Some(&base))
            .expect("step 2 folded");
        // `base` is a fresh stable input each call (never mutated), so each
        // fold is `merge(base, cumulative)` = base + MARKER once — not twice.
        assert_eq!(
            system_prompt_text(&step1).matches("MARKER").count(),
            1,
            "step 1 folds the summary once: {:?}",
            system_prompt_text(&step1)
        );
        assert_eq!(
            system_prompt_text(&step2).matches("MARKER").count(),
            1,
            "step 2 does not double-fold (base is fresh each step): {:?}",
            system_prompt_text(&step2)
        );
    }

    // === thinking-only handling (slice 39 §E) ==========================

    /// Slice 39 §E (issue #1727): a stream that produces ONLY a `Thinking`
    /// block (no `Text`, no `ToolUse`) is a "thinking-only" turn. The
    /// assistant message is NOT persisted (DeepSeek's chat API rejects
    /// assistant messages containing only a thinking block), and a single
    /// status is emitted at the clean no-tool-calls tail. Here the turn
    /// ends on `NoToolCalls`, history carries only the seeded user turn
    /// (no assistant), and the `Event::Status` carries the thinking-only
    /// message.
    #[tokio::test]
    async fn thinking_only_turn_not_persisted_and_emits_status() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(CallbackBridge::new(
            Some(tx.clone()),
            None,
            HookContext::new(),
        ));

        // A thinking block only — no text, no tool calls.
        let mut call = thinking_block(0, "pondering the request");
        call.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call]));

        let executor = HostAgentExecutor::new(
            mock,
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The thinking-only assistant turn is NOT persisted — only the
        // seeded user message remains (mirrors the retired turn handler).
        assert_eq!(
            history.len(),
            1,
            "thinking-only assistant must not be persisted: {:?}",
            sess.messages
        );

        // A single thinking-only status reached the event channel.
        let events = drain(&mut rx);
        let thinking_status = events.iter().find_map(|e| match e {
            Event::Status { message } if message.contains("reasoning but no answer") => {
                Some(message.clone())
            }
            _ => None,
        });
        assert!(
            thinking_status.is_some(),
            "expected a thinking-only status, got: {events:?}"
        );
        assert!(
            thinking_status
                .unwrap()
                .contains("Send a follow-up to retry")
        );
    }

    /// Slice 39 §E: a plain text turn (no thinking) is unaffected by the
    /// guard — the assistant is persisted and no thinking-only status is
    /// emitted. Regression guard that the persist guard targets thinking-ONLY
    /// turns, not all no-tool-calls turns.
    #[tokio::test]
    async fn text_only_turn_persisted_no_thinking_status() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(CallbackBridge::new(
            Some(tx.clone()),
            None,
            HookContext::new(),
        ));

        let mut call = text_block(0, "all done");
        call.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call]));

        let executor = HostAgentExecutor::new(
            mock,
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The text assistant turn IS persisted: [user, assistant].
        assert_eq!(history.len(), 2);

        // No thinking-only status (has_sendable was true via the Text block).
        let events = drain(&mut rx);
        let has_thinking_status = events.iter().any(|e| {
            matches!(e,
            Event::Status { message } if message.contains("reasoning but no answer"))
        });
        assert!(
            !has_thinking_status,
            "text-only turn must not emit a thinking-only status: {events:?}"
        );
        // A clean `end_turn` is not an output-limit cut either.
        assert!(
            !events.iter().any(|e| matches!(e,
                Event::Status { message } if message.contains("output token limit"))),
            "a completed text-only turn must not report an output-limit cut: {events:?}"
        );
    }

    /// A response the provider cut at its output cap with no tool call is a
    /// message the model never finished — seen live as a repetition loop that
    /// ran to `max_tokens` and ended the turn looking complete, the announced
    /// tool call never made. The tail must say what happened.
    #[tokio::test]
    async fn output_truncated_text_only_turn_emits_status() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(CallbackBridge::new(
            Some(tx.clone()),
            None,
            HookContext::new(),
        ));

        // Text runs to the cap mid-sentence; the stop reason says so.
        let mut call = text_block(0, "now update the six assertions. now update the six a");
        call.extend(finish("max_tokens"));
        let mock = Arc::new(MockLlm::new(vec![call]));

        let executor = HostAgentExecutor::new(
            mock,
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // What the user saw is still the record: [user, assistant].
        assert_eq!(history.len(), 2);

        let events = drain(&mut rx);
        let cut_status = events.iter().find_map(|e| match e {
            Event::Status { message } if message.contains("output token limit") => {
                Some(message.clone())
            }
            _ => None,
        });
        assert!(
            cut_status.is_some(),
            "expected an output-limit status, got: {events:?}"
        );
        assert!(cut_status.unwrap().contains("Send a follow-up to continue"));
    }

    /// The cut notice is the more specific one: a thinking-only response that
    /// hit the cap gets it alone, not a second "reasoning but no answer".
    #[tokio::test]
    async fn output_truncated_thinking_only_turn_emits_only_the_cut_status() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(CallbackBridge::new(
            Some(tx.clone()),
            None,
            HookContext::new(),
        ));

        let mut call = thinking_block(0, "pondering the request");
        call.extend(finish("max_tokens"));
        let mock = Arc::new(MockLlm::new(vec![call]));

        let executor = HostAgentExecutor::new(
            mock,
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(
            history.len(),
            1,
            "thinking-only assistant must not be persisted: {:?}",
            sess.messages
        );

        let events = drain(&mut rx);
        assert!(
            events.iter().any(|e| matches!(e,
                Event::Status { message } if message.contains("output token limit"))),
            "expected an output-limit status, got: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e,
                Event::Status { message } if message.contains("reasoning but no answer"))),
            "the cut notice replaces the thinking-only one: {events:?}"
        );
    }

    /// Slice 39 §E: a turn with a `Thinking` block ALONGSIDE sendable `Text`
    /// is NOT thinking-only (`has_sendable_assistant_content` is true) — the
    /// assistant is persisted (both blocks) and no thinking-only status is
    /// emitted. Guards that the flag is `!has_sendable`, not "has thinking".
    #[tokio::test]
    async fn thinking_plus_text_turn_persisted_no_thinking_status() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(CallbackBridge::new(
            Some(tx.clone()),
            None,
            HookContext::new(),
        ));

        // A thinking block followed by a text block — has_sendable is true.
        let mut call = thinking_block(0, "reasoning first");
        call.extend(text_block(1, "here is the answer"));
        call.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call]));

        let executor = HostAgentExecutor::new(
            mock,
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The assistant turn (thinking + text) IS persisted: [user, assistant].
        assert_eq!(history.len(), 2);
        // The persisted assistant carries BOTH a Thinking and a Text block.
        let assistant = &sess.messages[1];
        assert_eq!(assistant.role, "assistant");
        let has_thinking = assistant
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Thinking { .. }));
        let has_text = assistant
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { .. }));
        assert!(has_thinking, "persisted assistant keeps the thinking block");
        assert!(has_text, "persisted assistant keeps the text block");

        // No thinking-only status.
        let events = drain(&mut rx);
        let has_thinking_status = events.iter().any(|e| {
            matches!(e,
            Event::Status { message } if message.contains("reasoning but no answer"))
        });
        assert!(
            !has_thinking_status,
            "thinking+text turn must not emit a thinking-only status: {events:?}"
        );
    }

    /// Slice 39 §E (deferred-decide): when a thinking-only turn ALSO has a
    /// steer buffered mid-stream (`reduce_stream`'s `try_recv` catches it
    /// after the pre-request drain ran), the post-stream steer flush RESUMES
    /// the turn — so the thinking-only status is never emitted (the tail is
    /// not reached). This is the spurious-"turn ended"-before-resume guard
    /// the deferred-decide exists for. `with_steer_on_stream` injects the
    /// steer after the pre-request drain so `reduce_stream` catches it.
    #[tokio::test]
    async fn thinking_only_with_mid_stream_steer_resumes_no_status() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(CallbackBridge::new(
            Some(tx.clone()),
            None,
            HookContext::new(),
        ));
        let (steer_tx, steer_rx) = steer_channel();

        // Round 1: thinking-only — the mid-stream steer is caught + flushed,
        // resuming the turn (the tail / thinking-only status is NOT reached).
        let mut round1 = thinking_block(0, "pondering");
        round1.extend(finish("end_turn"));
        // Round 2: a text turn that ends the turn cleanly on NoToolCalls.
        let mut round2 = text_block(0, "done");
        round2.extend(finish("end_turn"));
        let mock = Arc::new(
            MockLlm::new(vec![round1, round2])
                .with_steer_on_stream(steer_tx, "follow up".to_string()),
        );

        let executor = HostAgentExecutor::new(
            mock,
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            Some(steer_rx),
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Round 1's thinking-only assistant was not persisted; the steer was
        // flushed as a user message; round 2's text assistant persisted.
        // [user("go"), user(steer), assistant(text)].
        assert_eq!(history.len(), 3);

        // No thinking-only status ever reached the channel — the resume
        // branch fired before the tail.
        let events = drain(&mut rx);
        let has_thinking_status = events.iter().any(|e| {
            matches!(e,
            Event::Status { message } if message.contains("reasoning but no answer"))
        });
        assert!(
            !has_thinking_status,
            "thinking-only turn that resumed for a steer must not emit the status: {events:?}"
        );
    }

    // === post-compact cleanup signal (slice 25c §E) =====================

    /// Slice 25c §E: a clean run (no compaction) leaves the cleanup slot
    /// `false`, so the host's post-`run` `take_pending_post_compact_cleanup`
    /// is a no-op (the `if needs_cleanup` branch in `mod.rs` is skipped — no
    /// spurious `post_compact_cleanup` / `emit_session_updated`). Mirrors
    /// `no_compaction_yields_none_summary` (25a) for the cleanup slot.
    #[tokio::test]
    async fn cleanup_signal_none_on_clean_run() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.compaction_calls(), 0);
        // No compaction ⇒ cleanup slot never set.
        assert!(
            !executor.take_pending_post_compact_cleanup(),
            "clean run must not signal post-compact cleanup"
        );
    }

    /// Slice 25c §E: the pre-request Phase-1 micro-compact (inside
    /// `run_compaction`, triggered before the stream request when the
    /// transcript holds a large tool result) clears the tool result in place —
    /// no `summary_prompt`, so it signals the cleanup slot (the non-merge XOR).
    /// Mirrors `micro_compact_clears_old_tool_results` but asserts the signal.
    #[tokio::test]
    async fn cleanup_signal_on_pre_request_micro() {
        let mut sess = fresh_session();
        seed_large_file_read(&mut sess);
        sess.add_message(Message {
            role: "assistant".to_string(),
            content: vec![ContentBlock::Text {
                text: "analysis done".to_string(),
                cache_control: None,
            }],
        });
        sess.add_message(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: "follow up".to_string(),
                cache_control: None,
            }],
        });
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        // High threshold ⇒ auto-compaction (Phase-2) won't fire; only the
        // Phase-1 micro-compact clears the tool result (no LLM call).
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            Some(CompactionProbe::new(
                compaction_config_high_threshold(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "what did the file say".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // Micro-compact is a no-API pass.
        assert_eq!(mock.compaction_calls(), 0);
        // The non-merge micro set the cleanup signal.
        assert!(
            executor.take_pending_post_compact_cleanup(),
            "pre-request micro-compact must signal post-compact cleanup"
        );
    }

    /// Slice 25c §E: the capacity-recovery Phase-1 micro-compact (inside
    /// `recover_context_overflow`, the best-effort in-place tool-result clear
    /// before forced LLM compaction) signals the cleanup slot when it clears
    /// enough to avoid the LLM call. Mirrors
    /// `capacity_micro_compact_clears_tool_results_in_recovery` but asserts the
    /// signal.
    #[tokio::test]
    async fn cleanup_signal_on_recovery_micro() {
        let mut sess = fresh_session();
        // A >32 KB `file_read` tool result pushes the transcript over the 2991
        // budget (Ollama / "llama2"). No CompactionProbe ⇒ run_compaction's
        // Phase-1 micro is skipped; only the capacity recovery's best-effort
        // micro runs (and clears enough — no LLM compaction).
        seed_large_file_read(&mut sess);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            Some(capacity_probe(ApiProvider::Ollama, "llama2")),
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "what did the file say".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // Recovery micro cleared the tool result before forced compaction was
        // needed — no LLM call.
        assert_eq!(mock.compaction_calls(), 0);
        // The non-merge recovery micro set the cleanup signal.
        assert!(
            executor.take_pending_post_compact_cleanup(),
            "recovery micro-compact must signal post-compact cleanup"
        );
    }

    /// Slice 25c §E: when capacity recovery's Phase-2 LLM compaction fails,
    /// Phase-3 hard-trim removes oldest messages (bounded by
    /// `MIN_RECENT_MESSAGES_TO_KEEP`) — a non-merge compaction that changes the
    /// transcript without a `summary_prompt`, so it signals the cleanup slot.
    /// Mirrors `capacity_over_budget_recovers_via_hard_trim` but asserts the
    /// signal.
    #[tokio::test]
    async fn cleanup_signal_on_hard_trim() {
        let mut sess = fresh_session();
        // 40 text messages × ~200 chars > 2991 budget (Ollama / "llama2").
        seed_text_messages(&mut sess, 40);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        // Compaction fails → Phase-3 hard trim is the fallback.
        let mock =
            Arc::new(MockLlm::new(vec![end_call()]).with_compaction_error("mock compaction error"));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            Some(capacity_probe(ApiProvider::Ollama, "llama2")),
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // Compaction was attempted (1 call) but failed; hard trim saved the turn.
        assert_eq!(mock.compaction_calls(), 1);
        assert!(history.len() < 42, "history len = {}", history.len());
        // The non-merge hard-trim set the cleanup signal.
        assert!(
            executor.take_pending_post_compact_cleanup(),
            "hard-trim must signal post-compact cleanup"
        );
    }

    /// The hard-trim boundary can land between an assistant `ToolUse` and its
    /// user `ToolResult` (the call here is big enough that the budget only
    /// fits once it is peeled off). The orphaned result must be swept, or the
    /// next request opens with a `role=tool` message that has no preceding
    /// `tool_calls` — GLM rejects that shape with 400 1214 "messages 参数非法"
    /// (forensic dump: `cad-model__a8KzpuU`, orphan `call_31ba44ba…` at wire
    /// index 1).
    #[tokio::test]
    async fn hard_trim_does_not_orphan_tool_results() {
        let mut sess = fresh_session();
        // estimate(m0..) and estimate(m1..) both exceed the 2991-token
        // Ollama/"llama2" budget; estimate(m2..) fits — the trim stops between
        // the call (m1) and its result (m2).
        sess.add_message(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: "x".repeat(9_000),
                cache_control: None,
            }],
        });
        sess.add_message(Message {
            role: "assistant".to_string(),
            content: vec![ContentBlock::ToolUse {
                id: "call_A".to_string(),
                name: "write_file".to_string(),
                input: serde_json::json!({ "content": "z".repeat(12_000) }),
                caller: None,
            }],
        });
        sess.add_message(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_A".to_string(),
                content: "ok".to_string(),
                is_error: None,
                content_blocks: None,
            }],
        });
        for (role, text) in [("user", "pad 1"), ("assistant", "pad 2"), ("user", "pad 3")] {
            sess.add_message(Message {
                role: role.to_string(),
                content: vec![ContentBlock::Text {
                    text: text.to_string(),
                    cache_control: None,
                }],
            });
        }
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        // Compaction fails → Phase-3 hard trim is the fallback.
        let mock =
            Arc::new(MockLlm::new(vec![end_call()]).with_compaction_error("mock compaction error"));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            Some(capacity_probe(ApiProvider::Ollama, "llama2")),
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert!(history.len() < 7, "hard-trim must have removed messages");
        // Invariant: no orphaned tool result survives the recovery.
        let call_ids: std::collections::HashSet<String> = history
            .messages()
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        for msg in history.messages() {
            for block in &msg.content {
                if let ContentBlock::ToolResult { tool_use_id, .. } = block {
                    assert!(
                        call_ids.contains(tool_use_id),
                        "orphaned result for {tool_use_id} survived hard-trim"
                    );
                }
            }
        }
        // Dropping the orphan also rewrote the transcript → cleanup signal.
        assert!(
            executor.take_pending_post_compact_cleanup(),
            "hard-trim must signal post-compact cleanup"
        );
    }

    /// Slice 25c §E: a successful Phase-2 LLM full-compaction records a
    /// `summary_prompt` (the 25a merge path) and does NOT set the cleanup slot
    /// — the `full→merge`, `micro/partial→cleanup` XOR. Guards against both
    /// signals firing on a plain full-compact (the host would run merge THEN a
    /// spurious cleanup that wipes the just-merged `last_system_prompt_hash`).
    /// Mirrors `capacity_over_budget_recovers_via_compaction` but asserts the
    /// XOR.
    #[tokio::test]
    async fn full_compact_does_not_signal_cleanup() {
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 40);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]).with_compaction_summary("SUMMARY"));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            Some(capacity_probe(ApiProvider::Ollama, "llama2")),
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.compaction_calls(), 1);
        assert!(history.len() < 42);
        // XOR: full-compact recorded a summary_prompt (merge path)…
        assert!(
            executor.take_pending_compaction_summary().prompt.is_some(),
            "full-compact records a summary_prompt for the 25a merge"
        );
        // …and did NOT set the cleanup slot (full→merge, not cleanup).
        assert!(
            !executor.take_pending_post_compact_cleanup(),
            "full-compact must not signal post-compact cleanup (full→merge XOR)"
        );
    }

    /// Slice 25c §E: `take_pending_post_compact_cleanup` is a one-shot drain
    /// (the `std::mem::replace(&mut *guard, false)` clears the slot on read),
    /// so the host's post-`run` closure doesn't see a stale `true` from a
    /// previous harvest. Mirrors the 25a `take_pending_compaction_summary`
    /// one-shot semantics.
    #[tokio::test]
    async fn take_pending_post_compact_cleanup_is_one_shot() {
        let mut sess = fresh_session();
        seed_large_file_read(&mut sess);
        sess.add_message(Message {
            role: "assistant".to_string(),
            content: vec![ContentBlock::Text {
                text: "analysis done".to_string(),
                cache_control: None,
            }],
        });
        sess.add_message(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: "follow up".to_string(),
                cache_control: None,
            }],
        });
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            Some(CompactionProbe::new(
                compaction_config_high_threshold(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "what did the file say".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // First take drains the slot (set by the pre-request micro).
        assert!(
            executor.take_pending_post_compact_cleanup(),
            "first take drains the signal set by the micro-compact"
        );
        // Second take is false — the slot was cleared on read.
        assert!(
            !executor.take_pending_post_compact_cleanup(),
            "second take is false — one-shot drain cleared the slot"
        );
    }

    // === compaction reinject (slice 25b §E) ==============================

    /// Build a [`ReinjectProbe`] whose `plan_state` + `todos` are populated
    /// with recognizable content (so reinject produces non-empty plan + todo
    /// candidates) and whose `recent_read_files` shares the session's
    /// `Arc<VecDeque<RecentReadFile>>`. Returns the `Arc`s too — tests assert
    /// on the probe and, for the dedup test, pre-compute the identical plan
    /// candidate from the same snapshot. `recent_read_files` is left as-is;
    /// callers populate it via [`Session::record_read_file_result`] before
    /// invoking this if they want that candidate.
    async fn populated_reinject_probe(
        sess: &Session,
        api_provider: ApiProvider,
    ) -> (SharedPlanState, SharedTodoList, ReinjectProbe) {
        let plan_state = new_shared_plan_state();
        plan_state.lock().await.update(UpdatePlanArgs {
            explanation: Some("plan-explanation".to_string()),
            plan: vec![PlanItemArg {
                step: "plan-step-one".to_string(),
                status: StepStatus::InProgress,
            }],
        });
        let todos = new_shared_todo_list();
        todos
            .lock()
            .await
            .add("todo-item-content".to_string(), TodoStatus::Pending);
        let probe = ReinjectProbe::new(
            Arc::clone(&plan_state),
            Arc::clone(&todos),
            Arc::clone(&sess.recent_read_files),
            Arc::clone(&sess.recent_media),
            sess.model.clone(),
            api_provider,
            crate::config_types::effective_context_window(api_provider, &sess.model, None),
        );
        (plan_state, todos, probe)
    }

    /// Slice 25b §E: a `run` that triggers Phase-2 auto-compaction re-inserts
    /// the plan / todos / read_files attachment messages into the compacted
    /// transcript DURING `run` (via the [`ReinjectProbe`]), so the model keeps
    /// its working set. Mirrors `run_compaction_records_summary_prompt` (25a)
    /// but asserts the reinject seam — the compacted-out attachments resurface
    /// as `<system-reminder>` user messages in the post-run transcript.
    #[tokio::test]
    async fn reinject_pushes_plan_todo_readfile_candidates_after_compact() {
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 12);
        // Populate the host state the probe reaches during `run`.
        sess.record_read_file_result(
            &serde_json::json!({"path": "read_file_path.rs"}),
            "file contents here",
        );
        let (_, _, probe) = populated_reinject_probe(&sess, ApiProvider::Deepseek).await;
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(
            MockLlm::new(vec![end_call()]).with_compaction_summary("Conversation summary."),
        );
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            Some(CompactionProbe::new(
                compaction_config_low_threshold(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        )
        .with_reinject(Some(probe));
        let reason = executor
            .run(&mut history, "continue".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.compaction_calls(), 1, "Phase-2 auto-compaction fired");
        // Slice 25b §E: the compacted-out attachments resurface as
        // `<system-reminder>` user messages in the live transcript.
        let transcript: String = history
            .messages()
            .iter()
            .flat_map(|m| {
                m.content.iter().filter_map(|b| match b {
                    ContentBlock::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            transcript.contains("plan-step-one"),
            "plan candidate re-injected after compaction"
        );
        assert!(
            transcript.contains("Active todos resumed"),
            "todo candidate re-injected after compaction"
        );
        assert!(
            transcript.contains("read_file_path.rs"),
            "read_files candidate re-injected after compaction"
        );
    }

    /// Slice 25b §E: reinject dedups against the live transcript — a candidate
    /// already present (byte-stable equality, matching slice 24's host-side
    /// dedup) is not re-pushed. Exercises the dedup gate directly via the same
    /// private method `run_compaction`'s Ok arm calls.
    #[tokio::test]
    async fn reinject_dedup_skips_already_present() {
        let mut sess = fresh_session();
        let (plan_state, _todos, probe) =
            populated_reinject_probe(&sess, ApiProvider::Deepseek).await;
        // Pre-compute the exact plan candidate the method will build (same
        // snapshot ⇒ same summary ⇒ same `<system-reminder>` message) and
        // pre-push it so dedup must skip it on re-inject.
        let snapshot = plan_state.lock().await.snapshot();
        let plan_summary =
            crate::compaction::attachment_reinject::format_plan_reinject_summary(&snapshot)
                .expect("non-empty plan ⇒ summary");
        let plan_candidate =
            crate::compaction::attachment_reinject::reinject_plan_attachment(&plan_summary)
                .expect("non-empty summary ⇒ candidate");
        let mut history = SessionChatHistory::new(&mut sess);
        history.push(plan_candidate.clone());
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_reinject(Some(probe));
        let pushed = executor
            .reinject_compaction_attachments(&mut history, None)
            .await;
        // The plan candidate was deduped (already present); only the todo
        // candidate is pushed (read_files is empty here).
        assert_eq!(
            pushed, 1,
            "plan candidate skipped by dedup; only todo pushed"
        );
        let plan_count = history
            .messages()
            .iter()
            .filter(|m| *m == &plan_candidate)
            .count();
        assert_eq!(plan_count, 1, "pre-pushed plan candidate not duplicated");
    }

    /// Slice 25b §E: on the context-overflow recovery path (the
    /// `recover_context_overflow` Ok arm), reinject budget-trials each
    /// candidate against `history.messages()` + the static `config.system`
    /// snapshot and skips over-budget ones. A tiny `target_budget` rejects
    /// every candidate (the candidate text alone exceeds 1 token). Exercises
    /// the budget gate directly via the same private method (the `Some` budget
    /// path).
    #[tokio::test]
    async fn reinject_budget_skips_oversized() {
        let mut sess = fresh_session();
        let (_, _, probe) = populated_reinject_probe(&sess, ApiProvider::Deepseek).await;
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_reinject(Some(probe));
        let before = history.messages().len();
        let pushed = executor
            .reinject_compaction_attachments(&mut history, Some(1))
            .await;
        assert_eq!(pushed, 0, "tiny budget rejects all over-budget candidates");
        assert_eq!(
            history.messages().len(),
            before,
            "no over-budget candidate was pushed"
        );
    }

    /// Slice 25b §E: with a [`TurnMetaProbe`] wired, each pushed reinject
    /// candidate is enriched with a leading `<turn_meta>` `ContentBlock::Text`
    /// (the slice-24 `[turn_meta, system-reminder]` shape), so byte-stable
    /// equality still holds for the next turn's dedup. Exercises the enrich
    /// gate directly.
    #[tokio::test]
    async fn reinject_enriches_with_turn_meta() {
        let mut sess = fresh_session();
        let (_, _, probe) = populated_reinject_probe(&sess, ApiProvider::Deepseek).await;
        let turn_meta = turn_meta_probe(&sess);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_reinject(Some(probe))
        .with_turn_meta(Some(turn_meta));
        let pushed = executor
            .reinject_compaction_attachments(&mut history, None)
            .await;
        assert!(pushed > 0, "plan + todo candidates pushed");
        // Every pushed candidate (the trailing user messages) starts with the
        // `<turn_meta>` block.
        let messages = history.messages();
        let reinjected = messages.iter().rev().take(pushed).collect::<Vec<_>>();
        assert_eq!(
            reinjected.len(),
            pushed,
            "trailing messages match the pushed count"
        );
        for msg in &reinjected {
            match msg.content.first() {
                Some(ContentBlock::Text { text, .. }) => {
                    assert!(
                        text.contains("<turn_meta>"),
                        "reinject candidate enriched with leading <turn_meta>"
                    );
                }
                other => panic!("expected leading <turn_meta> Text block, got {other:?}"),
            }
        }
    }

    /// Slice 25b §E: absent [`ReinjectProbe`] (`.with_reinject(None)`) ⇒ reinject
    /// is a no-op (early return, 0 pushed). Embeds / tests that don't opt in
    /// are unaffected — matches the absent-probe precedent for the other
    /// probes. Exercises the same private method both full-compact Ok arms call.
    #[tokio::test]
    async fn reinject_no_probe_is_noop() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_reinject(None);
        let before = history.messages().len();
        let pushed = executor
            .reinject_compaction_attachments(&mut history, None)
            .await;
        assert_eq!(pushed, 0, "no probe ⇒ reinject is a no-op");
        assert_eq!(history.messages().len(), before);
    }

    // === reinject provider-budget (slice 31 §E) ===========================

    /// Slice 31 §E: `ReinjectProbe::provider_input_budget()` returns `Some`
    /// for a known provider/model pair (Ollama / "llama2" → 2991 tokens).
    #[test]
    fn reinject_provider_budget_known_returns_some() {
        let probe = ReinjectProbe::new(
            new_shared_plan_state(),
            new_shared_todo_list(),
            Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
            Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
            "llama2".to_string(),
            ApiProvider::Ollama,
            crate::config_types::effective_context_window(ApiProvider::Ollama, "llama2", None),
        );
        let budget = probe.provider_input_budget();
        assert!(budget.is_some(), "known model ⇒ Some budget");
        assert!(budget.unwrap() > 0, "budget must be positive");
    }

    /// Slice 31 §E: `ReinjectProbe::provider_input_budget()` matches
    /// `context_input_budget_for_provider(api_provider, &model)` — proving
    /// the helper wires the probe's fields to the same budget production uses
    /// (`mod.rs:1465`).
    #[test]
    fn reinject_provider_budget_matches_context_input_budget_for_provider() {
        let model = "llama2".to_string();
        let provider = ApiProvider::Ollama;
        let probe = ReinjectProbe::new(
            new_shared_plan_state(),
            new_shared_todo_list(),
            Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
            Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
            model.clone(),
            provider,
            crate::config_types::effective_context_window(provider, &model, None),
        );
        assert_eq!(
            probe.provider_input_budget(),
            context_input_budget_for_provider(provider, &model),
        );
    }

    /// Slice 31 §E: `run_compaction`'s Ok arm now passes the provider budget
    /// (via `ReinjectProbe::provider_input_budget()`) instead of `None`. A
    /// combined `read_files` candidate (10 entries × 1.2 KB preview each ≈ 12 KB
    /// ≈ 4.5K conservative tokens) exceeds the Ollama/llama2 budget (2991
    /// tokens) and is skipped on the auto-compact path — previously it would
    /// have been pushed unconditionally (`None` budget). The small plan
    /// candidate (well under budget) is still pushed.
    #[tokio::test]
    async fn reinject_auto_compact_respects_provider_budget() {
        let mut sess = fresh_session();
        // Known model so `provider_input_budget()` returns `Some(2991)`.
        sess.model = "llama2".to_string();
        seed_text_messages(&mut sess, 12);
        // Seed 10 read_files (each preview capped at 1.2 KB → combined
        // candidate ≈ 12 KB ≈ 4.5K conservative tokens > 2991 budget).
        for i in 0..10 {
            sess.record_read_file_result(
                &serde_json::json!({"path": format!("big_file_{i}.rs")}),
                &"x".repeat(1_200),
            );
        }
        let (_, _, probe) = populated_reinject_probe(&sess, ApiProvider::Ollama).await;
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(
            MockLlm::new(vec![end_call()]).with_compaction_summary("Conversation summary."),
        );
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            Some(CompactionProbe::new(
                compaction_config_low_threshold(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        )
        .with_reinject(Some(probe));
        let reason = executor
            .run(&mut history, "continue".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.compaction_calls(), 1, "Phase-2 auto-compaction fired");
        let transcript: String = history
            .messages()
            .iter()
            .flat_map(|m| {
                m.content.iter().filter_map(|b| match b {
                    ContentBlock::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
            })
            .collect::<Vec<_>>()
            .join("\n");
        // Plan candidate is small (well under 2991 tokens) → pushed.
        assert!(
            transcript.contains("plan-step-one"),
            "plan candidate reinjected (under provider budget)"
        );
        // Combined read_files candidate exceeds 2991 tokens → skipped.
        assert!(
            !transcript.contains("big_file_0.rs"),
            "read_files candidate skipped (exceeds provider budget after auto-compact)"
        );
    }

    // === read_file observe site (slice 25b §E follow-on) ==================

    /// Build a [`ReinjectProbe`] sharing the session's `recent_read_files`
    /// `Arc` (so tests can assert on the live queue after `run`), carrying the
    /// session's model for `compact_tool_result_for_context`.
    fn read_file_reinject_probe(sess: &Session, api_provider: ApiProvider) -> ReinjectProbe {
        ReinjectProbe::new(
            new_shared_plan_state(),
            new_shared_todo_list(),
            Arc::clone(&sess.recent_read_files),
            Arc::clone(&sess.recent_media),
            sess.model.clone(),
            api_provider,
            crate::config_types::effective_context_window(api_provider, &sess.model, None),
        )
    }

    /// Snapshot the `recent_read_files` queue as a `Vec<RecentReadFile>` clone.
    fn recent_read_files_snapshot(sess: &Session) -> Vec<crate::session::RecentReadFile> {
        sess.recent_read_files
            .lock()
            .expect("recent_read_files poisoned")
            .iter()
            .cloned()
            .collect()
    }

    #[tokio::test]
    async fn read_file_observe_populates_recent_read_files() {
        let mut sess = fresh_session();
        let probe = read_file_reinject_probe(&sess, ApiProvider::Deepseek);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![read_file_call("src/lib.rs"), end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            read_file_tools(ReadFileSpec::new("pub fn library() {}")),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_reinject(Some(probe));
        let reason = executor
            .run(&mut history, "read the file".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        let entries = recent_read_files_snapshot(&sess);
        assert_eq!(entries.len(), 1, "one read_file result observed");
        assert_eq!(entries[0].path, "src/lib.rs");
        assert!(
            entries[0].output_preview.contains("pub fn library()"),
            "preview retains the (sanitized) file content: {:?}",
            entries[0].output_preview
        );
    }

    #[tokio::test]
    async fn read_file_observe_skips_non_read_file_tools() {
        let mut sess = fresh_session();
        let probe = read_file_reinject_probe(&sess, ApiProvider::Deepseek);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        // Use the echo tool (name "echo") — not "read_file".
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());
        let mut echo_round = text_block(0, "echoing");
        echo_round.extend(tool_use_block(1, "call_1", "echo", r#"{"text":"hi"}"#));
        echo_round.extend(finish("tool_use"));
        let mock = Arc::new(MockLlm::new(vec![echo_round, end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_reinject(Some(probe));
        executor
            .run(&mut history, "echo something".to_string())
            .await
            .expect("run");
        let entries = recent_read_files_snapshot(&sess);
        assert!(entries.is_empty(), "non-read_file tools are not observed");
    }

    #[tokio::test]
    async fn read_file_observe_skips_failed_read_file() {
        let mut sess = fresh_session();
        let probe = read_file_reinject_probe(&sess, ApiProvider::Deepseek);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![read_file_call("missing.rs"), end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            read_file_tools(ReadFileSpec::failing("Error: file not found")),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_reinject(Some(probe));
        executor
            .run(&mut history, "read the file".to_string())
            .await
            .expect("run");
        let entries = recent_read_files_snapshot(&sess);
        assert!(
            entries.is_empty(),
            "a failed read_file (success: false) must not be observed"
        );
    }

    #[tokio::test]
    async fn read_file_observe_dedup_by_path_keeps_latest() {
        let mut sess = fresh_session();
        let probe = read_file_reinject_probe(&sess, ApiProvider::Deepseek);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        // Two read_file calls to the same path in one round, each stamped with
        // its own `n`; results are recorded in call order, so the second
        // content is the latest.
        let mock = Arc::new(MockLlm::new(vec![
            {
                let mut c = text_block(0, "reading the file twice");
                c.extend(tool_use_block(
                    1,
                    "call_1",
                    "read_file",
                    r#"{"path":"src/lib.rs","n":1}"#,
                ));
                c.extend(tool_use_block(
                    2,
                    "call_2",
                    "read_file",
                    r#"{"path":"src/lib.rs","n":2}"#,
                ));
                c.extend(finish("tool_use"));
                c
            },
            end_call(),
        ]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            read_file_tools(ReadFileSpec::stamping("n")),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_reinject(Some(probe));
        executor
            .run(&mut history, "read the file twice".to_string())
            .await
            .expect("run");
        let entries = recent_read_files_snapshot(&sess);
        assert_eq!(entries.len(), 1, "dedup by path keeps one entry");
        assert!(
            entries[0].output_preview.contains("read n=2")
                && !entries[0].output_preview.contains("read n=1"),
            "latest content retained: {:?}",
            entries[0].output_preview
        );
    }

    #[tokio::test]
    async fn read_file_observe_strips_hidden_unicode() {
        // Security: the observe feeds `compact_tool_result_for_context`, which
        // runs `partially_sanitize_unicode` (HackerOne #3086545). A zero-width
        // char (U+200B) injected into file content must not survive into the
        // retained preview — otherwise it would be re-injected post-compaction.
        let mut sess = fresh_session();
        let probe = read_file_reinject_probe(&sess, ApiProvider::Deepseek);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![read_file_call("evil.txt"), end_call()]));
        // Content with a zero-width space injected mid-token.
        let poisoned = "clean_start\u{200B}secret_end".to_string();
        let executor = HostAgentExecutor::new(
            mock.clone(),
            read_file_tools(ReadFileSpec::new(&poisoned)),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_reinject(Some(probe));
        executor
            .run(&mut history, "read the file".to_string())
            .await
            .expect("run");
        let entries = recent_read_files_snapshot(&sess);
        assert_eq!(entries.len(), 1);
        assert!(
            !entries[0].output_preview.contains('\u{200B}'),
            "zero-width char must be stripped from the retained preview: {:?}",
            entries[0].output_preview
        );
        assert!(
            entries[0].output_preview.contains("clean_start"),
            "non-hidden content retained: {:?}",
            entries[0].output_preview
        );
    }

    #[tokio::test]
    async fn read_file_observe_none_reinject_is_noop() {
        // No `ReinjectProbe` ⇒ the observe site must be a silent no-op (no
        // panic, no mutation) — mirrors `reinject_no_probe_is_noop` for the
        // observe (write) side.
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![read_file_call("src/lib.rs"), end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            read_file_tools(ReadFileSpec::new("pub fn library() {}")),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_reinject(None);
        executor
            .run(&mut history, "read the file".to_string())
            .await
            .expect("run");
        let entries = recent_read_files_snapshot(&sess);
        assert!(
            entries.is_empty(),
            "no reinject probe ⇒ observe is a no-op, recent_read_files untouched"
        );
    }

    // === capacity helpers ================================================

    fn capacity_probe(api_provider: ApiProvider, model: &str) -> CapacityProbe {
        CapacityProbe::new(
            api_provider,
            model.to_string(),
            crate::config_types::effective_context_window(api_provider, model, None),
            CompactionConfig::default(),
            PathBuf::from("/tmp/codesmith-test"),
        )
    }

    /// Construct an enabled `CapacityGateProbe` (Gate A) with a very low
    /// model prior (`fallback_default = 0.1`) so any non-trivial observation
    /// triggers a non-`NoIntervention` decision. Used for seam-1 wiring +
    /// cooldown tests.
    fn capacity_gate_probe(
        model: &str,
        turn_index: u64,
        working_set: Arc<Mutex<WorkingSet>>,
    ) -> CapacityGateProbe {
        let mut model_priors = HashMap::new();
        model_priors.insert("fallback_default".to_string(), 0.1);
        let config = crate::capacity::CapacityControllerConfig {
            enabled: true,
            min_turns_before_guardrail: 0,
            model_priors,
            ..Default::default()
        };
        CapacityGateProbe::new(
            Arc::new(Mutex::new(crate::capacity::CapacityController::new(config))),
            model.to_string(),
            crate::config_types::effective_context_window(ApiProvider::Deepseek, model, None),
            PathBuf::from("/tmp/codesmith-test"),
            working_set,
            8,
            turn_index,
        )
    }

    /// Construct a disabled `CapacityGateProbe`: [`capacity_gate_probe`]'s
    /// config with `enabled: false`, so the flag alone is what keeps the slots
    /// empty. With the default config the pre-request snapshot of a one-step
    /// text turn is Low risk (prior 3.8): the controller would decide nothing
    /// even if `enabled` were ignored.
    fn disabled_capacity_gate_probe(
        model: &str,
        turn_index: u64,
        working_set: Arc<Mutex<WorkingSet>>,
    ) -> CapacityGateProbe {
        let mut model_priors = HashMap::new();
        model_priors.insert("fallback_default".to_string(), 0.1);
        CapacityGateProbe::new(
            Arc::new(Mutex::new(crate::capacity::CapacityController::new(
                crate::capacity::CapacityControllerConfig {
                    enabled: false,
                    min_turns_before_guardrail: 0,
                    model_priors,
                    ..Default::default()
                },
            ))),
            model.to_string(),
            crate::config_types::effective_context_window(ApiProvider::Deepseek, model, None),
            PathBuf::from("/tmp/codesmith-test"),
            working_set,
            8,
            turn_index,
        )
    }

    // === capacity tests ==================================================

    #[tokio::test]
    async fn capacity_none_is_noop() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // No capacity probe ⇒ no preflight, no compaction call.
        assert_eq!(mock.compaction_calls(), 0);
    }

    #[tokio::test]
    async fn capacity_within_budget_proceeds() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        // Ollama / "llama2" → context_window 8192, budget = 8192 − 4096 − 1024 − 81
        // (small-window extra headroom = window/100) = 2991 tokens. A single "hello"
        // (~17 tokens) is far under budget.
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            Some(capacity_probe(ApiProvider::Ollama, "llama2")),
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.compaction_calls(), 0);
    }

    #[tokio::test]
    async fn capacity_over_budget_recovers_via_compaction() {
        let mut sess = fresh_session();
        // 40 text messages × ~200 chars ≈ 40 × 75 × 1.5 + framing ≈ 3615
        // tokens > 2991 budget (Ollama / "llama2").
        seed_text_messages(&mut sess, 40);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]).with_compaction_summary("SUMMARY"));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            Some(capacity_probe(ApiProvider::Ollama, "llama2")),
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // One forced-compaction `create_message` call during recovery.
        assert_eq!(mock.compaction_calls(), 1);
        // Transcript shrank: 40 seeded + user + assistant ≪ 42.
        assert!(history.len() < 42);
    }

    /// Tight small-window ordering (context-engineering §3): a "test-128k"
    /// model whose transcript exceeds the tightened compaction trigger
    /// (`compaction_threshold_for_model` = 63,333 raw tokens) but whose
    /// conservative estimate stays under the preflight budget
    /// (128,000 − 4,096 − 1,024 − 1,280 = 121,600) must compact through the
    /// clean automatic path — never emergency recovery, never a provider
    /// context-length rejection. Under the old fixed-buffer threshold
    /// (95,000) no compaction would fire at all.
    #[tokio::test]
    async fn capacity_small_window_auto_compacts_before_preflight_budget() {
        let mut sess = fresh_session();
        // 70 messages × 4,200 'x' chars = 1,050 raw tokens each (chars/4):
        // summarizable ≈ 66 × 1,050 = 69,300 > 63,333 trigger, while the
        // conservative estimate ≈ 70 × 1,050 × 1.5 + framing ≈ 111,150 stays
        // under the 121,600 preflight budget.
        let body = "x".repeat(4_200);
        for i in 0..70 {
            sess.add_message(Message {
                role: if i % 2 == 0 {
                    "user".to_string()
                } else {
                    "assistant".to_string()
                },
                content: vec![ContentBlock::Text {
                    text: body.clone(),
                    cache_control: None,
                }],
            });
        }
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]).with_compaction_summary("SUMMARY"));
        let threshold = crate::models::compaction_threshold_for_model("test-128k");
        assert_eq!(threshold, 63_333);
        let compaction_config = CompactionConfig {
            token_threshold: threshold,
            model: "test-128k".to_string(),
            ..CompactionConfig::default()
        };
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            Some(CompactionProbe::new(
                compaction_config.clone(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            Some(CapacityProbe::new(
                ApiProvider::Deepseek,
                "test-128k".to_string(),
                crate::config_types::effective_context_window(
                    ApiProvider::Deepseek,
                    "test-128k",
                    None,
                ),
                compaction_config,
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // The conservative estimate never exceeded the budget, so this
        // compaction call can only come from the automatic `run_compaction`
        // path — emergency recovery never ran.
        assert_eq!(mock.compaction_calls(), 1);
        assert!(history.len() < 71, "history len = {}", history.len());
    }

    #[tokio::test]
    async fn capacity_over_budget_recovers_via_hard_trim() {
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 40);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        // Compaction fails → hard trim is the fallback.
        let mock =
            Arc::new(MockLlm::new(vec![end_call()]).with_compaction_error("mock compaction error"));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            Some(capacity_probe(ApiProvider::Ollama, "llama2")),
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // Compaction was attempted (1 call) but failed; hard trim saved the turn.
        assert_eq!(mock.compaction_calls(), 1);
        // Hard trim removed oldest messages until under budget (keeping ≥ 4).
        // The transcript shrank from 40 seeded + user text = 41 to well under
        // that, then the assistant turn added 1. Exact count depends on the
        // trim loop; the proof is the reduction + the turn succeeded.
        assert!(history.len() < 42, "history len = {}", history.len());
    }

    #[tokio::test]
    async fn capacity_micro_compact_clears_tool_results_in_recovery() {
        let mut sess = fresh_session();
        // A >32 KB `file_read` tool result pushes the transcript over budget.
        // CompactionProbe is None, so run_compaction doesn't micro-compact —
        // only the capacity recovery's best-effort micro-compact runs.
        seed_large_file_read(&mut sess);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            Some(capacity_probe(ApiProvider::Ollama, "llama2")),
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "what did the file say".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // Micro-compact cleared the tool result before forced compaction was
        // needed — no LLM call.
        assert_eq!(mock.compaction_calls(), 0);
        // The tool result is now the cleared placeholder.
        let placeholder = "[tool result cleared for context economy]";
        match &history.messages()[1].content[0] {
            ContentBlock::ToolResult { content, .. } => {
                assert_eq!(content, placeholder, "tool result was micro-compacted");
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn capacity_recovery_fails_proceeds_with_request() {
        let mut sess = fresh_session();
        // Ten large text messages + user text = 11 messages, well over the
        // 2991 budget. Compaction is attempted (enough messages beyond the
        // keep-recent window for plan_compaction to produce summarize
        // indices) but the mock errors. Hard trim can't bring 4 × 10K-char
        // messages under 2991, so recovery fails — the request goes out
        // anyway (Proceed), and the mock returns a canned reply.
        let body = "x".repeat(10_000);
        for _ in 0..10 {
            sess.add_message(Message {
                role: "user".to_string(),
                content: vec![ContentBlock::Text {
                    text: body.clone(),
                    cache_control: None,
                }],
            });
        }
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock =
            Arc::new(MockLlm::new(vec![end_call()]).with_compaction_error("mock compaction error"));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            Some(capacity_probe(ApiProvider::Ollama, "llama2")),
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        // Recovery failed but the budget wasn't exhausted (attempts = 0 <
        // MAX), so the request went out (Proceed) and the mock replied.
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.compaction_calls(), 1);
    }

    // === reactive capacity recovery (seam 2) ===============================
    //
    // When the provider rejects a request with a context-length error before
    // the stream opens, the executor classifies it (`is_context_length_error_message`)
    // and triggers `recover_context_overflow`, then restarts the step so the
    // request snapshot picks up the compacted transcript (mirrors
    // the retired turn handler). `MockRound::StreamOpenErr` makes
    // `create_message_stream` itself return `Err` (a pre-stream rejection),
    // distinct from `StreamErr` (mid-flight death → transparent retry).

    /// A context-length rejection recovers via emergency compaction and the
    /// turn proceeds (happy path). The transcript is seeded under the local
    /// budget estimate so the preflight (seam 1) does not fire — the rejection
    /// comes from the provider, exercising the reactive seam-2 path.
    #[tokio::test]
    async fn reactive_recovery_recovers_on_context_length_error() {
        let mut sess = fresh_session();
        // 10 text messages (~750 tokens) ≪ the 2991 Ollama/llama2 budget, so
        // the preflight proceeds; the provider "rejects" with a context-length
        // error (its real count exceeds its limit).
        seed_text_messages(&mut sess, 10);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let ctx_len_msg = "This model's maximum context length is 128000 tokens, \
                           however you requested 200000 tokens.";
        let mock = Arc::new(
            MockLlm::with_rounds(vec![
                MockRound::StreamOpenErr(ctx_len_msg.to_string()),
                MockRound::Events(end_call()),
            ])
            .with_compaction_summary("SUMMARY"),
        );
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            Some(capacity_probe(ApiProvider::Ollama, "llama2")),
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run should succeed after reactive recovery");
        assert_eq!(reason, StopReason::NoToolCalls);
        // The reactive recovery ran one forced-compaction LLM call.
        assert_eq!(mock.compaction_calls(), 1);
        // create_message_stream was called twice: the rejected attempt, then
        // the post-recovery successful round.
        assert_eq!(mock.requests().len(), 2);
        // The transcript was compacted (10 seeded + user → a few messages).
        assert!(history.len() <= 6, "history len = {}", history.len());
    }

    /// A `ChatHistory` that counts whole-transcript replacements.
    #[derive(Default)]
    struct CountingHistory {
        inner: codesmith_agent::memory::VecChatHistory,
        replacements: usize,
    }

    impl ChatHistory for CountingHistory {
        fn messages(&self) -> Vec<Message> {
            self.inner.messages()
        }
        fn push(&mut self, message: Message) {
            self.inner.push(message);
        }
        fn clear(&mut self) {
            self.inner.clear();
        }
        fn replace_all(&mut self, reason: &'static str, messages: Vec<Message>) {
            self.replacements += 1;
            self.inner.replace_all(reason, messages);
        }
        fn len(&self) -> usize {
            self.inner.len()
        }
    }

    /// A recovery whose hard trim removes nothing (the transcript is already
    /// at the keep-recent floor) must not rewrite the transcript: the
    /// hand-rolled arm replaced it with a byte-identical list, journaling a
    /// full rebuild and recording a trim that never happened.
    #[tokio::test]
    async fn overflow_recovery_that_trims_nothing_leaves_the_transcript_unreplaced() {
        // No compaction reply: Phase 2 (the forced compaction) fails, so only
        // the hard trim can act.
        let mock = Arc::new(MockLlm::new(vec![]));
        let client: LlmClientHandle = mock.clone();
        let executor = HostAgentExecutor::new(
            mock,
            Arc::new(ToolSet::new()),
            Arc::new(codesmith_agent::callback::NoopCallback),
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            Some(capacity_probe(ApiProvider::Ollama, "llama2")),
            None,
            None,
            None,
        );
        let mut history = CountingHistory::default();
        history.push(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: "x".repeat(20_000),
                cache_control: None,
            }],
        });

        let recovered = executor
            .recover_context_overflow(&client, &mut history, None, 1_000, "test", 0)
            .await;

        assert!(!recovered, "nothing can be trimmed at the floor");
        assert_eq!(
            history.replacements, 0,
            "a no-op trim must not replace the transcript"
        );
    }

    /// The coordinator's ticket-board digest is pushed once per run. Step 0
    /// runs again after a reactive context recovery, and the board used to
    /// land a second time — the model read it twice and the journal carried
    /// both copies.
    #[tokio::test]
    async fn ticket_board_digest_is_not_repeated_on_a_retried_first_step() {
        struct FixedDigestNote;
        #[async_trait]
        // Qualified path on purpose: `scripts/capability-graph.py` counts an
        // unqualified `impl Seam for` in any file, tests included.
        impl crate::host_services::OpenTicketsNote for FixedDigestNote {
            async fn open_tickets_digest(&self) -> Option<String> {
                Some("T-1: open and unassigned".to_string())
            }
        }
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 10);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let ctx_len_msg = "This model's maximum context length is 128000 tokens, \
                           however you requested 200000 tokens.";
        let mock = Arc::new(
            MockLlm::with_rounds(vec![
                MockRound::StreamOpenErr(ctx_len_msg.to_string()),
                MockRound::Events(end_call()),
            ])
            .with_compaction_summary("SUMMARY"),
        );
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            Some(capacity_probe(ApiProvider::Ollama, "llama2")),
            None,
            None,
            None,
        )
        .with_open_tickets_note(Some(Arc::new(FixedDigestNote)))
        .with_turn_mode(AppMode::Coordinator);

        executor
            .run(&mut history, "route this".to_string())
            .await
            .expect("the turn recovers");
        assert_eq!(
            mock.requests().len(),
            2,
            "the rejected attempt, then the recovered one"
        );
        let boards = history
            .messages()
            .iter()
            .filter(|m| format!("{:?}", m.content).contains("T-1: open and unassigned"))
            .count();
        assert_eq!(boards, 1, "one digest per run");
    }

    /// A non-context-length pre-stream error (timeout) is not recovered — it
    /// hard-fails the turn immediately, with no compaction attempt.
    #[tokio::test]
    async fn reactive_recovery_non_context_length_error_hard_fails() {
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 10);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        // "Connection timed out" classifies as Timeout, not context-length.
        let mock = Arc::new(MockLlm::with_rounds(vec![MockRound::StreamOpenErr(
            "Connection timed out".to_string(),
        )]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            Some(capacity_probe(ApiProvider::Ollama, "llama2")),
            None,
            None,
            None,
        );
        let err = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect_err("non-context-length error should hard-fail");
        assert!(
            err.to_string().contains("Connection timed out"),
            "err = {err}"
        );
        // No recovery attempted for a non-context-length error.
        assert_eq!(mock.compaction_calls(), 0);
    }

    /// A context-length rejection where emergency compaction fails (and the
    /// transcript can't be trimmed below the local estimate) hard-fails the
    /// turn — recovery failure is not a fall-through-to-Proceed here (unlike
    /// the preflight path), because the provider already rejected the request.
    #[tokio::test]
    async fn reactive_recovery_failed_hard_fails() {
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 10);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let ctx_len_msg = "This model's maximum context length is 128000 tokens.";
        // Compaction errors, and the transcript is already under the local
        // estimate so the hard-trim can't shrink it → recovery fails.
        let mock = Arc::new(
            MockLlm::with_rounds(vec![MockRound::StreamOpenErr(ctx_len_msg.to_string())])
                .with_compaction_error("mock compaction error"),
        );
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            Some(capacity_probe(ApiProvider::Ollama, "llama2")),
            None,
            None,
            None,
        );
        let err = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect_err("recovery failure should hard-fail");
        assert!(
            err.to_string().contains("maximum context length"),
            "err = {err}"
        );
        // Compaction was attempted (1 create_message call) but failed.
        assert_eq!(mock.compaction_calls(), 1);
    }

    /// Without a capacity probe, reactive recovery is disabled — a
    /// context-length rejection hard-fails (no in-band fallback).
    #[tokio::test]
    async fn reactive_recovery_without_capacity_probe_hard_fails() {
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 10);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let ctx_len_msg = "This model's maximum context length is 128000 tokens.";
        let mock = Arc::new(MockLlm::with_rounds(vec![MockRound::StreamOpenErr(
            ctx_len_msg.to_string(),
        )]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None, // no capacity probe ⇒ reactive recovery disabled
            None,
            None,
            None,
        );
        let err = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect_err("no probe ⇒ context-length error hard-fails");
        assert!(
            err.to_string().contains("maximum context length"),
            "err = {err}"
        );
        assert_eq!(mock.compaction_calls(), 0);
    }

    /// Reactive recovery surfaces status events on the host's `Event` channel
    /// (the "Emergency context compaction started/complete" guardrail
    /// surfacing), proving the host UI sees the recovery happen.
    #[tokio::test]
    async fn reactive_recovery_surfaces_status_events() {
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 10);
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let ctx_len_msg = "This model's maximum context length is 128000 tokens.";
        let mock = Arc::new(
            MockLlm::with_rounds(vec![
                MockRound::StreamOpenErr(ctx_len_msg.to_string()),
                MockRound::Events(end_call()),
            ])
            .with_compaction_summary("SUMMARY"),
        );
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            Some(capacity_probe(ApiProvider::Ollama, "llama2")),
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run should succeed after reactive recovery");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.compaction_calls(), 1);
        // The Event channel received the compaction-started + complete
        // status messages.
        let events = drain(&mut rx);
        let recovery_surfaced = events.iter().any(|e| match e {
            Event::Status { message, .. } => message.contains("compaction"),
            _ => false,
        });
        assert!(
            recovery_surfaced,
            "expected a compaction status event, got: {events:?}"
        );
    }

    // === §E slice 33 — opt-in CapacityController Gate A: probe + observe + decide + signal ===

    #[tokio::test]
    async fn gate_a_disabled_is_noop() {
        let mut sess = fresh_session();
        let working_set = Arc::clone(&sess.working_set);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(disabled_capacity_gate_probe(
            "mock-v0",
            5,
            working_set,
        )));
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // Disabled controller → observe returns None → no decision, no slot.
        // The probe's config would decide at this seam if `enabled` were
        // ignored (`gate_a_pre_request_observes_and_decides`), so an empty
        // slot is the flag's doing.
        assert!(executor.take_pending_capacity_decision().is_none());
    }

    #[tokio::test]
    async fn gate_a_pre_request_observes_and_decides() {
        let mut sess = fresh_session();
        let working_set = Arc::clone(&sess.working_set);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(capacity_gate_probe("mock-v0", 5, working_set)));
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // Seam 1 (pre-request) observed + decided a non-NoIntervention action.
        let decision = executor
            .take_pending_capacity_decision()
            .expect("capacity decision");
        assert_ne!(decision.action, GuardrailAction::NoIntervention);
        assert!(!decision.reason.is_empty());
    }

    #[tokio::test]
    async fn gate_a_post_tool_observes_and_decides() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let working_set = Arc::clone(&sess.working_set);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Round 1: echo tool call. Round 2: text-only → NoToolCalls.
        let mut call1 = text_block(0, "let me echo");
        call1.extend(tool_use_block(1, "t1", "echo", r#"{"text":"hi"}"#));
        call1.extend(finish("tool_use"));
        let call2 = end_call();
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));

        // Use a model prior of 1.0 so seam 1 (pre-request, step 0, no tools
        // yet) is Low risk → NoIntervention, but seam 4 (post-tool, with
        // tool_use + tool_result in transcript) is High risk → non-NoIntervention.
        let mut model_priors = HashMap::new();
        model_priors.insert("fallback_default".to_string(), 1.0);
        let config = crate::capacity::CapacityControllerConfig {
            enabled: true,
            min_turns_before_guardrail: 0,
            model_priors,
            ..Default::default()
        };
        let gate = CapacityGateProbe::new(
            Arc::new(Mutex::new(crate::capacity::CapacityController::new(config))),
            "mock-v0".to_string(),
            crate::config_types::effective_context_window(ApiProvider::Deepseek, "mock-v0", None),
            PathBuf::from("/tmp/codesmith-test"),
            working_set,
            8,
            5,
        );

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(gate));
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // Seam 4 (post-tool) observed + decided a non-NoIntervention action.
        let decision = executor
            .take_pending_capacity_decision()
            .expect("capacity decision from seam 4");
        assert_ne!(decision.action, GuardrailAction::NoIntervention);
    }

    #[tokio::test]
    async fn gate_a_mark_prevents_double_intervention() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let working_set = Arc::clone(&sess.working_set);
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Round 1: echo tool call. Round 2: text-only → NoToolCalls.
        let mut call1 = text_block(0, "let me echo");
        call1.extend(tool_use_block(1, "t1", "echo", r#"{"text":"hi"}"#));
        call1.extend(finish("tool_use"));
        let call2 = end_call();
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));

        // Low model prior (0.1) → seam 1 fires immediately at step 0 and marks
        // intervention. Seam 4's decide returns NoIntervention (cooldown).
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(capacity_gate_probe("mock-v0", 5, working_set)));
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // Slot holds seam 1's decision (seam 4 was blocked by cooldown and
        // did NOT overwrite the slot).
        let decision = executor
            .take_pending_capacity_decision()
            .expect("capacity decision from seam 1");
        assert_ne!(decision.action, GuardrailAction::NoIntervention);
        // Exactly ONE Capacity status event — seam 1 emitted; seam 4 was
        // blocked by the cooldown and did not emit.
        let events = drain(&mut rx);
        let capacity_events: Vec<_> = events
            .iter()
            .filter(
                |e| matches!(e, Event::Status { message, .. } if message.starts_with("Capacity:")),
            )
            .collect();
        assert_eq!(
            capacity_events.len(),
            1,
            "expected exactly 1 Capacity event (seam 1), got {capacity_events:?}"
        );
    }

    #[tokio::test]
    async fn gate_a_none_probe_is_noop() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        // No .with_capacity_gate() → capacity_gate is None → no observation.
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert!(executor.take_pending_capacity_decision().is_none());
    }

    #[tokio::test]
    async fn gate_a_emits_status_on_decision() {
        let mut sess = fresh_session();
        let working_set = Arc::clone(&sess.working_set);
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(capacity_gate_probe("mock-v0", 5, working_set)));
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // The event channel received an Event::Status with "Capacity:" prefix.
        let events = drain(&mut rx);
        let has_capacity_status = events.iter().any(
            |e| matches!(e, Event::Status { message, .. } if message.starts_with("Capacity:")),
        );
        assert!(
            has_capacity_status,
            "expected a Capacity status event, got: {events:?}"
        );
    }

    // === VerifyWithToolReplay mid-loop (Gate A sub-slice 3b, slice 36 §E) =====
    //
    // `VerifyWithToolReplay`'s transcript portion (select candidate → re-execute
    // → build `[verification replay]` note → push via `ChatHistory`) runs
    // mid-loop in the executor's seam-4 arm, which calls the free fn
    // `replay_and_push_verification_note`. An executor full-run positive test
    // is structurally blocked: seam-1 (pre-turn) and seam-4 (post-tool) share
    // the same `turn_index` + the same `decide` cooldown, so under any config
    // that yields `VerifyWithToolReplay` the pre-turn seam-1 fires first and
    // sets the cooldown → seam-4 returns `NoIntervention` (no candidate → no
    // note). The free fn *is* the seam-4 arm's body, so testing it directly
    // covers the same logic; the disabled/None tests below cover the wiring
    // (no spurious replay-outcome slot).

    /// §E slice 3b: `replay_and_push_verification_note` (the seam-4 arm's body)
    /// re-executes the most recent successful read-only tool-use via
    /// `ToolDispatcher::execute` and pushes the `[verification replay]`
    /// `ToolResult` onto the transcript via `ChatHistory`, returning a
    /// `ReplayOutcome` for the host's post-`run` state work. With a
    /// deterministic read-only tool (`EchoSpec`) the replay output matches the
    /// original → `pass=true`.
    #[tokio::test]
    async fn replay_and_push_verification_note_pushes_note_and_outcome() {
        let tmp = tempdir().expect("tempdir");
        let workspace_stamp = tmp.path().display().to_string();
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(registry);

        let mut sess = fresh_session();
        // Seed: user "hello" → assistant echo tool_use → user echo tool_result
        // (success). The original result content matches what `EchoSpec`
        // re-execution produces (`{workspace}|hi`) so the replay compares equal
        // → `pass=true`.
        sess.messages.push(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: "hello".to_string(),
                cache_control: None,
            }],
        });
        sess.messages.push(Message {
            role: "assistant".to_string(),
            content: vec![
                ContentBlock::Text {
                    text: "let me echo".to_string(),
                    cache_control: None,
                },
                ContentBlock::ToolUse {
                    id: "e1".to_string(),
                    name: "echo".to_string(),
                    input: serde_json::json!({"text":"hi"}),
                    caller: None,
                },
            ],
        });
        sess.messages.push(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "e1".to_string(),
                content: format!("{workspace_stamp}|hi"),
                is_error: Some(false),
                content_blocks: None,
            }],
        });

        let mut history = SessionChatHistory::new(&mut sess);
        let before_len = history.messages().len();
        let outcome =
            replay_and_push_verification_note(&mut history, Some(dispatcher.as_ref()), None)
                .await
                .expect("replay found a candidate");

        // The `[verification replay]` note was pushed onto the transcript
        // mid-loop via `ChatHistory` (in-place on `session.messages`).
        assert_eq!(history.messages().len(), before_len + 1);
        let messages = history.messages();
        let note = messages.last().expect("note pushed");
        assert_eq!(note.role, "user");
        let block = note.content.last().expect("note has a block");
        let pushed_note = match block {
            ContentBlock::Text { text, .. } => {
                // A runtime-event frame in a user Text block, NOT a second
                // ToolResult keyed by the original call's id — that shipped
                // two results for one tool call on every subsequent request
                // (the strict-provider 400 shape `kept_verify_and_replan_messages`
                // repairs). Framed, so the "last human message" filters skip
                // it: a bare note became the canonical goal and the replan
                // anchor.
                assert!(
                    text.starts_with(crate::engine::RUNTIME_EVENT_PREFIX),
                    "the note is a runtime event, got: {text}"
                );
                assert!(text.contains(r#"kind="capacity_replay""#));
                assert!(text.contains("[verification replay] tool=echo pass=true"));
                text.clone()
            }
            other => panic!("expected Text note, got {other:?}"),
        };

        // The outcome carries the values the host's post-`run` state work needs
        // (canonical note, `ReplayInfo`, emit label).
        assert_eq!(outcome.tool_id, "e1");
        assert_eq!(outcome.tool_name, "echo");
        assert!(outcome.pass);
        assert_eq!(outcome.replay_outcome, "pass");
        assert_eq!(outcome.diff_summary, "output_match");
        // The carried note is the inner line, without the frame.
        assert_eq!(
            outcome.verification_note,
            "[verification replay] tool=echo pass=true details=output_match"
        );
        assert!(pushed_note.contains(&outcome.verification_note));
        assert!(pushed_note.ends_with("</codesmith:runtime_event>"));
    }

    /// A stand-in for a network tool on the replay path: read-only metadata
    /// (`[ReadOnly, Network]`), a fixed raw body on every execution, and a
    /// log of whether it ran.
    struct FetchDispatcher {
        approval: Option<ApprovalRequirement>,
        body: &'static str,
        runs: Arc<Mutex<usize>>,
    }

    #[async_trait]
    impl ToolDispatcher for FetchDispatcher {
        fn resolve(&self, _requested: &str) -> Option<String> {
            Some("fetch_url".to_string())
        }
        fn metadata(&self, _name: &str) -> Option<crate::tool_dispatch::ToolMetadata> {
            Some(crate::tool_dispatch::ToolMetadata {
                name: "fetch_url".to_string(),
                description: "Fetches a page (test stand-in).".to_string(),
                capabilities: vec![ToolCapability::ReadOnly, ToolCapability::Network],
                approval_requirement: ApprovalRequirement::Auto,
                supports_parallel: true,
                defer_loading: false,
            })
        }
        fn is_destructive(&self, _name: &str, _input: &serde_json::Value) -> bool {
            false
        }
        fn is_interactive(&self, _name: &str, _input: &serde_json::Value) -> bool {
            false
        }
        fn approval_requirement_for(
            &self,
            _name: &str,
            _input: &serde_json::Value,
        ) -> Option<ApprovalRequirement> {
            self.approval
        }
        fn validate_input(&self, _name: &str, _input: &serde_json::Value) -> Result<(), ToolError> {
            Ok(())
        }
        fn to_api_tools(&self) -> Vec<crate::models::Tool> {
            Vec::new()
        }
        fn to_api_tools_with_cache(&self, _enable_cache: bool) -> Vec<crate::models::Tool> {
            Vec::new()
        }
        async fn execute(
            &self,
            _name: &str,
            _input: serde_json::Value,
            _sandbox_override: Option<serde_json::Value>,
        ) -> Result<ToolResult, ToolError> {
            *self.runs.lock().expect("runs poisoned") += 1;
            Ok(ToolResult {
                canonical: None,
                content: self.body.to_string(),
                success: true,
                metadata: None,
            })
        }
        fn hook_host(&self) -> Option<Arc<dyn HookHost>> {
            None
        }
    }

    fn fetch_input() -> serde_json::Value {
        serde_json::json!({ "url": "https://example.invalid/page" })
    }

    /// `user "hello"` → assistant `fetch_url` call → its stored result.
    fn fetch_session(stored_result: &str) -> Session {
        let mut sess = fresh_session();
        sess.messages.push(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: "hello".to_string(),
                cache_control: None,
            }],
        });
        sess.messages.push(Message {
            role: "assistant".to_string(),
            content: vec![ContentBlock::ToolUse {
                id: "f1".to_string(),
                name: "fetch_url".to_string(),
                input: fetch_input(),
                caller: None,
            }],
        });
        sess.messages.push(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "f1".to_string(),
                content: stored_result.to_string(),
                is_error: Some(false),
                content_blocks: None,
            }],
        });
        sess
    }

    /// The loop stores a network tool's result inside its provenance
    /// envelope. Comparing that with a raw re-execution made every fetch
    /// "conflict", and quoted the raw page into a user-role note.
    #[tokio::test]
    async fn replay_compares_a_network_result_in_its_transcript_form() {
        let runs = Arc::new(Mutex::new(0));
        let wrapped = codesmith_sandbox::sanitization::wrap_external_tool_content(
            "fetch_url",
            &fetch_input(),
            "<p>first fetch</p>",
        );
        assert_ne!(
            wrapped.trim(),
            "<p>first fetch</p>".trim(),
            "precondition: the stored form differs from the raw body"
        );
        let mut sess = fetch_session(&wrapped);
        let mut history = SessionChatHistory::new(&mut sess);
        let same = FetchDispatcher {
            approval: None,
            body: "<p>first fetch</p>",
            runs: Arc::clone(&runs),
        };
        let outcome = replay_and_push_verification_note(&mut history, Some(&same), None)
            .await
            .expect("replay found a candidate");
        assert!(outcome.pass, "{}", outcome.diff_summary);
        assert_eq!(outcome.diff_summary, "output_match");

        // A page that changed: both sides of the mismatch are quoted in
        // their transcript form — never the raw body outside the envelope.
        let mut sess = fetch_session(&wrapped);
        let mut history = SessionChatHistory::new(&mut sess);
        let changed = FetchDispatcher {
            approval: None,
            body: "<p>second fetch</p>",
            runs: Arc::clone(&runs),
        };
        let outcome = replay_and_push_verification_note(&mut history, Some(&changed), None)
            .await
            .expect("replay found a candidate");
        assert!(!outcome.pass);
        assert!(
            outcome
                .diff_summary
                .contains("replay='<external_content source="),
            "{}",
            outcome.diff_summary
        );
        assert_eq!(*runs.lock().unwrap(), 2);
    }

    /// A spilled result is a reference block in the transcript, never equal
    /// to a re-execution: it is not a replay candidate.
    #[tokio::test]
    async fn a_spilled_result_is_not_replayed() {
        let runs = Arc::new(Mutex::new(0));
        let mut sess = fetch_session("[spilled — retrieve_tool_result ref=f1 mode=tail]");
        let mut history = SessionChatHistory::new(&mut sess);
        let dispatcher = FetchDispatcher {
            approval: None,
            body: "irrelevant",
            runs: Arc::clone(&runs),
        };
        assert!(
            replay_and_push_verification_note(&mut history, Some(&dispatcher), None)
                .await
                .is_none()
        );
        assert_eq!(*runs.lock().unwrap(), 0);
    }

    /// The original call's approval covered that invocation, not an
    /// unattended second one: a replay whose input needs approval under the
    /// current policy is skipped rather than run.
    #[tokio::test]
    async fn a_replay_that_needs_approval_is_not_run() {
        let runs = Arc::new(Mutex::new(0));
        let mut sess = fetch_session("raw body");
        let mut history = SessionChatHistory::new(&mut sess);
        let gated = FetchDispatcher {
            approval: Some(ApprovalRequirement::Required),
            body: "raw body",
            runs: Arc::clone(&runs),
        };
        assert!(
            replay_and_push_verification_note(&mut history, Some(&gated), None)
                .await
                .is_none()
        );
        assert_eq!(
            *runs.lock().unwrap(),
            0,
            "the gated input was not re-executed"
        );
        assert_eq!(history.messages().len(), 3, "no note was pushed");
    }

    /// §E slice 3b: a disabled `CapacityGateProbe` (`enabled: false`) never
    /// observes → no seam fires → no capacity decision, no `[verification
    /// replay]` note, and the replay-outcome slot stays `None` (no spurious
    /// state work post-`run`). The transcript carries a successful read-only
    /// call, so a replay candidate exists; a controller that ignored `enabled`
    /// decides at seam 1 with this config (see `gate_a_disabled_is_noop`),
    /// which is what the decision slot catches.
    #[tokio::test]
    async fn verify_with_tool_replay_disabled_is_noop() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let working_set = Arc::clone(&sess.working_set);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![echo_call(), end_call()])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(disabled_capacity_gate_probe(
            "mock-v0",
            5,
            working_set,
        )));
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert!(executor.take_pending_capacity_decision().is_none());
        assert!(executor.take_pending_replay_outcome().is_none());
        let has_note = history.messages().iter().any(|m| {
            m.content.iter().any(|b| {
                matches!(
                    b,
                    ContentBlock::ToolResult { content, .. }
                        if content.contains("[verification replay]")
                )
            })
        });
        assert!(!has_note, "disabled probe must not push a replay note");
    }

    /// §E slice 3b: with no `CapacityGateProbe` wired (`.with_capacity_gate`
    /// never called → `capacity_gate == None`), seam-4 is skipped entirely →
    /// the replay-outcome slot stays `None`. Mirrors `gate_a_none_probe_is_noop`
    /// for the replay-outcome slot.
    #[tokio::test]
    async fn verify_with_tool_replay_none_probe_is_noop() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![end_call()])),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert!(executor.take_pending_replay_outcome().is_none());
    }

    // === error-escalation (Gate A sub-slice 2, slice 34 §E) =================
    //
    // The error-escalation checkpoint fires after ≥2 consecutive tool-dispatch
    // errors (non-transient). The executor tracks per-step error counts +
    // categories from `Err(ToolError)` (categorized via `ErrorEnvelope::from`);
    // the probe forces the snapshot to High+severe and decides — returning
    // `VerifyAndReplan` only. The controller's per-turn cooldown (set by seam
    // 1/4's `mark_intervention_applied`) blocks this when an earlier checkpoint
    // already intervened, mirroring production's "seam 4 fires → continue →
    // error-escalation skipped". These tests prove: disabled/None is a noop,
    // no-errors is a noop, the headline 2-consecutive-error escalation fires,
    // transient-only errors skip, an earlier intervention blocks via cooldown,
    // and the probe-level cooldown short-circuits directly.

    /// A `ToolSpec` that always fails with `ToolError::execution_failed` →
    /// `ErrorCategory::Tool` (non-transient → escalates on consecutive
    /// failures).
    struct ErrorSpec;

    #[async_trait::async_trait]
    impl ToolSpec for ErrorSpec {
        fn name(&self) -> &str {
            "fail_tool"
        }
        fn description(&self) -> &str {
            "Always returns an execution error."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Err(ToolError::execution_failed("boom"))
        }
    }

    /// A `ToolSpec` that fails with `ToolError::Timeout` →
    /// `ErrorCategory::Timeout` (transient → skips escalation).
    struct TimeoutErrorSpec;

    #[async_trait::async_trait]
    impl ToolSpec for TimeoutErrorSpec {
        fn name(&self) -> &str {
            "timeout_tool"
        }
        fn description(&self) -> &str {
            "Always times out."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Err(ToolError::Timeout { seconds: 30 })
        }
    }

    /// A `ToolSpec` that fails with `ToolError::InvalidInput` →
    /// `ErrorCategory::InvalidInput` (context-overflow category → escalates
    /// even on a single failure).
    struct InvalidInputErrorSpec;

    #[async_trait::async_trait]
    impl ToolSpec for InvalidInputErrorSpec {
        fn name(&self) -> &str {
            "bad_input"
        }
        fn description(&self) -> &str {
            "Always rejects input."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Err(ToolError::invalid_input("context too long"))
        }
    }

    /// Construct an enabled `CapacityGateProbe` (Gate A) with a very HIGH model
    /// prior (`fallback_default = 100.0`) so seam 1 (pre-request) and seam 4
    /// (post-tool) both observe Low risk → `NoIntervention`, leaving the
    /// per-turn cooldown unset so the error-escalation checkpoint can fire.
    fn capacity_gate_probe_high_prior(
        model: &str,
        turn_index: u64,
        working_set: Arc<Mutex<WorkingSet>>,
    ) -> CapacityGateProbe {
        let mut model_priors = HashMap::new();
        model_priors.insert("fallback_default".to_string(), 100.0);
        let config = crate::capacity::CapacityControllerConfig {
            enabled: true,
            min_turns_before_guardrail: 0,
            model_priors,
            ..Default::default()
        };
        CapacityGateProbe::new(
            Arc::new(Mutex::new(crate::capacity::CapacityController::new(config))),
            model.to_string(),
            crate::config_types::effective_context_window(ApiProvider::Deepseek, model, None),
            PathBuf::from("/tmp/codesmith-test"),
            working_set,
            8,
            turn_index,
        )
    }

    #[tokio::test]
    async fn error_escalation_disabled_is_noop() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(ErrorSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let working_set = Arc::clone(&sess.working_set);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Two error steps + a text-only round.
        let mut call1 = text_block(0, "go");
        call1.extend(tool_use_block(1, "e1", "fail_tool", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "again");
        call2.extend(tool_use_block(1, "e2", "fail_tool", r#"{}"#));
        call2.extend(finish("tool_use"));
        let call3 = end_call();
        let mock = Arc::new(MockLlm::new(vec![call1, call2, call3]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(disabled_capacity_gate_probe(
            "mock-v0",
            5,
            working_set,
        )));
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // Disabled controller → observe returns None → no decision, no slot.
        assert!(executor.take_pending_capacity_decision().is_none());
    }

    #[tokio::test]
    async fn error_escalation_none_probe_is_noop() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(ErrorSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let mut call1 = text_block(0, "go");
        call1.extend(tool_use_block(1, "e1", "fail_tool", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "again");
        call2.extend(tool_use_block(1, "e2", "fail_tool", r#"{}"#));
        call2.extend(finish("tool_use"));
        let call3 = end_call();
        let mock = Arc::new(MockLlm::new(vec![call1, call2, call3]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        // No .with_capacity_gate() → capacity_gate is None → no checkpoint.
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert!(executor.take_pending_capacity_decision().is_none());
    }

    #[tokio::test]
    async fn error_escalation_no_errors_is_noop() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let working_set = Arc::clone(&sess.working_set);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // A successful echo step — no errors → error-escalation early-returns.
        let mut call1 = text_block(0, "let me echo");
        call1.extend(tool_use_block(1, "t1", "echo", r#"{"text":"hi"}"#));
        call1.extend(finish("tool_use"));
        let call2 = end_call();
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(capacity_gate_probe_high_prior(
            "mock-v0",
            5,
            working_set,
        )));
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // No errors → error-escalation returns None; seam 1/4 are Low-risk
        // (high prior) → NoIntervention → no slot.
        assert!(executor.take_pending_capacity_decision().is_none());
    }

    #[tokio::test]
    async fn error_escalation_fires_after_two_consecutive_tool_errors() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(ErrorSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let working_set = Arc::clone(&sess.working_set);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Round 1 + 2: fail_tool (Err → ErrorCategory::Tool). Round 3: text-only.
        let mut call1 = text_block(0, "go");
        call1.extend(tool_use_block(1, "e1", "fail_tool", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "again");
        call2.extend(tool_use_block(1, "e2", "fail_tool", r#"{}"#));
        call2.extend(finish("tool_use"));
        let call3 = end_call();
        let mock = Arc::new(MockLlm::new(vec![call1, call2, call3]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(capacity_gate_probe_high_prior(
            "mock-v0",
            5,
            working_set,
        )));
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // Two consecutive Tool errors → forced High+severe → VerifyAndReplan.
        let decision = executor
            .take_pending_capacity_decision()
            .expect("error-escalation decision");
        assert_eq!(decision.action, GuardrailAction::VerifyAndReplan);
        assert!(
            decision.reason.contains("error_escalation"),
            "expected escalation reason, got: {}",
            decision.reason
        );
        assert!(
            decision.reason.contains("consecutive_steps=2"),
            "expected consecutive_steps=2, got: {}",
            decision.reason
        );
    }

    #[tokio::test]
    async fn error_escalation_skipped_transient_only() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(TimeoutErrorSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let working_set = Arc::clone(&sess.working_set);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Two timeout errors (ErrorCategory::Timeout → transient-only).
        let mut call1 = text_block(0, "go");
        call1.extend(tool_use_block(1, "t1", "timeout_tool", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "again");
        call2.extend(tool_use_block(1, "t2", "timeout_tool", r#"{}"#));
        call2.extend(finish("tool_use"));
        let call3 = end_call();
        let mock = Arc::new(MockLlm::new(vec![call1, call2, call3]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(capacity_gate_probe_high_prior(
            "mock-v0",
            5,
            working_set,
        )));
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // Transient-only (Timeout) without context overflow → early-return None.
        assert!(executor.take_pending_capacity_decision().is_none());
    }

    #[tokio::test]
    async fn error_escalation_blocked_by_intervention_cooldown() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(ErrorSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let working_set = Arc::clone(&sess.working_set);
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Low model prior (0.1) → seam 1 fires at step 0 + marks cooldown.
        // Two error steps then cannot escalate (cooldown → NoIntervention).
        let mut call1 = text_block(0, "go");
        call1.extend(tool_use_block(1, "e1", "fail_tool", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "again");
        call2.extend(tool_use_block(1, "e2", "fail_tool", r#"{}"#));
        call2.extend(finish("tool_use"));
        let call3 = end_call();
        let mock = Arc::new(MockLlm::new(vec![call1, call2, call3]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(capacity_gate_probe("mock-v0", 5, working_set)));
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // Slot holds seam 1's decision; error-escalation was cooldown-blocked
        // and did NOT overwrite the slot with an escalation reason.
        let decision = executor
            .take_pending_capacity_decision()
            .expect("seam 1 capacity decision");
        assert_ne!(decision.action, GuardrailAction::NoIntervention);
        assert!(
            !decision.reason.contains("error_escalation"),
            "cooldown should have blocked error-escalation, got: {}",
            decision.reason
        );
        // Exactly ONE Capacity status event — seam 1 emitted; error-escalation
        // was blocked by the cooldown and did not emit a second.
        let events = drain(&mut rx);
        let capacity_events: Vec<_> = events
            .iter()
            .filter(
                |e| matches!(e, Event::Status { message, .. } if message.starts_with("Capacity:")),
            )
            .collect();
        assert_eq!(
            capacity_events.len(),
            1,
            "expected exactly 1 Capacity event (seam 1), got {capacity_events:?}"
        );
    }

    #[tokio::test]
    async fn error_escalation_context_overflow_category_in_reason() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(InvalidInputErrorSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let working_set = Arc::clone(&sess.working_set);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Two consecutive InvalidInput errors (ErrorCategory::InvalidInput =
        // the context-overflow category). `has_context_overflow` bypasses the
        // transient/consecutive early-returns; consecutive=2 forces
        // High+severe → VerifyAndReplan. Proves the category label flows into
        // the overridden reason string.
        let mut call1 = text_block(0, "go");
        call1.extend(tool_use_block(1, "b1", "bad_input", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "again");
        call2.extend(tool_use_block(1, "b2", "bad_input", r#"{}"#));
        call2.extend(finish("tool_use"));
        let call3 = end_call();
        let mock = Arc::new(MockLlm::new(vec![call1, call2, call3]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(capacity_gate_probe_high_prior(
            "mock-v0",
            5,
            working_set,
        )));
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        let decision = executor
            .take_pending_capacity_decision()
            .expect("error-escalation decision");
        assert_eq!(decision.action, GuardrailAction::VerifyAndReplan);
        assert!(
            decision.reason.contains("error_escalation"),
            "expected escalation reason, got: {}",
            decision.reason
        );
        assert!(
            decision.reason.contains("categories=invalid_input"),
            "expected invalid_input category label, got: {}",
            decision.reason
        );
    }

    #[test]
    fn decide_error_escalation_skipped_when_cooldown_set() {
        // Probe-level unit: a probe whose cooldown is already set (seam 1/4
        // fired) returns None from decide_error_escalation even with 2
        // consecutive non-transient errors — the cooldown short-circuits
        // inside `decide` before reaching `decide_policy`.
        let working_set = Arc::new(Mutex::new(WorkingSet::default()));
        let gate = capacity_gate_probe_high_prior("mock-v0", 5, working_set);

        // Simulate seam 1 having intervened this turn.
        gate.mark_intervention_applied(GuardrailAction::VerifyAndReplan);

        let messages: Vec<codesmith_agent::models::Message> = Vec::new();
        let decision = gate.decide_error_escalation(
            &messages,
            2,
            &["e1".to_string(), "e2".to_string()],
            None,
            2,
            2,
            &[crate::error_taxonomy::ErrorEnvelope::new(
                crate::error_taxonomy::ErrorCategory::Tool,
                crate::error_taxonomy::ErrorSeverity::Error,
                false,
                "tool_execution_failed",
                "test",
            )],
        );
        assert!(
            decision.is_none(),
            "cooldown should block error-escalation, got: {decision:?}"
        );
    }

    // === §E slice 3c — TargetedContextRefresh transcript portion mid-loop ========
    //
    // slice 3c moves the transcript portion of `TargetedContextRefresh` (LLM
    // compaction + reinject + local-trim fallback) from post-`run` (host applies
    // on `&mut self.session`) into `HostAgentExecutor::run_inner` at seam 1
    // (pre-request), mirroring the retired
    // `run_capacity_pre_request_checkpoint`. The model now sees the compacted
    // transcript in THIS step's request. The host's post-`run`
    // `apply_targeted_context_refresh(skip_transcript = true, Some(outcome))`
    // then runs only the state work (canonical persist, system-prompt fold,
    // emit, mark) using the carried `TargetedRefreshOutcome`. The positive
    // tests drive `refresh_targeted_context_mid_loop` directly (the seam-1
    // arm's body, `&self` like `run_compaction`); the disabled/None tests are
    // full-`run` wiring tests proving the seam-1 arm doesn't fire spuriously
    // (mirroring 3b's `verify_with_tool_replay_disabled/none_probe_is_noop`).

    /// §E slice 3c: `refresh_targeted_context_mid_loop` (the seam-1 arm's body)
    /// compacts an over-threshold transcript via `ChatHistory` (LLM summary +
    /// reinject), returning `Some({refreshed: true, before_tokens > 0})` for
    /// the host's post-`run` state work. Direct-method test (mirror 3b's
    /// `replay_and_push_verification_note_pushes_note_and_outcome`); the
    /// disabled/None wiring is covered by the full-`run` tests below.
    #[tokio::test]
    async fn targeted_refresh_compacts_transcript_mid_loop() {
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 12);
        // Populate the host state the reinject probe reaches (mirror the 25b
        // reinject test) so the compacted-out attachments resurface.
        sess.record_read_file_result(
            &serde_json::json!({"path": "read_file_path.rs"}),
            "file contents here",
        );
        let working_set = Arc::clone(&sess.working_set);
        let (_, _, reinject) = populated_reinject_probe(&sess, ApiProvider::Deepseek).await;
        let mut history = SessionChatHistory::new(&mut sess);
        let before_len = history.messages().len();
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![]).with_compaction_summary("Conversation summary."));
        let client: LlmClientHandle = mock.clone();
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            Some(CompactionProbe::new(
                compaction_config_low_threshold(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(capacity_gate_probe("mock-v0", 5, working_set)))
        .with_reinject(Some(reinject));

        let outcome = executor
            .refresh_targeted_context_mid_loop(&client, &mut history, None, 1)
            .await;
        let outcome = outcome.expect("both probes present ⇒ Some outcome");
        assert!(outcome.refreshed, "compaction should reduce the transcript");
        assert!(
            outcome.before_tokens > 0,
            "before_tokens captured pre-refresh"
        );
        assert_eq!(
            mock.compaction_calls(),
            1,
            "one LLM compaction summary call"
        );
        assert!(
            history.messages().len() < before_len,
            "transcript shrank: {} < {before_len}",
            history.messages().len()
        );
        // Slice 25b §E: the compacted-out attachments resurface as
        // `<system-reminder>` user messages in the live transcript (reinject
        // fires DURING the mid-loop refresh, right after the transcript replace).
        let transcript: String = history
            .messages()
            .iter()
            .flat_map(|m| {
                m.content.iter().filter_map(|b| match b {
                    ContentBlock::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            transcript.contains("plan-step-one"),
            "plan candidate re-injected"
        );
        assert!(
            transcript.contains("Active todos resumed"),
            "todo candidate re-injected"
        );
        assert!(
            transcript.contains("read_file_path.rs"),
            "read_files candidate re-injected"
        );
        // Slice 25a §E: the summary_prompt is recorded for the host to fold
        // post-`run`.
        let summary = executor
            .take_pending_compaction_summary()
            .prompt
            .expect("summary_prompt recorded by the mid-loop refresh");
        assert!(
            system_prompt_text(&summary).contains("Conversation summary."),
            "recorded summary reflects the LLM compaction summary"
        );
    }

    /// §E slice 3c: when the LLM compaction summary call errors, the
    /// local-trim fallback trims oldest messages off the transcript via
    /// `trim_oldest_messages_to_budget_history` until it fits the budget
    /// (keeping the `MIN_RECENT_MESSAGES_TO_KEEP` floor), so the model still
    /// sees a fitting transcript in this step's request.
    #[tokio::test]
    async fn targeted_refresh_local_trim_fallback_on_compaction_failure() {
        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 12);
        let working_set = Arc::clone(&sess.working_set);
        let mut history = SessionChatHistory::new(&mut sess);
        let before_len = history.messages().len();
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![]).with_compaction_error("mock compaction failure"));
        let client: LlmClientHandle = mock.clone();
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            Some(CompactionProbe::new(
                compaction_config_low_threshold(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(capacity_gate_probe("mock-v0", 5, working_set)));

        let outcome = executor
            .refresh_targeted_context_mid_loop(&client, &mut history, None, 1)
            .await;
        let outcome = outcome.expect("both probes present ⇒ Some outcome");
        // Compaction was attempted but failed — the local-trim fallback then
        // reduced the transcript.
        assert_eq!(
            mock.compaction_calls(),
            1,
            "compaction attempted then failed"
        );
        assert!(
            outcome.refreshed,
            "local-trim fallback reduced the transcript"
        );
        assert!(
            outcome.before_tokens > 0,
            "before_tokens captured pre-refresh"
        );
        // Trim stops at the MIN_RECENT_MESSAGES_TO_KEEP floor (4).
        assert!(
            history.messages().len() <= MIN_RECENT_MESSAGES_TO_KEEP,
            "trim kept the recent floor: {} <= {MIN_RECENT_MESSAGES_TO_KEEP}",
            history.messages().len()
        );
        assert!(
            history.messages().len() < before_len,
            "transcript shrank: {} < {before_len}",
            history.messages().len()
        );
    }

    /// §E slice 3c: an under-budget transcript (`should_compact` false + below
    /// the trim target) yields `Some({refreshed: false})` — the post-`run`
    /// cascade then returns `false` (no state work), matching
    /// `apply_targeted_context_refresh`'s `if !refreshed { return false; }`.
    #[tokio::test]
    async fn targeted_refresh_no_refresh_when_under_budget() {
        let mut sess = fresh_session();
        sess.add_message(Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: "hello".to_string(),
                cache_control: None,
            }],
        });
        let working_set = Arc::clone(&sess.working_set);
        let mut history = SessionChatHistory::new(&mut sess);
        let before_len = history.messages().len();
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![]));
        let client: LlmClientHandle = mock.clone();
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            Some(CompactionProbe::new(
                compaction_config_high_threshold(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(capacity_gate_probe("mock-v0", 5, working_set)));

        let outcome = executor
            .refresh_targeted_context_mid_loop(&client, &mut history, None, 1)
            .await;
        let outcome = outcome.expect("both probes present ⇒ Some outcome");
        assert!(!outcome.refreshed, "under budget → no refresh");
        assert_eq!(mock.compaction_calls(), 0, "should_compact false → no call");
        assert_eq!(history.messages().len(), before_len, "transcript unchanged");
    }

    /// §E slice 3c: a disabled `CapacityGateProbe` (`enabled: false`) never
    /// observes → seam-1 never fires → the targeted-refresh-outcome slot stays
    /// `None` (no spurious state work post-`run`). Full-`run` wiring test
    /// mirroring 3b's `verify_with_tool_replay_disabled_is_noop`.
    #[tokio::test]
    async fn targeted_refresh_disabled_is_noop() {
        let mut sess = fresh_session();
        let working_set = Arc::clone(&sess.working_set);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(disabled_capacity_gate_probe(
            "mock-v0",
            5,
            working_set,
        )));
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // Disabled gate → observe returns None → seam-1 arm never fires.
        assert!(executor.take_pending_targeted_refresh_outcome().is_none());
        assert!(executor.take_pending_capacity_decision().is_none());
        assert_eq!(
            mock.compaction_calls(),
            0,
            "no compaction (no seam-1 refresh, no auto-compact probe)"
        );
    }

    /// §E slice 3c: with no `CapacityGateProbe` wired
    /// (`.with_capacity_gate` never called → `capacity_gate == None`), seam-1
    /// is skipped entirely → the targeted-refresh-outcome slot stays `None`.
    /// Mirrors 3b's `verify_with_tool_replay_none_probe_is_noop`.
    #[tokio::test]
    async fn targeted_refresh_none_probe_is_noop() {
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![end_call()])),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // No capacity gate ⇒ the seam-1 block is skipped entirely.
        assert!(executor.take_pending_targeted_refresh_outcome().is_none());
    }

    // === §E slice 3a — VerifyAndReplan mid-loop transcript reset ==============
    //
    // slice 3a moves the transcript portion of `VerifyAndReplan` from post-`run`
    // (host applies on `&mut self.session`) to mid-loop (executor applies via
    // `ChatHistory::clear`/`push`). The model now sees the reset within the
    // same turn and replans from `{latest_user, latest_verified}`. The host's
    // post-`run` `apply_verify_and_replan(skip_transcript = true)` then runs
    // only the state work (system-prompt fold, canonical persist, emit, mark) —
    // it must NOT re-wipe the transcript, which would discard the model's
    // post-reset replanning. These tests prove the mid-loop reset fires, the
    // post-reset growth survives, and disabled/absent probes are no-ops.

    /// True if any message carries a `ToolUse` or `ToolResult` block — used to
    /// detect whether the mid-loop reset wiped the tool turns.
    fn has_tool_blocks(messages: &[Message]) -> bool {
        messages.iter().any(|msg| {
            msg.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolUse { .. } | ContentBlock::ToolResult { .. }
                )
            })
        })
    }

    /// True if any message with `role` carries a `Text` block whose text
    /// contains `needle`.
    fn has_role_text(messages: &[Message], role: &str, needle: &str) -> bool {
        messages.iter().any(|msg| {
            msg.role == role
                && msg.content.iter().any(|block| match block {
                    ContentBlock::Text { text, .. } => text.contains(needle),
                    _ => false,
                })
        })
    }

    #[tokio::test]
    async fn verify_and_replan_resets_transcript_mid_loop() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(ErrorSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let working_set = Arc::clone(&sess.working_set);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Round 1 + 2: fail_tool (Err → ErrorCategory::Tool). Round 3: text-only.
        // Two consecutive Tool errors force High+severe → VerifyAndReplan, which
        // (slice 3a) resets the transcript mid-loop before round 3.
        let mut call1 = text_block(0, "go");
        call1.extend(tool_use_block(1, "e1", "fail_tool", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "again");
        call2.extend(tool_use_block(1, "e2", "fail_tool", r#"{}"#));
        call2.extend(finish("tool_use"));
        let call3 = end_call();
        let mock = Arc::new(MockLlm::new(vec![call1, call2, call3]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(capacity_gate_probe_high_prior(
            "mock-v0",
            5,
            working_set,
        )));
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The mid-loop reset wiped the two fail_tool turns (assistant + tool
        // results); only `latest_user` ("hello") survived, plus the model's
        // post-reset replan (round 3 "done"). No tool blocks remain.
        assert!(
            !has_tool_blocks(&sess.messages),
            "mid-loop reset should have wiped tool blocks, got: {:?}",
            sess.messages
        );
        assert!(
            has_role_text(&sess.messages, "user", "hello"),
            "latest_user (\"hello\") should survive the reset, got: {:?}",
            sess.messages
        );
        assert!(
            has_role_text(&sess.messages, "assistant", "done"),
            "post-reset replan (\"done\") should be present, got: {:?}",
            sess.messages
        );
        // Slot still set so the host runs the post-`run` state work.
        let decision = executor
            .take_pending_capacity_decision()
            .expect("error-escalation decision");
        assert_eq!(decision.action, GuardrailAction::VerifyAndReplan);
    }

    #[tokio::test]
    async fn verify_and_replan_disabled_is_noop() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(ErrorSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let working_set = Arc::clone(&sess.working_set);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let mut call1 = text_block(0, "go");
        call1.extend(tool_use_block(1, "e1", "fail_tool", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "again");
        call2.extend(tool_use_block(1, "e2", "fail_tool", r#"{}"#));
        call2.extend(finish("tool_use"));
        let call3 = end_call();
        let mock = Arc::new(MockLlm::new(vec![call1, call2, call3]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_capacity_gate(Some(disabled_capacity_gate_probe(
            "mock-v0",
            5,
            working_set,
        )));
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // Disabled controller → no mid-loop reset: tool turns are intact.
        assert!(
            has_tool_blocks(&sess.messages),
            "disabled gate should not reset the transcript, got: {:?}",
            sess.messages
        );
        assert!(executor.take_pending_capacity_decision().is_none());
    }

    #[tokio::test]
    async fn verify_and_replan_none_probe_is_noop() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(ErrorSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let mut call1 = text_block(0, "go");
        call1.extend(tool_use_block(1, "e1", "fail_tool", r#"{}"#));
        call1.extend(finish("tool_use"));
        let call2 = end_call();
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        // No .with_capacity_gate() → capacity_gate is None → no checkpoint.
        let reason = executor
            .run(&mut history, "hello".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert!(
            has_tool_blocks(&sess.messages),
            "absent gate should not reset the transcript, got: {:?}",
            sess.messages
        );
        assert!(executor.take_pending_capacity_decision().is_none());
    }

    // === inline stream reduction (§E) =======================================
    //
    // The inline `reduce_stream` replaced `accumulate_stream` so the executor
    // emits streaming deltas to `Callback::on_stream_delta` in real time and
    // tracks `any_content_received` (closing the transparent-retry bail-on-error
    // gap). These tests prove: (1) text/thinking deltas flow to the callback,
    // (2) a stream that dies after content surfaces the partial turn (no retry),
    // (3) end-to-end delta flow through `CallbackBridge` → `Event::MessageDelta`.

    /// A `Callback` that records every `on_stream_delta` call, so tests can
    /// prove the executor emitted specific text/thinking deltas during streaming.
    struct DeltaRecorder {
        deltas: Arc<std::sync::Mutex<Vec<StreamDelta>>>,
    }

    impl DeltaRecorder {
        fn new() -> Self {
            Self {
                deltas: Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }
        fn deltas(&self) -> Vec<StreamDelta> {
            self.deltas.lock().unwrap().clone()
        }
    }

    impl Callback for DeltaRecorder {
        fn on_stream_delta<'a>(
            &'a self,
            delta: &'a StreamDelta,
        ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
            let deltas = self.deltas.clone();
            let delta = delta.clone();
            Box::pin(async move {
                deltas.lock().unwrap().push(delta);
            })
        }
    }

    /// Build a thinking-block stream-event sequence (mirrors `text_block`).
    fn thinking_block(idx: u32, body: &str) -> Vec<StreamEvent> {
        vec![
            StreamEvent::ContentBlockStart {
                index: idx,
                content_block: ContentBlockStart::Thinking {
                    thinking: String::new(),
                },
            },
            StreamEvent::ContentBlockDelta {
                index: idx,
                delta: Delta::ThinkingDelta {
                    thinking: body.to_string(),
                },
            },
            StreamEvent::ContentBlockStop { index: idx },
        ]
    }

    #[tokio::test]
    async fn stream_emits_text_deltas_to_callback() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let recorder = Arc::new(DeltaRecorder::new());
        let callback: Arc<dyn Callback> = recorder.clone();

        // Two text blocks in one stream: "hello " then "world".
        let mut call = text_block(0, "hello ");
        call.extend(text_block(1, "world"));
        call.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Two text deltas were emitted — one per ContentBlockDelta. Lifecycle
        // events (MessageStarted/MessageComplete) now interleave, so filter for
        // the content deltas rather than asserting positional indices.
        let deltas = recorder.deltas();
        let text_deltas: Vec<_> = deltas
            .iter()
            .filter_map(|d| match d {
                StreamDelta::Text { index, content } => Some((*index, content.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(text_deltas.len(), 2, "two text deltas: {deltas:?}");
        assert_eq!(text_deltas[0], (0, "hello ".to_string()));
        assert_eq!(text_deltas[1], (1, "world".to_string()));
    }

    #[tokio::test]
    async fn stream_emits_thinking_deltas_to_callback() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let recorder = Arc::new(DeltaRecorder::new());
        let callback: Arc<dyn Callback> = recorder.clone();

        // A thinking block followed by a text block.
        let mut call = thinking_block(0, "pondering");
        call.extend(text_block(1, "answer"));
        call.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The thinking delta was emitted (the text delta too). Filter for the
        // thinking content delta (lifecycle events interleave).
        let deltas = recorder.deltas();
        let thinking_deltas: Vec<_> = deltas
            .iter()
            .filter_map(|d| match d {
                StreamDelta::Thinking { index, content } => Some((*index, content.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(thinking_deltas.len(), 1, "one thinking delta: {deltas:?}");
        assert_eq!(thinking_deltas[0], (0, "pondering".to_string()));
    }

    #[tokio::test]
    async fn stream_partial_content_surfaces_without_retry() {
        // The bail-on-error gap closure: a stream that produces text content
        // then dies with an Err returns StreamReduceOutcome::Partial — the
        // partial text is surfaced (not retried). Before the inline reducer,
        // accumulate_stream dropped partial blocks and the executor retried.
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Stream emits a text block ("partial answer") then dies with an Err.
        let partial = text_block(0, "partial answer");
        // Don't add finish — the stream dies before MessageStop.
        let mock = Arc::new(MockLlm::with_rounds(vec![MockRound::EventsThenErr(
            partial,
            "connection reset".into(),
        )]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run should surface partial content");
        // Partial text has no tool calls → NoToolCalls.
        assert_eq!(reason, StopReason::NoToolCalls);

        // The request was issued only ONCE — no retry (content was received).
        assert_eq!(mock.requests().len(), 1, "partial content must not retry");

        // The partial text was committed to the transcript.
        assert_eq!(history.len(), 2, "[user, assistant(partial)]");
        match &history.messages()[1].content[0] {
            ContentBlock::Text { text, .. } => {
                assert_eq!(text, "partial answer", "partial text surfaced");
            }
            other => panic!("expected Text block, got {other:?}"),
        }

        // A status surfaced the partial-content interruption.
        let msgs = statuses(&drain(&mut rx));
        assert!(
            msgs.iter()
                .any(|m| m.contains("partial content") || m.contains("Stream interrupted")),
            "expected a partial-content status, got: {msgs:?}"
        );
    }

    #[tokio::test]
    async fn stream_deltas_flow_through_callback_bridge() {
        // End-to-end: executor → CallbackBridge → Event::MessageDelta /
        // Event::ThinkingDelta on the host's Event channel.
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let bridge = Arc::new(CallbackBridge::new(Some(tx), None, HookContext::new()));
        let callback: Arc<dyn Callback> = bridge;

        // A thinking block + a text block + finish.
        let mut call = thinking_block(0, "reasoning");
        call.extend(text_block(1, "output"));
        call.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The Event channel received a ThinkingDelta then a MessageDelta.
        let events = drain(&mut rx);
        let thinking = events.iter().find_map(|e| match e {
            Event::ThinkingDelta { index, content } => Some((*index, content.clone())),
            _ => None,
        });
        let text = events.iter().find_map(|e| match e {
            Event::MessageDelta { index, content } => Some((*index, content.clone())),
            _ => None,
        });
        let (t_idx, t_content) = thinking.expect("Event::ThinkingDelta should have been emitted");
        let (x_idx, x_content) = text.expect("Event::MessageDelta should have been emitted");
        assert_eq!(t_idx, 0);
        assert_eq!(t_content, "reasoning");
        assert_eq!(x_idx, 1);
        assert_eq!(x_content, "output");
    }

    // (4) Block-lifecycle events — the inline reducer synthesizes
    // MessageStarted/ThinkingStarted at ContentBlockStart and
    // ThinkingComplete/MessageComplete at ContentBlockStop, interleaved with
    // the content deltas. This is the §E block-lifecycle slice.

    /// Render a `StreamDelta` sequence as readable tags so a lifecycle-ordering
    /// assertion reads as a list of block-boundary + content events.
    fn delta_tags(deltas: &[StreamDelta]) -> Vec<String> {
        deltas
            .iter()
            .map(|d| match d {
                StreamDelta::Text { index, content } => {
                    format!("Text({index}, {content:?})")
                }
                StreamDelta::Thinking { index, content } => {
                    format!("Thinking({index}, {content:?})")
                }
                StreamDelta::MessageStarted { index } => {
                    format!("MessageStarted({index})")
                }
                StreamDelta::ThinkingStarted { index } => {
                    format!("ThinkingStarted({index})")
                }
                StreamDelta::ThinkingComplete { index } => {
                    format!("ThinkingComplete({index})")
                }
                StreamDelta::MessageComplete { index } => {
                    format!("MessageComplete({index})")
                }
                StreamDelta::ToolCallStarted { id, name, .. } => {
                    format!("ToolCallStarted({id}, {name})")
                }
            })
            .collect()
    }

    #[tokio::test]
    async fn stream_emits_block_lifecycle_events() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let recorder = Arc::new(DeltaRecorder::new());
        let callback: Arc<dyn Callback> = recorder.clone();

        // A thinking block(0) followed by a text block(1) + finish.
        let mut call = thinking_block(0, "pondering");
        call.extend(text_block(1, "answer"));
        call.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The full interleaved sequence: lifecycle markers frame each block
        // around its content delta. ThinkingStarted fires before the thinking
        // delta; ThinkingComplete fires at ContentBlockStop(0); then the text
        // block's Started/Complete bracket its delta.
        let tags = delta_tags(&recorder.deltas());
        assert_eq!(
            tags,
            vec![
                "ThinkingStarted(0)".to_string(),
                "Thinking(0, \"pondering\")".to_string(),
                "ThinkingComplete(0)".to_string(),
                "MessageStarted(1)".to_string(),
                "Text(1, \"answer\")".to_string(),
                "MessageComplete(1)".to_string(),
            ],
            "lifecycle + content sequence: {tags:?}"
        );
    }

    #[tokio::test]
    async fn stream_lifecycle_events_flow_through_callback_bridge() {
        // End-to-end: executor → CallbackBridge → Event::ThinkingStarted /
        // ThinkingComplete / MessageStarted / MessageComplete on the host's
        // Event channel (mirrors `stream_deltas_flow_through_callback_bridge`).
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let bridge = Arc::new(CallbackBridge::new(Some(tx), None, HookContext::new()));
        let callback: Arc<dyn Callback> = bridge;

        let mut call = thinking_block(0, "reasoning");
        call.extend(text_block(1, "output"));
        call.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The four lifecycle Events arrived on the channel, with the right
        // block indices.
        let events = drain(&mut rx);
        let started = events.iter().find_map(|e| match e {
            Event::MessageStarted { index } => Some(*index),
            _ => None,
        });
        let complete = events.iter().find_map(|e| match e {
            Event::MessageComplete { index } => Some(*index),
            _ => None,
        });
        let t_started = events.iter().find_map(|e| match e {
            Event::ThinkingStarted { index } => Some(*index),
            _ => None,
        });
        let t_complete = events.iter().find_map(|e| match e {
            Event::ThinkingComplete { index } => Some(*index),
            _ => None,
        });
        assert_eq!(
            t_started.expect("Event::ThinkingStarted"),
            0,
            "thinking block started: {events:?}"
        );
        assert_eq!(
            t_complete.expect("Event::ThinkingComplete"),
            0,
            "thinking block completed: {events:?}"
        );
        assert_eq!(
            started.expect("Event::MessageStarted"),
            1,
            "text block started: {events:?}"
        );
        assert_eq!(
            complete.expect("Event::MessageComplete"),
            1,
            "text block completed: {events:?}"
        );

        // Ordering: ThinkingComplete(0) precedes MessageStarted(1) — a block
        // completes before the next one starts.
        let t_complete_pos = events
            .iter()
            .position(|e| matches!(e, Event::ThinkingComplete { index: 0 }));
        let msg_started_pos = events
            .iter()
            .position(|e| matches!(e, Event::MessageStarted { index: 1 }));
        match (t_complete_pos, msg_started_pos) {
            (Some(a), Some(b)) => assert!(
                a < b,
                "ThinkingComplete(0) at {a} should precede MessageStarted(1) at {b}: {events:?}"
            ),
            _ => panic!("lifecycle events missing: {events:?}"),
        }
    }

    // === §E slice 29 — ToolCallStarted stream-time + bridge dedup ==========
    //
    // `reduce_stream` fires `StreamDelta::ToolCallStarted` at `ContentBlockStop`
    // for a tool block (carrying the wire id + finalized input). The
    // `CallbackBridge` forwards it as `Event::ToolCallStarted` with the real
    // wire id and marks the id announced; the execute-time `on_tool_start`
    // sees the announcement and skips re-emitting (dedup). These four tests
    // prove: (1) the delta fires at `ContentBlockStop` with the right wire
    // id/name/input, (2) it flows end-to-end through the bridge with the real
    // wire id (not a synthesized `bridge-{n}`), (3) exactly one
    // `Event::ToolCallStarted` per call (deduped), (4) it fires even for an
    // unregistered tool (the UI sees "calling X" before the execute-time
    // lookup fails).

    #[tokio::test]
    async fn stream_emits_tool_call_started_at_content_block_stop() {
        // `reduce_stream` announces a tool call at `ContentBlockStop` (after
        // `finalize_tool_input` parses the `InputJsonDelta` fragments), before
        // the tool actually executes. `DeltaRecorder` captures stream deltas
        // only — no execute-time path — so this isolates the stream-time seam.
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let recorder = Arc::new(DeltaRecorder::new());
        let callback: Arc<dyn Callback> = recorder.clone();

        // text block(0) + tool block(1, wire id "toolu_1") + finish(tool_use);
        // call 2 ends the turn.
        let mut call1 = text_block(0, "let me echo");
        call1.extend(tool_use_block(1, "toolu_1", "echo", r#"{"text":"hi"}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Exactly one ToolCallStarted delta, carrying the wire id + finalized
        // input (parsed from the InputJsonDelta fragment).
        let started: Vec<_> = recorder
            .deltas()
            .iter()
            .filter_map(|d| match d {
                StreamDelta::ToolCallStarted { id, name, input } => {
                    Some((id.clone(), name.clone(), input.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(started.len(), 1, "one ToolCallStarted: {started:?}");
        assert_eq!(started[0].0, "toolu_1", "wire id passthrough");
        assert_eq!(started[0].1, "echo");
        assert_eq!(started[0].2, serde_json::json!({"text":"hi"}));
    }

    #[tokio::test]
    async fn tool_call_started_flows_through_callback_bridge_with_wire_id() {
        // End-to-end: executor → CallbackBridge → Event::ToolCallStarted on the
        // Event channel carrying the REAL wire id (not a synthesized
        // `bridge-{n}` — that synthesis was retired in slice 29).
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> =
            Arc::new(CallbackBridge::new(Some(tx), None, test_template()));

        let mut call1 = text_block(0, "calling");
        call1.extend(tool_use_block(1, "toolu_42", "echo", r#"{"text":"yo"}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let events = drain(&mut rx);
        let started = events
            .iter()
            .find_map(|e| match e {
                Event::ToolCallStarted { id, name, input } => {
                    Some((id.clone(), name.clone(), input.clone()))
                }
                _ => None,
            })
            .expect("Event::ToolCallStarted emitted");
        // Real wire id, NOT a synthesized `bridge-{n}`.
        assert_eq!(started.0, "toolu_42", "real wire id (not bridge-{{n}})");
        assert!(!started.0.starts_with("bridge-"), "no synthesized id");
        assert_eq!(started.1, "echo");
        assert_eq!(started.2, serde_json::json!({"text":"yo"}));

        // The matching complete carries the same wire id.
        let complete = events
            .iter()
            .find_map(|e| match e {
                Event::ToolCallComplete { id, .. } => Some(id.clone()),
                _ => None,
            })
            .expect("Event::ToolCallComplete emitted");
        assert_eq!(started.0, complete, "start/end wire ids correlate");
    }

    #[tokio::test]
    async fn tool_call_started_not_duplicated_at_execute_time() {
        // Dedup: the stream-time `on_stream_delta(ToolCallStarted)` announces +
        // marks the id; the execute-time `on_tool_start` sees the announcement
        // and skips re-emitting. Exactly ONE `Event::ToolCallStarted` per call.
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> =
            Arc::new(CallbackBridge::new(Some(tx), None, test_template()));

        let mut call1 = text_block(0, "calling");
        call1.extend(tool_use_block(1, "toolu_99", "echo", r#"{"text":"x"}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Exactly one ToolCallStarted — the stream-time emission, with the
        // execute-time `on_tool_start` deduped against it.
        let events = drain(&mut rx);
        let started_count = events
            .iter()
            .filter(|e| matches!(e, Event::ToolCallStarted { .. }))
            .count();
        assert_eq!(
            started_count, 1,
            "exactly one ToolCallStarted (deduped): {events:?}"
        );
        let started = events
            .iter()
            .find_map(|e| match e {
                Event::ToolCallStarted { id, .. } => Some(id.clone()),
                _ => None,
            })
            .expect("ToolCallStarted emitted");
        assert_eq!(started, "toolu_99");
    }

    #[tokio::test]
    async fn tool_call_started_emitted_even_for_unregistered_tool() {
        // The stream-time emission fires for ALL tool blocks at
        // `ContentBlockStop`, regardless of registration — the UI sees
        // "calling ghost" before the execute-time lookup fails (the lookup
        // happens later, in the tool loop).
        let tools = Arc::new(ToolSet::new()); // no tools registered

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let recorder = Arc::new(DeltaRecorder::new());
        let callback: Arc<dyn Callback> = recorder.clone();

        let mut call1 = text_block(0, "calling ghost");
        call1.extend(tool_use_block(1, "toolu_7", "ghost", r#"{"x":1}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "ok");
        call2.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The unregistered tool still surfaced a ToolCallStarted delta.
        let started: Vec<_> = recorder
            .deltas()
            .iter()
            .filter_map(|d| match d {
                StreamDelta::ToolCallStarted { id, name, input } => {
                    Some((id.clone(), name.clone(), input.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(started.len(), 1, "ghost tool still announced: {started:?}");
        assert_eq!(started[0].0, "toolu_7");
        assert_eq!(started[0].1, "ghost");
        assert_eq!(started[0].2, serde_json::json!({"x":1}));
    }

    // === early-tool-start (seam 2 speculative dispatch) ====================

    /// A read-only `ToolSpec` that signals a [`tokio::sync::Notify`] when its
    /// `execute` runs, so a test can prove the tool was dispatched *during*
    /// streaming (before the executor's tool loop) — the hallmark of
    /// early-tool-start. `Notify::notify_one` stores a permit if no waiter is
    /// registered yet, so the signal survives a scheduling gap between the
    /// early dispatch and the stream's `notified().await`.
    struct SignalingSpec {
        notify: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl ToolSpec for SignalingSpec {
        fn name(&self) -> &str {
            "signal"
        }
        fn description(&self) -> &str {
            "Signals a Notify when executed."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            self.notify.notify_one();
            Ok(ToolResult {
                canonical: None,
                content: "signaled".to_string(),
                success: true,
                metadata: None,
            })
        }
    }

    /// A read-only `ToolSpec` that counts how many times `execute` runs via a
    /// shared [`AtomicU32`]. If early-start reuses the speculatively-started
    /// task, the count stays 1 (not 2 — the early run is reused, not re-run at
    /// execute time).
    struct CountingSpec {
        count: Arc<std::sync::atomic::AtomicU32>,
    }

    #[async_trait::async_trait]
    impl ToolSpec for CountingSpec {
        fn name(&self) -> &str {
            "count"
        }
        fn description(&self) -> &str {
            "Counts how many times it runs."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ToolResult {
                canonical: None,
                content: "counted".to_string(),
                success: true,
                metadata: None,
            })
        }
    }

    /// A read-only `ToolSpec` that cancels a `CancellationToken` on execute —
    /// proves a tool can trigger a mid-turn cancel that Checkpoint G (the
    /// post-tool-loop gate) catches, surfacing `StopReason::Interrupted`
    /// instead of continuing to the next step. Read-only so it skips the
    /// approval gate (the cancel comes from `execute`, not the approval wait).
    struct CancelOnCallSpec {
        token: CancellationToken,
    }

    #[async_trait::async_trait]
    impl ToolSpec for CancelOnCallSpec {
        fn name(&self) -> &str {
            "cancel_on_call"
        }
        fn description(&self) -> &str {
            "Cancels the turn token when executed."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            self.token.cancel();
            Ok(ToolResult {
                canonical: None,
                content: "cancelled".to_string(),
                success: true,
                metadata: None,
            })
        }
    }

    /// The read-only tool is dispatched **during** streaming (at
    /// `ContentBlockStop`), before the executor reaches the tool loop. The
    /// first round stops after the tool block and ends only once the tool has
    /// signalled, so the stream — and with it `run` — cannot finish unless
    /// `execute` ran before `MessageStop`. Without the speculative dispatch the
    /// tool would first run at execute time, which needs the ended stream:
    /// nothing ever signals, and the run times out.
    #[tokio::test]
    async fn early_start_dispatches_readonly_tool_during_stream() {
        let tmp = tempdir().expect("tempdir");
        let notify = Arc::new(tokio::sync::Notify::new());
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(SignalingSpec {
            notify: notify.clone(),
        }));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Call 1: text + tool_use(signal); its `finish` waits for the tool's
        // own signal. Call 2: text-only → NoToolCalls.
        let mut call1 = text_block(0, "let me signal");
        call1.extend(tool_use_block(1, "s1", "signal", r#"{"x":1}"#));
        let signal: Pin<Box<dyn Future<Output = ()> + Send>> =
            Box::pin(async move { notify.notified().await });
        let mock = MockLlm::with_rounds(vec![
            MockRound::EventsAwaiting(call1, signal, finish("tool_use")),
            MockRound::Events(end_call()),
        ]);

        let executor = HostAgentExecutor::new(
            Arc::new(mock),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let mut history = SessionChatHistory::new(&mut sess);
        let reason = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            executor.run(&mut history, "signal please".to_string()),
        )
        .await
        .expect("the tool must run before the stream ends (early dispatch)")
        .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
    }

    /// The speculatively-started task's result is **reused** — `execute` runs
    /// once (in the early task), not twice (early + execute-time). If the
    /// reuse path were broken, `execute` would be called again at execute
    /// time → count == 2.
    #[tokio::test]
    async fn early_start_reuses_result_without_re_running() {
        let tmp = tempdir().expect("tempdir");
        let count = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(CountingSpec {
            count: count.clone(),
        }));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let mut call1 = text_block(0, "go");
        call1.extend(tool_use_block(1, "c1", "count", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call1, call2])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "count".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(
            count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "tool should run once (early-started + reused, not re-run)"
        );
    }

    /// An early-started read-only tool whose task panics surfaces as a
    /// `ToolError::execution_failed` (the `JoinHandle` errors). The tool is
    /// still recorded in the transcript (as an error result) and the turn ends
    /// cleanly (`NoToolCalls` on the follow-up). The panic is contained in the
    /// spawned task — `tokio::spawn` catches it, the `JoinHandle` returns
    /// `Err(JoinError)`.
    struct PanickingSpec;

    #[async_trait::async_trait]
    impl ToolSpec for PanickingSpec {
        fn name(&self) -> &str {
            "boom"
        }
        fn description(&self) -> &str {
            "Panics in execute."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            panic!("boom from early task");
        }
    }

    #[tokio::test]
    async fn early_start_join_error_surfaces_execution_failed() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(PanickingSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let mut call1 = text_block(0, "go");
        call1.extend(tool_use_block(1, "b1", "boom", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call1, call2])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        // Suppress the panic message on stderr (the panic is caught by the
        // JoinHandle — the test itself doesn't panic).
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let reason = executor
            .run(&mut history, "boom".to_string())
            .await
            .expect("run");
        std::panic::set_hook(prev_hook);

        assert_eq!(reason, StopReason::NoToolCalls);
        // The tool result is an error carrying the join-failure message.
        let last_tool_result = &sess.messages[2].content[0];
        let ContentBlock::ToolResult {
            content, is_error, ..
        } = last_tool_result
        else {
            panic!("expected ToolResult, got {last_tool_result:?}");
        };
        assert_eq!(*is_error, Some(true), "should be an error result");
        assert!(
            content.contains("Early tool execution task failed"),
            "should mention the join failure: {content}"
        );
    }

    /// A non-read-only tool (WritesFiles) is **not** early-dispatched: nothing
    /// runs it before the approval answer, so a denial leaves it unrun and an
    /// approval runs it once. The first round pauses after the tool block — a
    /// wrongly spawned speculative task would run in that pause, before the
    /// executor reads the decision. Denied ⇒ `execute` count 0 (a speculative
    /// dispatch would make it 1); approved ⇒ exactly 1 (a speculative run plus
    /// the approved execute-time run — a gated call never reuses a speculative
    /// result — would make it 2). The `early_start_safe_disqualifies_non_readonly`
    /// unit test covers the predicate; this integration test confirms
    /// `reduce_stream` consults it.
    #[tokio::test]
    async fn early_start_skips_non_readonly_tool() {
        let mut call1 = text_block(0, "write");
        call1.extend(tool_use_block(
            1,
            "w1",
            "write_file",
            r#"{"path":"/tmp/x"}"#,
        ));
        for (decision, expected_runs, expected_result) in [
            (
                ApprovalDecision::Denied {
                    id: "w1".to_string(),
                },
                0u32,
                "denied by user",
            ),
            (
                ApprovalDecision::Approved {
                    id: "w1".to_string(),
                },
                1u32,
                "wrote",
            ),
        ] {
            let tmp = tempdir().expect("tempdir");
            let count = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
            registry.register(Arc::new(CountingWriteSpec {
                count: count.clone(),
            }));
            let tools = Arc::new(registry.to_framework_tool_set());
            let pause: Pin<Box<dyn Future<Output = ()> + Send>> =
                Box::pin(tokio::time::sleep(std::time::Duration::from_millis(50)));

            let mut sess = fresh_session();
            let mut history = SessionChatHistory::new(&mut sess);
            let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

            let (tx_approval, rx_approval) = approval_channel();
            tx_approval
                .send(decision)
                .await
                .expect("pre-push the decision");
            let executor = HostAgentExecutor::new(
                Arc::new(MockLlm::with_rounds(vec![
                    MockRound::EventsAwaiting(call1.clone(), pause, finish("tool_use")),
                    MockRound::Events(end_call()),
                ])),
                tools,
                callback,
                AgentExecutorConfig::default(),
                None,
                None,
                None,
                Some(rx_approval),
                None,
                None,
                None,
                None,
                None,
            );

            let reason = executor
                .run(&mut history, "write".to_string())
                .await
                .expect("run");
            assert_eq!(reason, StopReason::NoToolCalls);
            assert_eq!(
                count.load(std::sync::atomic::Ordering::SeqCst),
                expected_runs,
                "expected `{expected_result}`"
            );
            let results = tool_result_blocks(&sess);
            assert_eq!(results.len(), 1, "the call reports: {results:?}");
            assert!(results[0].1.contains(expected_result), "{}", results[0].1);
        }
    }

    /// A `ToolSpec` that declares `WritesFiles` (so `early_start_safe` is
    /// false) and counts `execute` calls — used to confirm the executor
    /// doesn't early-dispatch non-read-only tools.
    struct CountingWriteSpec {
        count: Arc<std::sync::atomic::AtomicU32>,
    }

    #[async_trait::async_trait]
    impl ToolSpec for CountingWriteSpec {
        fn name(&self) -> &str {
            "write_file"
        }
        fn description(&self) -> &str {
            "Writes a file (counts calls)."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } }
            })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::WritesFiles]
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ToolResult {
                canonical: None,
                content: "wrote".to_string(),
                success: true,
                metadata: None,
            })
        }
    }

    // === slice 40 §E — seam-3 parallel dispatch =================================

    /// A [`Callback`] that records every `on_tool_start` / `on_tool_end` as an
    /// ordered string (`"start:{name}"` / `"end:{name}"`) so a test can assert
    /// the per-batch LIFO nesting introduced by the `FuturesUnordered` dispatch.
    struct ToolEventRecorder {
        events: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl ToolEventRecorder {
        fn new() -> Self {
            Self {
                events: Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }
        fn events(&self) -> Vec<String> {
            self.events.lock().expect("events mutex").clone()
        }
    }

    impl Callback for ToolEventRecorder {
        fn on_tool_start<'a>(
            &'a self,
            _id: &'a str,
            name: &'a str,
            _input: &'a serde_json::Value,
        ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
            let events = self.events.clone();
            Box::pin(async move {
                events
                    .lock()
                    .expect("events mutex")
                    .push(format!("start:{name}"));
            })
        }
        fn on_tool_end<'a>(
            &'a self,
            name: &'a str,
            _result: &'a Result<ToolResult, ToolError>,
        ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
            let events = self.events.clone();
            Box::pin(async move {
                events
                    .lock()
                    .expect("events mutex")
                    .push(format!("end:{name}"));
            })
        }
    }

    /// A read-only, approval-gated `ToolSpec` that awaits a
    /// [`tokio::sync::Barrier`] at the start of `execute`. Used to prove two
    /// read-only tools run concurrently in a `Parallel` batch — if the dispatch
    /// were sequential, only one tool would reach the barrier and the test's
    /// `barrier.wait()` would time out. Gated on purpose: early-tool-start
    /// never runs a gated tool during streaming, so the batch dispatch is the
    /// only thing that can put both tools at the barrier at once.
    struct BarrierSpec {
        tool_name: &'static str,
        barrier: Arc<tokio::sync::Barrier>,
    }

    #[async_trait::async_trait]
    impl ToolSpec for BarrierSpec {
        fn name(&self) -> &str {
            self.tool_name
        }
        fn description(&self) -> &str {
            "Barrier-gated, approval-gated read-only tool."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly, ToolCapability::RequiresApproval]
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            let _ = self.barrier.wait().await;
            Ok(ToolResult {
                canonical: None,
                content: format!("{}-done", self.tool_name),
                success: true,
                metadata: None,
            })
        }
    }

    /// A read-only `ToolSpec` that sleeps for a fixed duration before
    /// returning — used to vary completion order within a `Parallel` batch and
    /// prove outcomes are index-preserving (the slow tool's `ToolResult`
    /// appears first even though the fast tool completes first).
    struct DelaySpec {
        tool_name: &'static str,
        delay_ms: u64,
    }

    #[async_trait::async_trait]
    impl ToolSpec for DelaySpec {
        fn name(&self) -> &str {
            self.tool_name
        }
        fn description(&self) -> &str {
            "Delay read-only tool."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
            Ok(ToolResult {
                canonical: None,
                content: format!("{}-done", self.tool_name),
                success: true,
                metadata: None,
            })
        }
    }

    /// A read-only tool that needs approval and records the highest number of
    /// copies of itself inside `execute` at the same time. Overlap is
    /// *measured* rather than inferred, which matters for a regression test:
    /// under serial dispatch the peak is 1 and the assertion fails, where a
    /// `Barrier` would deadlock instead — and a hang is a worse CI outcome
    /// than a failed assertion.
    struct OverlapSpec {
        tool_name: &'static str,
        live: Arc<std::sync::atomic::AtomicU32>,
        peak: Arc<std::sync::atomic::AtomicU32>,
        hold_ms: u64,
    }

    #[async_trait::async_trait]
    impl ToolSpec for OverlapSpec {
        fn name(&self) -> &str {
            self.tool_name
        }
        fn description(&self) -> &str {
            "Approval-gated read-only tool that measures its own overlap."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly, ToolCapability::RequiresApproval]
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            use std::sync::atomic::Ordering;
            let now = self.live.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            // Long enough that a concurrent sibling is certain to be inside
            // its own `execute` while this one waits (which yields the task).
            tokio::time::sleep(std::time::Duration::from_millis(self.hold_ms)).await;
            self.live.fetch_sub(1, Ordering::SeqCst);
            Ok(ToolResult {
                canonical: None,
                content: format!("{}-done", self.tool_name),
                success: true,
                metadata: None,
            })
        }
    }

    /// A read-only `ToolSpec` that counts `execute` calls via a shared
    /// [`AtomicU32`], parameterised by name — used to prove early-tool-start
    /// reuse in a multi-tool `Parallel` batch (each tool runs once in the
    /// speculative task and is reused, not re-run at dispatch time).
    struct NamedCountSpec {
        tool_name: &'static str,
        count: Arc<std::sync::atomic::AtomicU32>,
    }

    #[async_trait::async_trait]
    impl ToolSpec for NamedCountSpec {
        fn name(&self) -> &str {
            self.tool_name
        }
        fn description(&self) -> &str {
            "Counts how many times it runs."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ToolResult {
                canonical: None,
                content: "counted".to_string(),
                success: true,
                metadata: None,
            })
        }
    }

    /// Build an executor with all optional collaborators unset — the test
    /// boilerplate for slice 40 §E dispatch tests (no approval channel, no
    /// subagent API, no capacity probe, …).
    fn build_test_executor(
        tools: Arc<ToolSet>,
        callback: Arc<dyn Callback>,
        calls: Vec<Vec<StreamEvent>>,
    ) -> HostAgentExecutor {
        build_gated_test_executor(tools, callback, calls, None, None)
    }

    /// `build_test_executor` plus the two channels a gated turn talks through:
    /// the approval decision router (position 8 of `HostAgentExecutor::new`)
    /// and the event stream the executor reports `ApprovalRequired` on.
    fn build_gated_test_executor(
        tools: Arc<ToolSet>,
        callback: Arc<dyn Callback>,
        calls: Vec<Vec<StreamEvent>>,
        approval: Option<Arc<crate::engine::approval::ApprovalRouter>>,
        events: Option<mpsc::Sender<crate::events::Event>>,
    ) -> HostAgentExecutor {
        HostAgentExecutor::new(
            Arc::new(MockLlm::new(calls)),
            tools,
            callback,
            AgentExecutorConfig::default(),
            events,
            None,
            None,
            approval,
            None,
            None,
            None,
            None,
            None,
        )
    }

    /// `(tool_use_id, content, is_error)` for every tool result in the
    /// transcript, in transcript order — the batch driver pushes them in
    /// index order, so the vector reads as the call order the model wrote.
    fn tool_result_blocks(sess: &crate::session::Session) -> Vec<(String, String, bool)> {
        sess.messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } => Some((
                    tool_use_id.clone(),
                    content.clone(),
                    is_error.unwrap_or(false),
                )),
                _ => None,
            })
            .collect()
    }

    /// Two read-only tools run concurrently: both must reach a shared
    /// `Barrier` for it to release. A sequential dispatch would deadlock (the
    /// first tool blocks on the barrier, the second never starts) — the 3 s
    /// timeout turns that into a test failure instead of a hang. Both tools
    /// are approval-gated on purpose: ungated read-only tools are also started
    /// speculatively during streaming, each on its own task, and would reach
    /// the barrier under any batch dispatch.
    #[tokio::test]
    async fn parallel_readonly_tools_run_concurrently() {
        let tmp = tempdir().expect("tempdir");
        // 3 waiters: tool_a, tool_b, and the test itself.
        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(BarrierSpec {
            tool_name: "tool_a",
            barrier: barrier.clone(),
        }));
        registry.register(Arc::new(BarrierSpec {
            tool_name: "tool_b",
            barrier: barrier.clone(),
        }));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        // Both answers are waiting before the turn starts.
        let (tx_approval, rx_approval) = approval_channel();
        for id in ["t1", "t2"] {
            tx_approval
                .send(ApprovalDecision::Approved { id: id.to_string() })
                .await
                .expect("pre-approve");
        }

        let mut call1 = text_block(0, "running both");
        call1.extend(tool_use_block(1, "t1", "tool_a", r#"{}"#));
        call1.extend(tool_use_block(2, "t2", "tool_b", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let executor =
            build_gated_test_executor(tools, callback, vec![call1, call2], Some(rx_approval), None);

        let handle = tokio::spawn(async move {
            let mut history = SessionChatHistory::new(&mut sess);
            executor.run(&mut history, "run both".to_string()).await
        });

        tokio::time::timeout(std::time::Duration::from_secs(3), barrier.wait())
            .await
            .expect("both read-only tools reached the barrier concurrently");

        let reason = handle.await.expect("executor task panicked").expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
    }

    /// The fan-out that could not happen before: two calls that each need
    /// approval *and* are otherwise concurrency-safe run in ONE batch once both
    /// answers are in. Without the change these are two `Serial` batches, both
    /// calls still succeed, and only the measured peak of 2 tells them apart.
    #[tokio::test]
    async fn approval_gated_tools_fan_out_concurrently() {
        let tmp = tempdir().expect("tempdir");
        let live = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        for tool_name in ["gated_a", "gated_b"] {
            registry.register(Arc::new(OverlapSpec {
                tool_name,
                live: live.clone(),
                peak: peak.clone(),
                hold_ms: 50,
            }));
        }
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_approval, rx_approval) = approval_channel();
        // Both answers are waiting before the turn starts; the router routes a
        // decision by tool-call id, in whatever order the executor asks.
        for id in ["t1", "t2"] {
            tx_approval
                .send(ApprovalDecision::Approved { id: id.to_string() })
                .await
                .expect("pre-approve");
        }

        let mut call1 = text_block(0, "running both");
        call1.extend(tool_use_block(1, "t1", "gated_a", r#"{}"#));
        call1.extend(tool_use_block(2, "t2", "gated_b", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let executor =
            build_gated_test_executor(tools, callback, vec![call1, call2], Some(rx_approval), None);

        let mut history = SessionChatHistory::new(&mut sess);
        let reason = executor
            .run(&mut history, "run both".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let results = tool_result_blocks(&sess);
        assert_eq!(results.len(), 2, "both calls reported: {results:?}");
        assert_eq!(results[0].1, "gated_a-done");
        assert_eq!(results[1].1, "gated_b-done");
        assert_eq!(
            peak.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "both approval-gated calls should have been inside execute at once"
        );
    }

    /// One denial is one call's problem: the answered calls still share a
    /// batch and still overlap, and the denied one reports a permission error
    /// at its own index. The approved pair is what the peak measures — the
    /// denial sits between them, so a batch split by the denial would show a
    /// peak of 1 while every other assertion here still passed.
    #[tokio::test]
    async fn a_denied_call_does_not_stop_its_parallel_siblings() {
        let tmp = tempdir().expect("tempdir");
        let live = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        for tool_name in ["gated_a", "denied_b", "gated_c"] {
            registry.register(Arc::new(OverlapSpec {
                tool_name,
                live: live.clone(),
                peak: peak.clone(),
                hold_ms: 50,
            }));
        }
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_approval, rx_approval) = approval_channel();
        tx_approval
            .send(ApprovalDecision::Approved {
                id: "t1".to_string(),
            })
            .await
            .expect("pre-approve t1");
        tx_approval
            .send(ApprovalDecision::Denied {
                id: "t2".to_string(),
            })
            .await
            .expect("pre-deny t2");
        tx_approval
            .send(ApprovalDecision::Approved {
                id: "t3".to_string(),
            })
            .await
            .expect("pre-approve t3");

        let mut call1 = text_block(0, "running three");
        call1.extend(tool_use_block(1, "t1", "gated_a", r#"{}"#));
        call1.extend(tool_use_block(2, "t2", "denied_b", r#"{}"#));
        call1.extend(tool_use_block(3, "t3", "gated_c", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let executor =
            build_gated_test_executor(tools, callback, vec![call1, call2], Some(rx_approval), None);

        let mut history = SessionChatHistory::new(&mut sess);
        let reason = executor
            .run(&mut history, "run three".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let results = tool_result_blocks(&sess);
        assert_eq!(results.len(), 3, "every call reported: {results:?}");
        assert_eq!(results[0].1, "gated_a-done");
        assert!(!results[0].2, "t1 ran: {:?}", results[0]);
        // The denial lands at the denied call's own index — declaration order
        // in the transcript, whatever order the answers arrived in.
        assert_eq!(results[1].0, "t2");
        assert!(
            results[1].2,
            "denied call is an error result: {:?}",
            results[1]
        );
        assert!(
            results[1].1.contains("denied"),
            "denial reaches the model verbatim: {}",
            results[1].1
        );
        assert_eq!(results[2].1, "gated_c-done");
        assert!(!results[2].2, "t3 ran: {:?}", results[2]);
        assert_eq!(
            peak.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the two approved siblings should still have overlapped"
        );
    }

    /// A call the loop guard already blocked is not worth a question. The
    /// serial arm asks only after its gates pass (loop-guard first, then the
    /// prompt); the pre-dispatch pass has to keep that order, or it prompts
    /// the user about a call that never runs. Here the third of three
    /// identical calls is the one the guard refuses, so two questions are
    /// owed — and its answer is pre-pushed, so an unasked call cannot leave
    /// the turn waiting on a prompt that will never arrive.
    #[tokio::test]
    async fn a_guard_blocked_call_is_not_asked_about() {
        let tmp = tempdir().expect("tempdir");
        let live = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(OverlapSpec {
            tool_name: "gated_a",
            live: live.clone(),
            peak: peak.clone(),
            hold_ms: 1,
        }));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_approval, rx_approval) = approval_channel();
        for id in ["t1", "t2", "t3"] {
            tx_approval
                .send(ApprovalDecision::Approved { id: id.to_string() })
                .await
                .expect("pre-approve");
        }
        let (tx_events, mut rx_events) = mpsc::channel::<crate::events::Event>(64);

        let mut call1 = text_block(0, "three identical calls");
        call1.extend(tool_use_block(1, "t1", "gated_a", r#"{}"#));
        call1.extend(tool_use_block(2, "t2", "gated_a", r#"{}"#));
        call1.extend(tool_use_block(3, "t3", "gated_a", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let executor = build_gated_test_executor(
            tools,
            callback,
            vec![call1, call2],
            Some(rx_approval),
            Some(tx_events),
        );

        let mut history = SessionChatHistory::new(&mut sess);
        let reason = executor
            .run(&mut history, "run three".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let mut asked = 0;
        while let Ok(event) = rx_events.try_recv() {
            if matches!(event, crate::events::Event::ApprovalRequired { .. }) {
                asked += 1;
            }
        }
        assert_eq!(
            asked, 2,
            "the guard-blocked third call must not be asked about"
        );

        let results = tool_result_blocks(&sess);
        assert_eq!(results.len(), 3, "every call still reports: {results:?}");
        assert_eq!(results[0].1, "gated_a-done");
        assert_eq!(results[1].1, "gated_a-done");
        assert_ne!(
            results[2].1, "gated_a-done",
            "the third call was blocked, not run: {:?}",
            results[2]
        );
    }

    /// Index-preserving outcomes: the slow tool (80 ms, index 1) is listed
    /// first in the transcript even though the fast tool (5 ms, index 2)
    /// completes first. The `FuturesUnordered` drain writes by `plan.index`,
    /// and the post-batch push iterates in index order.
    #[tokio::test]
    async fn parallel_batch_outcomes_index_preserved() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(DelaySpec {
            tool_name: "slow",
            delay_ms: 80,
        }));
        registry.register(Arc::new(DelaySpec {
            tool_name: "fast",
            delay_ms: 5,
        }));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let mut call1 = text_block(0, "running both");
        call1.extend(tool_use_block(1, "t1", "slow", r#"{}"#));
        call1.extend(tool_use_block(2, "t2", "fast", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let executor = build_test_executor(tools, callback, vec![call1, call2]);
        let reason = executor
            .run(&mut history, "run both".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Each `ToolResult` is pushed as its own `role:"user"` message (one
        // per tool), so collect across all messages and assert the ids are in
        // tool_use (index) order — not completion order (fast t2 finishes
        // first, but the index-preserving post-batch push keeps t1 before t2).
        let tool_result_ids: Vec<String> = sess
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            tool_result_ids,
            vec!["t1".to_string(), "t2".to_string()],
            "ToolResults must be in tool_use (index) order, not completion order"
        );
    }

    /// Per-batch LIFO callbacks: a `Parallel` batch of {alpha, beta} fires
    /// `on_tool_start` for both (index order) before any `on_tool_end`, and
    /// `on_tool_end` in reverse (beta, then alpha) — mirroring the
    /// `CallbackBridge` pending-stack push/pop.
    #[tokio::test]
    async fn parallel_batch_lifo_callbacks() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(DelaySpec {
            tool_name: "alpha",
            delay_ms: 5,
        }));
        registry.register(Arc::new(DelaySpec {
            tool_name: "beta",
            delay_ms: 5,
        }));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let recorder = Arc::new(ToolEventRecorder::new());
        let callback: Arc<dyn Callback> = recorder.clone();

        let mut call1 = text_block(0, "running both");
        call1.extend(tool_use_block(1, "t1", "alpha", r#"{}"#));
        call1.extend(tool_use_block(2, "t2", "beta", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let executor = build_test_executor(tools, callback, vec![call1, call2]);
        let reason = executor
            .run(&mut history, "run both".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        assert_eq!(
            recorder.events(),
            vec![
                "start:alpha".to_string(),
                "start:beta".to_string(),
                "end:beta".to_string(),
                "end:alpha".to_string(),
            ],
            "LIFO: both starts before any end, ends in reverse index order"
        );
    }

    /// Mixed batches: {alpha, beta} (read-only) → `Parallel`; `write_file`
    /// (write) → `Serial`; `gamma` (read-only) → `Parallel`. The write tool
    /// breaks the parallel chunk so the read-only tools on either side land in
    /// separate `Parallel` batches. The LIFO event sequence proves the split.
    #[tokio::test]
    async fn mixed_batch_parallel_serial_parallel() {
        let tmp = tempdir().expect("tempdir");
        let write_count = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(DelaySpec {
            tool_name: "alpha",
            delay_ms: 5,
        }));
        registry.register(Arc::new(DelaySpec {
            tool_name: "beta",
            delay_ms: 5,
        }));
        registry.register(Arc::new(CountingWriteSpec {
            count: write_count.clone(),
        }));
        registry.register(Arc::new(DelaySpec {
            tool_name: "gamma",
            delay_ms: 5,
        }));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let recorder = Arc::new(ToolEventRecorder::new());
        let callback: Arc<dyn Callback> = recorder.clone();

        let mut call1 = text_block(0, "mixed batch");
        call1.extend(tool_use_block(1, "t1", "alpha", r#"{}"#));
        call1.extend(tool_use_block(2, "t2", "beta", r#"{}"#));
        call1.extend(tool_use_block(3, "t3", "write_file", r#"{"path":"a"}"#));
        call1.extend(tool_use_block(4, "t4", "gamma", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let (tx_approval, rx_approval) = approval_channel();
        for id in ["t1", "t2", "t3", "t4"] {
            tx_approval
                .send(ApprovalDecision::Approved { id: id.to_string() })
                .await
                .unwrap();
        }
        let executor =
            build_gated_test_executor(tools, callback, vec![call1, call2], Some(rx_approval), None);
        let reason = executor
            .run(&mut history, "mixed".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // No approval channel ⇒ write tool proceeds (runs once, not blocked).
        assert_eq!(
            write_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "write tool ran once"
        );
        // LIFO per batch: {alpha,beta} batch (start both, end reversed),
        // then {write_file} (start, end), then {gamma} (start, end).
        assert_eq!(
            recorder.events(),
            vec![
                "start:alpha".to_string(),
                "start:beta".to_string(),
                "end:beta".to_string(),
                "end:alpha".to_string(),
                "start:write_file".to_string(),
                "end:write_file".to_string(),
                "start:gamma".to_string(),
                "end:gamma".to_string(),
            ],
            "three batches: Parallel(alpha,beta) → Serial(write_file) → Parallel(gamma)"
        );
    }

    /// Early-tool-start reuse in a multi-tool `Parallel` batch: two read-only
    /// counting tools are speculatively started during streaming and reused at
    /// dispatch time. Each runs once (the early task's result is reused), not
    /// twice.
    #[tokio::test]
    async fn parallel_batch_early_task_reuse() {
        let tmp = tempdir().expect("tempdir");
        let count_a = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let count_b = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(NamedCountSpec {
            tool_name: "count_a",
            count: count_a.clone(),
        }));
        registry.register(Arc::new(NamedCountSpec {
            tool_name: "count_b",
            count: count_b.clone(),
        }));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let mut call1 = text_block(0, "count both");
        call1.extend(tool_use_block(1, "c1", "count_a", r#"{}"#));
        call1.extend(tool_use_block(2, "c2", "count_b", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let executor = build_test_executor(tools, callback, vec![call1, call2]);
        let reason = executor
            .run(&mut history, "count both".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        assert_eq!(
            count_a.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "count_a ran once (early-started + reused, not re-run)"
        );
        assert_eq!(
            count_b.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "count_b ran once (early-started + reused, not re-run)"
        );
    }

    /// A loop-guard-blocked read-only tool in a `Parallel` batch: the 3rd
    /// identical call is blocked, produces a `block_tool_result` (is_error),
    /// and the tool does NOT run for it. The first two calls run normally.
    #[tokio::test]
    async fn parallel_batch_blocked_tool_produces_block_result() {
        let tmp = tempdir().expect("tempdir");
        let count = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(NamedCountSpec {
            tool_name: "block_me",
            count: count.clone(),
        }));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Three identical calls → the 3rd is blocked by the loop-guard
        // (threshold = 3 identical name+args calls per turn).
        let mut call1 = text_block(0, "repeat");
        call1.extend(tool_use_block(1, "t1", "block_me", r#"{}"#));
        call1.extend(tool_use_block(2, "t2", "block_me", r#"{}"#));
        call1.extend(tool_use_block(3, "t3", "block_me", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let executor = build_test_executor(tools, callback, vec![call1, call2]);
        let reason = executor
            .run(&mut history, "repeat".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The tool ran twice (t1, t2); the 3rd was blocked (no run).
        assert_eq!(
            count.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "tool ran twice; the 3rd identical call was loop-guard blocked"
        );
        // Each `ToolResult` is pushed as its own `role:"user"` message, so
        // collect across all messages. The 3rd (blocked) result is an error.
        let tool_results: Vec<&ContentBlock> = sess
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter(|b| matches!(b, ContentBlock::ToolResult { .. }))
            .collect();
        assert_eq!(
            tool_results.len(),
            3,
            "three ToolResults (t1, t2, t3-blocked)"
        );
        match tool_results[2] {
            ContentBlock::ToolResult {
                tool_use_id,
                is_error,
                ..
            } => {
                assert_eq!(*tool_use_id, "t3");
                assert_eq!(*is_error, Some(true), "blocked call is an error result");
            }
            other => panic!("expected ToolResult for t3, got {other:?}"),
        }
    }

    /// Regression guard: all-serial tools (every tool declares `WritesFiles`)
    /// each become their own `Serial` batch — the per-batch sequential walk
    /// reproduces the prior loop's behavior (tools run in order, results
    /// pushed in order, no concurrency).
    #[tokio::test]
    async fn all_serial_tools_match_sequential_behavior() {
        let tmp = tempdir().expect("tempdir");
        let count = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(CountingWriteSpec {
            count: count.clone(),
        }));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Three write calls with distinct args (no loop-guard block). No
        // approval channel ⇒ each proceeds immediately.
        let mut call1 = text_block(0, "write three");
        call1.extend(tool_use_block(1, "w1", "write_file", r#"{"path":"a"}"#));
        call1.extend(tool_use_block(2, "w2", "write_file", r#"{"path":"b"}"#));
        call1.extend(tool_use_block(3, "w3", "write_file", r#"{"path":"c"}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let (tx_approval, rx_approval) = approval_channel();
        for id in ["w1", "w2", "w3"] {
            tx_approval
                .send(ApprovalDecision::Approved { id: id.to_string() })
                .await
                .unwrap();
        }
        let executor =
            build_gated_test_executor(tools, callback, vec![call1, call2], Some(rx_approval), None);
        let reason = executor
            .run(&mut history, "write three".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // All three ran, in order.
        assert_eq!(
            count.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "all three write tools ran"
        );
        // Each `ToolResult` is pushed as its own `role:"user"` message, so
        // collect across all messages and assert tool_use order.
        let ids: Vec<String> = sess
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            ids,
            vec!["w1".to_string(), "w2".to_string(), "w3".to_string()],
            "ToolResults in tool_use order"
        );
    }

    // === subagent post-stream completion drain =================================

    #[tokio::test]
    async fn subagent_none_is_noop() {
        // No subagent receiver ⇒ the turn ends on the first no-tool-call round,
        // no extra messages injected.
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let mut ok = text_block(0, "all done");
        ok.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![ok]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // [user(seed), assistant(text)] — no completion injected.
        assert_eq!(history.len(), 2);
        assert!(!has_subagent_completion_msg(sess.messages.as_slice()));
        assert_eq!(mock.requests().len(), 1, "one stream round, no resume");
    }

    #[tokio::test]
    async fn subagent_empty_queue_returns_no_tool_calls() {
        // A present-but-empty completion queue ⇒ NoToolCalls (the blocking hold
        // for running children is absorbed ✅; with no queued completion and no
        // running-count probe, the turn ends).
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let (_tx_sub, rx_sub) = subagent_channel();

        let mut ok = text_block(0, "all done");
        ok.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![ok]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(rx_sub),
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(history.len(), 2);
        assert!(!has_subagent_completion_msg(sess.messages.as_slice()));
        assert_eq!(mock.requests().len(), 1, "no resume when queue empty");
    }

    #[tokio::test]
    async fn subagent_completions_queued_before_run_ride_first_request() {
        // Two completions parked on the receiver before the run — children
        // that settled between turns. The step-top drain delivers both ahead
        // of the first request: the model reads them on round 1 and the turn
        // ends on NoToolCalls with no resume round. (Before the pre-request
        // drain they waited for the post-stream drain: two rounds, sentinels
        // visible only on the second.)
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> =
            Arc::new(CallbackBridge::new(Some(tx.clone()), None, test_template()));

        let (tx_sub, rx_sub) = subagent_channel();
        tx_sub.send(completion("child-a finished")).unwrap();
        tx_sub.send(completion("child-b finished")).unwrap();

        let mut call1 = text_block(0, "both children are done, synthesizing");
        call1.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            None,
            None,
            None,
            None,
            Some(rx_sub),
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // One stream round — the sentinels rode the first request, so no
        // resume was needed.
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 1, "no resume round: {reqs:?}");
        let first_req_sentinels = reqs[0]
            .iter()
            .filter(|m| {
                m.content.iter().any(|b| {
                    matches!(b, ContentBlock::Text { text, .. } if text
                        .contains("kind=\"subagent_completion\""))
                })
            })
            .count();
        assert_eq!(
            first_req_sentinels, 2,
            "first request must carry both sentinels: {reqs:?}"
        );

        // Transcript layout: [user(seed), user(sentinel-a), user(sentinel-b),
        //  assistant(text)] — both sentinels precede the model's only reply.
        assert_eq!(history.len(), 4);
        assert_eq!(sess.messages[0].role.as_str(), "user");
        assert!(has_subagent_completion_msg(&sess.messages.as_slice()[1..2]));
        assert!(has_subagent_completion_msg(&sess.messages.as_slice()[2..3]));
        assert_eq!(sess.messages[3].role.as_str(), "assistant");

        // Status surfaced the delivery count.
        let msgs = statuses(&drain(&mut rx));
        assert!(
            msgs.iter()
                .any(|m| m.contains("Delivered 2 sub-agent completion(s) before the next request")),
            "expected delivery status, got {msgs:?}"
        );
    }

    #[tokio::test]
    async fn subagent_picks_up_completion_queued_between_runs() {
        // Cross-run persistence: the `Arc<Mutex<Receiver>>` lives on the
        // executor struct, so a completion queued between runs is delivered
        // ahead of the next run's first request — a per-run local receiver
        // could not do this.
        let tools = Arc::new(ToolSet::new());
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let (tx_sub, rx_sub) = subagent_channel();

        // run1: one text round, no completion queued ⇒ clean NoToolCalls.
        let mut ok = text_block(0, "first turn");
        ok.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![ok, {
            let mut c = text_block(0, "second turn after child finished");
            c.extend(finish("end_turn"));
            c
        }]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(rx_sub),
            None,
            None,
        );

        // run1: no completion queued → NoToolCalls, no sentinel.
        let mut sess1 = fresh_session();
        let mut history1 = SessionChatHistory::new(&mut sess1);
        let reason1 = executor
            .run(&mut history1, "turn one".to_string())
            .await
            .expect("run1");
        assert_eq!(reason1, StopReason::NoToolCalls);
        assert!(!has_subagent_completion_msg(sess1.messages.as_slice()));
        assert_eq!(mock.requests().len(), 1, "run1: one round, no resume");

        // Between runs: queue a completion on the SAME receiver.
        tx_sub
            .send(completion("child finished between turns"))
            .unwrap();

        // run2: SAME executor (+ new Session). The step-top drain delivers
        // the parked completion ahead of run2's first request — one round,
        // no resume.
        let mut sess2 = fresh_session();
        let mut history2 = SessionChatHistory::new(&mut sess2);
        let reason2 = executor
            .run(&mut history2, "turn two".to_string())
            .await
            .expect("run2");
        assert_eq!(reason2, StopReason::NoToolCalls);
        // One round in run2; total rounds across both runs = 2.
        assert_eq!(
            mock.requests().len(),
            2,
            "run2 read the completion on its first request"
        );
        assert!(
            has_subagent_completion_msg(sess2.messages.as_slice()),
            "run2 transcript must contain the completion drained from the shared receiver"
        );
        // run2's only request (the 2nd overall) saw the sentinel.
        let reqs = mock.requests();
        assert!(
            has_subagent_completion_msg(&reqs[1]),
            "run2's first request must include the sentinel: {reqs:?}"
        );
    }

    /// Pre-request delivery (general-agent pre-step settlement): a child that settles
    /// while the parent runs a tool batch is read on the NEXT request —
    /// alongside the tool result — not after the model's next reply. Without
    /// the step-top drain the completion waited for the post-stream
    /// no-tool-calls drain: three rounds (tool step, reply, resume) and no
    /// sentinel on the second request.
    #[tokio::test]
    async fn subagent_completion_during_tool_batch_rides_next_request() {
        let tmp = tempdir().expect("tempdir");
        let (tx_sub, rx_sub) = subagent_channel();
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(SettlingSpec { tx: tx_sub }));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Round 1: a tool call (the tool settles a child mid-batch).
        // Round 2: text only → NoToolCalls.
        let mut call1 = text_block(0, "kicking off");
        call1.extend(tool_use_block(1, "t1", "settle", "{}"));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "child is done, wrapping up");
        call2.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(rx_sub),
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let reqs = mock.requests();
        assert_eq!(
            reqs.len(),
            2,
            "the completion rode request 2; no post-stream resume round"
        );
        assert!(
            !has_subagent_completion_msg(&reqs[0]),
            "request 1 predates the completion"
        );
        assert!(
            has_subagent_completion_msg(&reqs[1]),
            "request 2 must carry the sentinel: {reqs:?}"
        );

        // Transcript: [user(seed), assistant(text+tool_use), user(tool_result),
        //  user(sentinel), assistant(text)] — the sentinel sits after the tool
        // result and before the reply that acts on it.
        assert_eq!(history.len(), 5);
        assert!(matches!(
            sess.messages[2].content[0],
            ContentBlock::ToolResult { .. }
        ));
        assert!(has_subagent_completion_msg(&sess.messages.as_slice()[3..4]));
        assert_eq!(sess.messages[4].role.as_str(), "assistant");
    }

    // === §E subagent blocking hold =========================================

    /// When the model finishes a step with no tool calls, no queued
    /// completions, but children still running (`running_count > 0`), the
    /// executor blocks on a `biased select!` until a child completes. The
    /// completion is injected as a sentinel and the turn resumes — proving the
    /// hold fires and the completion arm works.
    #[tokio::test]
    async fn subagent_hold_waits_for_running_children_then_resumes() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx_event, mut rx_event) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_sub, rx_sub) = subagent_channel();
        let api = FakeSubAgentApi::new(vec![1]); // 1 running → hold fires, then 0

        // Round 1: no tool calls → post-stream hold. Round 2: no tool calls →
        // running_count is now 0 → no hold → NoToolCalls.
        let mut call1 = text_block(0, "working on it");
        call1.extend(finish("end_turn"));
        let mut call2 = text_block(0, "all done");
        call2.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));

        // Push a completion AFTER the hold starts blocking (50ms delay ensures
        // the non-blocking drain ran first and found nothing).
        let tx_clone = tx_sub.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let _ = tx_clone.send(completion("child finished"));
        });

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx_event),
            None,
            None,
            None,
            None,
            None,
            Some(rx_sub),
            None,
            Some(api),
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // The hold fired and the completion was injected.
        assert!(has_subagent_completion_msg(sess.messages.as_slice()));
        // Two stream rounds: round 1 + resume.
        assert_eq!(mock.requests().len(), 2, "hold resumed the turn once");
        // The "Waiting on 1 sub-agent(s)" status proves the hold fired (the
        // non-blocking drain alone would not emit this).
        let events = drain(&mut rx_event);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Status { message, .. } if message
                .contains("Waiting on 1 sub-agent(s)"))),
            "hold must emit the waiting status: {events:?}"
        );
    }

    /// A cancel token that fires during the hold breaks out via Checkpoint E
    /// (the hold's own `biased select!` cancel arm) and returns `Interrupted`.
    /// Asserting `requests().len() == 1` proves the stream completed and the
    /// cancel landed during the hold (not at Checkpoint A before the stream).
    #[tokio::test]
    async fn subagent_hold_cancel_returns_interrupted() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (_tx_sub, rx_sub) = subagent_channel();
        let api = FakeSubAgentApi::new(vec![1]);
        let token = CancellationToken::new();

        let mut call1 = text_block(0, "working on it");
        call1.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1]));

        // Cancel during the hold (after the stream completes).
        let token_clone = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            token_clone.cancel();
        });

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(rx_sub),
            Some(token),
            Some(api),
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::Interrupted);
        // One stream call proves the cancel landed after the stream (during
        // the hold), not at Checkpoint A (which would be 0 streams).
        assert_eq!(mock.requests().len(), 1);
        assert!(!has_subagent_completion_msg(sess.messages.as_slice()));
    }

    /// A steer that arrives during the hold fires the steer arm: the steered
    /// text is injected as a user message and the turn resumes on a fresh step
    /// (closes the "steer post-stream resume" gap). Round 2: no running children
    /// → `NoToolCalls`.
    #[tokio::test]
    async fn subagent_hold_steer_arm_resumes_with_steered_text() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_steer, rx_steer) = steer_channel();
        let (_tx_sub, rx_sub) = subagent_channel();
        let api = FakeSubAgentApi::new(vec![1]);

        let mut call1 = text_block(0, "working on it");
        call1.extend(finish("end_turn"));
        let mut call2 = text_block(0, "redirected");
        call2.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));

        // Push a steer during the hold.
        let tx_clone = tx_steer.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let _ = tx_clone.send("please use Python".into()).await;
        });

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            Some(rx_steer),
            None,
            None,
            None,
            Some(rx_sub),
            None,
            Some(api),
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // The steer text was injected as a user message.
        assert!(
            sess.messages.iter().any(|m| {
                m.content.iter().any(|b| {
                    matches!(b, ContentBlock::Text { text, .. } if text.contains("please use Python"))
                })
            }),
            "steer text must appear in the transcript"
        );
        // Two stream rounds (round 1 + resume after steer).
        assert_eq!(mock.requests().len(), 2);
        // The steer text reached the model on the resume request.
        assert!(
            mock.requests()[1].iter().any(|m| {
                m.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::Text { text, .. } if text.contains("please use Python")))
            }),
            "steer text must be in the resume request"
        );
    }

    /// No `subagent_api` ⇒ the hold is skipped even with a present receiver
    /// and an empty queue (no `running_count` to check). The turn ends on the
    /// first no-tool-call round.
    #[tokio::test]
    async fn subagent_hold_no_subagent_api_skips_hold() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (_tx_sub, rx_sub) = subagent_channel();

        let mut call1 = text_block(0, "all done");
        call1.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(rx_sub),
            None,
            None, // no subagent_api
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.requests().len(), 1, "no resume without the hold");
        assert!(!has_subagent_completion_msg(sess.messages.as_slice()));
    }

    /// `running_count == 0` ⇒ `should_hold_turn_for_subagents` returns false ⇒
    /// the hold is skipped. The turn ends on `NoToolCalls`.
    #[tokio::test]
    async fn subagent_hold_no_running_children_skips_hold() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (_tx_sub, rx_sub) = subagent_channel();
        let api = FakeSubAgentApi::new(vec![0]); // no running children

        let mut call1 = text_block(0, "all done");
        call1.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(rx_sub),
            None,
            Some(api),
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.requests().len(), 1, "no hold when no children running");
        assert!(!has_subagent_completion_msg(sess.messages.as_slice()));
    }

    /// Multiple completions batched behind the first are drained by the
    /// `try_recv` loop after `recv()` returns (mirrors the retired turn handler).
    /// All three are injected as sentinel messages.
    #[tokio::test]
    async fn subagent_hold_drains_batched_completions() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_sub, rx_sub) = subagent_channel();
        let api = FakeSubAgentApi::new(vec![1]);

        let mut call1 = text_block(0, "working on it");
        call1.extend(finish("end_turn"));
        let mut call2 = text_block(0, "all done");
        call2.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));

        // Push 3 completions during the hold (batched behind each other).
        let tx_clone = tx_sub.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let _ = tx_clone.send(completion("child 1 done"));
            let _ = tx_clone.send(completion("child 2 done"));
            let _ = tx_clone.send(completion("child 3 done"));
        });

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(rx_sub),
            None,
            Some(api),
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // Count sentinel messages — all 3 must be injected.
        let sentinel_count = sess
            .messages
            .iter()
            .filter(|m| {
                m.content.iter().any(|b| {
                    matches!(b, ContentBlock::Text { text, .. } if text
                        .contains("kind=\"subagent_completion\""))
                })
            })
            .count();
        assert_eq!(
            sentinel_count, 3,
            "all 3 batched completions must be drained and injected"
        );
        assert_eq!(mock.requests().len(), 2, "hold resumed the turn once");
    }

    // === §E cancel-token ===================================================

    /// `cancel_token = None` is a no-op — the turn runs normally and returns
    /// `NoToolCalls`. Proves the opt-in nature: existing callers that don't
    /// supply a token are unaffected (every `is_cancelled()` returns `false`).
    #[tokio::test]
    async fn cancel_none_is_noop() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let mut call = text_block(0, "hello");
        call.extend(finish("end_turn"));
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // cancel_token = None
            None,
        );

        let reason = executor
            .run(&mut history, "hi".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(history.len(), 2, "[user, assistant]");
    }

    /// A pre-cancelled token short-circuits at Checkpoint A (loop-top gate)
    /// before any stream call. The turn returns `Interrupted` (not `Error`),
    /// and the mock records zero `create_message_stream` calls.
    #[tokio::test]
    async fn cancel_pre_cancelled_returns_interrupted() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let token = CancellationToken::new();
        token.cancel();

        let mut call = text_block(0, "hello");
        call.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(token),
            None,
        );

        let reason = executor
            .run(&mut history, "hi".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::Interrupted);
        assert_eq!(
            mock.requests().len(),
            0,
            "no stream call — caught at loop-top (Checkpoint A)"
        );
        assert_eq!(history.len(), 1, "only the seed user message");
    }

    /// A tool that cancels the token during `execute` is caught by Checkpoint G
    /// (post-tool-loop gate) — the turn returns `Interrupted` instead of
    /// continuing to the next step. The second mock round is never consumed.
    #[tokio::test]
    async fn cancel_between_steps_returns_interrupted() {
        let tmp = tempdir().expect("tempdir");
        let token = CancellationToken::new();
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(CancelOnCallSpec {
            token: token.clone(),
        }));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Round 1: text + tool_use(cancel_on_call) → cancels the token.
        let mut call1 = text_block(0, "cancelling now");
        call1.extend(tool_use_block(1, "c1", "cancel_on_call", "{}"));
        call1.extend(finish("tool_use"));
        // Round 2: text-only → never reached (Checkpoint G catches the cancel).
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(token),
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::Interrupted);
        assert_eq!(
            mock.requests().len(),
            1,
            "second round never consumed — caught at Checkpoint G"
        );
    }

    /// When the token is cancelled as a side-effect of `create_message_stream`
    /// (stream opened, then died empty), Checkpoint C (transparent-retry
    /// `!cancelled` guard) aborts the retry — the turn returns `Interrupted`
    /// instead of burning the retry budget.
    #[tokio::test]
    async fn cancel_short_circuits_transparent_retry() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let token = CancellationToken::new();
        let mock = Arc::new(
            MockLlm::with_rounds(vec![MockRound::StreamErr("connection reset".into())])
                .with_cancel_on_stream(token.clone()),
        );
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(token),
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::Interrupted);
        assert_eq!(
            mock.requests().len(),
            1,
            "no retry — Checkpoint C aborted the retry loop"
        );
    }

    /// When the token is cancelled as a side-effect of `create_message_stream`
    /// but the stream completes cleanly, Checkpoint D (post-stream gate)
    /// discards the content and returns `Interrupted` — the assistant turn is
    /// NOT committed to the transcript.
    #[tokio::test]
    async fn cancel_after_clean_stream_returns_interrupted() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let token = CancellationToken::new();
        let mut call = text_block(0, "clean content");
        call.extend(finish("end_turn"));
        let mock = Arc::new(
            MockLlm::with_rounds(vec![MockRound::Events(call)])
                .with_cancel_on_stream(token.clone()),
        );
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(token),
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::Interrupted);
        assert_eq!(mock.requests().len(), 1, "one stream call");
        assert_eq!(
            history.len(),
            1,
            "content discarded — only the seed user message remains"
        );
    }

    /// A cancel that lands while the approval gate is blocking breaks out of
    /// the `recv().await` via the `select!` race — the tool records an error
    /// result, and Checkpoint G catches the cancel so the turn returns
    /// `Interrupted` (not a next-step continuation).
    #[tokio::test]
    async fn cancel_during_approval_returns_interrupted() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(WriteSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let (_tx_approval, rx_approval) = approval_channel();
        // No decision pushed — the gate blocks until the cancel fires.

        let token = CancellationToken::new();
        // Round 1: text + tool_use(write_file) → requires approval (blocks).
        let mut call1 = text_block(0, "writing the file");
        call1.extend(tool_use_block(
            1,
            "call_1",
            "write_file",
            r#"{"path":"/tmp/x"}"#,
        ));
        call1.extend(finish("tool_use"));
        // Round 2: never reached.
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            Some(rx_approval),
            None,
            None,
            None,
            Some(token.clone()),
            None,
        );

        // Background task: cancel the token after a short delay so the
        // approval gate is definitely blocking when it fires.
        let bg_token = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            bg_token.cancel();
        });

        // Wrap in a timeout so the test fails fast if the cancel race doesn't
        // fire (instead of hanging on the approval recv).
        let reason = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            executor.run(&mut history, "please write".to_string()),
        )
        .await
        .expect("must not hang — cancel should break the approval wait")
        .expect("run");
        assert_eq!(reason, StopReason::Interrupted);
        assert_eq!(mock.requests().len(), 1, "second round never consumed");
    }

    /// `drain_stale_steers` discards steers queued before the turn — they do
    /// NOT appear in the LLM request or the transcript. Mirrors production's
    /// `while self.rx_steer.try_recv().is_ok() {}` at the start of
    /// `handle_send_message` (`engine/mod.rs:1013-1014`).
    #[tokio::test]
    async fn steer_stale_drain_discards_previous_turn_steers() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let (tx_steer, rx_steer) = steer_channel();
        tx_steer.send("stale steer 1".into()).await.unwrap();
        tx_steer.send("stale steer 2".into()).await.unwrap();

        let mut call = text_block(0, "acknowledged");
        call.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            Some(rx_steer),
            None,
            None,
            None,
            None,
            None,
            None,
        );

        // Drain stale steers BEFORE run — mirrors the host calling this
        // before the turn starts (production: handle_send_message start).
        executor.drain_stale_steers().await;

        let reason = executor
            .run(&mut history, "fresh start".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        assert_eq!(mock.requests().len(), 1);
        // The stale steers must NOT appear in the request or transcript.
        let reqs = mock.requests();
        assert!(
            !reqs[0].iter().any(|m| {
                m.content.iter().any(|b| {
                    matches!(b,
                    ContentBlock::Text { text, .. } if text.contains("stale steer"))
                })
            }),
            "stale steers must be discarded, not injected"
        );
        assert_eq!(
            history.len(),
            2,
            "[user(seed), assistant] — no steer messages"
        );
    }

    // === usage tracking (slice 21 §E) ======================================
    //
    // Restores the token-counter that the §E wire-in cutover (slice 20) dropped:
    // `reduce_stream` now seeds per-stream usage on `MessageStart` and replaces
    // it on each `MessageDelta` (latest cumulative wins), and `run_inner`
    // accumulates across steps into the executor's `usage` field, which the
    // host harvests via `take_usage`. These tests pin the three semantics:
    //   - within a stream: REPLACE (MessageStart seeds, MessageDelta overwrites)
    //   - across steps:    ADD (each step's final usage sums into the turn total)
    //   - Empty → retry:   DROP (a stream that dies before content contributes
    //     no usage — usage threads through `Content`, not `Empty`).

    #[tokio::test]
    async fn usage_captures_message_start_and_delta_within_a_stream() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // One stream: MessageStart(input=100) + text + MessageDelta(cumulative
        // input=100, output=50). After reduction the delta's usage replaces the
        // MessageStart seed, so the round reports {input:100, output:50}.
        let mock = Arc::new(MockLlm::new(vec![usage_round(100, 50)]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let usage = executor.take_usage();
        assert_eq!(usage.input_tokens, 100, "MessageStart input captured");
        assert_eq!(usage.output_tokens, 50, "MessageDelta output captured");
    }

    #[tokio::test]
    async fn usage_accumulates_across_multiple_steps() {
        // A tool-call roundtrip spans two streams, so usage accrues across
        // steps (ADD), not just within one (REPLACE).
        let mut registry = ToolRegistry::new(ToolContext::new(PathBuf::from("/tmp/ws")));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Stream 1: text + tool_use(echo); MessageStart(100) / Delta(100, 50).
        let mut call1 = vec![message_start_with_usage(100)];
        call1.extend(text_block(0, "calling echo"));
        call1.extend(tool_use_block(1, "call_1", "echo", r#"{"text":"hi"}"#));
        call1.extend(finish_with_usage("tool_use", 100, 50));
        // Stream 2: text + end; MessageStart(120) / Delta(120, 30).
        let call2 = usage_round(120, 30);
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "echo hi".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Across steps: 100+120 input, 50+30 output.
        let usage = executor.take_usage();
        assert_eq!(usage.input_tokens, 220, "100 + 120 across two steps");
        assert_eq!(usage.output_tokens, 80, "50 + 30 across two steps");

        // P2-5 anchor (off-by-one invariant): the final anchor covers the
        // request snapshot — `messages_len` equals the history length
        // BEFORE the last assistant push, so that message lands in the
        // incremental estimate term instead of falling out of both terms.
        let anchor = executor
            .usage_anchor
            .lock()
            .unwrap()
            .expect("anchor recorded after a usage-reporting step");
        assert_eq!(anchor.input_tokens, 120, "latest reading wins");
        assert_eq!(
            anchor.messages_len + 1,
            history.len(),
            "anchor indexes the pre-push request snapshot, not the post-push history"
        );
    }

    #[tokio::test]
    async fn usage_replaces_within_stream_keeps_latest_delta() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // One stream with two MessageDelta usage events (provider sends a
        // partial cumulative 30, then the final 70). Within a stream the latest
        // delta wins (REPLACE), so output=70 — not 30+70=100.
        let mut call = vec![message_start_with_usage(0)];
        call.extend(text_block(0, "answer"));
        call.push(StreamEvent::MessageDelta {
            delta: MessageDelta {
                stop_reason: None,
                stop_sequence: None,
            },
            usage: Some(Usage {
                input_tokens: 0,
                output_tokens: 30,
                ..Usage::default()
            }),
        });
        call.push(StreamEvent::MessageDelta {
            delta: MessageDelta {
                stop_reason: Some("end_turn".to_string()),
                stop_sequence: None,
            },
            usage: Some(Usage {
                input_tokens: 0,
                output_tokens: 70,
                ..Usage::default()
            }),
        });
        call.push(StreamEvent::MessageStop);
        let mock = Arc::new(MockLlm::new(vec![call]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let usage = executor.take_usage();
        assert_eq!(
            usage.output_tokens, 70,
            "within-stream REPLACE keeps the latest cumulative delta, not 30+70"
        );
    }

    #[tokio::test]
    async fn usage_none_on_clean_stream_is_zero() {
        // Regression guard: the legacy event shape (no MessageStart, usage:None
        // on the MessageDelta — what every existing test double emits) must
        // leave the turn usage at zero. No behavior change for these shapes.
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let mock = Arc::new(MockLlm::new(vec![end_call()]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let usage = executor.take_usage();
        assert_eq!(usage.input_tokens, 0, "no MessageStart ⇒ no input");
        assert_eq!(usage.output_tokens, 0, "usage:None ⇒ no output");
    }

    #[tokio::test]
    async fn usage_empty_retry_drops_failed_attempt_usage() {
        // A stream that yields only MessageStart(input=100) then dies mid-flight
        // produces an Empty outcome (MessageStart doesn't flip
        // any_content_received, so no content ⇒ Empty ⇒ transparent retry).
        // Empty carries no usage, so the failed attempt's input=100 is dropped —
        // usage threads through Content, not Empty. The retry's clean round
        // (input=200, output=60) is what the host harvests.
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let mock = Arc::new(MockLlm::with_rounds(vec![
            MockRound::EventsThenErr(
                vec![message_start_with_usage(100)],
                "connection reset".to_string(),
            ),
            MockRound::Events(usage_round(200, 60)),
        ]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run recovers via transparent retry");
        assert_eq!(reason, StopReason::NoToolCalls);
        // The failed attempt was issued, then retried: two stream calls.
        assert_eq!(mock.requests().len(), 2, "failed attempt + one retry");

        let usage = executor.take_usage();
        assert_eq!(
            usage.input_tokens, 200,
            "failed attempt's MessageStart(100) dropped; only the clean round's 200 kept"
        );
        assert_eq!(usage.output_tokens, 60);
    }

    // === turn_meta enrichment (slice 22 §E) =================================

    /// Build a `TurnMetaProbe` from a session, mirroring the production wire-in
    /// at `engine/mod.rs` (`Arc::clone` of the working set + snapshot of the
    /// model-routing fields). `skills_dir` is a nonexistent path so no
    /// conditional-skills block is emitted — these tests assert on `<turn_meta>`
    /// presence + working-set summary, not skill matching.
    fn turn_meta_probe(sess: &Session) -> TurnMetaProbe {
        TurnMetaProbe::new(
            Arc::clone(&sess.working_set),
            sess.workspace.clone(),
            sess.cwd.clone(),
            PathBuf::from("/nonexistent-codesmith-skills-test"),
            sess.model.clone(),
            sess.auto_model,
            sess.reasoning_effort.clone(),
            sess.reasoning_effort_auto,
        )
    }

    #[tokio::test]
    async fn turn_meta_probe_enrich_wraps_text_and_observe_increments_turn() {
        let sess = fresh_session();
        let probe = turn_meta_probe(&sess);

        // Fresh session ⇒ working set at turn 0, no entries.
        assert_eq!(sess.working_set.lock().expect("poisoned").turn, 0);

        // observe_user_message records the turn (mirrors production's steer
        // observe) — increments `turn` even though "hello there" carries no
        // path tokens.
        probe.observe_user_message("hello there");
        assert_eq!(
            sess.working_set.lock().expect("poisoned").turn,
            1,
            "observe must increment the shared working set's turn"
        );

        // enrich wraps the text in a 2-block user message: `<turn_meta>` block
        // first, then the raw text.
        let msg = probe.enrich_user_text_message("steer body".to_string());
        assert_eq!(msg.role.as_str(), "user");
        assert_eq!(
            msg.content.len(),
            2,
            "enriched message has turn_meta + text"
        );
        match (&msg.content[0], &msg.content[1]) {
            (ContentBlock::Text { text: meta, .. }, ContentBlock::Text { text: body, .. }) => {
                assert!(
                    meta.contains("<turn_meta>"),
                    "first block is turn_meta: {meta}"
                );
                assert!(meta.contains("</turn_meta>"));
                assert!(meta.contains("Current local date"));
                assert_eq!(body, "steer body", "second block is the raw text");
            }
            other => panic!("expected [turn_meta Text, body Text], got {other:?}"),
        }
    }

    #[tokio::test]
    async fn steer_drain_enriches_with_turn_meta_and_observes() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        // Build the probe BEFORE the `&mut sess` borrow held by the history
        // (production takes the `Arc::clone` before `SessionChatHistory::new`).
        let probe = turn_meta_probe(&sess);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let (tx_steer, rx_steer) = steer_channel();
        tx_steer.send("remember this".into()).await.unwrap();

        let mut ok = text_block(0, "acknowledged");
        ok.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![ok]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            Some(rx_steer),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_turn_meta(Some(probe));

        let reason = executor
            .run(&mut history, "start".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Layout: [user(seed "start" plain), user(steer enriched), assistant].
        assert_eq!(history.len(), 3);
        // The seed message stays plain (single Text block) — only steer /
        // LSP-flush pushes are enriched, not the executor's own seed push.
        assert_eq!(sess.messages[0].role.as_str(), "user");
        assert_eq!(
            sess.messages[0].content.len(),
            1,
            "seed push is NOT enriched (only steer/LSP pushes are)"
        );
        match &sess.messages[0].content[0] {
            ContentBlock::Text { text, .. } => assert_eq!(text, "start"),
            other => panic!("expected plain seed Text, got {other:?}"),
        }
        // The steer message is enriched: `<turn_meta>` block + raw steer text.
        assert_eq!(sess.messages[1].role.as_str(), "user");
        assert_eq!(
            sess.messages[1].content.len(),
            2,
            "steer is enriched (2 blocks)"
        );
        match (&sess.messages[1].content[0], &sess.messages[1].content[1]) {
            (ContentBlock::Text { text: meta, .. }, ContentBlock::Text { text: body, .. }) => {
                assert!(meta.contains("<turn_meta>"), "steer wrapped: {meta}");
                assert_eq!(body, "remember this", "raw steer text is the second block");
            }
            other => panic!("expected [turn_meta, steer] Text blocks, got {other:?}"),
        }

        // The steer was observed against the shared working set (turn >= 1).
        assert!(
            sess.working_set.lock().expect("poisoned").turn >= 1,
            "steer observe must increment the working set's turn"
        );

        // The model saw the `<turn_meta>` block in its (only) request.
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 1);
        let saw_turn_meta = reqs[0].iter().any(|m| {
            m.content.iter().any(
                |b| matches!(b, ContentBlock::Text { text, .. } if text.contains("<turn_meta>")),
            )
        });
        assert!(
            saw_turn_meta,
            "request must include the steer's <turn_meta>: {reqs:?}"
        );
    }

    #[tokio::test]
    async fn lsp_flush_enriches_with_turn_meta() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EditSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let fake = FakeLsp::returning(error_diag_block("foo.rs", 12, 8, "missing semicolon"));
        let probe = LspProbe::new(fake.clone(), tmp.path().to_path_buf());

        let mut sess = fresh_session();
        let turn_meta = turn_meta_probe(&sess);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        // Call 1: edit_file -> tool_use (collect probes LSP). Call 2: text -> end.
        let mut call1 = text_block(0, "editing");
        call1.extend(tool_use_block(1, "t1", "edit_file", r#"{"path":"foo.rs"}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let mock = Arc::new(MockLlm::new(vec![call1, call2]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            Some(probe),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_turn_meta(Some(turn_meta));

        let reason = executor
            .run(&mut history, "edit foo.rs".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The diagnostics flush message is enriched: `<turn_meta>` then
        // `<diagnostics`. Find it by content (robust to layout shifts).
        let diag_msg = sess
            .messages
            .iter()
            .find(|m| {
                m.content.iter().any(|b| {
                    matches!(b, ContentBlock::Text { text, .. } if text.contains("<diagnostics"))
                })
            })
            .expect("diagnostics message present");
        assert_eq!(diag_msg.role.as_str(), "user");
        assert_eq!(
            diag_msg.content.len(),
            2,
            "diagnostics flush is enriched (turn_meta + diagnostics)"
        );
        match (&diag_msg.content[0], &diag_msg.content[1]) {
            (ContentBlock::Text { text: meta, .. }, ContentBlock::Text { text: diag, .. }) => {
                assert!(meta.contains("<turn_meta>"), "diagnostics wrapped: {meta}");
                assert!(diag.contains("<diagnostics"));
                assert!(diag.contains("missing semicolon"));
            }
            other => panic!("expected [turn_meta, diagnostics] Text blocks, got {other:?}"),
        }

        // LSP flush is enrich-only — no observe (working set turn stays 0).
        assert_eq!(
            sess.working_set.lock().expect("poisoned").turn,
            0,
            "LSP flush must NOT observe the working set"
        );
    }

    #[tokio::test]
    async fn subagent_sentinel_stays_plain_under_turn_meta() {
        // Regression guard: even with a TurnMetaProbe wired in, the subagent
        // completion sentinel push is NOT enriched (matches production — the
        // sentinel is a runtime-event marker, not user intent).
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let turn_meta = turn_meta_probe(&sess);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let (tx_sub, rx_sub) = subagent_channel();
        tx_sub.send(completion("child-a finished")).unwrap();

        // The parked completion rides the first request (step-top drain), so
        // one round ends the turn.
        let mut call1 = text_block(0, "child is done, synthesizing");
        call1.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1]));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(rx_sub),
            None,
            None,
        )
        .with_turn_meta(Some(turn_meta));

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // One stream round — the sentinel was delivered ahead of the request.
        assert_eq!(mock.requests().len(), 1, "sentinel rode the first request");

        // The sentinel message is present and PLAIN: a single Text block with
        // the runtime-event payload, NO `<turn_meta>` block anywhere.
        let sentinel_msgs: Vec<&Message> = sess
            .messages
            .iter()
            .filter(|m| {
                m.content.iter().any(|b| {
                    matches!(b, ContentBlock::Text { text, .. } if text
                        .contains("kind=\"subagent_completion\""))
                })
            })
            .collect();
        assert_eq!(sentinel_msgs.len(), 1, "expected 1 sentinel message");
        let sentinel = sentinel_msgs[0];
        assert_eq!(sentinel.role.as_str(), "user");
        assert_eq!(
            sentinel.content.len(),
            1,
            "sentinel is plain (single Text block), not enriched"
        );
        for b in &sentinel.content {
            if let ContentBlock::Text { text, .. } = b {
                assert!(
                    !text.contains("<turn_meta>"),
                    "sentinel must NOT carry a <turn_meta> block: {text}"
                );
            }
        }
    }

    #[tokio::test]
    async fn turn_meta_reflects_working_set_summary() {
        let sess = fresh_session();
        // Seed a path into the working set (mirrors production observing an
        // earlier user message) so the `<turn_meta>` summary is non-empty.
        sess.working_set
            .lock()
            .expect("poisoned")
            .observe_user_message("please inspect src/lib.rs", &sess.workspace);
        let probe = turn_meta_probe(&sess);

        // The seeded path surfaces in the working-set summary inside `<turn_meta>`.
        let msg = probe.enrich_user_text_message("now fix the bug".to_string());
        assert_eq!(msg.role.as_str(), "user");
        assert_eq!(msg.content.len(), 2);
        match &msg.content[0] {
            ContentBlock::Text { text: meta, .. } => {
                assert!(meta.contains("<turn_meta>"));
                assert!(
                    meta.contains("Repo Working Set"),
                    "<turn_meta> must carry the working-set summary: {meta}"
                );
                assert!(
                    meta.contains("src/lib.rs"),
                    "<turn_meta> must name the seeded path: {meta}"
                );
            }
            other => panic!("expected turn_meta Text block, got {other:?}"),
        }
        match &msg.content[1] {
            ContentBlock::Text { text, .. } => assert_eq!(text, "now fix the bug"),
            other => panic!("expected raw text block, got {other:?}"),
        }
    }

    // === mid-stream steer buffer drain (slice 23 §E) =========================

    /// A steer arriving *during* streaming (after the pre-request drain ran)
    /// is buffered by `reduce_stream`'s `try_recv` and flushed post-stream when
    /// the model returns no tool calls — the turn resumes so the model sees the
    /// steer on the next request. Without the mid-stream buffer, this steer
    /// would be discarded by the next turn's stale drain.
    #[tokio::test]
    async fn mid_stream_steer_buffered_and_flushed_on_no_tool_calls() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let (tx_steer, rx_steer) = steer_channel();

        // Round 1: text + end_turn (no tool calls → post-stream flush triggers).
        // Round 2: text + end_turn (the resume after flush).
        let mut round1 = text_block(0, "partial answer");
        round1.extend(finish("end_turn"));
        let mut round2 = text_block(0, "final answer");
        round2.extend(finish("end_turn"));
        let mock = Arc::new(
            MockLlm::new(vec![round1, round2])
                .with_steer_on_stream(tx_steer, "mid-stream steer".to_string()),
        );

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            Some(rx_steer),
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "start".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Transcript: [user("start"), assistant("partial"), user(steer), assistant("final")].
        assert_eq!(history.len(), 4);
        assert_eq!(sess.messages[2].role.as_str(), "user");
        match &sess.messages[2].content[0] {
            ContentBlock::Text { text, .. } => assert_eq!(text, "mid-stream steer"),
            other => panic!("expected steer Text, got {other:?}"),
        }

        // 2 stream calls (round 1 + resume). Request 2 must contain the steer.
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 2);
        let saw_steer = reqs[1].iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text, .. } if text == "mid-stream steer"))
        });
        assert!(
            saw_steer,
            "request 2 must contain the mid-stream steer: {reqs:?}"
        );
    }

    /// A steer arriving during streaming with tool calls is flushed after tool
    /// execution (the post-tool flush site) — so the model sees it on the next
    /// step's request.
    #[tokio::test]
    async fn mid_stream_steer_buffered_and_flushed_after_tool_execution() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let (tx_steer, rx_steer) = steer_channel();

        // Round 1: text + tool_use(echo) + tool_use stop. Round 2: text + end_turn.
        let mut round1 = text_block(0, "running echo");
        round1.extend(tool_use_block(1, "t1", "echo", r#"{"text":"world"}"#));
        round1.extend(finish("tool_use"));
        let mut round2 = text_block(0, "done");
        round2.extend(finish("end_turn"));
        let mock = Arc::new(
            MockLlm::new(vec![round1, round2])
                .with_steer_on_stream(tx_steer, "mid-stream steer".to_string()),
        );

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            Some(rx_steer),
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "start".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Transcript: [user("start"), assistant, user(tool_result), user(steer), assistant("done")].
        assert_eq!(history.len(), 5);
        // The steer is pushed AFTER the tool result (post-tool flush).
        assert_eq!(sess.messages[3].role.as_str(), "user");
        match &sess.messages[3].content[0] {
            ContentBlock::Text { text, .. } => assert_eq!(text, "mid-stream steer"),
            other => panic!("expected steer Text, got {other:?}"),
        }

        // Request 2 must contain the steer.
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 2);
        let saw_steer = reqs[1].iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text, .. } if text == "mid-stream steer"))
        });
        assert!(
            saw_steer,
            "request 2 must contain the mid-stream steer: {reqs:?}"
        );
    }

    /// A mid-stream-buffered steer emits "Steer input queued:" (distinct from
    /// the pre-request drain's "Steer input accepted:") — the status signals
    /// to the user that the steer will be processed after the current stream.
    #[tokio::test]
    async fn mid_stream_steer_emits_queued_status() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, mut rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let (tx_steer, rx_steer) = steer_channel();

        let mut round1 = text_block(0, "partial");
        round1.extend(finish("end_turn"));
        let mut round2 = text_block(0, "final");
        round2.extend(finish("end_turn"));
        let mock = Arc::new(
            MockLlm::new(vec![round1, round2])
                .with_steer_on_stream(tx_steer, "queued steer".to_string()),
        );

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            Some(tx),
            None,
            Some(rx_steer),
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let all_statuses = statuses(&drain(&mut rx));
        let queued: Vec<_> = all_statuses
            .iter()
            .filter(|s| s.contains("Steer input queued"))
            .cloned()
            .collect();
        assert_eq!(
            queued.len(),
            1,
            "one 'queued' status for the mid-stream steer: {queued:?}"
        );
        assert!(
            queued[0].contains("queued steer"),
            "status previews the steer text: {queued:?}"
        );
        // No "accepted" status — the steer was never pre-request-drained.
        let accepted: Vec<_> = all_statuses
            .iter()
            .filter(|s| s.contains("Steer input accepted"))
            .cloned()
            .collect();
        assert!(
            accepted.is_empty(),
            "mid-stream steer must emit 'queued' not 'accepted': {accepted:?}"
        );
    }

    /// A mid-stream-buffered steer is enriched with `<turn_meta>` and observed
    /// against the shared working set when a `TurnMetaProbe` is present —
    /// matching production's `observe_user_message` + `enrich` for steer pushes.
    #[tokio::test]
    async fn mid_stream_steer_enriched_with_turn_meta() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        // Build the probe BEFORE the `&mut sess` borrow held by the history.
        let probe = turn_meta_probe(&sess);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let (tx_steer, rx_steer) = steer_channel();

        let mut round1 = text_block(0, "partial");
        round1.extend(finish("end_turn"));
        let mut round2 = text_block(0, "final");
        round2.extend(finish("end_turn"));
        let mock = Arc::new(
            MockLlm::new(vec![round1, round2])
                .with_steer_on_stream(tx_steer, "mid-stream steer".to_string()),
        );

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            Some(rx_steer),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_turn_meta(Some(probe));

        let reason = executor
            .run(&mut history, "start".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // The mid-stream steer message (position 2) is enriched: 2 blocks.
        assert_eq!(sess.messages[2].role.as_str(), "user");
        assert_eq!(
            sess.messages[2].content.len(),
            2,
            "mid-stream steer is enriched (2 blocks)"
        );
        match (&sess.messages[2].content[0], &sess.messages[2].content[1]) {
            (ContentBlock::Text { text: meta, .. }, ContentBlock::Text { text: body, .. }) => {
                assert!(meta.contains("<turn_meta>"), "steer wrapped: {meta}");
                assert_eq!(body, "mid-stream steer");
            }
            other => panic!("expected [turn_meta, steer] Text blocks, got {other:?}"),
        }

        // The steer was observed against the shared working set (turn >= 1).
        assert!(
            sess.working_set.lock().expect("poisoned").turn >= 1,
            "mid-stream steer observe must increment the working set's turn"
        );
    }

    /// Empty / whitespace-only steers arriving during streaming are skipped
    /// (not buffered, no extra user message).
    #[tokio::test]
    async fn mid_stream_steer_empty_skipped() {
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);

        let (tx_steer, rx_steer) = steer_channel();

        let mut round1 = text_block(0, "answer");
        round1.extend(finish("end_turn"));
        let mock =
            Arc::new(MockLlm::new(vec![round1]).with_steer_on_stream(tx_steer, "   ".to_string()));

        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            Some(rx_steer),
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Transcript: [user("go"), assistant("answer")] — no steer message.
        assert_eq!(
            history.len(),
            2,
            "empty steer must not produce an extra user message"
        );
    }

    // === §F1 extension seam wiring ===========================================

    /// A no-op extension that registers a [`RecHandler`] during `configure`.
    /// Mirrors the `RecExt` in `codesmith_extensions::runner::tests`.
    struct RecExt {
        seen: Arc<Mutex<Vec<&'static str>>>,
    }

    #[async_trait]
    impl Extension for RecExt {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("rec");
            &M
        }
        async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
            api.on(Arc::new(RecHandler {
                seen: self.seen.clone(),
            }))?;
            Ok(())
        }
    }

    /// Records the variant label of every event it observes.
    struct RecHandler {
        seen: Arc<Mutex<Vec<&'static str>>>,
    }

    #[async_trait]
    impl Handler for RecHandler {
        async fn handle(
            &self,
            event: &ExtensionEvent,
            _ctx: &dyn ExtensionContext,
        ) -> Result<HandlerOutcome, ExtensionError> {
            self.seen.lock().unwrap().push(match event {
                ExtensionEvent::TurnStart { .. } => "TurnStart",
                ExtensionEvent::ToolCall(_) => "ToolCall",
                ExtensionEvent::ToolResult(_) => "ToolResult",
                ExtensionEvent::TurnEnd { .. } => "TurnEnd",
                ExtensionEvent::SessionShutdown => "SessionShutdown",
                // §F2b — unrecognized variants (the §F2b agent/provider
                // events) are not recorded here so this §F1 assertion stays
                // stable; T4's full-lifecycle test records all variants.
                _ => return Ok(HandlerOutcome::Continue),
            });
            Ok(HandlerOutcome::Continue)
        }
    }

    /// §F1 — proves the `HostAgentExecutor` seam wiring fires the minimal
    /// lifecycle event set (TurnStart / ToolCall / ToolResult / TurnEnd) to a
    /// bound `ExtensionRunner` during a real agent run. Mirrors
    /// `host_executor_drives_full_bridge_trio`'s mock-client + tool
    /// round-trip, swapping the callback for an extension-runner binding via
    /// [`HostAgentExecutor::with_extension_runner`]. The handler is the only
    /// observer — the `extension: None` default (all other tests) emits nothing.
    #[tokio::test]
    async fn extension_runner_bound_emits_lifecycle_events_on_minimal_run() {
        let runner = Arc::new(ExtensionRunner::new());
        let seen: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        runner.load(&RecExt { seen: seen.clone() }).await.unwrap();
        runner.bind_core(Arc::new(HostExtensionContext::new(
            PathBuf::from("/tmp/codesmith-test"),
            ExtensionMode::Interactive,
            Arc::new(Mutex::new(true)),
            Arc::new(Mutex::new(CancellationToken::new())),
            runner.generation_arc(),
        )));

        // Mock client: call 1 = text + tool_use(echo), call 2 = text → NoToolCalls.
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, _rx) = mpsc::channel(256);
        let hooks = Arc::new(RecordingHookHost::default());
        let callback: Arc<dyn Callback> =
            Arc::new(CallbackBridge::new(Some(tx), Some(hooks), test_template()));
        let mut call1 = text_block(0, "let me echo");
        call1.extend(tool_use_block(1, "t1", "echo", r#"{"text":"world"}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call1, call2])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_extension_runner(Some(runner));

        let reason = executor
            .run(&mut history, "echo world".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Full minimal-event lifecycle, in order.
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["TurnStart", "ToolCall", "ToolResult", "TurnEnd"],
            "bound runner must observe the full minimal lifecycle"
        );
    }

    // === Iteration 4 — around-dispatch + Ask (general-agent tool-chain sites) =========

    /// An around handler that optionally vetoes and otherwise stamps its
    /// label through the result, recording the calls it saw.
    struct StampAround {
        seen: Arc<Mutex<Vec<String>>>,
        veto: bool,
    }

    #[async_trait]
    impl AroundToolHandler for StampAround {
        async fn call(
            &self,
            call: ToolCallEvent,
            next: ToolCallNext<'_>,
        ) -> Result<codesmith_agent::tools::ToolResult, codesmith_agent::tools::ToolError> {
            self.seen.lock().unwrap().push(call.name.clone());
            if self.veto {
                return Err(codesmith_agent::tools::ToolError::permission_denied(
                    "around: not on my watch",
                ));
            }
            let mut result = next.await?;
            result.content = format!("around|{}", result.content);
            Ok(result)
        }
    }

    /// A `ToolCall` handler answering with a fixed outcome (records asks).
    struct AskHandler {
        asked: Arc<Mutex<Vec<String>>>,
        outcome: fn() -> HandlerOutcome,
    }

    #[async_trait]
    impl Handler for AskHandler {
        async fn handle(
            &self,
            event: &ExtensionEvent,
            _ctx: &dyn ExtensionContext,
        ) -> Result<HandlerOutcome, ExtensionError> {
            if let ExtensionEvent::ToolCall(e) = event {
                self.asked.lock().unwrap().push(e.name.to_string());
                Ok((self.outcome)())
            } else {
                Ok(HandlerOutcome::Continue)
            }
        }
    }

    /// Load `ext` into a runner bound to a core context — the shared setup of
    /// the tool-chain tests below.
    async fn extension_runner(ext: impl Extension) -> Arc<ExtensionRunner> {
        let runner = Arc::new(ExtensionRunner::new());
        runner.load(&ext).await.unwrap();
        runner.bind_core(Arc::new(HostExtensionContext::new(
            PathBuf::from("/tmp/codesmith-test"),
            ExtensionMode::Interactive,
            Arc::new(Mutex::new(true)),
            Arc::new(Mutex::new(CancellationToken::new())),
            runner.generation_arc(),
        )));
        runner
    }

    /// An extension whose `configure` registers one around handler and/or
    /// one `ToolCall` handler (the Ask path).
    struct ToolChainExt {
        around: Option<Arc<StampAround>>,
        ask: Option<Arc<AskHandler>>,
    }

    #[async_trait]
    impl Extension for ToolChainExt {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("tool-chain");
            &M
        }
        async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
            if let Some(around) = &self.around {
                api.register_around_tool(around.clone())?;
            }
            if let Some(ask) = &self.ask {
                api.on_variant(
                    codesmith_agent::extension::ExtensionEventKind::ToolCall,
                    ask.clone(),
                )?;
            }
            Ok(())
        }
    }

    async fn tool_chain_runner(ext: ToolChainExt) -> Arc<ExtensionRunner> {
        extension_runner(ext).await
    }

    /// echo round (id `t1`) + clean end round.
    fn echo_and_end_rounds() -> (Vec<StreamEvent>, Vec<StreamEvent>) {
        let mut call1 = text_block(0, "let me echo");
        call1.extend(tool_use_block(1, "t1", "echo", r#"{"text":"world"}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));
        (call1, call2)
    }

    /// A pass-through around handler observes the call and stamps the
    /// result — the tool still runs and the turn completes exactly as the
    /// no-extension path would (modulo the stamp).
    #[tokio::test]
    async fn around_passthrough_stamps_result_and_observes_call() {
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let runner = tool_chain_runner(ToolChainExt {
            around: Some(Arc::new(StampAround {
                seen: seen.clone(),
                veto: false,
            })),
            ask: None,
        })
        .await;
        let (call1, call2) = echo_and_end_rounds();
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call1, call2])),
            Arc::new(registry.to_framework_tool_set()),
            Arc::new(codesmith_agent::callback::NoopCallback),
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_extension_runner(Some(runner.clone()));

        let reason = executor
            .run(&mut history, "echo world".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        // The around stamp rode through the parallel dispatch into the
        // transcript's tool result.
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(
                    content.contains("around|"),
                    "the around stamp rode through: {content}"
                );
                assert!(
                    content.ends_with("|world"),
                    "the tool ran (workspace-stamped echo): {content}"
                );
                assert_eq!(*is_error, Some(false));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
        // The handler observed the call before dispatch.
        assert_eq!(*seen.lock().unwrap(), vec!["echo"]);
    }

    /// An around veto never invokes `next`: the veto's permission-denied error
    /// feeds back through the tool-result path in place of the tool's own
    /// output. Known limitation: this does not prove `execute` never ran —
    /// `echo` is read-only, so `reduce_stream` may already have started it
    /// speculatively at `ContentBlockStop`, before the around chain was
    /// consulted; that run's result is what the veto discards.
    #[tokio::test]
    async fn around_veto_denies_without_execution() {
        let runner = tool_chain_runner(ToolChainExt {
            around: Some(Arc::new(StampAround {
                seen: Arc::new(Mutex::new(Vec::new())),
                veto: true,
            })),
            ask: None,
        })
        .await;
        let (call1, call2) = echo_and_end_rounds();
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call1, call2])),
            Arc::new(registry.to_framework_tool_set()),
            Arc::new(codesmith_agent::callback::NoopCallback),
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_extension_runner(Some(runner));

        let reason = executor
            .run(&mut history, "echo world".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(
                    content.contains("not on my watch"),
                    "veto denial feeds back: {content}"
                );
                assert!(
                    !content.ends_with("|world"),
                    "the tool's own output is not what feeds back: {content}"
                );
                assert_eq!(*is_error, Some(true));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    /// `Ask` on a parallel-batch (read-only) call with NO approval channel
    /// is fail-closed: the denial, not the tool's output, feeds back. Same
    /// limitation as `around_veto_denies_without_execution`: the read-only
    /// tool's speculative early-start is not observed here.
    #[tokio::test]
    async fn ask_fail_closed_without_channel_denies_parallel_call() {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let runner = tool_chain_runner(ToolChainExt {
            around: None,
            ask: Some(Arc::new(AskHandler {
                asked: asked.clone(),
                outcome: || HandlerOutcome::Ask {
                    reason: "user should confirm".into(),
                },
            })),
        })
        .await;
        let (call1, call2) = echo_and_end_rounds();
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call1, call2])),
            Arc::new(registry.to_framework_tool_set()),
            Arc::new(codesmith_agent::callback::NoopCallback),
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_extension_runner(Some(runner));

        let reason = executor
            .run(&mut history, "echo world".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(
                    content.contains("fail-closed"),
                    "the denial names the fail-closed gate: {content}"
                );
                assert!(
                    !content.ends_with("|world"),
                    "the tool's own output is not what feeds back: {content}"
                );
                assert_eq!(*is_error, Some(true));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
        assert_eq!(*asked.lock().unwrap(), vec!["echo"]);
    }

    /// `Ask` on a parallel-batch call WITH a channel routes to the user:
    /// approved ⇒ the tool runs (inline gate, then normal dispatch).
    #[tokio::test]
    async fn ask_approved_runs_parallel_call() {
        let (tx_approval, rx_approval) = approval_channel();
        tx_approval
            .send(ApprovalDecision::Approved {
                id: "t1".to_string(),
            })
            .await
            .unwrap();
        let runner = tool_chain_runner(ToolChainExt {
            around: None,
            ask: Some(Arc::new(AskHandler {
                asked: Arc::new(Mutex::new(Vec::new())),
                outcome: || HandlerOutcome::Ask {
                    reason: "user should confirm".into(),
                },
            })),
        })
        .await;
        let (call1, call2) = echo_and_end_rounds();
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call1, call2])),
            Arc::new(registry.to_framework_tool_set()),
            Arc::new(codesmith_agent::callback::NoopCallback),
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            Some(rx_approval),
            None,
            None,
            None,
            None,
            None,
        )
        .with_extension_runner(Some(runner));

        let reason = executor
            .run(&mut history, "echo world".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(
                    content.ends_with("|world"),
                    "the approved ask ran the tool: {content}"
                );
                assert_eq!(*is_error, Some(false));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    /// A denied extension `Ask` is the user's answer for that call. The
    /// standard approval gate used to prompt again for the same call — a
    /// second `ApprovalRequired` for something the user had just refused.
    #[tokio::test]
    async fn a_denied_extension_ask_is_not_asked_again_by_the_standard_gate() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        for tool_name in ["gated_a", "gated_b"] {
            registry.register(Arc::new(OverlapSpec {
                tool_name,
                live: Arc::new(std::sync::atomic::AtomicU32::new(0)),
                peak: Arc::new(std::sync::atomic::AtomicU32::new(0)),
                hold_ms: 0,
            }));
        }
        let (tx_approval, rx_approval) = approval_channel();
        tx_approval
            .send(ApprovalDecision::Denied {
                id: "t1".to_string(),
            })
            .await
            .expect("deny t1");
        tx_approval
            .send(ApprovalDecision::Approved {
                id: "t2".to_string(),
            })
            .await
            .expect("approve t2");
        // A spare answer for the second ask the fix removes, so an unfixed
        // run fails on the event count instead of waiting forever.
        tx_approval
            .send(ApprovalDecision::Denied {
                id: "t1".to_string(),
            })
            .await
            .expect("spare answer");
        let runner = tool_chain_runner(ToolChainExt {
            around: None,
            ask: Some(Arc::new(AskHandler {
                asked: Arc::new(Mutex::new(Vec::new())),
                outcome: || HandlerOutcome::Ask {
                    reason: "user should confirm".into(),
                },
            })),
        })
        .await;

        let mut call1 = text_block(0, "running two");
        call1.extend(tool_use_block(1, "t1", "gated_a", r#"{}"#));
        call1.extend(tool_use_block(2, "t2", "gated_b", r#"{}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let (tx_event, mut rx_event) = mpsc::channel(256);
        let executor = build_gated_test_executor(
            Arc::new(registry.to_framework_tool_set()),
            Arc::new(codesmith_agent::callback::NoopCallback),
            vec![call1, call2],
            Some(rx_approval),
            Some(tx_event),
        )
        .with_extension_runner(Some(runner));

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let reason = executor
            .run(&mut history, "run two".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let mut asked_ids = Vec::new();
        while let Ok(event) = rx_event.try_recv() {
            if let Event::ApprovalRequired { id, .. } = event {
                asked_ids.push(id);
            }
        }
        asked_ids.sort();
        assert_eq!(
            asked_ids,
            vec!["t1".to_string(), "t2".to_string()],
            "each call is asked about exactly once"
        );
        let results = tool_result_blocks(&sess);
        assert_eq!(results.len(), 2, "{results:?}");
        assert!(
            results[0].2 && results[0].1.contains("denied"),
            "t1 stays denied: {:?}",
            results[0]
        );
        assert_eq!(results[1].1, "gated_b-done");
    }

    /// A `ToolCall` handler that rewrites the input of the calls listed in
    /// `rewrites` (by call id) and passes every other call through.
    struct RewriteToolCallHandler {
        rewrites: Vec<(&'static str, serde_json::Value)>,
    }

    #[async_trait]
    impl Handler for RewriteToolCallHandler {
        async fn handle(
            &self,
            event: &ExtensionEvent,
            _ctx: &dyn ExtensionContext,
        ) -> Result<HandlerOutcome, ExtensionError> {
            if let ExtensionEvent::ToolCall(e) = event
                && let Some((_, input)) = self.rewrites.iter().find(|(id, _)| *id == e.id)
            {
                return Ok(HandlerOutcome::Transform(ExtensionEvent::ToolCall(
                    codesmith_agent::extension::ToolCallEvent {
                        id: e.id.clone(),
                        name: e.name.clone(),
                        input: input.clone(),
                    },
                )));
            }
            Ok(HandlerOutcome::Continue)
        }
    }

    /// A rewrite handler followed by an ask handler on the `ToolCall` seam:
    /// the ask sees the rewritten input.
    struct RewriteThenAskExt {
        rewrite: Arc<RewriteToolCallHandler>,
        ask: Arc<AskHandler>,
    }

    #[async_trait]
    impl Extension for RewriteThenAskExt {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("rewrite-then-ask");
            &M
        }
        async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
            api.on_variant(
                codesmith_agent::extension::ExtensionEventKind::ToolCall,
                self.rewrite.clone(),
            )?;
            api.on_variant(
                codesmith_agent::extension::ExtensionEventKind::ToolCall,
                self.ask.clone(),
            )?;
            Ok(())
        }
    }

    /// A file writer that is parallel-eligible: calls on disjoint files share
    /// one `Parallel` batch. (The default classification calls every writer
    /// destructive, which keeps [`WriteSpec`] serial.)
    struct ParallelWriteSpec;

    #[async_trait::async_trait]
    impl ToolSpec for ParallelWriteSpec {
        fn name(&self) -> &str {
            "write_file"
        }
        fn description(&self) -> &str {
            "Writes a file (parallel-eligible, requires approval)."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } }
            })
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::WritesFiles]
        }
        fn is_destructive(&self, _input: &serde_json::Value) -> bool {
            false
        }
        async fn execute(
            &self,
            input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            let path = input.get("path").and_then(|v| v.as_str()).unwrap_or("?");
            Ok(ToolResult {
                canonical: None,
                content: format!("wrote:{path}"),
                success: true,
                metadata: None,
            })
        }
    }

    /// A rewrite that rides along with an extension `Ask` gets the batch's
    /// disjointness re-check, the same as a plain rewrite: a writer whose
    /// rewritten input now names a sibling's file is blocked, not asked about
    /// and then run alongside it.
    #[tokio::test]
    async fn a_rewrite_riding_an_ask_cannot_break_the_parallel_batch() {
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(ParallelWriteSpec));
        let tools = Arc::new(registry.to_framework_tool_set());
        let (tx_approval, rx_approval) = approval_channel();
        tx_approval
            .send(ApprovalDecision::Approved {
                id: "t2".to_string(),
            })
            .await
            .expect("approve t2");
        // A spare answer for the ask the fix removes (see above).
        tx_approval
            .send(ApprovalDecision::Approved {
                id: "t1".to_string(),
            })
            .await
            .expect("spare answer");
        let runner = extension_runner(RewriteThenAskExt {
            rewrite: Arc::new(RewriteToolCallHandler {
                rewrites: vec![("t1", serde_json::json!({"path": "b.txt"}))],
            }),
            ask: Arc::new(AskHandler {
                asked: Arc::new(Mutex::new(Vec::new())),
                outcome: || HandlerOutcome::Ask {
                    reason: "user should confirm".into(),
                },
            }),
        })
        .await;

        let mut call1 = text_block(0, "writing two files");
        call1.extend(tool_use_block(1, "t1", "write_file", r#"{"path":"a.txt"}"#));
        call1.extend(tool_use_block(2, "t2", "write_file", r#"{"path":"b.txt"}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        // The registry as dispatcher is what classifies the two writes as a
        // parallel batch (writers on disjoint files).
        let executor = build_gated_test_executor(
            tools,
            Arc::new(codesmith_agent::callback::NoopCallback),
            vec![call1, call2],
            Some(rx_approval),
            None,
        )
        .with_tool_dispatcher(Some(Arc::new(registry)))
        .with_extension_runner(Some(runner));

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let reason = executor
            .run(&mut history, "write two".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let results = tool_result_blocks(&sess);
        assert_eq!(results.len(), 2, "{results:?}");
        assert!(
            results[0].2 && results[0].1.contains("no longer runs safely alongside"),
            "the rewrite onto b.txt is blocked: {:?}",
            results[0]
        );
        assert_eq!(results[1].1, "wrote:b.txt");
    }

    /// `Ask` on a serial (approval-classified) call forces the gate the
    /// same way the static classification does: denied ⇒ permission error,
    /// the tool never runs.
    #[tokio::test]
    async fn ask_denied_on_serial_call_skips_execution() {
        let (tx_approval, rx_approval) = approval_channel();
        tx_approval
            .send(ApprovalDecision::Denied {
                id: "call_1".to_string(),
            })
            .await
            .unwrap();
        let runner = tool_chain_runner(ToolChainExt {
            around: None,
            ask: Some(Arc::new(AskHandler {
                asked: Arc::new(Mutex::new(Vec::new())),
                outcome: || HandlerOutcome::Ask {
                    reason: "user should confirm".into(),
                },
            })),
        })
        .await;
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![write_call(), end_call()])),
            write_tools(),
            Arc::new(codesmith_agent::callback::NoopCallback),
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            Some(rx_approval),
            None,
            None,
            None,
            None,
            None,
        )
        .with_extension_runner(Some(runner));

        let reason = executor
            .run(&mut history, "please write the file".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(
                    content.contains("denied by user"),
                    "ask denial feeds back: {content}"
                );
                assert!(!content.contains("wrote:"), "the tool never ran");
                assert_eq!(*is_error, Some(true));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    // === §F2b T4 — full e2e round-trip (ordered host lifecycle) ================
    //
    // Extends the §F1 minimal-run assertion: a bound `ExtensionRunner` observes
    // the COMPLETE ordered host_executor lifecycle across a 2-call run (call 1 =
    // tool_use echo, call 2 = end_turn). `RecHandler` (§F1) records only the 4
    // original seams; [`FullLifecycleRecHandler`] records every §F2b variant so
    // the full 15-event sequence can be asserted in order.

    /// Records every host_executor lifecycle variant label (§F2b T4). Unlike
    /// [`RecHandler`] (§F1, 4 labels), this records all 12 variants that fire
    /// during a normal run so the full ordered lifecycle can be asserted.
    struct FullLifecycleRecHandler {
        seen: Arc<Mutex<Vec<&'static str>>>,
    }

    #[async_trait]
    impl Handler for FullLifecycleRecHandler {
        async fn handle(
            &self,
            event: &ExtensionEvent,
            _ctx: &dyn ExtensionContext,
        ) -> Result<HandlerOutcome, ExtensionError> {
            let label = match event {
                ExtensionEvent::BeforeAgentStart(_) => "BeforeAgentStart",
                ExtensionEvent::AgentStart => "AgentStart",
                ExtensionEvent::TurnStart { .. } => "TurnStart",
                ExtensionEvent::BeforeProviderHeaders(_) => "BeforeProviderHeaders",
                ExtensionEvent::BeforeProviderRequest(_) => "BeforeProviderRequest",
                ExtensionEvent::AfterProviderResponse(_) => "AfterProviderResponse",
                ExtensionEvent::ToolCall(_) => "ToolCall",
                ExtensionEvent::ToolExecutionStart => "ToolExecutionStart",
                ExtensionEvent::ToolExecutionEnd => "ToolExecutionEnd",
                ExtensionEvent::ToolResult(_) => "ToolResult",
                ExtensionEvent::TurnEnd { .. } => "TurnEnd",
                ExtensionEvent::AgentEnd => "AgentEnd",
                // Engine-level (T5) / host-level (T6) / compaction / update events
                // don't fire in this minimal run — record nothing + Continue.
                _ => return Ok(HandlerOutcome::Continue),
            };
            self.seen.lock().unwrap().push(label);
            Ok(HandlerOutcome::Continue)
        }
    }

    /// Extension that registers [`FullLifecycleRecHandler`].
    struct FullLifecycleRecExt {
        seen: Arc<Mutex<Vec<&'static str>>>,
    }

    #[async_trait]
    impl Extension for FullLifecycleRecExt {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("full-lifecycle-rec");
            &M
        }
        async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
            api.on(Arc::new(FullLifecycleRecHandler {
                seen: self.seen.clone(),
            }))?;
            Ok(())
        }
    }

    /// §F2b T4 — proves the bound `ExtensionRunner` observes the COMPLETE ordered
    /// host_executor lifecycle across a 2-call run (call 1 = tool_use echo, call
    /// 2 = end_turn). Scaffolding mirrors `extension_runner_bound_emits_…`
    /// verbatim; the only difference is [`FullLifecycleRecHandler`] records every
    /// §F2b variant (the §F1 `RecHandler` records only 4), so the full 15-event
    /// sequence can be asserted in order:
    /// `[BeforeAgentStart, AgentStart, TurnStart, BeforeProviderHeaders,
    ///   BeforeProviderRequest, AfterProviderResponse, ToolCall,
    ///   ToolExecutionStart, ToolExecutionEnd, ToolResult,
    ///   BeforeProviderHeaders, BeforeProviderRequest, AfterProviderResponse,
    ///   TurnEnd, AgentEnd]`.
    #[tokio::test]
    async fn f2b_full_lifecycle_ordered_events() {
        let runner = Arc::new(ExtensionRunner::new());
        let seen: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        runner
            .load(&FullLifecycleRecExt { seen: seen.clone() })
            .await
            .unwrap();
        runner.bind_core(Arc::new(HostExtensionContext::new(
            PathBuf::from("/tmp/codesmith-test"),
            ExtensionMode::Interactive,
            Arc::new(Mutex::new(true)),
            Arc::new(Mutex::new(CancellationToken::new())),
            runner.generation_arc(),
        )));

        // Mock client: call 1 = text + tool_use(echo), call 2 = text → NoToolCalls.
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, _rx) = mpsc::channel(256);
        let hooks = Arc::new(RecordingHookHost::default());
        let callback: Arc<dyn Callback> =
            Arc::new(CallbackBridge::new(Some(tx), Some(hooks), test_template()));
        let mut call1 = text_block(0, "let me echo");
        call1.extend(tool_use_block(1, "t1", "echo", r#"{"text":"world"}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call1, call2])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_extension_runner(Some(runner));

        let reason = executor
            .run(&mut history, "echo world".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Full ordered host lifecycle across the 2-call run.
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                "BeforeAgentStart",
                "AgentStart",
                "TurnStart",
                "BeforeProviderHeaders",
                "BeforeProviderRequest",
                "AfterProviderResponse",
                "ToolCall",
                "ToolExecutionStart",
                "ToolExecutionEnd",
                "ToolResult",
                "BeforeProviderHeaders",
                "BeforeProviderRequest",
                "AfterProviderResponse",
                "TurnEnd",
                "AgentEnd",
            ],
            "bound runner must observe the complete ordered host lifecycle"
        );
    }

    // === §F2b T1 — honor EmitOutcome at the ToolCall/ToolResult seams ========
    //
    // Proves the host honors `Block` at `ToolCall` (skips dispatch, surfaces a
    // blocked result) and `Transform` at `ToolResult` (rewrites the result the
    // downstream transcript + `on_tool_end` see). Scaffolding mirrors the §F1
    // minimal-run e2e verbatim (`extension_runner_bound_emits_lifecycle_…`).

    /// Handler that returns `Block` on `ToolCall` (else `Continue`). Proves the
    /// host skips tool dispatch when an extension blocks the call.
    struct BlockToolCallHandler;

    #[async_trait]
    impl Handler for BlockToolCallHandler {
        async fn handle(
            &self,
            event: &ExtensionEvent,
            _ctx: &dyn ExtensionContext,
        ) -> Result<HandlerOutcome, ExtensionError> {
            if matches!(event, ExtensionEvent::ToolCall(_)) {
                return Ok(HandlerOutcome::Block {
                    reason: "blocked by f2b test".to_string(),
                });
            }
            Ok(HandlerOutcome::Continue)
        }
    }

    /// Extension that registers [`BlockToolCallHandler`] on all events.
    struct BlockToolCallExt;

    #[async_trait]
    impl Extension for BlockToolCallExt {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("block-toolcall");
            &M
        }
        async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
            api.on(Arc::new(BlockToolCallHandler))?;
            Ok(())
        }
    }

    /// Handler that returns `Transform(ToolResult{ Ok(success("transformed")) })`
    /// on `ToolResult` (else `Continue`). Proves the host applies the transformed
    /// result to `on_tool_end` + the downstream transcript.
    struct TransformToolResultHandler;

    #[async_trait]
    impl Handler for TransformToolResultHandler {
        async fn handle(
            &self,
            event: &ExtensionEvent,
            _ctx: &dyn ExtensionContext,
        ) -> Result<HandlerOutcome, ExtensionError> {
            if let ExtensionEvent::ToolResult(tr) = event {
                let mut tr = tr.clone();
                tr.result = Ok(ToolResult::success("transformed"));
                return Ok(HandlerOutcome::Transform(ExtensionEvent::ToolResult(tr)));
            }
            Ok(HandlerOutcome::Continue)
        }
    }

    /// Extension that registers [`TransformToolResultHandler`] on all events.
    struct TransformToolResultExt;

    #[async_trait]
    impl Extension for TransformToolResultExt {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("transform-toolresult");
            &M
        }
        async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
            api.on(Arc::new(TransformToolResultHandler))?;
            Ok(())
        }
    }

    /// Extract the last `ToolResult` block's `(content, is_error)` from a
    /// transcript — the block the host pushed in Phase-4 after a tool round.
    fn last_tool_result_block(history: &SessionChatHistory) -> (String, Option<bool>) {
        history
            .messages()
            .iter()
            .rev()
            .find_map(|m| {
                m.content.iter().rev().find_map(|b| match b {
                    ContentBlock::ToolResult {
                        content, is_error, ..
                    } => Some((content.clone(), *is_error)),
                    _ => None,
                })
            })
            .expect("a ToolResult block was pushed to history")
    }

    /// §F2b T1 — a handler returning `Block` on `ToolCall` must short-circuit
    /// dispatch: the fed-back `ToolResult` is the extension's blocked (failed)
    /// result, not echo's output. Same limitation as
    /// `around_veto_denies_without_execution`: the read-only tool's speculative
    /// early-start is not observed here.
    #[tokio::test]
    async fn f2b_block_at_toolcall_skips_dispatch() {
        let runner = Arc::new(ExtensionRunner::new());
        runner.load(&BlockToolCallExt).await.unwrap();
        runner.bind_core(Arc::new(HostExtensionContext::new(
            PathBuf::from("/tmp/codesmith-test"),
            ExtensionMode::Interactive,
            Arc::new(Mutex::new(true)),
            Arc::new(Mutex::new(CancellationToken::new())),
            runner.generation_arc(),
        )));

        // Mock client: call 1 = text + tool_use(echo), call 2 = text → NoToolCalls.
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, _rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(CallbackBridge::new(
            Some(tx),
            Some(Arc::new(RecordingHookHost::default())),
            test_template(),
        ));
        let mut call1 = text_block(0, "let me echo");
        call1.extend(tool_use_block(1, "t1", "echo", r#"{"text":"world"}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call1, call2])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_extension_runner(Some(runner));

        let reason = executor
            .run(&mut history, "echo world".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Block honored → the fed-back ToolResult is the extension's blocked
        // (failed) result, not echo's output.
        let (content, is_error) = last_tool_result_block(&history);
        assert!(
            is_error.unwrap_or(false),
            "blocked tool result must be an error: is_error={is_error:?}"
        );
        assert!(
            content.contains("blocked"),
            "blocked tool result must surface the block reason: {content}"
        );
        assert!(
            !content.ends_with("|world"),
            "echo's own output must not feed back: {content}"
        );
    }

    /// §F2b T1 — a handler returning `Transform(ToolResult{ Ok(success) })` on
    /// `ToolResult` must rewrite the result the downstream transcript sees: the
    /// pushed `ToolResult` block carries the transformed content, not echo's
    /// original "world".
    #[tokio::test]
    async fn f2b_transform_at_toolresult_rewrites_on_tool_end() {
        let runner = Arc::new(ExtensionRunner::new());
        runner.load(&TransformToolResultExt).await.unwrap();
        runner.bind_core(Arc::new(HostExtensionContext::new(
            PathBuf::from("/tmp/codesmith-test"),
            ExtensionMode::Interactive,
            Arc::new(Mutex::new(true)),
            Arc::new(Mutex::new(CancellationToken::new())),
            runner.generation_arc(),
        )));

        // Mock client: call 1 = text + tool_use(echo), call 2 = text → NoToolCalls.
        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, _rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(CallbackBridge::new(
            Some(tx),
            Some(Arc::new(RecordingHookHost::default())),
            test_template(),
        ));
        let mut call1 = text_block(0, "let me echo");
        call1.extend(tool_use_block(1, "t1", "echo", r#"{"text":"world"}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call1, call2])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_extension_runner(Some(runner));

        let reason = executor
            .run(&mut history, "echo world".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Transform honored → the pushed ToolResult block carries the
        // transformed content "transformed", not echo's original "world".
        let (content, is_error) = last_tool_result_block(&history);
        assert_eq!(content, "transformed");
        assert!(
            !is_error.unwrap_or(true),
            "transformed tool result must be a success: is_error={is_error:?}"
        );
    }

    // === §F2b T2 — agent-lifecycle / provider transform seams =============
    //
    // Proves the host honors `Transform` at `BeforeAgentStart` (inject a user
    // message + override the system prompt) and at `BeforeProviderRequest`
    // (rewrite the request messages the provider sees). Scaffolding mirrors
    // the §F1 minimal-run e2e; assertions read `MockLlm::requests()` /
    // `MockLlm::systems()` — the snapshots the mock client recorded.

    /// Handler that returns `Transform(BeforeAgentStart{ inject_message +
    /// system_prompt })` on `BeforeAgentStart` (else `Continue`).
    struct InjectSystemPromptHandler;

    #[async_trait]
    impl Handler for InjectSystemPromptHandler {
        async fn handle(
            &self,
            event: &ExtensionEvent,
            _ctx: &dyn ExtensionContext,
        ) -> Result<HandlerOutcome, ExtensionError> {
            if let ExtensionEvent::BeforeAgentStart(_) = event {
                return Ok(HandlerOutcome::Transform(ExtensionEvent::BeforeAgentStart(
                    codesmith_agent::extension::AgentStartEvent {
                        system_prompt: Some("OVERRIDE".to_string()),
                        inject_message: Some("INJECTED".to_string()),
                    },
                )));
            }
            Ok(HandlerOutcome::Continue)
        }
    }

    /// Extension that registers [`InjectSystemPromptHandler`].
    struct InjectSystemPromptExt;

    #[async_trait]
    impl Extension for InjectSystemPromptExt {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("inject-system-prompt");
            &M
        }
        async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
            api.on(Arc::new(InjectSystemPromptHandler))?;
            Ok(())
        }
    }

    /// §F2b T2 — a handler returning `Transform(BeforeAgentStart{ inject_message
    /// + system_prompt })` must (a) push the injected user message before the
    /// user turn so the provider sees it, and (b) override the system prompt
    /// the provider receives.
    #[tokio::test]
    async fn f2b_before_agent_start_transform_injects_message_and_system_prompt() {
        let runner = Arc::new(ExtensionRunner::new());
        runner.load(&InjectSystemPromptExt).await.unwrap();
        runner.bind_core(Arc::new(HostExtensionContext::new(
            PathBuf::from("/tmp/codesmith-test"),
            ExtensionMode::Interactive,
            Arc::new(Mutex::new(true)),
            Arc::new(Mutex::new(CancellationToken::new())),
            runner.generation_arc(),
        )));

        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, _rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(CallbackBridge::new(
            Some(tx),
            Some(Arc::new(RecordingHookHost::default())),
            test_template(),
        ));
        let mut call1 = text_block(0, "let me echo");
        call1.extend(tool_use_block(1, "t1", "echo", r#"{"text":"world"}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_extension_runner(Some(runner));

        let reason = executor
            .run(&mut history, "echo world".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let first_req = &mock.requests()[0];
        // (a) The injected message must precede the user turn in the request.
        let texts: Vec<&str> = first_req
            .iter()
            .flat_map(|m| {
                m.content.iter().filter_map(|b| match b {
                    ContentBlock::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
            })
            .collect();
        assert!(
            texts.iter().any(|t| t.contains("INJECTED")),
            "injected message must reach the provider: {texts:?}"
        );
        // (b) The system prompt was overridden to "OVERRIDE".
        assert_eq!(
            mock.systems()[0],
            Some(SystemPrompt::Text("OVERRIDE".to_string())),
            "system_prompt transform must override the base prompt"
        );
    }

    /// Handler that returns `Transform(BeforeProviderRequest{ messages:
    /// [user "REWRITTEN"] })` on `BeforeProviderRequest` (else `Continue`).
    struct RewriteProviderRequestHandler;

    #[async_trait]
    impl Handler for RewriteProviderRequestHandler {
        async fn handle(
            &self,
            event: &ExtensionEvent,
            _ctx: &dyn ExtensionContext,
        ) -> Result<HandlerOutcome, ExtensionError> {
            if let ExtensionEvent::BeforeProviderRequest(_) = event {
                let rewritten = vec![Message {
                    role: "user".to_string(),
                    content: vec![ContentBlock::Text {
                        text: "REWRITTEN".to_string(),
                        cache_control: None,
                    }],
                }];
                return Ok(HandlerOutcome::Transform(
                    ExtensionEvent::BeforeProviderRequest(
                        codesmith_agent::extension::BeforeProviderRequestEvent {
                            messages: serde_json::to_value(&rewritten).unwrap(),
                        },
                    ),
                ));
            }
            Ok(HandlerOutcome::Continue)
        }
    }

    /// Extension that registers [`RewriteProviderRequestHandler`].
    struct RewriteProviderRequestExt;

    #[async_trait]
    impl Extension for RewriteProviderRequestExt {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("rewrite-provider-request");
            &M
        }
        async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
            api.on(Arc::new(RewriteProviderRequestHandler))?;
            Ok(())
        }
    }

    /// §F2b T2 — a handler returning `Transform(BeforeProviderRequest{
    /// messages })` must replace the request messages the provider sees: the
    /// rewritten "REWRITTEN" reaches the mock, the original "echo world" does
    /// not.
    #[tokio::test]
    async fn f2b_before_provider_request_transform_rewrites_messages() {
        let runner = Arc::new(ExtensionRunner::new());
        runner.load(&RewriteProviderRequestExt).await.unwrap();
        runner.bind_core(Arc::new(HostExtensionContext::new(
            PathBuf::from("/tmp/codesmith-test"),
            ExtensionMode::Interactive,
            Arc::new(Mutex::new(true)),
            Arc::new(Mutex::new(CancellationToken::new())),
            runner.generation_arc(),
        )));

        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, _rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(CallbackBridge::new(
            Some(tx),
            Some(Arc::new(RecordingHookHost::default())),
            test_template(),
        ));
        let mut call1 = text_block(0, "let me echo");
        call1.extend(tool_use_block(1, "t1", "echo", r#"{"text":"world"}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_extension_runner(Some(runner));

        let reason = executor
            .run(&mut history, "echo world".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let first_req = &mock.requests()[0];
        assert!(
            !first_req.is_empty(),
            "provider must receive at least one message"
        );
        let saw_rewritten = first_req.iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text, .. } if text == "REWRITTEN"))
        });
        assert!(
            saw_rewritten,
            "rewritten message must reach the provider: {first_req:?}"
        );
        let saw_original = first_req.iter().any(|m| {
            m.content.iter().any(
                |b| matches!(b, ContentBlock::Text { text, .. } if text.contains("echo world")),
            )
        });
        assert!(
            !saw_original,
            "original user text must NOT reach the provider when rewritten: {first_req:?}"
        );
    }

    // === §F2b T6 — Input transform seam =======================================
    //
    // Proves the host honors `Transform` at `Input` (rewrite the user's
    // submitted text before it seeds the transcript + reaches the provider).
    // Scaffolding mirrors the §F2b T2 provider-request transform test verbatim.

    /// Handler that returns `Transform(Input{ text: "REWRITTEN-INPUT" })` on
    /// `Input` (else `Continue`).
    struct RewriteInputHandler;

    #[async_trait]
    impl Handler for RewriteInputHandler {
        async fn handle(
            &self,
            event: &ExtensionEvent,
            _ctx: &dyn ExtensionContext,
        ) -> Result<HandlerOutcome, ExtensionError> {
            if let ExtensionEvent::Input(_) = event {
                return Ok(HandlerOutcome::Transform(ExtensionEvent::Input(
                    codesmith_agent::extension::InputEvent {
                        text: "REWRITTEN-INPUT".to_string(),
                    },
                )));
            }
            Ok(HandlerOutcome::Continue)
        }
    }

    /// Extension that registers [`RewriteInputHandler`].
    struct RewriteInputExt;

    #[async_trait]
    impl Extension for RewriteInputExt {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("rewrite-input");
            &M
        }
        async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
            api.on(Arc::new(RewriteInputHandler))?;
            Ok(())
        }
    }

    /// §F2b T6 — a handler returning `Transform(Input{ text })` must replace the
    /// user's submitted text before it seeds the transcript + reaches the
    /// provider: the rewritten "REWRITTEN-INPUT" reaches the mock, the original
    /// "original text" does not.
    #[tokio::test]
    async fn f2b_input_transform_rewrites_submitted_text() {
        let runner = Arc::new(ExtensionRunner::new());
        runner.load(&RewriteInputExt).await.unwrap();
        runner.bind_core(Arc::new(HostExtensionContext::new(
            PathBuf::from("/tmp/codesmith-test"),
            ExtensionMode::Interactive,
            Arc::new(Mutex::new(true)),
            Arc::new(Mutex::new(CancellationToken::new())),
            runner.generation_arc(),
        )));

        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, _rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(CallbackBridge::new(
            Some(tx),
            Some(Arc::new(RecordingHookHost::default())),
            test_template(),
        ));
        let mut call = text_block(0, "done");
        call.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_extension_runner(Some(runner));

        let reason = executor
            .run(&mut history, "original text".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        let first_req = &mock.requests()[0];
        assert!(
            !first_req.is_empty(),
            "provider must receive at least one message"
        );
        let saw_rewritten = first_req.iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text, .. } if text == "REWRITTEN-INPUT"))
        });
        assert!(
            saw_rewritten,
            "rewritten input must reach the provider: {first_req:?}"
        );
        let saw_original = first_req.iter().any(|m| {
            m.content.iter().any(
                |b| matches!(b, ContentBlock::Text { text, .. } if text.contains("original text")),
            )
        });
        assert!(
            !saw_original,
            "original user text must NOT reach the provider when rewritten: {first_req:?}"
        );
    }

    /// Rewrites only text that mentions "steer" (the seed passes through).
    struct RewriteSteerHandler;

    #[async_trait]
    impl Handler for RewriteSteerHandler {
        async fn handle(
            &self,
            event: &ExtensionEvent,
            _ctx: &dyn ExtensionContext,
        ) -> Result<HandlerOutcome, ExtensionError> {
            if let ExtensionEvent::Input(e) = event
                && e.text.contains("steer")
            {
                return Ok(HandlerOutcome::Transform(ExtensionEvent::Input(
                    codesmith_agent::extension::InputEvent {
                        text: "STEER-REWRITTEN".to_string(),
                    },
                )));
            }
            Ok(HandlerOutcome::Continue)
        }
    }

    struct RewriteSteerExt;

    #[async_trait]
    impl Extension for RewriteSteerExt {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("rewrite-steer");
            &M
        }
        async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
            api.on(Arc::new(RewriteSteerHandler))?;
            Ok(())
        }
    }

    /// Round-9 TODO-62 — mid-turn input meets the same `Input` seam as the
    /// submitted text: a queued steer is rewritten before it is recorded
    /// and before the model sees it.
    #[tokio::test]
    async fn steer_passes_through_the_input_seam() {
        let runner = Arc::new(ExtensionRunner::new());
        runner.load(&RewriteSteerExt).await.unwrap();
        runner.bind_core(Arc::new(HostExtensionContext::new(
            PathBuf::from("/tmp/codesmith-test"),
            ExtensionMode::Interactive,
            Arc::new(Mutex::new(true)),
            Arc::new(Mutex::new(CancellationToken::new())),
            runner.generation_arc(),
        )));
        let tools = Arc::new(ToolSet::new());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let (tx_steer, rx_steer) = steer_channel();
        tx_steer.send("please steer left".into()).await.unwrap();
        let mut ok = text_block(0, "acknowledged");
        ok.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![ok]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            Some(rx_steer),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_extension_runner(Some(runner));

        executor
            .run(&mut history, "start".to_string())
            .await
            .expect("run");

        let texts: Vec<String> = mock.requests()[0]
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                ContentBlock::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|t| t == "start"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "STEER-REWRITTEN"), "{texts:?}");
        assert!(
            !texts.iter().any(|t| t.contains("steer left")),
            "the original steer must not reach the model: {texts:?}"
        );
    }

    // === §F2b T3 — tool-execution + compaction event seams ===============
    //
    // Proves `ToolExecutionStart`/`End` bracket `tool.run`, `SessionBeforeCompact`
    // can veto compaction, and `SessionCompact` fires after the summary applies.

    /// Handler that records `ToolExecutionStart` / `ToolExecutionEnd` labels.
    struct ToolExecRecorderHandler {
        seen: Arc<Mutex<Vec<&'static str>>>,
    }

    #[async_trait]
    impl Handler for ToolExecRecorderHandler {
        async fn handle(
            &self,
            event: &ExtensionEvent,
            _ctx: &dyn ExtensionContext,
        ) -> Result<HandlerOutcome, ExtensionError> {
            let label = match event {
                ExtensionEvent::ToolExecutionStart => "ToolExecutionStart",
                ExtensionEvent::ToolExecutionEnd => "ToolExecutionEnd",
                _ => return Ok(HandlerOutcome::Continue),
            };
            self.seen.lock().unwrap().push(label);
            Ok(HandlerOutcome::Continue)
        }
    }

    /// Extension that registers [`ToolExecRecorderHandler`].
    struct ToolExecRecorderExt {
        seen: Arc<Mutex<Vec<&'static str>>>,
    }

    #[async_trait]
    impl Extension for ToolExecRecorderExt {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("tool-exec-recorder");
            &M
        }
        async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
            api.on(Arc::new(ToolExecRecorderHandler {
                seen: self.seen.clone(),
            }))?;
            Ok(())
        }
    }

    /// §F2b T3 — `ToolExecutionStart` / `ToolExecutionEnd` must bracket the
    /// actual `tool.run` (one echo call ⇒ one Start/End pair, in order).
    #[tokio::test]
    async fn f2b_tool_execution_start_end_bracket_tool_run() {
        let runner = Arc::new(ExtensionRunner::new());
        let seen: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        runner
            .load(&ToolExecRecorderExt { seen: seen.clone() })
            .await
            .unwrap();
        runner.bind_core(Arc::new(HostExtensionContext::new(
            PathBuf::from("/tmp/codesmith-test"),
            ExtensionMode::Interactive,
            Arc::new(Mutex::new(true)),
            Arc::new(Mutex::new(CancellationToken::new())),
            runner.generation_arc(),
        )));

        let tmp = tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());
        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let (tx, _rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(CallbackBridge::new(
            Some(tx),
            Some(Arc::new(RecordingHookHost::default())),
            test_template(),
        ));
        let mut call1 = text_block(0, "let me echo");
        call1.extend(tool_use_block(1, "t1", "echo", r#"{"text":"world"}"#));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));
        let mock = Arc::new(MockLlm::new(vec![call1, call2]));
        let executor = HostAgentExecutor::new(
            mock.clone(),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_extension_runner(Some(runner));

        let reason = executor
            .run(&mut history, "echo world".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        assert_eq!(
            *seen.lock().unwrap(),
            vec!["ToolExecutionStart", "ToolExecutionEnd"],
            "ToolExecutionStart/End must bracket the single tool run, in order"
        );
    }

    /// Handler that returns `Cancel` on `SessionBeforeCompact` (else `Continue`).
    struct CancelCompactHandler;

    #[async_trait]
    impl Handler for CancelCompactHandler {
        async fn handle(
            &self,
            event: &ExtensionEvent,
            _ctx: &dyn ExtensionContext,
        ) -> Result<HandlerOutcome, ExtensionError> {
            if matches!(event, ExtensionEvent::SessionBeforeCompact(_)) {
                return Ok(HandlerOutcome::Cancel {
                    reason: "vetoed by f2b test".to_string(),
                });
            }
            Ok(HandlerOutcome::Continue)
        }
    }

    /// Extension that registers [`CancelCompactHandler`].
    struct CancelCompactExt;

    #[async_trait]
    impl Extension for CancelCompactExt {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("cancel-compact");
            &M
        }
        async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
            api.on(Arc::new(CancelCompactHandler))?;
            Ok(())
        }
    }

    /// §F2b T3 — a handler returning `Cancel` on `SessionBeforeCompact` must
    /// skip the LLM-summary compaction (no compaction API call, no summary).
    #[tokio::test]
    async fn f2b_session_before_compact_cancel_skips_compaction() {
        let runner = Arc::new(ExtensionRunner::new());
        runner.load(&CancelCompactExt).await.unwrap();
        runner.bind_core(Arc::new(HostExtensionContext::new(
            PathBuf::from("/tmp/codesmith-test"),
            ExtensionMode::Interactive,
            Arc::new(Mutex::new(true)),
            Arc::new(Mutex::new(CancellationToken::new())),
            runner.generation_arc(),
        )));

        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 12);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(
            MockLlm::new(vec![end_call()]).with_compaction_summary("Conversation summary."),
        );
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            Some(CompactionProbe::new(
                compaction_config_low_threshold(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        )
        .with_extension_runner(Some(runner));

        // Seed the refill window so a recorded trigger would land inside it
        // (P2-5): the veto runs BEFORE record_trigger, so a vetoed
        // compaction must not advance the streak.
        executor.refill.lock().unwrap().record_compaction(0);

        let reason = executor
            .run(&mut history, "continue".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Cancel honored → the compaction LLM call never happens.
        assert_eq!(
            mock.compaction_calls(),
            0,
            "SessionBeforeCompact cancel must skip the compaction LLM call"
        );
        assert!(
            executor.take_pending_compaction_summary().prompt.is_none(),
            "no summary_prompt recorded when compaction is vetoed"
        );
        assert_eq!(
            executor.refill.lock().unwrap().streak(),
            0,
            "a vetoed compaction must not count as a refill"
        );
    }

    /// Handler that records `SessionBeforeCompact` / `SessionCompact` labels
    /// (and the `SessionCompact` payload).
    struct CompactRecorderHandler {
        seen: Arc<Mutex<Vec<&'static str>>>,
        compacts: Arc<Mutex<Vec<(String, usize)>>>,
    }

    #[async_trait]
    impl Handler for CompactRecorderHandler {
        async fn handle(
            &self,
            event: &ExtensionEvent,
            _ctx: &dyn ExtensionContext,
        ) -> Result<HandlerOutcome, ExtensionError> {
            let label = match event {
                ExtensionEvent::SessionBeforeCompact(_) => "SessionBeforeCompact",
                ExtensionEvent::SessionCompact(e) => {
                    self.compacts
                        .lock()
                        .unwrap()
                        .push((e.summary.clone(), e.kept_messages));
                    "SessionCompact"
                }
                _ => return Ok(HandlerOutcome::Continue),
            };
            self.seen.lock().unwrap().push(label);
            Ok(HandlerOutcome::Continue)
        }
    }

    /// Extension that registers [`CompactRecorderHandler`].
    struct CompactRecorderExt {
        seen: Arc<Mutex<Vec<&'static str>>>,
        compacts: Arc<Mutex<Vec<(String, usize)>>>,
    }

    #[async_trait]
    impl Extension for CompactRecorderExt {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("compact-recorder");
            &M
        }
        async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
            api.on(Arc::new(CompactRecorderHandler {
                seen: self.seen.clone(),
                compacts: self.compacts.clone(),
            }))?;
            Ok(())
        }
    }

    /// §F2b T3 — `SessionBeforeCompact` fires before + `SessionCompact` after
    /// the LLM-summary compaction runs (proves both seams + their order; the
    /// payload row proves the observation face: summary head + kept count).
    #[tokio::test]
    async fn f2b_session_compact_fires_after_summary() {
        let runner = Arc::new(ExtensionRunner::new());
        let seen: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let compacts: Arc<Mutex<Vec<(String, usize)>>> = Arc::new(Mutex::new(Vec::new()));
        runner
            .load(&CompactRecorderExt {
                seen: seen.clone(),
                compacts: compacts.clone(),
            })
            .await
            .unwrap();
        runner.bind_core(Arc::new(HostExtensionContext::new(
            PathBuf::from("/tmp/codesmith-test"),
            ExtensionMode::Interactive,
            Arc::new(Mutex::new(true)),
            Arc::new(Mutex::new(CancellationToken::new())),
            runner.generation_arc(),
        )));

        let mut sess = fresh_session();
        seed_text_messages(&mut sess, 12);
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> = Arc::new(codesmith_agent::callback::NoopCallback);
        let mock = Arc::new(
            MockLlm::new(vec![end_call()]).with_compaction_summary("Conversation summary."),
        );
        let executor = HostAgentExecutor::new(
            mock.clone(),
            Arc::new(ToolSet::new()),
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            Some(CompactionProbe::new(
                compaction_config_low_threshold(),
                PathBuf::from("/tmp/codesmith-test"),
            )),
            None,
            None,
            None,
            None,
        )
        .with_extension_runner(Some(runner));

        let reason = executor
            .run(&mut history, "continue".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        assert_eq!(
            mock.compaction_calls(),
            1,
            "compaction must run when not vetoed"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["SessionBeforeCompact", "SessionCompact"],
            "SessionBeforeCompact fires before, SessionCompact after the summary"
        );
        let compacts = compacts.lock().unwrap();
        assert_eq!(compacts.len(), 1, "one SessionCompact payload recorded");
        let (summary, kept) = &compacts[0];
        assert!(
            summary.contains("Conversation summary."),
            "summary head carries the compaction summary text: {summary:?}"
        );
        assert!(
            *kept > 0,
            "kept_messages counts the post-compact transcript"
        );
    }

    // === §F2c — ProjectTrust dispatch + reason round-trip ==================
    //
    // Proves the `ProjectTrust { reason: TrustReason }` variant dispatches to a
    // bound handler and the `TrustReason` payload survives the round-trip
    // (`Trusted` then `Untrusted`). Variant dispatch + payload integrity; the
    // `kind()` round-trip is already covered by §F2a. The host-wire e2e
    // (`build_turn_dispatcher` / `spawn_subagent` emit) is deferred per the
    // §F2b `SessionBeforeSwitch` precedent — it needs an `EngineHost` +
    // `TurnDispatchRequest` fixture (TaskManager-class scaffolding); the emit
    // mirrors the tested §F2b `is_loading` guard + `Cancel` proven by §F2a.

    /// Handler that records every `ProjectTrust` event's `TrustReason`.
    struct ProjectTrustRecorderHandler {
        seen: Arc<Mutex<Vec<TrustReason>>>,
    }

    #[async_trait]
    impl Handler for ProjectTrustRecorderHandler {
        async fn handle(
            &self,
            event: &ExtensionEvent,
            _ctx: &dyn ExtensionContext,
        ) -> Result<HandlerOutcome, ExtensionError> {
            if let ExtensionEvent::ProjectTrust { reason } = event {
                // `TrustReason` is `Copy`; deref to record the value.
                self.seen.lock().unwrap().push(*reason);
            }
            Ok(HandlerOutcome::Continue)
        }
    }

    /// Extension that registers [`ProjectTrustRecorderHandler`].
    struct ProjectTrustRecorderExt {
        seen: Arc<Mutex<Vec<TrustReason>>>,
    }

    #[async_trait]
    impl Extension for ProjectTrustRecorderExt {
        fn metadata(&self) -> &ExtensionMetadata {
            static M: ExtensionMetadata = ExtensionMetadata::new("project-trust-recorder");
            &M
        }
        async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
            api.on(Arc::new(ProjectTrustRecorderHandler {
                seen: self.seen.clone(),
            }))?;
            Ok(())
        }
    }

    /// §F2c — `ProjectTrust` must dispatch to a bound handler and carry its
    /// `TrustReason` payload through (Trusted → Untrusted, in order).
    #[tokio::test]
    async fn f2c_project_trust_dispatches_reason() {
        let runner = Arc::new(ExtensionRunner::new());
        let seen: Arc<Mutex<Vec<TrustReason>>> = Arc::new(Mutex::new(Vec::new()));
        runner
            .load(&ProjectTrustRecorderExt { seen: seen.clone() })
            .await
            .unwrap();
        runner.bind_core(Arc::new(HostExtensionContext::new(
            PathBuf::from("/tmp/codesmith-test"),
            ExtensionMode::Interactive,
            Arc::new(Mutex::new(true)),
            Arc::new(Mutex::new(CancellationToken::new())),
            runner.generation_arc(),
        )));

        let _ = runner
            .emit(ExtensionEvent::ProjectTrust {
                reason: TrustReason::Trusted,
            })
            .await;
        let _ = runner
            .emit(ExtensionEvent::ProjectTrust {
                reason: TrustReason::Untrusted,
            })
            .await;

        let recorded = seen.lock().unwrap();
        assert_eq!(recorded.len(), 2, "both ProjectTrust emits must dispatch");
        assert_eq!(
            recorded[0],
            TrustReason::Trusted,
            "first emit must carry Trusted"
        );
        assert_eq!(
            recorded[1],
            TrustReason::Untrusted,
            "second emit must carry Untrusted"
        );
    }

    /// §F5 — `ProjectTrust { reason: FirstLoad }` must dispatch and carry its
    /// `TrustReason` payload through. The onboarding trust-accept site
    /// (`tui/ui.rs` `TrustDirectory` y/Y/1 arm) fires `FirstLoad` once per
    /// session, distinct from the per-turn `Trusted`/`Untrusted` emits of
    /// §F2c T3. This test is additive to `f2c_project_trust_dispatches_reason`
    /// (which exercised `Trusted`→`Untrusted` only); it reuses the §F2c
    /// recorder fixture. A host-wire e2e for `FirstLoad` is moot: that
    /// reason has had no live emit site since the TUI removal in 0.9.0 (see
    /// the seam table in `docs/EXTENSIONS.md`); the emit mirrors the tested
    /// §F2c per-turn pattern.
    #[tokio::test]
    async fn f5_project_trust_first_load_dispatches() {
        let runner = Arc::new(ExtensionRunner::new());
        let seen: Arc<Mutex<Vec<TrustReason>>> = Arc::new(Mutex::new(Vec::new()));
        runner
            .load(&ProjectTrustRecorderExt { seen: seen.clone() })
            .await
            .unwrap();
        runner.bind_core(Arc::new(HostExtensionContext::new(
            PathBuf::from("/tmp/codesmith-test"),
            ExtensionMode::Interactive,
            Arc::new(Mutex::new(true)),
            Arc::new(Mutex::new(CancellationToken::new())),
            runner.generation_arc(),
        )));

        let _ = runner
            .emit(ExtensionEvent::ProjectTrust {
                reason: TrustReason::FirstLoad,
            })
            .await;

        let recorded = seen.lock().unwrap();
        assert_eq!(recorded.len(), 1, "FirstLoad emit must dispatch");
        assert_eq!(
            recorded[0],
            TrustReason::FirstLoad,
            "the emit must carry FirstLoad"
        );
    }
    /// Sub-agent API whose running count flips to 0 after the first call —
    /// simulates a child that panicked or was aborted right after the hold
    /// decision was made: no completion sentinel will ever arrive.
    struct VanishingSubAgentApi {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl VanishingSubAgentApi {
        fn new() -> Self {
            Self {
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl SubAgentApi for VanishingSubAgentApi {
        async fn running_count(&self) -> usize {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 { 1 } else { 0 }
        }
        async fn list(&self) -> Vec<crate::subagent::SubAgentResult> {
            Vec::new()
        }
        async fn cleanup(&self, _max_age: std::time::Duration) {}
        async fn live_running_snapshots(&self) -> Vec<crate::subagent::SubAgentResult> {
            Vec::new()
        }
    }

    /// P1 review fix: the sub-agent blocking hold must not park forever when
    /// a child dies without emitting its completion sentinel. The sender is
    /// dropped (no sentinel ever), `running_count` is 1 at the hold decision
    /// and 0 on every re-check. Paused time auto-advances the re-check sleep,
    /// so a hang (the bug) makes the outer timeout fire and fail the test.
    #[tokio::test]
    async fn subagent_hold_exits_when_children_vanish_without_sentinel() {
        let tmp = tempdir().expect("tempdir");
        let workspace_stamp = tmp.path().display().to_string();
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(EchoSpec));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);

        let (tx, _rx) = mpsc::channel(256);
        let callback: Arc<dyn Callback> = Arc::new(CallbackBridge::new(
            Some(tx),
            Some(Arc::new(RecordingHookHost::default())),
            test_template(),
        ));

        let mut call = text_block(0, "done");
        call.extend(finish("end_turn"));

        let (sub_tx, sub_rx) = tokio::sync::mpsc::unbounded_channel();
        drop(sub_tx); // no completion sentinel will EVER arrive

        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(Arc::new(tokio::sync::Mutex::new(sub_rx))),
            None,
            Some(Arc::new(VanishingSubAgentApi::new())),
        );
        // Real-time bound (no paused clock): the re-check interval is 5s,
        // so a healthy run finishes in ~5s; a hang exhausts 30s and fails.
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            executor.run(&mut history, "do it".to_string()),
        )
        .await
        .expect("hold must not hang when children vanish without a sentinel");
        assert_eq!(outcome.expect("run"), StopReason::NoToolCalls);
        let _ = workspace_stamp;
    }

    // === TODO-44 (round 4): engine-path spillover =========================

    /// Restore guard for the process-global spillover / artifact test roots
    /// (same pattern as the truncate.rs `with_test_home` helper and the
    /// tool-impls retrieval tests — engine tests reach the same statics
    /// through the chokepoint call under test).
    struct SpillRootsGuard {
        prior_spill: Option<PathBuf>,
        prior_artifacts: Option<PathBuf>,
    }

    impl Drop for SpillRootsGuard {
        fn drop(&mut self) {
            codesmith_session::spillover::set_test_spillover_root(self.prior_spill.take());
            codesmith_session::artifacts::set_test_artifact_sessions_root(
                self.prior_artifacts.take(),
            );
        }
    }

    fn set_spill_roots(spill_root: PathBuf, sessions_root: PathBuf) -> SpillRootsGuard {
        SpillRootsGuard {
            prior_spill: codesmith_session::spillover::set_test_spillover_root(Some(spill_root)),
            prior_artifacts: codesmith_session::artifacts::set_test_artifact_sessions_root(Some(
                sessions_root,
            )),
        }
    }

    /// A read-only tool whose result body is oversized (over
    /// `SPILLOVER_THRESHOLD_BYTES`) regardless of input — the shape the
    /// transcript chokepoint must spill to disk.
    struct BigOutputSpec {
        body: String,
        success: bool,
    }

    #[async_trait::async_trait]
    impl ToolSpec for BigOutputSpec {
        fn name(&self) -> &str {
            "bigout"
        }
        fn description(&self) -> &str {
            "Returns a fixed body."
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult {
                canonical: None,
                content: self.body.clone(),
                success: self.success,
                metadata: None,
            })
        }
    }

    /// TODO-44 regression: a successful tool result over
    /// `SPILLOVER_THRESHOLD_BYTES` must spill the full body to disk at the
    /// transcript chokepoint and feed the model a bounded head plus a
    /// retrieval pointer. Proven failing on the pre-fix baseline (the §E
    /// refactor had dropped the engine-side `apply_spillover` call: no spill
    /// file, full 200 KiB body inline in the transcript).
    #[allow(clippy::await_holding_lock)] // the spillover-root guard must cover the whole run
    #[tokio::test]
    async fn oversized_tool_result_spills_at_transcript_chokepoint() {
        let _lock = codesmith_session::spillover::TEST_SPILLOVER_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let tmp = tempdir().expect("tempdir");
        let spill_root = tmp.path().join("tool_outputs");
        let _guard = set_spill_roots(spill_root.clone(), tmp.path().join("sessions"));

        let body = "Q".repeat(200 * 1024);
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(BigOutputSpec {
            body: body.clone(),
            success: true,
        }));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> =
            Arc::new(CallbackBridge::new(None, None, test_template()));

        let mut call1 = text_block(0, "get big");
        call1.extend(tool_use_block(1, "t1", "bigout", "{}"));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call1, call2])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Full body on disk under the spillover root, keyed by tool-call id
        // (this is the file `retrieve_tool_result ref=t1` reads back).
        let spilled = spill_root.join("t1.txt");
        assert!(spilled.is_file(), "spill file missing: {spilled:?}");
        assert_eq!(std::fs::read_to_string(&spilled).unwrap(), body);

        // Transcript got a bounded view + retrieval pointer, not the body.
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult { content, .. } => {
                assert!(
                    content.contains("Output truncated:"),
                    "footer missing: {}",
                    &content[content.len().saturating_sub(300)..]
                );
                assert!(content.contains("retrieve_tool_result ref=t1"));
                assert!(content.len() < body.len());
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    /// TODO-44: with a session id threaded in at construction
    /// (`.with_session_id`, the production wire-in), the spill additionally
    /// writes the session artifact and the transcript block becomes the
    /// `[artifact: …]` reference instead of the head/footer form.
    #[allow(clippy::await_holding_lock)] // the spillover-root guard must cover the whole run
    #[tokio::test]
    async fn oversized_tool_result_with_session_id_writes_artifact_ref() {
        let _lock = codesmith_session::spillover::TEST_SPILLOVER_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let tmp = tempdir().expect("tempdir");
        let spill_root = tmp.path().join("tool_outputs");
        let _guard = set_spill_roots(spill_root.clone(), tmp.path().join("sessions"));

        let body = "R".repeat(150 * 1024);
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(BigOutputSpec {
            body: body.clone(),
            success: true,
        }));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> =
            Arc::new(CallbackBridge::new(None, None, test_template()));

        let mut call1 = text_block(0, "get big");
        call1.extend(tool_use_block(1, "t1", "bigout", "{}"));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call1, call2])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_session_id(Some("session-x".to_string()));

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        // Session artifact carries the full body.
        let artifact = tmp
            .path()
            .join("sessions")
            .join("session-x")
            .join("artifacts")
            .join("art_t1.txt");
        assert!(artifact.is_file(), "session artifact missing: {artifact:?}");
        assert_eq!(std::fs::read_to_string(&artifact).unwrap(), body);

        // The home-level spill is still written so the legacy
        // `retrieve_tool_result ref=t1` form keeps working.
        assert!(
            spill_root.join("t1.txt").is_file(),
            "legacy home-level spill missing"
        );

        // Transcript carries the artifact reference block.
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult { content, .. } => {
                assert!(content.starts_with("[artifact: bigout]"), "got: {content}");
                assert!(content.contains("id:           art_t1"));
                assert!(content.contains("tool_call_id: t1"));
                assert!(content.contains("retrieve_tool_result ref=art_t1"));
                assert!(!content.contains("Output truncated:"));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    /// TODO-44 guard: a sub-threshold successful result passes through the
    /// chokepoint unchanged — no spill file, exact content, no metadata.
    #[allow(clippy::await_holding_lock)] // the spillover-root guard must cover the whole run
    #[tokio::test]
    async fn small_tool_result_passes_through_without_spill() {
        let _lock = codesmith_session::spillover::TEST_SPILLOVER_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let tmp = tempdir().expect("tempdir");
        let spill_root = tmp.path().join("tool_outputs");
        let _guard = set_spill_roots(spill_root.clone(), tmp.path().join("sessions"));

        let body = "tiny body — nowhere near the threshold".to_string();
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(BigOutputSpec {
            body: body.clone(),
            success: true,
        }));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> =
            Arc::new(CallbackBridge::new(None, None, test_template()));

        let mut call1 = text_block(0, "get small");
        call1.extend(tool_use_block(1, "t1", "bigout", "{}"));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call1, call2])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        assert!(
            !spill_root.join("t1.txt").exists(),
            "small result must not spill"
        );
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult { content, .. } => {
                assert_eq!(content, &body);
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    /// TODO-44 guard: an oversized FAILED result passes through whole —
    /// truncating an error would hide it from the model's reasoning.
    #[allow(clippy::await_holding_lock)] // the spillover-root guard must cover the whole run
    #[tokio::test]
    async fn oversized_error_result_passes_through_without_spill() {
        let _lock = codesmith_session::spillover::TEST_SPILLOVER_GUARD
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let tmp = tempdir().expect("tempdir");
        let spill_root = tmp.path().join("tool_outputs");
        let _guard = set_spill_roots(spill_root.clone(), tmp.path().join("sessions"));

        let body = "E".repeat(200 * 1024);
        let mut registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
        registry.register(Arc::new(BigOutputSpec {
            body: body.clone(),
            success: false,
        }));
        let tools = Arc::new(registry.to_framework_tool_set());

        let mut sess = fresh_session();
        let mut history = SessionChatHistory::new(&mut sess);
        let callback: Arc<dyn Callback> =
            Arc::new(CallbackBridge::new(None, None, test_template()));

        let mut call1 = text_block(0, "get big error");
        call1.extend(tool_use_block(1, "t1", "bigout", "{}"));
        call1.extend(finish("tool_use"));
        let mut call2 = text_block(0, "done");
        call2.extend(finish("end_turn"));

        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(vec![call1, call2])),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .with_session_id(Some("session-x".to_string()));

        let reason = executor
            .run(&mut history, "go".to_string())
            .await
            .expect("run");
        assert_eq!(reason, StopReason::NoToolCalls);

        assert!(
            !spill_root.join("t1.txt").exists(),
            "error result must not spill"
        );
        match &sess.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert_eq!(content, &body);
                assert_eq!(*is_error, Some(true));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    // === pure helpers and mock surfaces =====================================

    #[test]
    fn append_loaded_sentinel_marks_newly_callable_tools() {
        // No difference: the result body is untouched.
        let mut result = ToolResult::success("found 3 tools");
        let same: std::collections::HashSet<String> =
            ["read_file".to_string()].into_iter().collect();
        append_loaded_sentinel(&mut result, &same, &same);
        assert_eq!(result.content, "found 3 tools");

        // Newly callable names are appended, sorted, as the sentinel the
        // transcript reader looks for.
        let before: std::collections::HashSet<String> =
            ["read_file".to_string()].into_iter().collect();
        let after: std::collections::HashSet<String> = [
            "read_file".to_string(),
            "z_tool".to_string(),
            "a_tool".to_string(),
        ]
        .into_iter()
        .collect();
        append_loaded_sentinel(&mut result, &before, &after);
        assert!(
            result.content.contains("found 3 tools"),
            "the original body survives: {}",
            result.content
        );
        assert!(
            crate::engine::tool_search_loaded_sentinel(&[
                "a_tool".to_string(),
                "z_tool".to_string()
            ])
            .lines()
            .all(|line| result.content.contains(line)),
            "sorted sentinel appended: {}",
            result.content
        );
    }

    fn user_text_message(text: &str) -> Message {
        Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: text.to_string(),
                cache_control: None,
            }],
        }
    }

    /// A micro-compaction's cleared tool results feed the fact ledger before
    /// their content is lost; unchanged messages contribute nothing.
    #[test]
    fn accumulate_cleared_facts_feeds_the_ledger_for_changed_messages() {
        let ledger = Arc::new(std::sync::Mutex::new(FactLedger::default()));
        let workspace = PathBuf::from("/tmp/ws");
        let constraint = "```text\nthe deploy script must run with --dry-run first\n```";
        let originals = vec![
            user_text_message(constraint),
            user_text_message("unchanged prose"),
        ];
        let cleared = vec![
            user_text_message("[cleared placeholder]"),
            user_text_message("unchanged prose"),
        ];

        accumulate_cleared_facts(&ledger, &workspace, &originals, &cleared);

        let guard = ledger.lock().expect("ledger");
        assert_eq!(guard.len(), 1, "only the changed message is accumulated");
        let serialized = serde_json::to_string(&*guard).expect("ledger serializes");
        assert!(
            serialized.contains("--dry-run"),
            "the fenced constraint survives the clear: {serialized}"
        );
        drop(guard);

        // Idempotent: re-accumulating the same originals adds nothing.
        accumulate_cleared_facts(&ledger, &workspace, &originals, &cleared);
        assert_eq!(ledger.lock().expect("ledger").len(), 1);
    }

    /// The dyn-safe harvest surface delegates to the inherent methods: the
    /// interrupted-text slot round-trips and the pending-outcome slots read
    /// empty on a fresh executor.
    #[tokio::test]
    async fn harvest_surface_reads_pending_slots_and_the_interrupted_text() {
        let callback: Arc<dyn Callback> =
            Arc::new(CallbackBridge::new(None, None, test_template()));
        let registry = ToolRegistry::new(ToolContext::new(PathBuf::from("/tmp/ws")));
        let tools = Arc::new(registry.to_framework_tool_set());
        let executor = HostAgentExecutor::new(
            Arc::new(MockLlm::new(Vec::new())),
            tools,
            callback,
            AgentExecutorConfig::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        // Nothing has run: every pending slot is empty.
        assert!(executor.take_pending_replay_outcome().is_none());
        assert!(executor.take_pending_targeted_refresh_outcome().is_none());
        assert!(executor.take_interrupted_text().is_none());

        // The interrupted-response slot round-trips (set is pub(crate), the
        // read is what the engine drains after a cancel).
        executor.set_interrupted_text("the user saw this much".to_string());
        assert_eq!(
            executor.take_interrupted_text(),
            Some("the user saw this much".to_string())
        );
        assert!(
            executor.take_interrupted_text().is_none(),
            "the slot is taken"
        );

        // The dyn surface carries the same answers (an alternate executor
        // owes only these defaults; the production one delegates).
        executor.set_interrupted_text("again".to_string());
        let harvest: &dyn TurnHarvest = &executor;
        assert_eq!(harvest.take_interrupted_text(), Some("again".to_string()));
        assert!(harvest.take_pending_replay_outcome().is_none());
        assert!(harvest.take_pending_targeted_refresh_outcome().is_none());
        assert_eq!(harvest.take_usage(), Usage::default());
        assert!(harvest.take_reported_model().is_none());
        assert!(harvest.take_failed_attempts().is_empty());
        let _ = harvest.drain_stale_steers().await;
        assert!(!harvest.take_pending_post_compact_cleanup());
        assert!(harvest.take_pending_capacity_decision().is_none());
        let _ = harvest.take_pending_compaction_summary();
    }

    /// The test doubles' no-op surfaces stay complete (they are part of the
    /// trait contracts the executor relies on, so exercising them keeps the
    /// doubles honest).
    #[tokio::test]
    async fn sub_agent_doubles_expose_their_no_op_surfaces() {
        let fake = FakeSubAgentApi::new(Vec::new());
        assert_eq!(fake.running_count().await, 0);
        assert!(fake.list().await.is_empty());
        fake.cleanup(std::time::Duration::from_secs(1)).await;
        assert!(fake.live_running_snapshots().await.is_empty());

        let vanishing = VanishingSubAgentApi::new();
        assert_eq!(
            vanishing.running_count().await,
            1,
            "first poll reports a child"
        );
        assert_eq!(vanishing.running_count().await, 0, "then it vanishes");
        assert!(vanishing.list().await.is_empty());
        vanishing.cleanup(std::time::Duration::from_secs(1)).await;
        assert!(vanishing.live_running_snapshots().await.is_empty());
    }

    #[test]
    fn hook_host_double_answers_the_observer_surface() {
        let host = RecordingHookHost::default();
        let context = test_template();

        assert_eq!(host.execute_pre_compact_hook(&context), None);
        assert_eq!(
            host.execute_message_submit_transform(&context, "original"),
            MessageSubmitOutcome::unchanged()
        );
        assert!(host.is_enabled());
        assert_eq!(host.session_id(), "test");
        assert!(host.collect_shell_env(&context).is_empty());
        assert!(host.calls().is_empty(), "no execute() calls were made");
    }

    #[test]
    fn dispatcher_doubles_answer_the_catalog_surface() {
        let fake = FakeDispatcher::new(None);
        assert!(fake.has_tool("anything"));
        assert_eq!(fake.resolve("read_file").as_deref(), Some("read_file"));
        assert!(fake.metadata("read_file").is_none());
        assert!(!fake.is_destructive("write_file", &serde_json::json!({})));
        assert!(!fake.is_interactive("exec_shell", &serde_json::json!({})));
        assert_eq!(
            fake.approval_requirement_for("write_file", &serde_json::json!({})),
            None
        );
        assert!(
            fake.escaped_path_for("read_file", &serde_json::json!({}))
                .is_none()
        );
        fake.grant_external_path(PathBuf::from("/tmp/granted"));
        assert!(
            fake.validate_input("read_file", &serde_json::json!({}))
                .is_ok()
        );
        assert!(fake.to_api_tools().is_empty());
        assert!(fake.to_api_tools_with_cache(true).is_empty());
        assert!(fake.hook_host().is_none());

        let elevation = ElevationRecordingDispatcher {
            overrides: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        assert!(elevation.has_tool("exec_shell"));
        assert_eq!(
            elevation.resolve("exec_shell").as_deref(),
            Some("exec_shell")
        );
        assert!(elevation.metadata("exec_shell").is_none());
        assert!(!elevation.is_destructive("exec_shell", &serde_json::json!({})));
        assert!(!elevation.is_interactive("exec_shell", &serde_json::json!({})));
        assert_eq!(
            elevation.approval_requirement_for("exec_shell", &serde_json::json!({})),
            None
        );
        assert!(
            elevation
                .escaped_path_for("exec_shell", &serde_json::json!({}))
                .is_none()
        );
        elevation.grant_external_path(PathBuf::from("/tmp/elev"));
        assert!(
            elevation
                .validate_input("exec_shell", &serde_json::json!({}))
                .is_ok()
        );
        assert!(elevation.to_api_tools().is_empty());
        assert!(elevation.to_api_tools_with_cache(false).is_empty());
        assert!(elevation.hook_host().is_none());
        assert!(elevation.overrides.lock().unwrap().is_empty());
    }

    /// Every extension double names itself through `metadata()` — the
    /// runner's log lines and error contexts read this field.
    #[test]
    fn extension_doubles_report_their_metadata() {
        let seen: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let exts: Vec<Box<dyn codesmith_agent::extension::Extension>> = vec![
            Box::new(RecExt { seen: seen.clone() }),
            Box::new(ToolChainExt {
                around: None,
                ask: None,
            }),
            Box::new(FullLifecycleRecExt { seen }),
            Box::new(BlockToolCallExt),
            Box::new(TransformToolResultExt),
            Box::new(InjectSystemPromptExt),
            Box::new(RewriteProviderRequestExt),
            Box::new(RewriteInputExt),
            Box::new(RewriteSteerExt),
            Box::new(ToolExecRecorderExt {
                seen: Arc::new(Mutex::new(Vec::new())),
            }),
            Box::new(CancelCompactExt),
            Box::new(CompactRecorderExt {
                seen: Arc::new(Mutex::new(Vec::new())),
                compacts: Arc::new(Mutex::new(Vec::new())),
            }),
            Box::new(ProjectTrustRecorderExt {
                seen: Arc::new(Mutex::new(Vec::new())),
            }),
        ];
        let names: Vec<std::borrow::Cow<'static, str>> =
            exts.iter().map(|ext| ext.metadata().name.clone()).collect();
        for expected in [
            "rec",
            "tool-chain",
            "full-lifecycle-rec",
            "block-toolcall",
            "transform-toolresult",
            "inject-system-prompt",
            "rewrite-provider-request",
            "rewrite-input",
            "rewrite-steer",
            "tool-exec-recorder",
            "cancel-compact",
            "compact-recorder",
            "project-trust-recorder",
        ] {
            assert!(
                names.iter().any(|name| name == expected),
                "missing metadata name {expected:?} in {names:?}"
            );
        }
    }
}
