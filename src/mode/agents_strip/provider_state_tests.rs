use super::*;
use crate::agent::worker_events::{Event, Kind};

fn e(at: u64, kind: Kind, category: Option<&str>, count: Option<u32>, wait: Option<u64>) -> Event {
    Event {
        diag: Default::default(),
        at,
        kind,
        category: category.map(str::to_string),
        count,
        wait_secs: wait,
        attempt: Some(1),
    }
}

#[test]
fn failures_counts_and_cooldown_are_derived_without_provider_text() {
    let ev = [
        e(1_000, Kind::AttemptStart, None, None, None),
        e(
            2_000,
            Kind::ProviderFailure,
            Some("response interrupted or timed out"),
            Some(1),
            None,
        ),
        e(2_001, Kind::AutoContinue, None, Some(1), Some(30)),
    ];
    let s = ProviderState::from_events(&ev, 10_000).unwrap();
    assert_eq!((s.failures, s.continuations), (1, 1));
    assert_eq!(s.cooldown_until, Some(2_001 + 30_000));
    let text = s.describe(Instant::now());
    assert!(
        text.starts_with("provider unavailable · response interrupted or timed out"),
        "{text}"
    );
    assert!(
        text.contains("continuation 1") && text.contains("retry in"),
        "{text}"
    );
}

#[test]
fn a_new_attempt_and_recovery_clear_the_provider_state() {
    let failed = [
        e(1, Kind::AttemptStart, None, None, None),
        e(
            2,
            Kind::ProviderFailure,
            Some("transport error"),
            Some(1),
            None,
        ),
    ];
    assert!(ProviderState::from_events(&failed, 3).is_some());
    let restarted = [
        failed.to_vec(),
        vec![e(9, Kind::AttemptStart, None, None, None)],
    ]
    .concat();
    assert_eq!(
        ProviderState::from_events(&restarted, 10),
        None,
        "stale failures from the previous attempt"
    );
    let recovered = [
        failed.to_vec(),
        vec![e(5, Kind::Recovered, None, Some(1), None)],
    ]
    .concat();
    assert_eq!(ProviderState::from_events(&recovered, 10), None);
}

#[test]
fn passed_cooldown_reads_as_retrying_not_as_a_countdown() {
    let ev = [
        e(1, Kind::AttemptStart, None, None, None),
        e(
            2,
            Kind::ProviderFailure,
            Some("rate limited"),
            Some(1),
            None,
        ),
        e(3, Kind::AutoContinue, None, Some(1), Some(5)),
    ];
    let s = ProviderState::from_events(&ev, 60_000).unwrap();
    assert_eq!(s.cooldown_until, None);
    assert!(s.describe(Instant::now()).ends_with("retrying"));
}

/// Provider-internal retry waits (no-headers, HTTP status) count as
/// failures, carry the fixed category and the last-failure time, and are
/// cleared by a new attempt.
#[test]
fn retry_waits_count_as_failures_with_last_failure_time() {
    let rw = |at: u64, cat: &str, wait: u64| Event {
        diag: Default::default(),
        at,
        kind: Kind::RetryWait,
        category: Some(cat.into()),
        count: Some(1),
        wait_secs: Some(wait),
        attempt: Some(1),
    };
    let ev = [
        e(1, Kind::AttemptStart, None, None, None),
        rw(5_000, "no response headers after 60s", 10),
        rw(20_000, "rate limited", 20),
    ];
    let s = ProviderState::from_events(&ev, 21_000).unwrap();
    assert_eq!(s.failures, 2);
    assert_eq!(s.last_failure_at, Some(20_000));
    assert_eq!(s.category, "rate limited");
    assert_eq!(s.cooldown_until, Some(40_000));
    let text = s.describe(Instant::now());
    assert!(
        text.contains("2 failures") && text.contains("retry in"),
        "{text}"
    );
    let next = [
        ev.to_vec(),
        vec![e(50_000, Kind::AttemptStart, None, None, None)],
    ]
    .concat();
    assert_eq!(
        ProviderState::from_events(&next, 60_000),
        None,
        "new attempt has no stale retries"
    );
}

/// B1: a continuously failing worker keeps its streak across restarts
/// on the same route. Only a real success or a fresh route clears it.
#[test]
fn streak_survives_same_route_restarts_until_success() {
    let fail = |at: u64| e(at, Kind::RetryWait, Some("transport error"), None, Some(5));
    let resume = |at: u64| Event {
        diag: Default::default(),
        at,
        kind: Kind::Resume,
        category: None,
        count: None,
        wait_secs: None,
        attempt: Some(1),
    };
    let cont = |at: u64, n: u32| e(at, Kind::AutoContinue, None, Some(n), Some(5));
    let ev = [
        e(1_000, Kind::AttemptStart, None, None, None),
        fail(2_000),
        cont(2_001, 1),
        resume(3_000),
        fail(4_000),
        cont(4_001, 2),
        resume(5_000),
    ];
    let s = ProviderState::from_events(&ev, 6_000).expect("streak survives restarts");
    assert_eq!(s.failures, 2, "failures accumulate across restarts");
    assert_eq!(
        s.continuations, 2,
        "continuations accumulate across restarts"
    );
    // Success on the same route clears it.
    let recovered = [
        ev.to_vec(),
        vec![e(7_000, Kind::Recovered, None, Some(2), None)],
    ]
    .concat();
    assert_eq!(ProviderState::from_events(&recovered, 7_500), None);
}

/// B1 regression at the writer's exact event sequence: a worker that
/// keeps failing across all 3 auto-continues (MAX_AUTO_CONTINUES, i.e.
/// 3 same-route restarts) is still failing evidence after the last
/// restart — never shown healthy. (The writer emits Resume on each
/// same-route restart and clears `resuming` per spawned child, so no
/// AttemptStart can appear mid-streak; a fresh route clears, as
/// `fresh_route_clears_the_streak` shows.)
#[test]
fn three_auto_continues_across_restarts_still_warn() {
    let fail = |at: u64| {
        e(
            at,
            Kind::RetryWait,
            Some("no response headers after 60s"),
            None,
            Some(30),
        )
    };
    let fail429 = |at: u64, n: u32| {
        e(
            at,
            Kind::ProviderFailure,
            Some("rate limited"),
            Some(n),
            None,
        )
    };
    let cont = |at: u64, n: u32| e(at, Kind::AutoContinue, None, Some(n), Some(15));
    let resume = |at: u64| Event {
        diag: Default::default(),
        at,
        kind: Kind::Resume,
        category: None,
        count: None,
        wait_secs: None,
        attempt: Some(1),
    };
    let mut ev = vec![e(1_000, Kind::AttemptStart, None, None, None)];
    // Three failing rounds, each ending in an auto-continue and a
    // same-route restart of the same process transcript.
    for round in 0..3u32 {
        let t = 2_000 + round * 1_000;
        if round % 2 == 0 {
            ev.push(fail429(t.into(), round + 1));
        } else {
            ev.push(fail(t.into()));
        }
        ev.push(cont((t + 1).into(), round + 1));
        ev.push(resume((t + 2).into()));
    }
    let s = ProviderState::from_events(&ev, 5_500).expect("3 continuations in, still failing");
    assert_eq!(
        s.failures, 3,
        "every failure across restarts counted: {:?}",
        s
    );
    assert_eq!(s.continuations, 3);
    assert_eq!(s.category, "rate limited", "last failure's category wins");
    let w = crate::watchdog::deterministic_warning(&crate::watchdog::AgentStatus {
        id: "a1".into(),
        label: None,
        state: "running".into(),
        elapsed_secs: 5,
        quiet_secs: Some(3),
        last: None,
        provider: Some(s),
    })
    .unwrap();
    assert!(
        w.contains("3 provider failures") && w.contains("3 automatic continuations"),
        "{w}"
    );
}

/// A fresh route (AttemptStart) starts a new attempt with no stale streak.
#[test]
fn fresh_route_clears_the_streak() {
    let ev = [
        e(1_000, Kind::AttemptStart, None, None, None),
        e(
            2_000,
            Kind::ProviderFailure,
            Some("rate limited"),
            Some(1),
            None,
        ),
        e(3_000, Kind::AttemptStart, None, None, None),
    ];
    assert_eq!(ProviderState::from_events(&ev, 3_500), None);
}

/// S1: one absorbed failure does not read as an outage forever. Once no
/// event has come for STALE_STREAK_MS the state decays.
#[test]
fn stale_single_failure_decays_after_the_window() {
    let ev = [
        e(1_000, Kind::AttemptStart, None, None, None),
        e(2_000, Kind::RetryWait, Some("rate limited"), None, Some(1)),
    ];
    assert!(
        ProviderState::from_events(&ev, 2_000 + 60_000).is_some(),
        "recent: still shown"
    );
    assert_eq!(
        ProviderState::from_events(&ev, 2_000 + STALE_STREAK_MS + 1),
        None,
        "an hour of silence must not keep 'provider unavailable'"
    );
}

/// The cooldown token stays the parseable `(retry in Ns)` form in the
/// strip's own text too.
/// The recorded HTTP status / cause reaches the worker row; the row says
/// what was left out, and a failure streak that spans auto-continue
/// restarts keeps its evidence (audit B1).
#[test]
fn row_shows_recorded_status_and_survives_auto_continue_restart() {
    let mut fail = e(
        2_000,
        Kind::ProviderFailure,
        Some("rate limited"),
        Some(1),
        None,
    );
    fail.diag = crate::provider::Diagnostic::from_status(429);
    let ev = [
        e(1_000, Kind::AttemptStart, None, None, None),
        fail,
        e(2_100, Kind::AutoContinue, None, Some(1), Some(30)),
        e(3_000, Kind::Resume, None, None, None),
    ];
    let s = ProviderState::from_events(&ev, 4_000)
        .expect("restart must not clear a live failure streak");
    assert_eq!((s.failures, s.continuations), (1, 1));
    let text = s.describe(Instant::now());
    assert!(
        text.contains("last: HTTP 429 (response body omitted)"),
        "{text}"
    );
    assert!(
        text.contains("rate limited") && text.contains("continuation 1"),
        "{text}"
    );
}

#[test]
fn describe_keeps_the_cooldown_token_last() {
    let s = ProviderState {
        failures: 2,
        continuations: 1,
        category: "transport error".into(),
        diag: Default::default(),
        cooldown_until: None,
        last_failure_at: None,
    };
    assert!(s.describe(Instant::now()).ends_with("retrying"));
}
