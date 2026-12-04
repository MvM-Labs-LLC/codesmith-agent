//! Unattended event pump for the idle REPL (round 10 TODO-69).
//!
//! While the main loop is blocked in the synchronous `readline`, nobody
//! reads the engine's event channel — yet the engine may be running an
//! idle-wake turn (a background sub-agent completion synthesized the next
//! turn). The channel's `MessageDelta` backpressure is intentional
//! ("ordered and lossless": a stalled consumer stalls the bridge), so an
//! unattended turn would stall the engine at 256 queued events until the
//! user types. This pump is the second reader for exactly that window.
//!
//! Ownership protocol (the channel has exactly one reader at a time):
//! - [`IdlePump::release`] before the main loop blocks in `readline` — the
//!   pump may read.
//! - [`IdlePump::hold`] before the main loop reads events itself
//!   (`pump_turn`): a `watch`-flag flip plus an awaited ack. The pump
//!   finishes the event it is handling, then acknowledges and parks — no
//!   half-processed event, no second reader. An already-held `hold` is a
//!   no-op (the pump is parked and will not re-ack).
//! - The main loop keeps pumping while `EngineHandle::turn_in_flight` —
//!   its own turn may queue behind a synthesized one, and `pump_turn`
//!   exits at the first `TurnComplete` it sees.
//!
//! ## Policy while unattended
//!
//! Interactive questions must be answered, not dropped: an approval the
//! pump consumed can never be re-shown (events are not replayable), and
//! leaving the router waiting would hang the turn until the user types.
//! The pump answers the way the headless paths (`exec`, team teammate)
//! do: approvals / path-access / elevation are **denied** (a synthesized
//! turn running under `ApprovalMode::Suggest` never asked the UI for
//! anything it may do silently; sessions running `Auto` do not ask at
//! all), `UserInputRequired` is cancelled — the tool result tells the
//! model to ask in plain text. Deny is the conservative direction: an
//! unattended turn can work around a denial, not around an approval it
//! never should have had.
//!
//! ## Known limitations
//!
//! - Prints while rustyline is editing overwrite the prompt line visually
//!   until the next keypress redraws it. Claude Code prints background
//!   notifications the same way; the typed draft itself is not lost.
//! - The pump does not update `ReplState` (loading flag, statusline,
//!   crash-recovery checkpoints) and does not persist the session
//!   snapshot — the session journal (round 9) is the durable record and
//!   recovers the transcript on load.
//! - Rendering is deliberately minimal (tool lines, assistant text,
//!   status lines); the full turn view belongs to `pump_turn`.

use colored::Colorize;
use tokio::sync::watch;

use super::state::ReplState;
use crate::core::engine::EngineHandle;
use crate::core::events::Event;
use codesmith_agent_runtime::utils::spawn_supervised;

/// Gate + pump controlling who reads `rx_event` while the REPL is at the
/// prompt. Start one per engine and keep it for the session. Always
/// constructible (`start` on a state without an engine yields a parked
/// no-op) so call sites never unwrap.
pub(crate) struct IdlePump {
    /// `true` = the main loop owns the event channel (pump parked).
    owned_tx: Option<watch::Sender<bool>>,
    /// `true` = the pump is parked. A state, not an event — see [`hold`].
    parked_rx: watch::Receiver<bool>,
}

impl IdlePump {
    /// Spawn the pump for `state`'s engine. Without an engine the pump is a
    /// no-op (the caller retries nothing — `run_repl` wires the engine
    /// before the first readline).
    pub(crate) fn start(state: &ReplState) -> Self {
        let Some(engine) = state.engine.as_ref() else {
            // No engine, no pump: the gate reads "parked", so `hold` is a
            // no-op.
            let (_owned_tx, parked_rx) = watch::channel(true);
            return Self {
                owned_tx: None,
                parked_rx,
            };
        };
        let engine = engine.clone();
        let (owned_tx, owned_rx) = watch::channel(true);
        let (parked_tx, parked_rx) = watch::channel(true);
        spawn_supervised(
            "repl-idle-pump",
            std::panic::Location::caller(),
            async move {
                run(engine, owned_rx, parked_tx).await;
            },
        );
        Self {
            owned_tx: Some(owned_tx),
            parked_rx,
        }
    }

    /// Let the pump read events (call right before blocking in `readline`).
    pub(crate) fn release(&self) {
        if let Some(owned_tx) = &self.owned_tx {
            let _ = owned_tx.send(false);
        }
    }

    /// Take the channel back from the pump: returns once the pump is
    /// parked, so the caller is the sole reader before it pumps.
    pub(crate) async fn hold(&self) {
        if let Some(owned_tx) = &self.owned_tx {
            hold(owned_tx, &self.parked_rx).await;
        }
    }
}

/// Park while the main loop owns the channel; publish `false` ("reading")
/// on the way out.
///
/// "Parked" is published on every entry. It has to be a state, not an
/// event: a release and the next `hold` that both land before the pump is
/// polled again leave it in this loop, where an ack sent only from the read
/// loop never comes — `hold` waited forever and the REPL froze at its
/// prompt. Stored as a state, the pump's parked flag releases that `hold`
/// at once.
async fn park_while_owned(
    owned_rx: &mut watch::Receiver<bool>,
    parked_tx: &watch::Sender<bool>,
) -> Result<(), watch::error::RecvError> {
    let _ = parked_tx.send(true);
    while *owned_rx.borrow_and_update() {
        owned_rx.changed().await?;
    }
    let _ = parked_tx.send(false);
    Ok(())
}

/// Ask the pump to park and return once it has.
async fn hold(owned_tx: &watch::Sender<bool>, parked_rx: &watch::Receiver<bool>) {
    if !*owned_tx.borrow() {
        let _ = owned_tx.send(true);
        let mut parked = parked_rx.clone();
        let _ = parked.wait_for(|parked| *parked).await;
    }
}

async fn run(
    engine: EngineHandle,
    mut owned_rx: watch::Receiver<bool>,
    parked_tx: watch::Sender<bool>,
) {
    loop {
        if park_while_owned(&mut owned_rx, &parked_tx).await.is_err() {
            return;
        }
        // Read events while the main loop is at the prompt.
        let mut assistant_buffer = String::new();
        loop {
            tokio::select! {
                changed = owned_rx.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    if *owned_rx.borrow_and_update() {
                        // Main loop takes over. An assistant message that
                        // is mid-flight has only been buffered so far, and
                        // the main loop's pump prints the deltas still to
                        // come: without this flush the answer appears on
                        // screen without its beginning.
                        flush_partial(&mut assistant_buffer);
                        let _ = parked_tx.send(true);
                        break;
                    }
                }
                event = async {
                    let mut rx = engine.rx_event.write().await;
                    rx.recv().await
                } => {
                    let Some(event) = event else {
                        // Engine gone: publish "parked" so a pending hold
                        // never waits on a dead pump, then stop.
                        let _ = parked_tx.send(true);
                        return;
                    };
                    handle_unattended(&engine, event, &mut assistant_buffer).await;
                }
            }
        }
    }
}

/// Print an assistant message this pump will not see completed, and hand
/// the buffer back empty.
fn flush_partial(assistant: &mut String) {
    let text = std::mem::take(assistant);
    if !text.trim().is_empty() {
        println!("\n{text}");
    }
}

/// Answer interactive requests and print a minimal view of everything else.
async fn handle_unattended(engine: &EngineHandle, event: Event, assistant: &mut String) {
    match event {
        Event::MessageDelta { content, .. } => {
            assistant.push_str(&content);
        }
        Event::MessageComplete { .. } => flush_partial(assistant),
        Event::ToolCallStarted { name, input, .. } => {
            let args = crate::tool_summary::summarize_tool_args(&input)
                .map(|summary| format!(" {summary}"))
                .unwrap_or_default();
            println!("{} {}{}", "⏺".cyan(), name.cyan(), args.dimmed());
        }
        Event::ToolCallComplete { name, result, .. } => {
            let ok = result.as_ref().map(|r| r.success).unwrap_or(false);
            let mark = if ok { "✓".green() } else { "✗".red() };
            println!("  {mark} {name}");
        }
        Event::AgentComplete { id, result } => {
            println!(
                "{} sub-agent {id} completed: {}",
                "⏺".cyan(),
                crate::tool_summary::summarize_tool_output(&result)
            );
        }
        Event::Status { message } => {
            println!("{}", format!("⏺ {message}").dimmed());
        }
        Event::TurnComplete { status, .. } => {
            println!(
                "{}",
                format!("⏺ background turn ended ({status:?})").dimmed()
            );
        }
        // Headless policy (see module docs): deny / cancel, never leave the
        // router waiting on a prompt that was consumed and cannot resurface.
        Event::ApprovalRequired { id, tool_name, .. } => {
            println!(
                "{}",
                format!(
                    "⏸ approval for {tool_name} denied (unattended) — submit any input to take over"
                )
                .yellow()
            );
            let _ = engine.deny_tool_call(id).await;
        }
        Event::PathAccessRequired { id, .. } => {
            let _ = engine.deny_tool_call(id).await;
        }
        Event::ElevationRequired {
            tool_id,
            tool_name,
            denial_reason,
            ..
        } => {
            println!(
                "{}",
                format!("⏸ sandbox denied {tool_name}: {denial_reason} (unattended)").yellow()
            );
            let _ = engine.deny_tool_call(tool_id).await;
        }
        Event::UserInputRequired { id, request } => {
            let question = request
                .questions
                .first()
                .map(|q| q.question.clone())
                .unwrap_or_default();
            println!(
                "{}",
                format!("⏸ question unanswered (unattended): {question}").yellow()
            );
            let _ = engine.cancel_user_input(id).await;
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codesmith_agent_runtime::events::TurnOutcomeStatus;

    /// P1-1 — the REPL pump-path invariant: a synthesized (idle-wake) turn's
    /// full event sequence flows through `handle_unattended` like any other
    /// turn — streamed text accumulates and prints, the turn end renders,
    /// nothing special-cases (or drops) `synthesized` turns at the prompt.
    /// The ACP side of the invariant (a synthesized turn never completes a
    /// pending client prompt) is pinned in `acp_server`'s tests.
    /// Found in the review: a message buffered by the unattended pump was
    /// dropped when the pump parked mid-message — the first half of the
    /// answer never printed. The flush hands the buffer over (empty
    /// afterwards); whitespace-only text prints nothing.
    #[test]
    fn flushing_a_partial_message_empties_the_buffer() {
        let mut assistant = String::from("the first half of an answer");
        flush_partial(&mut assistant);
        assert!(assistant.is_empty(), "the buffered text is handed over");
        let mut assistant = String::from("  \n ");
        flush_partial(&mut assistant);
        assert!(assistant.is_empty());
    }

    #[tokio::test]
    async fn synthesized_turn_sequence_flows_through_the_unattended_handler() {
        let mut mock = crate::core::engine::mock_engine_handle();
        let handle = mock.handle.clone();
        let mut assistant = String::new();
        // The exact event shape an idle-wake synthesized turn emits.
        handle_unattended(
            &handle,
            Event::TurnStarted {
                turn_id: "t1".to_string(),
                synthesized: true,
            },
            &mut assistant,
        )
        .await;
        for content in ["coordinated ", "after wake"] {
            handle_unattended(
                &handle,
                Event::MessageDelta {
                    index: 0,
                    content: content.to_string(),
                },
                &mut assistant,
            )
            .await;
        }
        assert_eq!(
            assistant, "coordinated after wake",
            "a synthesized turn's deltas accumulate"
        );
        handle_unattended(&handle, Event::MessageComplete { index: 0 }, &mut assistant).await;
        assert!(assistant.is_empty(), "complete flushed the buffer");
        handle_unattended(
            &handle,
            Event::TurnComplete {
                usage: Default::default(),
                status: TurnOutcomeStatus::Completed,
                error: None,
                tool_catalog: None,
                base_url: None,
                reported_model: None,
                failed_attempts: Vec::new(),
            },
            &mut assistant,
        )
        .await;
        // The turn end renders, and nothing special-cases the synthesized
        // turn: it is neither cancelled nor sent an op.
        assert!(
            !mock.cancel_token.is_cancelled(),
            "a synthesized turn is not cancelled"
        );
        assert!(mock.rx_op.try_recv().is_err(), "and sends the engine no op");
    }

    /// A stand-in for `run`: the real park loop and the real park-on-hold
    /// publish, with nothing to read in between — the reading arm just
    /// waits for the next ownership change.
    fn stand_in_pump() -> (
        watch::Sender<bool>,
        watch::Receiver<bool>,
        tokio::task::JoinHandle<()>,
    ) {
        let (owned_tx, mut owned_rx) = watch::channel(true);
        let (parked_tx, parked_rx) = watch::channel(true);
        let task = tokio::spawn(async move {
            loop {
                if park_while_owned(&mut owned_rx, &parked_tx).await.is_err() {
                    return;
                }
                if owned_rx.changed().await.is_err() {
                    return;
                }
                if *owned_rx.borrow_and_update() {
                    let _ = parked_tx.send(true);
                    break;
                }
            }
        });
        (owned_tx, parked_rx, task)
    }

    /// The handshake functions alone (`hold`, `park_while_owned`), with a
    /// stand-in for the reading side so the ordering can be asserted. The
    /// gate type and the real read loop are
    /// `idle_pump_reads_only_while_released_and_parks_on_hold`.
    #[tokio::test]
    async fn hold_returns_only_once_the_reading_side_is_parked() {
        let (owned_tx, parked_rx, pump_task) = stand_in_pump();

        // Release first (the main loop calls `release` before readline);
        // the pump leaves its park loop and reads. In production the
        // blocking readline is the await boundary between release and hold
        // — here one yield stands in for it.
        owned_tx.send(false).expect("release");
        tokio::task::yield_now().await;
        let probe = owned_tx.subscribe();
        assert!(!*probe.borrow());
        assert!(!*parked_rx.borrow(), "the pump published 'reading'");

        // Hold: flips the flag and returns only once the pump is parked.
        hold(&owned_tx, &parked_rx).await;
        assert!(
            *parked_rx.borrow(),
            "the pump is parked before hold returns"
        );

        // Release: reading resumes.
        owned_tx.send(false).expect("release");
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            let mut parked = parked_rx.clone();
            let _ = parked.wait_for(|parked| !*parked).await;
        })
        .await
        .expect("the pump resumes reading after release");
        pump_task.abort();
    }

    /// Found in the review: "parked" was an event — a `Notify` ack sent
    /// only from the read loop. A release and the next hold that both land
    /// before the pump is polled again (a buffered Enter: `readline`
    /// returns at once) leave it in the park loop, where no ack is ever
    /// sent: `hold` never returned, no prompt was drawn, and the session
    /// had to be killed. Parked is a state now.
    #[tokio::test]
    async fn hold_returns_for_a_release_the_pump_never_saw() {
        let (owned_tx, parked_rx, pump_task) = stand_in_pump();

        // No await between the two: the pump is not polled in between, so
        // it never leaves its park loop and never publishes "reading".
        owned_tx.send(false).expect("release");
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            hold(&owned_tx, &parked_rx),
        )
        .await
        .expect("a release the pump never saw must not hang the next hold");

        pump_task.abort();
    }

    fn test_repl_state() -> ReplState {
        let options = crate::app_state::InteractiveOptions {
            load_project_presets: false,
            model: "test-model".to_string(),
            workspace: std::env::temp_dir(),
            config_path: None,
            config_profile: None,
            allow_shell: false,
            max_subagents: 2,
            skills_dir: std::env::temp_dir(),
            memory_path: std::env::temp_dir().join("memory.md"),
            mcp_config_path: std::env::temp_dir().join("mcp.json"),
            use_memory: false,
            start_in_agent_mode: true,
            yolo: false,
            resume_session_id: None,
            initial_input: None,
        };
        ReplState::new(options, &crate::config::Config::default())
    }

    /// The next decision the engine receives on its user-input channel.
    async fn next_user_input(
        rx: &mut tokio::sync::mpsc::Receiver<crate::core::engine::UserInputDecision>,
    ) -> crate::core::engine::UserInputDecision {
        tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("the pump must answer the prompt")
            .expect("user-input channel open")
    }

    /// Take the next event the way the main loop does: the prompt's id, or
    /// `None` when the channel is empty or holds another event. A reading
    /// pump holds the receiver's lock for as long as it reads, so the lock
    /// is taken under a bound: a pump still holding it after `hold` is the
    /// defect this test reports, not a hang.
    async fn take_event(mock: &crate::core::engine::MockEngineHandle) -> Option<String> {
        let mut rx = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            mock.handle.rx_event.write(),
        )
        .await
        .expect("the pump still holds the event channel after hold() returned");
        match rx.try_recv() {
            Ok(Event::UserInputRequired { id, .. }) => Some(id),
            _ => None,
        }
    }

    /// Let a runnable pump run before a negative assertion ("the pump left
    /// the event alone"): a parked pump stays parked however long this waits.
    async fn settle() {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    /// The gate itself — `IdlePump::start`, `release`, `hold` and the real
    /// read loop — against the mock engine: who gets an event is the only
    /// honest observation of who owns the channel. While parked the pump
    /// leaves an event for the main loop; released, it takes one (the
    /// cancellation it answers with is the proof); once `hold` returns it
    /// takes none.
    #[tokio::test]
    // The env lock serializes `ReplState::new`'s settings read against the
    // tests that redirect the environment; held across awaits as in
    // `render.rs`'s plan tests.
    #[allow(clippy::await_holding_lock)]
    async fn idle_pump_reads_only_while_released_and_parks_on_hold() {
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        let mock = crate::core::engine::mock_engine_handle();
        // The mock leaves no receiver on the engine's user-input channel; a
        // live one is what makes the pump's answer observable.
        let (tx_user_input, mut rx_user_input) = tokio::sync::mpsc::channel(32);
        let mut state = test_repl_state();
        state.engine = Some(crate::core::engine::EngineHandle {
            tx_user_input,
            ..mock.handle.clone()
        });
        let pump = IdlePump::start(&state);
        let question = |id: &str| Event::UserInputRequired {
            id: id.to_string(),
            request: codesmith_agent_runtime::user_input::UserInputRequest {
                questions: Vec::new(),
            },
        };

        // Parked from the start: the main loop is the sole reader.
        mock.tx_event
            .send(question("parked"))
            .await
            .expect("event channel open");
        settle().await;
        assert_eq!(
            take_event(&mock).await.as_deref(),
            Some("parked"),
            "a parked pump leaves the event to the main loop"
        );

        // Released: the pump takes the next event — its answer is the proof.
        pump.release();
        mock.tx_event
            .send(question("released"))
            .await
            .expect("event channel open");
        let cancelled = next_user_input(&mut rx_user_input).await;
        assert!(
            matches!(
                &cancelled,
                crate::core::engine::UserInputDecision::Cancelled { id } if id == "released"
            ),
            "a released pump answers the event itself: {cancelled:?}"
        );

        // Hold: it returns only once the pump has parked, so the next event
        // stays for the main loop.
        tokio::time::timeout(std::time::Duration::from_secs(5), pump.hold())
            .await
            .expect("hold returns once the pump is parked");
        mock.tx_event
            .send(question("held"))
            .await
            .expect("event channel open");
        settle().await;
        assert_eq!(
            take_event(&mock).await.as_deref(),
            Some("held"),
            "after hold() returns the main loop is the sole reader"
        );

        // Released again: reading resumes.
        pump.release();
        mock.tx_event
            .send(question("again"))
            .await
            .expect("event channel open");
        let cancelled = next_user_input(&mut rx_user_input).await;
        assert!(
            matches!(
                &cancelled,
                crate::core::engine::UserInputDecision::Cancelled { id } if id == "again"
            ),
            "the pump reads again after release: {cancelled:?}"
        );
    }
}
