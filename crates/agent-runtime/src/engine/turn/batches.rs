//! Turn-loop tool phase: plan the parsed tool calls into batches and execute
//! them (seam 3, per-tool dispatch).
//!
//! Split out of `engine/host_executor.rs` (codebase-health §1, step 1),
//! together with `stream.rs`. [`HostAgentExecutor::execute_tool_batches`] runs
//! the four phases that used to live inline in `run_inner`: planning
//! (loop-guard `record_attempt`, speculative early-task pops, the scheduling
//! metadata the classifier reads), batch classification via
//! `plan_tool_execution_batches` (the production classifier in
//! `engine::dispatch`), per-batch dispatch (`Parallel` batches concurrently
//! via `FuturesUnordered`, `Serial` batches one-by-one), and the sequential
//! post-batch pass (loop-guard outcomes, LSP collect, read-file observe,
//! error taxonomy, `ToolResult` transcript push). The method was extracted
//! verbatim — the parameters are exactly the step-loop locals this phase reads
//! or mutates.
//!
//! What a batch may run concurrently, and why — the classification lives in
//! `engine::dispatch`; this module owns the approval side of it:
//!
//! - A `Parallel` batch is **not** approval-free by construction. Every member
//!   that needs approval is asked about in the sequential pre-dispatch pass
//!   before any future spawns, in declaration order, so a fan-out asks its
//!   questions up front and then runs concurrently instead of serializing
//!   behind one prompt per call. A denial stops that one call and leaves its
//!   siblings running.
//! - **Known limitation**: an approved sandbox **escalation** cannot thread
//!   into a concurrent batch (the `RetryWithPolicy` re-dispatch needs a
//!   sequential dispatch). Such a call logs and runs with the fixed context —
//!   the same fallback an extension `Ask` on a parallel call has always had.
//! - **Known limitation**: where a write and a read of one file land in one
//!   batch, the classifier only keeps them apart when *both* name their
//!   targets. A reader with no path information (`grep_files` over a tree) and
//!   a writer never share a batch, so the guarantee holds by refusing to
//!   guess rather than by resolving paths at dispatch time.
//! - The **serial** arm ends in the post-run sandbox gate
//!   (`request_elevation`): a plain run that came back sandbox-denied while
//!   the turn auto-approves is handed to the host before its result is
//!   recorded. **Known limitation**: a denied member of a `Parallel` batch
//!   keeps its own result — the re-dispatch needs a sequential dispatch.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;

use codesmith_agent::callback::Callback;
use codesmith_agent::extension::{ToolCallEvent, ToolCallNext, wrap_tool_dispatch};
use codesmith_agent::memory::ChatHistory;
use codesmith_agent::models::{ContentBlock, Message};
use codesmith_agent::tools::{Tool, ToolCapability, ToolError, ToolResult, ToolSet};

use super::approval::input_requires_approval;
use super::stream::{EarlyToolTask, early_start_safe};
use super::truncation::stop_reason_indicates_output_truncation;
use crate::engine::dispatch::{
    ToolExecutionBatch, ToolExecutionPlan, batch_stays_parallel_safe_with,
    plan_tool_execution_batches, should_stop_after_plan_tool,
};
use crate::engine::host_executor::HostAgentExecutor;
use crate::engine::loop_guard::{AttemptDecision, LoopGuard, OutcomeDecision};
use crate::error_taxonomy::ErrorEnvelope;

/// The `ToolResult` fed back when the loop-guard blocks an identical repeat
/// call (mirrors `handle_deepseek_turn`'s `loop_guard_block_tool_result`). Duplicated here
/// rather than imported to keep this slice additive — zero production call-site
/// changes; a later cleanup can lift it into `loop_guard` proper as the single
/// source of truth.
fn block_tool_result(message: String) -> ToolResult {
    ToolResult::error(message).with_metadata(serde_json::json!({
        "loop_guard": "identical_tool_call"
    }))
}

/// The `ToolResult` fed back when a tool call is refused because its
/// arguments were cut off by the provider output limit (P0-2): the streamed
/// argument JSON failed to parse on a turn whose stop reason says the
/// output cap was hit, so the model never finished writing the call.
/// Executing it — or worse, repairing the fragment into parseable
/// arguments — would run a command the model didn't write. The call is not
/// executed and the model is asked to re-send it complete (upstream v0.9.13
/// #5986 semantics: route truncated calls to the malformed-arguments path,
/// never "fix the JSON and run it").
fn truncated_tool_result(tool_name: &str, stop_reason: Option<&str>) -> ToolResult {
    let reason = stop_reason
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .unwrap_or("length");
    ToolResult::error(format!(
        "Tool call '{tool_name}' was NOT executed: its arguments JSON was cut off by the \
         output token limit (stop_reason={reason}) and only a fragment arrived. Partial \
         arguments are never repaired or auto-completed — re-send the complete tool call \
         with all required arguments. If the arguments are long, shorten or split them so \
         the call fits within the output limit."
    ))
    .with_metadata(serde_json::json!({
        "truncated_tool_call": "output_limit"
    }))
}

/// Per-tool dispatch outcome carried from the batch-dispatch phase to the
/// sequential post-batch phase (slice 40 §E — seam-3 parallel dispatch).
/// `blocked` marks loop-guard interventions (a guard-blocked call records no
/// `record_outcome` / LSP / read-file, mirroring the prior sequential loop's
/// `!blocked` guard). Local struct instead of `dispatch::ToolExecOutcome` to
/// avoid that type's unused `started_at` / `context_patch` fields and to carry
/// the `blocked` flag the post-batch pass needs.
struct DispatchedTool {
    index: usize,
    id: String,
    name: String,
    input: serde_json::Value,
    result: Result<ToolResult, ToolError>,
    blocked: bool,
}

/// What a drained tool batch hands back to the step loop.
pub(crate) struct ToolBatchOutcome {
    /// The loop-guard failure halt message, when this batch tripped it.
    pub(crate) loop_guard_halt: Option<String>,
    /// Whether this batch ran the call that ends the turn — an approved
    /// `exit_plan_mode` in a Plan turn (see
    /// [`should_stop_after_plan_tool`](crate::engine::dispatch::should_stop_after_plan_tool)).
    /// Read at the (4) seam, which is where the loop can still return a stop
    /// reason instead of asking the model for another step.
    pub(crate) plan_approved: bool,
}

impl HostAgentExecutor {
    /// A parallel batch is classified on its ORIGINAL inputs. An extension
    /// rewrite has to re-classify its call against the batch (see
    /// [`batch_stays_parallel_safe_with`]): two writers whose rewritten inputs
    /// name the same file would run concurrently and lose updates. `Some` is
    /// the block reason for a rewrite that voids the guarantee — the call is
    /// reported as an extension-caused intervention rather than raced.
    fn rewritten_input_breaks_parallel_batch(
        &self,
        batch_plans: &[ToolExecutionPlan],
        plan: &ToolExecutionPlan,
        rewritten: &serde_json::Value,
    ) -> Option<String> {
        if !plan.writes_files {
            return None;
        }
        let rewritten_paths = self
            .tool_dispatcher
            .as_ref()
            .map(|d| d.touched_paths(&plan.name, rewritten))
            .unwrap_or_default();
        (!batch_stays_parallel_safe_with(batch_plans, plan.index, &rewritten_paths)).then(|| {
            format!(
                "extension rewrote the input of `{}` so it no longer runs safely \
                 alongside this batch's other calls; not executed — re-issue it on its own",
                plan.name
            )
        })
    }
}

impl HostAgentExecutor {
    /// Execute the parsed tool calls and feed each result back as a
    /// `role:"user"` `ToolResult` block (Anthropic/OpenAI-compat shape).
    ///
    /// (3) per-tool seam — ✅ loop-guard; ✅ approval; ✅ early-tool-start
    /// (reuse a speculatively-started task spawned at `ContentBlockStop`
    /// during streaming if the args still match; otherwise abort + run
    /// fresh); ✅ LSP post-edit collect; ✅ parallel dispatch (slice 40 §E).
    /// `plan_tool_execution_batches` groups consecutive parallel-safe
    /// tool_uses into a single `Parallel` batch run concurrently via
    /// `FuturesUnordered` — safe means read-only, an explicit
    /// `supports_parallel` opt-in, or a file writer with disjoint target
    /// paths; interactive and destructive calls, and a writer that names no
    /// target, become their own `Serial` batch. Approval does not force a
    /// call out of a parallel batch any more: it is asked in the
    /// pre-dispatch pass (see the module doc). Outcomes are
    /// index-preserving (a pre-allocated array written by `plan.index`),
    /// and `record_outcome` / LSP / read-file / error-escalation / push
    /// `ToolResult` are deferred to a sequential post-batch pass.
    /// `on_tool_start`/`on_tool_end` fire per-batch LIFO (starts in index
    /// order before dispatch, ends in reverse order after) so the
    /// `CallbackBridge`'s pending-stack pairing stays correct. Deferred:
    /// `multi_tool_use.parallel` parsing (host concern — the framework
    /// executor receives flat `tool_uses` from `reduce_stream`) and
    /// `tool_exec_lock` (unnecessary for single-loop dispatch — a
    /// `Parallel` batch drains before the next `Serial` batch starts).
    /// `loop_guard_halt` is per-step: a halt short-circuits the tool loop
    /// and the whole turn at the (4) seam in `run_inner`.
    /// ✅ truncation gate (P0-2): on a turn whose stop reason says the
    /// provider output limit was hit, a tool call whose streamed argument
    /// JSON failed to parse (`input == Null` — `finalize_tool_input`'s
    /// strict-parse failure sentinel) is never executed and never repaired;
    /// it is fed back via [`truncated_tool_result`] asking the model to
    /// re-send the complete call. Calls whose arguments did parse were
    /// fully received and execute normally.
    // Signature mirrors `run_inner`'s step locals 1:1 (behavior-preserving
    // extraction); collapsing into a params struct is left for a later pass.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn execute_tool_batches(
        &self,
        history: &mut dyn ChatHistory,
        tool_uses: Vec<(String, String, serde_json::Value)>,
        turn_stop_reason: Option<&str>,
        early_tasks: &mut HashMap<String, EarlyToolTask>,
        loop_guard: &mut LoopGuard,
        tools: &Arc<ToolSet>,
        callback: &Arc<dyn Callback>,
        extension: &Option<Arc<codesmith_extensions::ExtensionRunner>>,
        intent_summary: &Option<String>,
        step_error_count: &mut usize,
        step_error_envelopes: &mut Vec<ErrorEnvelope>,
    ) -> ToolBatchOutcome {
        let mut loop_guard_halt: Option<String> = None;
        let mut plan_approved = false;
        let n = tool_uses.len();
        // general-agent around-dispatch (tools/execute): the generation's around
        // handlers wrap the dispatch terminal in BOTH arms below — the view
        // at this turn's dispatch scope (a sub-agent's chain drops
        // dylib-origin wrappers). An empty snapshot (no runner / none
        // registered) leaves the dispatch path untouched — no-extension
        // parity is structural, not a flag.
        let around_handlers: Vec<Arc<dyn codesmith_agent::extension::AroundToolHandler>> =
            extension
                .as_ref()
                .map(|runner| runner.around_tool_handlers_for(&self.dispatch_scope))
                .unwrap_or_default();

        // P0-2 truncation classification — computed once for the whole turn:
        // a stop reason that says the output limit was hit (minus the
        // per-provider mis-report exemptions) turns every unparseable-args
        // call below into a refusal + re-send feedback instead of an
        // execution attempt.
        let turn_output_truncated = stop_reason_indicates_output_truncation(
            turn_stop_reason,
            Some(self.client.provider_name()),
        );

        // --- Phase 1: planning (sequential) — build a `ToolExecutionPlan`
        // per tool_use, pop speculative `early_tasks`, and run the loop-guard
        // `record_attempt` (the guard is per-tool, in order, so deferring it
        // would mis-count identical calls). `early_for_plan` / `tool_for_plan`
        // are parallel arrays keyed by `plan.index` — the `ToolExecutionPlan`
        // struct's own `blocked_error` field is left `None` (the framework
        // executor tracks speculative early-start tasks in its own distinct
        // `EarlyToolTask` type + `early_tasks` map, not on the plan).
        let mut plans: Vec<ToolExecutionPlan> = Vec::with_capacity(n);
        let mut early_for_plan: Vec<Option<EarlyToolTask>> = Vec::with_capacity(n);
        let mut tool_for_plan: Vec<Option<Arc<dyn Tool>>> = Vec::with_capacity(n);
        for (i, (id, name, input)) in tool_uses.into_iter().enumerate() {
            // P0-2 truncation gate: on an output-limit-truncated turn, a call
            // whose argument JSON failed to parse was cut off mid-argument.
            // Refuse it before anything else — no loop-guard attempt (the
            // model never finished making this call), no speculative early
            // task, no execution. Like a guard block, this is an
            // intervention, not an execution, so it must not count toward
            // the error-escalation halt (`blocked` in `DispatchedTool`).
            let truncation_refusal = if turn_output_truncated && input.is_null() {
                early_tasks.remove(&id);
                Some(truncated_tool_result(&name, turn_stop_reason))
            } else {
                None
            };
            // loop-guard: block the 3rd identical (name+args) call this turn.
            let guard_result = match truncation_refusal {
                Some(result) => Some(result),
                None => match loop_guard.record_attempt(&name, &input) {
                    AttemptDecision::Block(message) => {
                        // Abort any speculatively-started task — the call
                        // won't execute (Drop aborts the `JoinHandle`).
                        early_tasks.remove(&id);
                        Some(block_tool_result(message))
                    }
                    AttemptDecision::Proceed => None,
                },
            };
            // Pop the speculative early-start task (if any) for reuse / abort
            // at dispatch time.
            let early_task = early_tasks.remove(&id);
            let tool = tools.get(&name).cloned();
            let caps: Vec<ToolCapability> =
                tool.as_ref().map(|t| t.capabilities()).unwrap_or_default();
            let read_only = caps.contains(&ToolCapability::ReadOnly);
            let writes_files = caps.contains(&ToolCapability::WritesFiles);
            // Scheduling metadata is a per-tool-and-input answer that only the
            // host dispatcher carries (`ToolMetadata::supports_parallel`,
            // `is_interactive`, `is_destructive`, `touched_paths`) — the
            // framework `Tool` trait exposes capability flags alone. Without a
            // dispatcher (embeds, framework tests) the classifier falls back to
            // those flags, which is what it used unconditionally before; with
            // one, every arm fails closed: an unregistered tool, or one whose
            // metadata cannot be resolved, is never concurrent.
            let supports_parallel = tool.is_some()
                && self
                    .tool_dispatcher
                    .as_ref()
                    .is_none_or(|d| d.metadata(&name).is_some_and(|m| m.supports_parallel));
            let interactive = self
                .tool_dispatcher
                .as_ref()
                .is_some_and(|d| d.is_interactive(&name, &input));
            let destructive = self
                .tool_dispatcher
                .as_ref()
                .is_some_and(|d| d.is_destructive(&name, &input));
            let touched_paths = self
                .tool_dispatcher
                .as_ref()
                .map(|d| d.touched_paths(&name, &input))
                .unwrap_or_default();
            // Per-input approval override (mirrors `request_approval`'s
            // own logic in `turn::approval`): a host dispatcher's
            // `Required` / `Suggest` downgrades/upgrades the gate per
            // input; `Auto` or `None` falls back to the static capability gate.
            let approval_required =
                input_requires_approval(self.tool_dispatcher.as_ref(), &name, &input, &caps);
            // Plan mode's execution gate (see `plan_mode_refusal`): computed
            // beside the other refusal gates and fed through the same seam, so
            // a call an open plan session does not allow never reaches dispatch
            // *or* the approval prompt. Read live per call — which is how
            // `exit_plan_mode` restores the write tools inside the same turn.
            let guard_result = match guard_result {
                Some(refusal) => Some(refusal),
                None => self.plan_mode_refusal(&name, &caps).await,
            };
            // Progressive disclosure (see `deferred_tool_guard`): the discovery
            // control tool runs here, and a withheld tool's call is answered
            // with the schema-hydration guidance instead of dispatched. Both
            // append the loaded-sentinel that activates the tool for the next
            // request.
            let guard_result = match guard_result {
                Some(refusal) => Some(refusal),
                None => self.deferred_tool_guard(&name, &input, history),
            };
            plans.push(ToolExecutionPlan {
                index: i,
                id: id.clone(),
                name: name.clone(),
                input: input.clone(),
                caller: None,
                interactive,
                approval_required,
                approval_description: String::new(),
                supports_parallel,
                read_only,
                writes_files,
                destructive,
                touched_paths,
                stream_early_start_safe: early_start_safe(&caps),
                blocked_error: None,
                guard_result: guard_result.clone(),
            });
            early_for_plan.push(early_task);
            tool_for_plan.push(tool);
        }

        // --- Phase 2: batch classification (reuses the production classifier).
        let batches = plan_tool_execution_batches(plans);

        // --- Phase 3: per-batch dispatch. A `Parallel` batch runs its plans
        // concurrently via `FuturesUnordered` (each future is `'static` — it
        // owns an `Arc<dyn Tool>` clone, matching the early-start spawn
        // site's `async move { tool.run(input).await }` pattern); a `Serial`
        // batch runs one tool with its approval gate inline (borrows `&self`).
        let mut outcomes: Vec<Option<DispatchedTool>> = (0..n).map(|_| None).collect();
        for batch in batches {
            match batch {
                ToolExecutionBatch::Parallel(batch_plans) => {
                    // `on_tool_start` in index order before dispatch (LIFO
                    // push — `CallbackBridge` stashes each on its pending
                    // stack).
                    // §F2b T1 — honor `Block` at `ToolCall` (parallel arm):
                    // record per-plan block reasons here, then skip dispatch
                    // for those indices (mirrors the loop-guard blocked path).
                    // Route B (pipeline refinement) — the seam is also
                    // transform-capable: a rewritten `input` (transform
                    // chain's terminal event) replaces the call's input
                    // before dispatch, so approval + execution gate what
                    // actually runs.
                    let mut ext_blocks: HashMap<usize, String> = HashMap::new();
                    let mut ext_rewrites: HashMap<usize, serde_json::Value> = HashMap::new();
                    // Approval answers for a parallel batch. A batch is no
                    // longer approval-free by classification: a call that
                    // needs approval is asked about HERE, in this sequential
                    // pre-dispatch pass — the same shape an extension `Ask`
                    // has always used — and only then do the futures spawn.
                    // What the gate asks about is the input that will
                    // actually run (post-rewrite). A denial is one call's
                    // problem: it records a `permission_denied` outcome at
                    // that index, and its siblings still run concurrently.
                    let mut approval_denials: HashMap<usize, String> = HashMap::new();
                    // Calls whose approval was asked about in this pass. The
                    // speculative early-start result for such a call was
                    // produced before the user's answer, so reusing it would
                    // consume a pre-grant result — the serial arm gates reuse
                    // on `!approval_required` for the same reason.
                    let mut approval_gated: HashMap<usize, ()> = HashMap::new();
                    for plan in &batch_plans {
                        // Resolve the extension transform FIRST so
                        // `on_tool_start` reports the input that will
                        // actually run — hook hosts and audit records must
                        // agree with the executed call, not the pre-rewrite
                        // plan input.
                        let mut effective_input = plan.input.clone();
                        // Whether this call's approval requirement was already
                        // answered by an extension `Ask` above — the user is
                        // asked once per call, whichever seam raised it.
                        let mut asked = false;
                        // The capability gate says yes for the batch's own
                        // classification; an extension rewrite can add a
                        // requirement the original input did not carry.
                        let mut needs_approval = plan.approval_required;
                        if let Some(runner) = &extension {
                            let out = runner
                                .emit_scoped(
                                    self.dispatch_scope.clone(),
                                    codesmith_agent::extension::ExtensionEvent::ToolCall(
                                        codesmith_agent::extension::ToolCallEvent {
                                            id: plan.id.clone(),
                                            name: plan.name.clone(),
                                            input: plan.input.clone(),
                                        },
                                    ),
                                )
                                .await;
                            if let codesmith_agent::extension::HandlerOutcome::Block { reason } =
                                out.outcome
                            {
                                ext_blocks.insert(plan.index, reason);
                            } else if let codesmith_agent::extension::HandlerOutcome::Ask {
                                reason,
                            } = out.outcome
                                // A call the gates already refused never runs,
                                // so there is nothing to approve — the same
                                // precedence the standard gate below and the
                                // serial arm apply.
                                && plan.guard_result.is_none()
                            {
                                // Iteration 4 — an asked call leaves the
                                // approval-free batch semantics: the user is
                                // asked NOW (this pre-dispatch loop is
                                // sequential; the futures spawn after). A
                                // denial is the user's answer and records as a
                                // `permission_denied` error, exactly as a
                                // denial at the standard gate or in the serial
                                // arm does — its semantics do not depend on
                                // which seam raised the question. The ask
                                // targets the folded terminal input (a pre-Ask
                                // transform rides along as the rewrite).
                                let ask_input = match &out.event {
                                    codesmith_agent::extension::ExtensionEvent::ToolCall(e)
                                        if e.input != plan.input =>
                                    {
                                        let rewritten = e.input.clone();
                                        tracing::info!(
                                            target: "codesmith_extensions",
                                            "tool-call input rewritten by extension: {} ({})",
                                            plan.name,
                                            plan.id
                                        );
                                        ext_rewrites.insert(plan.index, rewritten.clone());
                                        rewritten
                                    }
                                    _ => plan.input.clone(),
                                };
                                // `on_tool_start` and the audit record must
                                // see the input that actually runs.
                                effective_input = ask_input.clone();
                                // A rewrite that rides along with the ask gets
                                // the batch's disjointness re-check too (the
                                // same one the rewrite branch below runs): one
                                // that voids the guarantee is blocked instead
                                // of asked about and then raced.
                                if let Some(block_reason) = self
                                    .rewritten_input_breaks_parallel_batch(
                                        &batch_plans,
                                        plan,
                                        &ask_input,
                                    )
                                {
                                    ext_blocks.insert(plan.index, block_reason);
                                }
                                // A classifier/registry divergence (a plan
                                // whose tool vanished) degrades to a typed
                                // per-call result below instead of aborting
                                // the turn loop here.
                                let Some(tool) = tool_for_plan[plan.index].clone() else {
                                    continue;
                                };
                                if !ext_blocks.contains_key(&plan.index) {
                                    // The forced gate owns this call whichever
                                    // way the user answers. A denial that left
                                    // `asked` false let the standard gate below
                                    // prompt again for a call the user had just
                                    // refused.
                                    asked = true;
                                    match self
                                        .request_approval_forced(
                                            &plan.id,
                                            &plan.name,
                                            &ask_input,
                                            &tool,
                                            intent_summary,
                                            &reason,
                                        )
                                        .await
                                    {
                                        // Approved (or an escalation the parallel
                                        // batch cannot thread — it logs and runs
                                        // with the fixed context, plain-approval
                                        // semantics, same fallback as a missing
                                        // dispatcher).
                                        Ok(maybe_policy) => {
                                            if maybe_policy.is_some() {
                                                tracing::warn!(
                                                    target: "codesmith_agent_runtime::engine",
                                                    "approval escalation on an asked parallel-batch \
                                                     call cannot thread into the concurrent batch; \
                                                     running with the fixed context"
                                                );
                                            }
                                        }
                                        Err(denial) => {
                                            approval_denials.insert(plan.index, denial);
                                        }
                                    }
                                }
                            } else if let codesmith_agent::extension::ExtensionEvent::ToolCall(e) =
                                out.event
                                && e.input != plan.input
                            {
                                tracing::info!(
                                    target: "codesmith_extensions",
                                    "tool-call input rewritten by extension: {} ({})",
                                    plan.name,
                                    plan.id
                                );
                                // The parallel batch was classified on the
                                // ORIGINAL input: the rewritten input has to
                                // re-classify, and a rewrite that newly needs
                                // approval is no longer a dead end — the
                                // pre-dispatch approval pass below owns the
                                // whole batch's gating, so the rewritten input
                                // is simply what the user is asked about. The
                                // rewrite always lands in `ext_rewrites`, so
                                // the executed input and the recorded one agree.
                                let caps = tool_for_plan[plan.index]
                                    .as_ref()
                                    .map(|t| t.capabilities())
                                    .unwrap_or_default();
                                if input_requires_approval(
                                    self.tool_dispatcher.as_ref(),
                                    &plan.name,
                                    &e.input,
                                    &caps,
                                ) {
                                    needs_approval = true;
                                }
                                // The batch's disjointness guarantee was
                                // computed on the ORIGINAL inputs: re-run the
                                // batch classifier with this plan's paths
                                // recomputed for the rewritten input.
                                if let Some(block_reason) = self
                                    .rewritten_input_breaks_parallel_batch(
                                        &batch_plans,
                                        plan,
                                        &e.input,
                                    )
                                {
                                    ext_blocks.insert(plan.index, block_reason);
                                }
                                effective_input = e.input.clone();
                                ext_rewrites.insert(plan.index, e.input);
                            }
                        }
                        // Approval for a gated call: answered NOW, before the
                        // futures spawn, in index order. Session grants and the
                        // auto posture answer without a prompt. Known
                        // limitation, same as the `Ask` seam above: an approved
                        // sandbox escalation cannot thread into a concurrent
                        // batch — it logs and the call runs with the fixed
                        // context.
                        if !ext_blocks.contains_key(&plan.index)
                            && needs_approval
                            && !asked
                            // A call the gates already refused never runs, so
                            // there is nothing to approve: the same order the
                            // serial arm uses (loop-guard first, then the
                            // question).
                            && plan.guard_result.is_none()
                            && let Some(tool) = tool_for_plan[plan.index].clone()
                        {
                            match self
                                .request_approval(
                                    &plan.id,
                                    &plan.name,
                                    &effective_input,
                                    &tool,
                                    intent_summary,
                                )
                                .await
                            {
                                Ok(elevation) => {
                                    if elevation.is_some() {
                                        tracing::warn!(
                                            target: "codesmith_agent_runtime::engine",
                                            "approval escalation on a parallel-batch call cannot \
                                             thread into the concurrent batch; running with the \
                                             fixed context"
                                        );
                                    }
                                }
                                Err(denial) => {
                                    approval_denials.insert(plan.index, denial);
                                }
                            }
                        }
                        if needs_approval || asked {
                            approval_gated.insert(plan.index, ());
                        }
                        callback
                            .on_tool_start(&plan.id, &plan.name, &effective_input)
                            .await;
                    }
                    let mut futs: FuturesUnordered<
                        Pin<Box<dyn Future<Output = DispatchedTool> + Send>>,
                    > = FuturesUnordered::new();
                    for plan in &batch_plans {
                        let Some(tool) = tool_for_plan[plan.index].clone() else {
                            // Classifier/registry divergence: the plan has no
                            // registered tool. Degrade to the typed result the
                            // serial arm uses for unregistered tools instead of
                            // aborting the whole turn loop on a cross-module
                            // invariant this file cannot enforce.
                            let index = plan.index;
                            let (id, name, input) =
                                (plan.id.clone(), plan.name.clone(), plan.input.clone());
                            futs.push(Box::pin(async move {
                                DispatchedTool {
                                    index,
                                    id,
                                    name: name.clone(),
                                    input,
                                    result: Err(ToolError::not_available(format!(
                                        "tool `{name}` is not registered"
                                    ))),
                                    blocked: false,
                                }
                            }));
                            continue;
                        };
                        let early = early_for_plan[plan.index].take();
                        let gated = approval_gated.contains_key(&plan.index);
                        let guard = plan.guard_result.clone();
                        // §F2b T1 — the per-plan extension Block reason
                        // (if a handler blocked this `ToolCall`), cloned
                        // into the `'static` future.
                        let ext_block_reason = ext_blocks.get(&plan.index).cloned();
                        // The user's answer for this call, if they were asked
                        // (a denial is the only answer that stops it).
                        let approval_denial = approval_denials.get(&plan.index).cloned();
                        // §F2b T3 — capture the runner into the `'static`
                        // future so ToolExecutionStart/End can bracket the
                        // tool run from inside `async move`.
                        let ext = extension.clone();
                        let scope = self.dispatch_scope.clone();
                        let id = plan.id.clone();
                        let name = plan.name.clone();
                        // Route B — the extension chain's terminal input
                        // (rewritten by a transform), else the plan's.
                        let input = ext_rewrites
                            .get(&plan.index)
                            .cloned()
                            .unwrap_or_else(|| plan.input.clone());
                        let index = plan.index;
                        // Iteration 4 — the per-future around snapshot (general-agent
                        // tools/execute); `Arc` clones only.
                        let around = around_handlers.clone();
                        futs.push(Box::pin(async move {
                            let blocked = guard.is_some() || ext_block_reason.is_some();
                            let result = if let Some(g) = guard {
                                // Loop-guard blocked this call — don't run
                                // the tool (the speculative task was already
                                // aborted in planning).
                                Ok(g)
                            } else if let Some(denial) = approval_denial {
                                // Approval denied in the pre-dispatch pass.
                                // Mirroring the serial arm: the answer feeds
                                // back as a permission error so the model can
                                // react, and the turn continues. Not a block —
                                // it counts toward error escalation exactly as
                                // a denied serial call does.
                                Err(ToolError::permission_denied(denial))
                            } else if let Some(reason) = ext_block_reason {
                                // §F2b T1 — an extension blocked this
                                // `ToolCall`; skip dispatch and feed back a
                                // blocked (failed) result (an intervention,
                                // not an execution failure — does not count
                                // toward the error-escalation halt).
                                Ok(ToolResult::error(reason))
                            } else {
                                // Early-tool-start reuse: await the
                                // speculatively-started task if the model
                                // didn't revise the args; otherwise abort
                                // (Drop) and run fresh.
                                // §F2b T3 — ToolExecutionStart/End bracket
                                // the actual tool run (mirrors the serial arm).
                                if let Some(runner) = &ext {
                                    let _ = runner
                                        .emit_scoped(scope.clone(),
                                            codesmith_agent::extension::ExtensionEvent::ToolExecutionStart,
                                        )
                                        .await;
                                }
                                // Iteration 4 — the around chain wraps the
                                // dispatch terminal (early reuse or a fresh
                                // run), outermost-first; an empty chain
                                // awaits the terminal directly
                                // (no-extension parity).
                                let call = ToolCallEvent {
                                    id: id.clone(),
                                    name: name.clone(),
                                    input: input.clone(),
                                };
                                let terminal_name = name.clone();
                                let terminal_input = input.clone();
                                let terminal: ToolCallNext = Box::pin(async move {
                                    match early {
                                        // Reuse only when the call was never
                                        // approval-gated: a speculative result
                                        // computed before the user's answer
                                        // must not stand in for the approved
                                        // run (mirrors the serial arm).
                                        Some(mut early)
                                            if !gated
                                                && early.name == terminal_name
                                                && early.input == terminal_input =>
                                        {
                                            let handle = early
                                                .handle
                                                .take()
                                                .expect("handle present until consumed");
                                            match handle.await {
                                                Ok(result) => result,
                                                Err(join_err) => Err(ToolError::execution_failed(
                                                    format!(
                                                        "Early tool execution task failed: {join_err}"
                                                    ),
                                                )),
                                            }
                                        }
                                        Some(_) => {
                                            // Args revised after the block closed
                                            // — the dropped `EarlyToolTask` (Drop
                                            // aborts) cleans up the orphaned task.
                                            tool.run(terminal_input.clone()).await
                                        }
                                        None => tool.run(terminal_input.clone()).await,
                                    }
                                });
                                let r = if around.is_empty() {
                                    terminal.await
                                } else {
                                    wrap_tool_dispatch(&around, call, terminal).await
                                };
                                if let Some(runner) = &ext {
                                    let _ = runner
                                        .emit_scoped(scope.clone(),
                                            codesmith_agent::extension::ExtensionEvent::ToolExecutionEnd,
                                        )
                                        .await;
                                }
                                r
                            };
                            DispatchedTool {
                                index,
                                id,
                                name,
                                input,
                                result,
                                blocked,
                            }
                        }));
                    }
                    // Index-preserving drain — completion order is
                    // irrelevant; each outcome is written at its `index`.
                    while let Some(outcome) = futs.next().await {
                        let index = outcome.index;
                        outcomes[index] = Some(outcome);
                    }
                    // `on_tool_end` in reverse index order (LIFO pop).
                    // §F2b T1 — honor `Transform` at `ToolResult`: emit
                    // BEFORE `on_tool_end` so the callback + downstream
                    // transcript see the (possibly transformed) result, and
                    // write the final result back into `outcomes` so Phase-4
                    // pushes the transformed (not original) `ToolResult`.
                    for plan in batch_plans.iter().rev() {
                        let original_result = outcomes[plan.index]
                            .as_ref()
                            .expect("outcome populated by the FuturesUnordered drain")
                            .result
                            .clone();
                        let final_result = if let Some(runner) = &extension {
                            let out = runner
                                .emit_scoped(
                                    self.dispatch_scope.clone(),
                                    codesmith_agent::extension::ExtensionEvent::ToolResult(
                                        codesmith_agent::extension::ToolResultEvent {
                                            id: plan.id.clone(),
                                            name: plan.name.clone(),
                                            result: original_result.clone(),
                                        },
                                    ),
                                )
                                .await;
                            match out.event {
                                codesmith_agent::extension::ExtensionEvent::ToolResult(tr) => {
                                    tr.result
                                }
                                // Out-of-place transform (the terminal
                                // event is not `ToolResult`) → Continue.
                                _ => original_result,
                            }
                        } else {
                            original_result
                        };
                        callback.on_tool_end(&plan.name, &final_result).await;
                        outcomes[plan.index]
                            .as_mut()
                            .expect("outcome populated by the FuturesUnordered drain")
                            .result = final_result;
                    }
                }
                ToolExecutionBatch::Serial(plan) => {
                    let idx = plan.index;
                    // §F2b T1 — honor `Block` at `ToolCall` (serial arm):
                    // capture the block reason, then skip approval/`tool.run`
                    // below (mirrors the loop-guard blocked path — a failed
                    // result, not an execution error). Route B (pipeline
                    // refinement) — the seam is also transform-capable: a
                    // rewritten `input` replaces the call's input for
                    // approval + execution (what runs is what was gated).
                    let mut ext_input: Option<serde_json::Value> = None;
                    // Iteration 4 — an `Ask` at this seam forces the approval
                    // gate below (fail-closed when no channel is attached).
                    let mut ext_ask: Option<String> = None;
                    let ext_blocked_reason: Option<String> = if let Some(runner) = &extension {
                        let out = runner
                            .emit_scoped(
                                self.dispatch_scope.clone(),
                                codesmith_agent::extension::ExtensionEvent::ToolCall(
                                    codesmith_agent::extension::ToolCallEvent {
                                        id: plan.id.clone(),
                                        name: plan.name.clone(),
                                        input: plan.input.clone(),
                                    },
                                ),
                            )
                            .await;
                        if let codesmith_agent::extension::HandlerOutcome::Block { reason } =
                            out.outcome
                        {
                            Some(reason)
                        } else {
                            if let codesmith_agent::extension::HandlerOutcome::Ask { reason } =
                                out.outcome
                            {
                                ext_ask = Some(reason);
                            }
                            if let codesmith_agent::extension::ExtensionEvent::ToolCall(e) =
                                out.event
                                && e.input != plan.input
                            {
                                tracing::info!(
                                    target: "codesmith_extensions",
                                    "tool-call input rewritten by extension: {} ({})",
                                    plan.name,
                                    plan.id
                                );
                                ext_input = Some(e.input);
                            }
                            None
                        }
                    } else {
                        None
                    };
                    let run_input = ext_input.unwrap_or_else(|| plan.input.clone());
                    // `on_tool_start` fires with the input that will actually
                    // run (post-rewrite) so hooks and audit records agree
                    // with the executed call.
                    callback
                        .on_tool_start(&plan.id, &plan.name, &run_input)
                        .await;
                    // approval gate: a tool that requires approval is gated
                    // behind the decision channel; denied ⇒ the tool never
                    // runs and a `permission_denied` error is fed back so the
                    // model can react (turn continues). Order: loop-guard
                    // first (matches production), then approval, then
                    // early-start reuse.
                    let (result, blocked) = if let Some(guard) = &plan.guard_result {
                        (Ok(guard.clone()), true)
                    } else if let Some(reason) = ext_blocked_reason {
                        // §F2b T1 — extension blocked this `ToolCall`; skip
                        // approval/`tool.run` and feed back a blocked result.
                        (Ok(ToolResult::error(reason)), true)
                    } else {
                        // §F2b T3 — ToolExecutionStart/End bracket the
                        // serial dispatch (approval + run).
                        if let Some(runner) = &extension {
                            let _ = runner
                                .emit_scoped(
                                    self.dispatch_scope.clone(),
                                    codesmith_agent::extension::ExtensionEvent::ToolExecutionStart,
                                )
                                .await;
                        }
                        // Iteration 4 — the around chain (general-agent tools/execute)
                        // wraps the serial dispatch terminal: the approval
                        // gate + run, i.e. the whole execution transaction (a
                        // veto skips the question too). An `Ask` forces the
                        // gate inside the terminal (fail-closed on a missing
                        // channel); an empty chain awaits the terminal
                        // directly (no-extension parity).
                        let tool = tool_for_plan[idx].clone();
                        let early = early_for_plan[idx].take();
                        let ext_ask = ext_ask.clone();
                        let run_input_terminal = run_input.clone();
                        // Borrow `plan` for the terminal: `async move`
                        // otherwise moves the used field paths, and the
                        // `call`/`DispatchedTool` constructions after the
                        // block still read them.
                        let plan = &plan;
                        let terminal: ToolCallNext = Box::pin(async move {
                            // `request_user_input` is answered by the host, not
                            // by its (error-only) tool body: emit the question,
                            // wait for the answer, validate it. The batch
                            // classifier keeps interactive calls serial, so this
                            // is the only dispatch path for it.
                            if plan.name == crate::engine::tool_catalog::REQUEST_USER_INPUT_NAME {
                                return self
                                    .request_user_input(&plan.id, &run_input_terminal)
                                    .await;
                            }
                            match tool {
                                Some(tool) => {
                                    let approval = match &ext_ask {
                                        Some(reason) => {
                                            self.request_approval_forced(
                                                &plan.id,
                                                &plan.name,
                                                &run_input_terminal,
                                                &tool,
                                                intent_summary,
                                                reason,
                                            )
                                            .await
                                        }
                                        None => {
                                            self.request_approval(
                                                &plan.id,
                                                &plan.name,
                                                &run_input_terminal,
                                                &tool,
                                                intent_summary,
                                            )
                                            .await
                                        }
                                    };
                                    let run = match approval {
                                        Ok(elevation) => {
                                            if let (Some(policy), Some(dispatcher)) =
                                                (&elevation, self.tool_dispatcher.as_ref())
                                            {
                                                // An approved one-shot sandbox
                                                // escalation re-dispatches through
                                                // the dispatcher's override
                                                // wire-in — the single path that
                                                // can apply a wider policy (the
                                                // registry rejects non-widening
                                                // overrides there). Final: the
                                                // escalated run is not asked
                                                // about again below.
                                                return match serde_json::to_value(policy) {
                                                    Ok(override_value) => {
                                                        dispatcher
                                                            .execute(
                                                                &plan.name,
                                                                run_input_terminal.clone(),
                                                                Some(override_value),
                                                            )
                                                            .await
                                                    }
                                                    Err(err) => {
                                                        Err(ToolError::execution_failed(format!(
                                                            "sandbox override serialization failed: {err}"
                                                        )))
                                                    }
                                                };
                                            } else {
                                                // Plain approval (or an elevation
                                                // with no dispatcher attached —
                                                // the override cannot thread in,
                                                // so the fixed context runs).
                                                //
                                                // Early-tool-start reuse (same shape
                                                // as the parallel arm, but sequential).
                                                // A call that needed approval never
                                                // reuses the speculative result: it was
                                                // produced before the user's answer —
                                                // for an approved path, before the
                                                // grant existed, so it could only fail.
                                                // Aborting it (Drop) and running fresh
                                                // is the point of the approval.
                                                match early {
                                                    Some(mut early)
                                                        if !plan.approval_required
                                                            && early.name == plan.name
                                                            && early.input
                                                                == run_input_terminal =>
                                                    {
                                                        let handle = early.handle.take().expect(
                                                            "handle present until consumed",
                                                        );
                                                        match handle.await {
                                                            Ok(result) => result,
                                                            Err(join_err) => {
                                                                Err(ToolError::execution_failed(
                                                                    format!(
                                                                        "Early tool execution task failed: {join_err}"
                                                                    ),
                                                                ))
                                                            }
                                                        }
                                                    }
                                                    Some(_) => {
                                                        // Args revised after the block
                                                        // closed — can't reuse; the
                                                        // dropped `EarlyToolTask` (Drop
                                                        // aborts) cleans up the orphaned
                                                        // speculative task.
                                                        tool.run(run_input_terminal.clone()).await
                                                    }
                                                    None => {
                                                        tool.run(run_input_terminal.clone()).await
                                                    }
                                                }
                                            }
                                        }
                                        Err(denial) => {
                                            // Approval denied — the owned
                                            // speculative task drops + aborts
                                            // (defensive: early-start-safe
                                            // tools don't require approval),
                                            // and the denial feeds back so
                                            // the model can react (the turn
                                            // continues).
                                            Err(ToolError::permission_denied(denial))
                                        }
                                    };
                                    // A plain run the sandbox refused: under
                                    // auto-approve the host decides whether the
                                    // call is widened and re-run; anywhere else
                                    // this returns the result unchanged.
                                    self.request_elevation(
                                        &plan.id,
                                        &plan.name,
                                        &run_input_terminal,
                                        run,
                                    )
                                    .await
                                }
                                None => {
                                    // No tool registered — the owned
                                    // speculative task drops + aborts
                                    // (`reduce_stream` only spawns for
                                    // registered tools, so this is
                                    // defensive).
                                    Err(ToolError::NotAvailable {
                                        message: format!("no tool named '{}'", plan.name),
                                    })
                                }
                            }
                        });
                        let call = ToolCallEvent {
                            id: plan.id.clone(),
                            name: plan.name.clone(),
                            input: run_input.clone(),
                        };
                        let r = if around_handlers.is_empty() {
                            terminal.await
                        } else {
                            wrap_tool_dispatch(&around_handlers, call, terminal).await
                        };
                        // §F2b T3 — ToolExecutionEnd brackets the
                        // serial dispatch.
                        if let Some(runner) = &extension {
                            let _ = runner
                                .emit_scoped(
                                    self.dispatch_scope.clone(),
                                    codesmith_agent::extension::ExtensionEvent::ToolExecutionEnd,
                                )
                                .await;
                        }
                        (r, false)
                    };
                    // §F2b T1 — honor `Transform` at `ToolResult`: emit
                    // BEFORE `on_tool_end` so the callback + downstream
                    // transcript see the (possibly transformed) result;
                    // write the final result into `outcomes` so Phase-4
                    // pushes the transformed `ToolResult`.
                    let final_result = if let Some(runner) = &extension {
                        let out = runner
                            .emit_scoped(
                                self.dispatch_scope.clone(),
                                codesmith_agent::extension::ExtensionEvent::ToolResult(
                                    codesmith_agent::extension::ToolResultEvent {
                                        id: plan.id.clone(),
                                        name: plan.name.clone(),
                                        result: result.clone(),
                                    },
                                ),
                            )
                            .await;
                        match out.event {
                            codesmith_agent::extension::ExtensionEvent::ToolResult(tr) => tr.result,
                            // Out-of-place transform → Continue.
                            _ => result,
                        }
                    } else {
                        result
                    };
                    callback.on_tool_end(&plan.name, &final_result).await;
                    outcomes[idx] = Some(DispatchedTool {
                        index: idx,
                        id: plan.id.clone(),
                        name: plan.name.clone(),
                        // The executed input (possibly extension-rewritten) —
                        // the persisted record must agree with what ran
                        // (model-visible means logged); mirrors the parallel
                        // arm's captured `input`.
                        input: run_input.clone(),
                        result: final_result,
                        blocked,
                    });
                }
            }
        }

        // --- Phase 4: post-batch processing (sequential, index order).
        // `record_outcome` / LSP collect / read-file observe /
        // error-escalation / push `ToolResult` are deferred to here so they
        // run after every concurrent batch has drained — behavior-preserving
        // w.r.t. the prior sequential loop (the loop-guard's failure halt is
        // checked at the (4) seam below, after the tool loop, so deferring
        // `record_outcome` to this pass does not change the halt decision).
        let mut ordered: Vec<DispatchedTool> = outcomes
            .into_iter()
            .map(|o| o.expect("every plan slot filled by the batch dispatch"))
            .collect();
        for o in &mut ordered {
            let blocked = o.blocked;
            // loop-guard: track consecutive failures of this tool (warn at
            // 3, halt at 8). A guard-blocked call records no outcome — it
            // is an intervention, not an execution, so it doesn't count
            // toward the failure halt.
            if !blocked {
                let success = o.result.as_ref().map(|r| r.success).unwrap_or(false);
                match loop_guard.record_outcome(&o.name, success) {
                    OutcomeDecision::Continue => {}
                    OutcomeDecision::Warn(message) => {
                        tracing::warn!("{}", message);
                        self.emit_status(message).await;
                    }
                    OutcomeDecision::Halt(message) => {
                        loop_guard_halt.get_or_insert(message);
                    }
                }
            }

            // (3) per-tool seam — loop-guard (absorbed); ✅ LSP post-edit
            // collect (only on a successful, non-blocked edit — mirrors
            // production `output.success && tool_was_executed`); ✅ read_file
            // observe (records the compacted/sanitized output into
            // `recent_read_files` for post-compaction reinject); ✅ parallel
            // dispatch (slice 40 §E — post-batch).
            if !blocked {
                if let Ok(r) = &o.result {
                    if r.success {
                        self.collect_lsp_diagnostics(&o.name, &o.input).await;
                        self.record_read_file_result(&o.name, &o.input, r);
                        // The approved plan ends a Plan turn. Decided here —
                        // the one place a finished result is in hand — and
                        // consumed at the (4) seam, where the loop can return
                        // `StopReason::PlanApproved` instead of asking the
                        // model for a step in a toolset that has no write
                        // tools. `blocked` calls never reach this (a guard
                        // intervention is not an approval), and a refusal is
                        // an `Err` (the `[r]` revise loop).
                        if should_stop_after_plan_tool(self.turn_mode, &o.name, &o.result) {
                            plan_approved = true;
                        }
                    }
                } else if let Err(e) = &o.result {
                    // Error-escalation tracking (slice 34 §E): categorize a
                    // dispatch error via the shared taxonomy (the retired
                    // `handle_deepseek_turn`). Only `Err(ToolError)` counts —
                    // `Ok(ToolResult { success: false })` is a failed result,
                    // not a dispatch error (faithful to production).
                    let envelope: ErrorEnvelope = e.clone().into();
                    *step_error_count += 1;
                    step_error_envelopes.push(envelope);
                }
            }

            // P3-8 replay cost bound: record the executed duration (when
            // the tool reports one in metadata) keyed by tool-call id.
            // This is the single chokepoint where a result enters the
            // transcript, and the persisted block carries only rendered
            // content — the post-turn claim verifier cannot recover the
            // duration any other way.
            if let Some(durations) = &self.tool_durations
                && let Ok(r) = &o.result
                && let Some(ms) = r
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("duration_ms"))
                    .and_then(serde_json::Value::as_u64)
            {
                // Advisory replay metadata: a poisoned lock must not take
                // every later tool result down with the original panic.
                durations
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(o.id.clone(), ms);
            }
            // Round-4 TODO-44: spill an oversized successful result before it
            // enters the transcript — the engine-side call the §E refactor
            // dropped and `truncate.rs` had kept promising. Runs after
            // read-file observe / duration recording (they see the original
            // result) and before the content is pushed, so the model receives
            // a bounded head plus a retrieval pointer while the full body
            // lands on disk (`tool_outputs/<tool-id>.txt`, plus a session
            // artifact when a session id was threaded in at construction —
            // see `with_session_id`). Error results and sub-threshold results
            // are untouched; a disk failure degrades to passing the original
            // content through (never fails the tool call). Not a substitute
            // for the `large_output_router`: the router summarizes inside
            // tool execution (workshop-gated) and consumes the oversized
            // body, while spillover runs engine-side afterwards on whatever
            // the tool returned and preserves the original bytes.
            let spillable = matches!(&o.result, Ok(r) if r.success);
            // The result is moved out for the spill and put back below (the
            // stand-in only exists while the blocking task runs).
            if spillable
                && let Ok(mut r) =
                    std::mem::replace(&mut o.result, Ok(ToolResult::error("result spilled")))
            {
                // The spill writes and fsyncs the whole body (twice, with a
                // session id): blocking work, so it runs on the blocking pool.
                // A disk failure — or a panic in that task — still degrades to
                // passing the original content through.
                let original = r.clone();
                let (id, name, session_id) =
                    (o.id.clone(), o.name.clone(), self.session_id.clone());
                let (spilled, r) = match tokio::task::spawn_blocking(move || {
                    let spilled = match session_id.as_deref() {
                        Some(session_id) => {
                            codesmith_session::spillover::apply_spillover_with_artifact(
                                &mut r, &id, &name, session_id,
                            )
                        }
                        None => codesmith_session::spillover::apply_spillover(&mut r, &id),
                    };
                    (spilled, r)
                })
                .await
                {
                    Ok(spilled) => spilled,
                    Err(_join_err) => (None, original),
                };
                o.result = Ok(r);
                if let Some(path) = spilled {
                    tracing::info!(
                        target: "spillover",
                        tool = %o.name,
                        id = %o.id,
                        path = %path.display(),
                        "oversized tool result spilled at the transcript chokepoint"
                    );
                }
            }
            let (content_str, is_error) = match &o.result {
                Ok(r) => (
                    // P1-4: provenance delimiter for external-network tool
                    // results. Applied here — the single chokepoint where a
                    // tool result enters the model-facing transcript — so
                    // every downstream path (history, compaction, UI) sees
                    // the wrapped form. Append-only: existing history is
                    // never rewritten, and the source label is byte-stable,
                    // so the KV prefix-cache discipline is untouched. Local
                    // tools pass through unchanged.
                    codesmith_sandbox::sanitization::wrap_external_tool_content(
                        &o.name, &o.input, &r.content,
                    ),
                    !r.success,
                ),
                Err(e) => (format!("Error: {e}"), true),
            };
            history.push(Message {
                role: "user".to_string(),
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: o.id.clone(),
                    content: content_str,
                    is_error: Some(is_error),
                    content_blocks: None,
                }],
            });
        }

        // Abort any speculatively-started tasks that weren't consumed by
        // the tool loop (e.g. a tool block completed during streaming but
        // didn't survive into the parsed `tool_uses`, or an args-mismatch
        // path left an orphaned task). `Drop` on each `EarlyToolTask`
        // aborts the spawned task. In normal operation every spawned task
        // is consumed or aborted within the loop, so this is defensive.
        early_tasks.clear();

        ToolBatchOutcome {
            loop_guard_halt,
            plan_approved,
        }
    }
}
