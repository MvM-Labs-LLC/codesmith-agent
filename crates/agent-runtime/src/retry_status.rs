//! Process-wide retry-state surface (#499).
//!
//! The engine's transparent stream-retry loop (`engine::turn/stream`)
//! times its waits and knows the error category. This module lets a host
//! UI observe that state — `start`, `succeeded`, and `failed` flip a
//! global `RetryState` that a status panel reads each frame through
//! [`snapshot`].
//!
//! Why a process-wide global: the user-facing REPL runs as one engine
//! per process, and the only retry state worth surfacing is the one the
//! user is staring at. If a future feature ever needs per-engine retry
//! surfaces, swap this for an `Arc<RwLock<...>>` carried on the
//! `EngineHandle`; the public API stays the same.
//!
//! # Known limitations
//!
//! - Nothing reads the surface today: the footer that called
//!   [`snapshot`] left with the ratatui TUI (v0.10.0), so the module is
//!   write-only until a host wires up a reader.
//! - "Foreground only" is not enforced. The mutators sit in the one retry
//!   loop that main turns and in-process sub-agent turns both run, so the
//!   global reflects whichever turn retried last. A reader has to gate on
//!   the main-turn shape before rendering, or a background sub-agent's
//!   retry shows up as the foreground's own.
//! - The tests live in `tests/retry_status.rs`, in a process of their own.
//!   In this crate's unit-test binary every test that drives a failing
//!   model stream writes this global through production code, and a write
//!   landing between a test's setter and its `snapshot()` flips the
//!   assertion. Keep them there.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// One in-flight retry attempt. `deadline` is the wall-clock time the
/// next request will fire — the UI subtracts `Instant::now()` from it
/// to render a live countdown.
#[derive(Debug, Clone)]
pub struct RetryBanner {
    /// 1-indexed retry attempt number (the first retry is attempt 1).
    pub attempt: u32,
    /// Time at which the next request will be sent.
    pub deadline: Instant,
    /// Short human-readable reason ("rate limited", "server error", …).
    pub reason: String,
}

/// Snapshot of the retry surface for the UI to render.
#[derive(Debug, Clone, Default)]
pub enum RetryState {
    /// No retry in flight. Banner hidden.
    #[default]
    Idle,
    /// A request is sleeping before retrying. Show countdown banner.
    Active(RetryBanner),
    /// All retries exhausted; show failure row until the next turn
    /// starts. `since` records when the row was set so a future polish
    /// pass can age it out automatically; today the engine clears it on
    /// `TurnStarted`.
    Failed {
        reason: String,
        #[allow(dead_code)]
        since: Instant,
    },
}

impl RetryState {
    /// Wall-clock seconds remaining on the active banner, or `None` if
    /// not active. Saturates at zero — the renderer should treat any
    /// negative remaining as "firing now".
    #[must_use]
    pub fn seconds_remaining(&self) -> Option<u64> {
        match self {
            Self::Active(banner) => Some(
                banner
                    .deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs(),
            ),
            _ => None,
        }
    }
}

/// Lazy-init the cell on first read so callers don't have to initialize
/// process-wide state at boot.
fn cell() -> &'static Mutex<RetryState> {
    static STATE: OnceLock<Mutex<RetryState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(RetryState::Idle))
}

/// A banner whose deadline passed more than this long ago is stale.
/// Some call paths never emit a terminal `succeeded()`/`failed()` — the
/// user aborts mid-retry, or the rate-limit-hold reset zeroes the attempt
/// counter so the next healthy round skips the gated `succeeded()` — and
/// without self-healing the "retrying / firing now" banner lingers for
/// the rest of a healthy turn.
const STALE_ACTIVE_GRACE: Duration = Duration::from_secs(30);

/// Public read snapshot for renderers.
///
/// Poison recovery everywhere (not a silent `Err(_) => Idle`): after one
/// panic while the lock is held, the whole surface would otherwise freeze —
/// `snapshot()` lying "no retry" while a banner stays Active, and every
/// mutator no-op'ing until process restart. `RetryState` is a plain enum
/// with no panic-sensitive invariant, so recovering the guard is safe (the
/// same recovery `test_guard` below already demonstrates).
#[must_use]
pub fn snapshot() -> RetryState {
    let mut state = cell().lock().unwrap_or_else(|e| e.into_inner());
    if let RetryState::Active(banner) = &*state
        && Instant::now().saturating_duration_since(banner.deadline) > STALE_ACTIVE_GRACE
    {
        *state = RetryState::Idle;
    }
    state.clone()
}

/// Mark an in-flight retry. `attempt` is the number of the *upcoming*
/// retry (1 for the first); `delay` is how long the client will sleep
/// before firing.
///
/// # Call-site contract
///
/// The global is last-writer-wins with no chain ownership: two concurrent
/// retry chains clobber each other's state (chain B's `start` overwrites
/// chain A's countdown; B's `succeeded` erases A's still-in-flight banner
/// mid-countdown). The one call site today is reached by main turns and
/// in-process sub-agent turns alike — see the module's known limitations.
pub fn start(attempt: u32, delay: Duration, reason: impl Into<String>) {
    let now = Instant::now();
    // `Add<Duration> for Instant` panics on overflow; a bogus
    // Retry-After-derived delay must degrade, not panic.
    let deadline = now.checked_add(delay).unwrap_or(now);
    let banner = RetryBanner {
        attempt,
        deadline,
        reason: reason.into(),
    };
    *cell().lock().unwrap_or_else(|e| e.into_inner()) = RetryState::Active(banner);
}

/// Mark the retry chain as having succeeded. Hides the banner.
pub fn succeeded() {
    *cell().lock().unwrap_or_else(|e| e.into_inner()) = RetryState::Idle;
}

/// Mark the retry chain as having exhausted retries. The renderer keeps
/// the failure row until [`clear`] (typically called on `TurnStarted`).
pub fn failed(reason: impl Into<String>) {
    *cell().lock().unwrap_or_else(|e| e.into_inner()) = RetryState::Failed {
        reason: reason.into(),
        since: Instant::now(),
    };
}

/// Reset to idle. Called on `TurnStarted` so the previous turn's
/// failure row doesn't bleed into the next turn.
pub fn clear() {
    *cell().lock().unwrap_or_else(|e| e.into_inner()) = RetryState::Idle;
}
