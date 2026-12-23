use std::path::PathBuf;
use std::sync::{Arc, Barrier};

use super::*;
use crate::stats::outcome::OutcomeRow;

const NOW: i64 = 1_800_000_000_000;
const HOUR: i64 = 3_600_000;

/// A store in its own temporary directory; never the user's.
fn store() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = crate::stats::db_path_in(dir.path());
    drop(Store::open(&path).unwrap());
    (dir, path)
}

fn used(path: &Path, model: &str, at: i64) {
    let mut s = Store::open(path).unwrap();
    s.record_outcome(&OutcomeRow {
        run: "r".into(),
        agent: format!("{model}-{at}"),
        at,
        account: "acc".into(),
        model: model.into(),
        difficulty: "easy".into(),
        steps_total: 1,
        steps_done: 1,
        state: "done".into(),
        worktree_outcome: None,
        checks_failed: 0,
        stop_by: None,
        provider_fault: false,
        superseded_by: None,
        score: Some(1.0),
        turns: 1,
        tokens: 10,
        duration_ms: 1000,
        cache_hits: 0,
        cache_input: 0,
        tag: None,
    })
    .unwrap();
}

fn cand(model: &str, score: f64) -> RotationCandidate {
    RotationCandidate {
        account: "acc".into(),
        model: model.into(),
        score,
        load: 0.0,
        healthy: true,
    }
}

fn policy(interval: u32) -> RoutingPolicy {
    let mut p = RoutingPolicy::default();
    for m in [&mut p.auto, &mut p.economy, &mut p.high_quality] {
        m.rotation_interval = interval;
    }
    p
}

fn go_as(
    path: &Path,
    p: &RoutingPolicy,
    id: &str,
    preference: WorkPreference,
    difficulty: Difficulty,
    candidates: &[RotationCandidate],
    now_ms: i64,
) -> RotationPick {
    // These tests are about counting, not about the wait on a slow disk.
    commit_within(
        Some(path),
        p,
        &RotationRequest {
            dispatch_id: id,
            preference,
            difficulty,
            candidates,
            now_ms,
        },
        Duration::from_secs(5),
    )
    // The counter is asserted end to end by the dispatch tests.
    .map(|p| RotationPick { counter: None, ..p })
    .unwrap()
}

fn go(path: &Path, p: &RoutingPolicy, id: &str, c: &[RotationCandidate], now: i64) -> RotationPick {
    go_as(path, p, id, WorkPreference::Auto, Difficulty::Easy, c, now)
}

fn pick(index: usize, kind: PickKind) -> RotationPick {
    RotationPick {
        index,
        kind,
        counter: None,
    }
}

#[test]
fn default_intervals_are_exact_and_survive_reopening() {
    for (preference, n) in [
        (WorkPreference::Auto, 20),
        (WorkPreference::Economy, 20),
        (WorkPreference::HighQuality, 40),
    ] {
        let (_dir, path) = store();
        used(&path, "best", NOW);
        let c = [cand("best", 0.9), cand("fresh", 0.1)];
        // Every call opens the store anew, as after a restart.
        for i in 1..=n * 2 {
            let got = go_as(
                &path,
                &RoutingPolicy::default(),
                &i.to_string(),
                preference,
                Difficulty::Easy,
                &c,
                NOW,
            );
            let want = if i == n {
                pick(1, PickKind::New)
            } else {
                // The second opportunity finds nothing: `fresh` is pending.
                pick(0, PickKind::Ordinary)
            };
            assert_eq!(got, want, "{preference:?} dispatch {i}");
        }
    }
}

#[test]
fn hard_and_high_quality_medium_never_count() {
    let (_dir, path) = store();
    let p = policy(2);
    let c = [cand("best", 0.9), cand("fresh", 0.1)];
    used(&path, "best", NOW);
    for (i, (preference, difficulty)) in [
        (WorkPreference::Auto, Difficulty::Hard),
        (WorkPreference::Economy, Difficulty::Hard),
        (WorkPreference::HighQuality, Difficulty::Hard),
        (WorkPreference::HighQuality, Difficulty::Medium),
    ]
    .into_iter()
    .cycle()
    .take(12)
    .enumerate()
    {
        let got = go_as(&path, &p, &i.to_string(), preference, difficulty, &c, NOW);
        assert_eq!(got, pick(0, PickKind::Ordinary));
    }
    // Medium counts for Auto, from zero.
    let medium = |id| {
        go_as(
            &path,
            &p,
            id,
            WorkPreference::Auto,
            Difficulty::Medium,
            &c,
            NOW,
        )
    };
    assert_eq!(medium("m1"), pick(0, PickKind::Ordinary));
    assert_eq!(medium("m2"), pick(1, PickKind::New));
}

#[test]
fn preferences_count_separately_and_share_pending_models() {
    let (_dir, path) = store();
    let p = policy(2);
    used(&path, "best", NOW);
    let c = [cand("best", 0.9), cand("x", 0.2), cand("y", 0.1)];
    let run = |id, preference| go_as(&path, &p, id, preference, Difficulty::Easy, &c, NOW);
    assert_eq!(run("1", WorkPreference::Auto), pick(0, PickKind::Ordinary));
    assert_eq!(
        run("2", WorkPreference::Economy),
        pick(0, PickKind::Ordinary)
    );
    assert_eq!(run("3", WorkPreference::Auto), pick(1, PickKind::New));
    assert_eq!(run("4", WorkPreference::Economy), pick(2, PickKind::New));
}

#[test]
fn new_and_overdue_alternate_with_stable_order() {
    let (_dir, path) = store();
    let p = policy(1);
    used(&path, "best", NOW);
    used(&path, "old", NOW - 100 * HOUR);
    used(&path, "tie-b", NOW - 50 * HOUR);
    used(&path, "tie-a", NOW - 50 * HOUR);
    used(&path, "strong", NOW - 50 * HOUR);
    used(&path, "edge", NOW - 24 * HOUR);
    used(&path, "recent", NOW - 24 * HOUR + 1);
    let c = [
        cand("best", 0.9),
        cand("recent", 0.8),
        cand("tie-b", 0.3),
        cand("tie-a", 0.3),
        cand("strong", 0.4),
        cand("old", 0.1),
        cand("new-low", 0.1),
        cand("new-high", 0.2),
        cand("edge", 0.99),
    ];
    let got: Vec<_> = (0..9)
        .map(|i| {
            let r = go(&path, &p, &i.to_string(), &c, NOW);
            (c[r.index].model.clone(), r.kind)
        })
        .collect();
    let want = [
        ("new-high", PickKind::New),
        ("old", PickKind::Overdue),
        ("new-low", PickKind::New),
        ("strong", PickKind::Overdue),
        ("tie-a", PickKind::Overdue),
        ("tie-b", PickKind::Overdue),
        ("edge", PickKind::Overdue),
        ("best", PickKind::Ordinary),
        ("best", PickKind::Ordinary),
    ];
    assert_eq!(got, want.map(|(m, k)| (m.to_string(), k)));
}

#[test]
fn an_opportunity_without_takers_is_not_saved_up() {
    let (_dir, path) = store();
    let p = policy(3);
    used(&path, "best", NOW);
    let mut busy = cand("busy", 0.5);
    busy.load = 0.25;
    let mut sick = cand("sick", 0.5);
    sick.healthy = false;
    let blocked = [cand("best", 0.9), busy, sick];
    for i in 0..6 {
        let got = go(&path, &p, &format!("a{i}"), &blocked, NOW);
        assert_eq!(got, pick(0, PickKind::Ordinary));
    }
    let open = [cand("best", 0.9), cand("fresh", 0.1)];
    assert_eq!(go(&path, &p, "b1", &open, NOW), pick(0, PickKind::Ordinary));
    assert_eq!(go(&path, &p, "b2", &open, NOW), pick(0, PickKind::Ordinary));
    assert_eq!(go(&path, &p, "b3", &open, NOW), pick(1, PickKind::New));
}

#[test]
fn a_retried_dispatch_is_not_counted_again() {
    let (_dir, path) = store();
    let p = policy(2);
    used(&path, "best", NOW);
    let c = [cand("best", 0.9), cand("fresh", 0.1)];
    assert_eq!(go(&path, &p, "one", &c, NOW), pick(0, PickKind::Ordinary));
    assert_eq!(go(&path, &p, "one", &c, NOW), pick(0, PickKind::Replayed));
    assert_eq!(go(&path, &p, "two", &c, NOW), pick(1, PickKind::New));
    assert_eq!(go(&path, &p, "two", &c, NOW), pick(1, PickKind::Replayed));
}

#[test]
fn concurrent_connections_share_one_count() {
    let (_dir, path) = store();
    used(&path, "best", NOW);
    let c: Vec<_> = std::iter::once(cand("best", 0.9))
        .chain((0..8).map(|i| cand(&format!("fresh{i}"), 0.1)))
        .collect();
    let threads = 16;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            let (path, c, barrier) = (path.clone(), c.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                (0..5)
                    .map(|i| {
                        // A lock timeout on a slow disk records nothing, so
                        // the same dispatch can simply ask again.
                        let id = format!("{t}-{i}");
                        std::iter::repeat_with(|| go(&path, &policy(10), &id, &c, NOW))
                            .take(20)
                            .find(|p| !matches!(p.kind, PickKind::Unavailable(_)))
                            .expect("the store stayed locked")
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let picks: Vec<_> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    let mut rotated: Vec<_> = picks
        .iter()
        .filter(|p| p.kind == PickKind::New)
        .map(|p| p.index)
        .collect();
    assert!(
        picks
            .iter()
            .all(|p| matches!(p.kind, PickKind::New | PickKind::Ordinary)),
        "{picks:?}"
    );
    rotated.sort_unstable();
    assert_eq!(rotated, (1..=8).collect::<Vec<_>>(), "80 dispatches, N=10");
}

#[test]
fn disabled_absent_or_broken_stores_give_the_ordinary_pick() {
    let dir = tempfile::tempdir().unwrap();
    let path = crate::stats::db_path_in(dir.path());
    let c = [cand("best", 0.9), cand("fresh", 0.1)];
    let request = RotationRequest {
        dispatch_id: "d",
        preference: WorkPreference::Auto,
        difficulty: Difficulty::Easy,
        candidates: &c,
        now_ms: NOW,
    };
    let kind = |path: Option<&Path>| {
        let got = commit_dispatch(path, &policy(1), &request).unwrap();
        assert_eq!(got.index, 0);
        got.kind
    };
    assert!(matches!(kind(None), PickKind::Unavailable(_)));
    assert!(matches!(kind(Some(&path)), PickKind::Unavailable(_)));
    assert!(!path.exists(), "an absent store is not created");
    std::fs::write(&path, "not a database, but long enough to have a header").unwrap();
    assert!(matches!(kind(Some(&path)), PickKind::Unavailable(_)));
    let mut off = policy(1);
    off.idle_rotation = false;
    let got = commit_dispatch(Some(&path), &off, &request);
    assert_eq!(got, Some(pick(0, PickKind::Ordinary)));
    let empty = RotationRequest {
        candidates: &[],
        ..request
    };
    assert_eq!(commit_dispatch(Some(&path), &off, &empty), None);
}

#[test]
fn an_existing_store_gains_the_tables_and_keeps_history() {
    let (_dir, path) = store();
    used(&path, "best", NOW);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "DROP TABLE rotation_policies; DROP TABLE rotation_models;
             DROP TABLE rotation_dispatches;",
        )
        .unwrap();
    let s = Store::open(&path).unwrap();
    assert!(s.outcome("r", &format!("best-{NOW}")).unwrap().is_some());
    let c = [cand("best", 0.9)];
    assert_eq!(
        go(&path, &policy(1), "d", &c, NOW),
        pick(0, PickKind::Ordinary)
    );
}
