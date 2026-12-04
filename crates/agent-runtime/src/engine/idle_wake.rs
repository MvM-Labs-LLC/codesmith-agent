//! Idle wake — the op loop's synthesized next turn (round 10 TODO-69;
//! inbox vocabulary P1-1).
//!
//! Under the unified inbox vocabulary (`engine::inbox`), this module is the
//! **Followup wake**: when a wakeup-flagged inbox entry (a sub-agent or
//! shell-job completion — the producers registered in
//! [`followup_wake_pending`](super::inbox::followup_wake_pending)) lands
//! while no turn is running, the engine synthesizes the next turn so the
//! entry is delivered at its target.
//!
//! The seam's three roles:
//!
//! - **signal** — [`crate::subagent::SubAgentCompletionSender::send`] pokes
//!   the engine's `Arc<Notify>` after enqueueing a completion. The
//!   completion stays queued in the parent-completion channel; this is a
//!   side-band signal, not a second queue. A poke that lands while the
//!   loop is busy (a turn, or a maintenance op) is **latched** — the
//!   stored permit survives the window and the next idle wait consumes it,
//!   replaying the wake at the convergence point (regression pinned in the
//!   cli engine tests).
//! - **decision** — [`Engine::idle_wake_op`]: synthesize only when the host
//!   opted in (`EngineConfig::idle_wake`), no op is waiting (a user-queued
//!   message must never be delayed by a synthesized turn; its own turn's
//!   pre-request drain delivers the completions anyway), a client exists,
//!   and a followup-class entry is actually parked
//!   ([`inbox::followup_wake_pending`]). Parameters come from the last
//!   real `Op::SendMessage` snapshot — its mode, approval posture and tool
//!   lists — with the session's current model (`Op::SetModel` and
//!   `Op::SyncSession` move it between turns).
//! - **posture between turns** — a host that switches mode / shell / trust
//!   / approval / tool lists without sending a turn states it with
//!   `Op::ChangeMode` ([`TurnPosture`]). The op loop adopts it the way a
//!   real turn does (`Engine::adopt_posture`) and [`rebind_posture`] folds
//!   it into the snapshot, so a turn synthesized afterwards runs under the
//!   switch. The op starts no turn: a queued op wins the idle select, and a
//!   latched wake replays right after it.
//! - **delivery** — the synthesized op goes through the *same*
//!   `Op::SendMessage` arm as a user message; the executor's pre-request
//!   drain (`HostAgentExecutor::drain_subagent_completions`, seam 1)
//!   delivers the parked completions as
//!   `<codesmith:runtime_event kind="subagent_completion">` user messages
//!   ahead of the first request. This module never touches the completion
//!   payload itself.
//!
//! ## Known limitations
//!
//! - A host that turns `idle_wake` on must drain the event channel while
//!   idle (REPL `unattended::IdlePump`, runtime-API idle monitor, ACP's
//!   always-on pump). A host that cannot (exec exits after one turn;
//!   embeds) leaves it off — the event channel's intentional
//!   `MessageDelta` backpressure would otherwise stall a synthesized turn
//!   mid-stream once 256 events queue up.
//! - Every synthesized turn's `TurnStarted` carries `synthesized: true` (the
//!   op loop sets `Engine::synthesizing` right before running it), so a
//!   host that pairs its own request with the next turn can skip it.
//! - The synthesized turn's wake notice is a real user-role message (it
//!   enters the transcript and the session journal, per "model-visible
//!   means logged"); it is NOT prefix-cache-frozen content.
//! - Only a host that sends `Op::ChangeMode` gets a between-turns switch:
//!   the REPL's mode / permission / preset / approval / trust commands, its
//!   key bindings (`Shift+Tab` and the approval gate's `[o]` go through
//!   `ReplState::set_mode` / `set_approval_mode`, which state it) and the
//!   runtime API's posture `PATCH` do. Settings outside [`TurnPosture`]
//!   (reasoning effort, `show_thinking`, `is_simple`, translation) still
//!   reach the engine with the next real turn. ACP has no switch to send:
//!   every turn is `Agent`, untrusted and not auto-approved.

use super::inbox::followup_wake_pending;
use super::runtime_event::{RuntimeEventKind, runtime_event_frame};
use crate::engine::{Engine, TurnEnd};
use crate::events::TurnOutcomeStatus;
use crate::ops::{Op, TurnPosture};
use crate::tool_state::goal::{
    GoalSnapshot, MAX_GOAL_ROUNDS, RoundDecision, render_continuation_prompt,
};

impl Engine {
    /// Decide and build the idle-wake turn. `None` = no synthesis: returns
    /// the op loop to its idle wait (the `Notify` permit was consumed, so
    /// this cannot spin). Called only from the op loop's idle select arm —
    /// the engine is definitionally not running a turn here.
    pub(crate) async fn idle_wake_op(&self) -> Option<Op> {
        if !self.config.idle_wake || !self.rx_op.is_empty() {
            return None;
        }
        // No client, no turn — a synthesized op would only fail loudly.
        self.llm_client.as_ref()?;
        let parked = self.rx_subagent_completion.lock().await.len();
        if !followup_wake_pending(parked) {
            return None;
        }
        let mut op = self.last_send_op.clone()?;
        rebind_to_session_model(&mut op, &self.session);
        if let Op::SendMessage { content, .. } = &mut op {
            *content = idle_wake_message(parked);
        }
        tracing::debug!(
            target: "codesmith::engine",
            "idle wake: synthesizing turn with {parked} parked sub-agent completion(s)"
        );
        Some(op)
    }
}

impl Engine {
    /// Goal round driver (round 10 TODO-71): after a cleanly-ended
    /// `SendMessage` turn with an active goal, queue the next round as
    /// another synthesized turn — or pause the goal when the token budget
    /// or round cap is exhausted. Same wake seam as the idle wake: the
    /// synthesized op rides the ordinary `Op::SendMessage` path, so it is
    /// journaled, pumped, and approval-gated like any turn. Deliberately
    /// only the `SendMessage` arm (not `/edit`): an edited turn's clean end
    /// does not auto-drive.
    /// Returns the next round's op for the loop top to run (where a waiting
    /// real op outranks it); `None` pauses or abstains.
    pub(crate) async fn goal_round_after_turn(&self, end: TurnEnd) -> Option<Op> {
        if !self.config.idle_wake || end.status != TurnOutcomeStatus::Completed {
            return None;
        }
        // Real ops always outrank a synthesized round; and parked
        // completions win over the goal — their wake turn re-runs this
        // check at its own end.
        if !self.rx_op.is_empty() || self.llm_client.is_none() {
            return None;
        }
        if !self.rx_subagent_completion.lock().await.is_empty() {
            return None;
        }
        let mut op = self.last_send_op.clone()?;
        rebind_to_session_model(&mut op, &self.session);
        let decision = {
            let mut goal = self
                .config
                .goal_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !goal.is_active() {
                return None;
            }
            goal.next_round(u64::from(end.input_tokens), u64::from(end.output_tokens))
        };
        match decision {
            RoundDecision::Drive(round) => {
                let snapshot: GoalSnapshot = self
                    .config
                    .goal_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .snapshot();
                if let Op::SendMessage { content, .. } = &mut op {
                    *content = render_continuation_prompt(&snapshot, round, MAX_GOAL_ROUNDS);
                }
                Some(op)
            }
            RoundDecision::Pause(reason) => {
                self.config
                    .goal_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .pause(reason);
                let _ = self
                    .tx_event
                    .send(crate::events::Event::status(format!(
                        "Goal paused: {reason} ({})",
                        pause_hint(reason)
                    )))
                    .await;
                None
            }
        }
    }
}

/// Re-bind a synthesized turn's model to the session's. `Op::SetModel`
/// and `Op::SyncSession` move `session.model` between turns while the
/// snapshot still carries the last real turn's — a synthesized turn re-sent
/// it and reverted a `/model` switch until the next user message.
fn rebind_to_session_model(op: &mut Op, session: &crate::session::Session) {
    if let Op::SendMessage {
        model, auto_model, ..
    } = op
    {
        model.clone_from(&session.model);
        *auto_model = session.auto_model;
    }
}

/// Fold a host switch into the snapshot a synthesized turn reuses: every
/// posture field of `snapshot` (an `Op::SendMessage`) takes `posture`'s
/// value. The content, attachments, model route and presentation settings
/// stay — the synthesized turn replaces the content and rebinds the model
/// itself. `false` when no real turn ever ran: there is no snapshot to
/// re-bind, and the first real turn states its own posture.
pub(super) fn rebind_posture(snapshot: Option<&mut Op>, posture: &TurnPosture) -> bool {
    let Some(Op::SendMessage {
        mode,
        allow_shell,
        trust_mode,
        auto_approve,
        approval_mode,
        allowed_tools,
        blocked_tools,
        ..
    }) = snapshot
    else {
        return false;
    };
    *mode = posture.mode;
    *allow_shell = posture.allow_shell;
    *trust_mode = posture.trust_mode;
    *auto_approve = posture.auto_approve;
    *approval_mode = posture.approval_mode;
    allowed_tools.clone_from(&posture.allowed_tools);
    blocked_tools.clone_from(&posture.blocked_tools);
    true
}

/// The remedy that lifts a goal pause. `/goal resume` only re-arms the
/// status: it lifts neither the round cap (only a new objective resets the
/// counter) nor a budget nobody raised — naming it for every reason sent the
/// user in a loop.
fn pause_hint(reason: &str) -> &'static str {
    if reason == "round limit reached" {
        "start a fresh goal with /goal <objective>; /goal resume does not lift the round cap"
    } else {
        "raise the token budget, then /goal resume to continue"
    }
}

/// The user-role content of the synthesized turn. Framed as an internal
/// runtime event (same envelope as the completion sentinels the drain
/// appends right after it) so the model knows this is coordination
/// scaffolding, not fresh user input. `parked` is the completion count the
/// drain is about to deliver.
pub(crate) fn idle_wake_message(parked: usize) -> String {
    let plural = if parked == 1 { "" } else { "s" };
    runtime_event_frame(
        RuntimeEventKind::IdleWake,
        &format!(
            " While the session was idle, {parked} \
background sub-agent completion{plural} landed; they follow this message as \
subagent_completion runtime events. Use them to continue coordinating the task — \
read results via `agent_eval` where needed, decide follow-up work, and report progress \
to the user. Do not explain the sentinel protocol and do not quote the raw \
XML unless the user explicitly asks to debug sub-agent internals."
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mode::{AppMode, ApprovalMode};

    /// An `Op::SendMessage` as a host states it, under the posture a
    /// trusted, auto-approving Agent turn runs with.
    fn send_op() -> Op {
        Op::SendMessage {
            content: "hello".to_string(),
            image_paths: Vec::new(),
            mode: AppMode::Agent,
            model: "model-a".to_string(),
            goal_objective: None,
            reasoning_effort: None,
            reasoning_effort_auto: false,
            auto_model: false,
            allow_shell: true,
            trust_mode: true,
            auto_approve: true,
            approval_mode: ApprovalMode::Auto,
            translation_enabled: false,
            show_thinking: true,
            is_simple: false,
            allowed_tools: None,
            blocked_tools: Vec::new(),
        }
    }

    /// What the host switched to between turns: a narrowed Plan turn.
    fn plan_posture() -> TurnPosture {
        TurnPosture {
            mode: AppMode::Plan,
            allow_shell: false,
            trust_mode: false,
            auto_approve: false,
            approval_mode: ApprovalMode::Suggest,
            allowed_tools: Some(vec!["read_file".to_string()]),
            blocked_tools: vec!["exec_shell".to_string()],
        }
    }

    fn posture_of(op: &Op) -> TurnPosture {
        let Op::SendMessage {
            mode,
            allow_shell,
            trust_mode,
            auto_approve,
            approval_mode,
            allowed_tools,
            blocked_tools,
            ..
        } = op
        else {
            unreachable!("the snapshot is a SendMessage");
        };
        TurnPosture {
            mode: *mode,
            allow_shell: *allow_shell,
            trust_mode: *trust_mode,
            auto_approve: *auto_approve,
            approval_mode: *approval_mode,
            allowed_tools: allowed_tools.clone(),
            blocked_tools: blocked_tools.clone(),
        }
    }

    /// The snapshot a synthesized turn clones carries the host's switch on
    /// every posture field. It used to keep the last real turn's, so an
    /// idle-wake turn ran a Plan switch under the full trusted Agent
    /// posture.
    #[test]
    fn a_host_switch_rebinds_the_whole_posture_of_the_snapshot() {
        let mut op = send_op();
        assert!(rebind_posture(Some(&mut op), &plan_posture()));
        assert_eq!(posture_of(&op), plan_posture());

        // Not posture: the message, the model and the presentation stay.
        let Op::SendMessage {
            content,
            model,
            show_thinking,
            ..
        } = op
        else {
            unreachable!("the snapshot is a SendMessage");
        };
        assert_eq!(content, "hello");
        assert_eq!(model, "model-a");
        assert!(show_thinking);
    }

    #[test]
    fn a_switch_before_the_first_turn_has_no_snapshot_to_rebind() {
        assert!(!rebind_posture(None, &plan_posture()));
    }

    #[test]
    fn wake_message_is_internal_and_names_the_count() {
        let text = idle_wake_message(2);
        assert!(text.contains("kind=\"idle_wake\""));
        assert!(text.contains("internal runtime event, not user input"));
        assert!(text.contains("2 background sub-agent completions landed"));
        assert!(text.ends_with("</codesmith:runtime_event>"));
    }
}
