//! The state machine of `codesmith_agent_runtime::retry_status`, in a
//! binary of its own. The module keeps one process-wide `RetryState`, and in
//! the library's unit-test binary every test that drives a failing model
//! stream writes that global through production code with no lock: a write
//! landing between a test's setter and its `snapshot()` flipped the
//! assertion. The five tests below are this binary's only writers, so one
//! guard between them is the whole serialization.

use codesmith_agent_runtime::retry_status::{
    RetryState, clear, failed, snapshot, start, succeeded,
};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Acquire the shared guard and reset the state to `Idle` before yielding
/// to the test body.
fn setup() -> MutexGuard<'static, ()> {
    static GUARD: Mutex<()> = Mutex::new(());
    let guard = GUARD.lock().unwrap_or_else(PoisonError::into_inner);
    clear();
    guard
}

#[test]
fn idle_by_default_after_clear() {
    let _g = setup();
    assert!(matches!(snapshot(), RetryState::Idle));
    assert_eq!(snapshot().seconds_remaining(), None);
}

#[test]
fn start_then_succeeded_returns_to_idle() {
    let _g = setup();
    start(1, Duration::from_secs(5), "rate limited");
    let s = snapshot();
    assert!(matches!(s, RetryState::Active(_)));
    let remaining = s.seconds_remaining().unwrap();
    assert!(remaining <= 5, "{remaining}");
    succeeded();
    assert!(matches!(snapshot(), RetryState::Idle));
}

#[test]
fn failed_persists_until_clear() {
    let _g = setup();
    failed("upstream 500");
    let s = snapshot();
    assert!(matches!(s, RetryState::Failed { .. }));
    if let RetryState::Failed { reason, .. } = s {
        assert_eq!(reason, "upstream 500");
    } else {
        panic!("expected Failed");
    }
    clear();
    assert!(matches!(snapshot(), RetryState::Idle));
}

#[test]
fn deadline_in_past_yields_zero_remaining() {
    let _g = setup();
    // A zero delay puts the deadline at "now", already due by the time
    // anything reads it: `start` takes no negative delay, and the cell the
    // old unit test planted a past deadline in is private to the module.
    start(2, Duration::ZERO, "test");
    assert_eq!(snapshot().seconds_remaining(), Some(0));
    clear();
}

#[test]
fn start_with_huge_delay_degrades_instead_of_panicking() {
    // `Instant::now() + Duration` panics on overflow; a bogus
    // Retry-After-derived delay must clamp, not crash the caller.
    let _g = setup();
    start(1, Duration::from_secs(u64::MAX), "rate limited");
    let s = snapshot();
    assert!(matches!(s, RetryState::Active(_)), "{s:?}");
    // Clamped deadline is "now or already due" — never negative.
    assert!(s.seconds_remaining() <= Some(1));
    clear();
}
