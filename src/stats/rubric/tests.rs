use super::*;
use crate::agent::difficulty::{active_rubric, refresh_rubric, test_assessment};
use crate::stats::calibration::{Part, PointChange};
use crate::TempNanopiHome;

const NOW: i64 = 1_800_000_000_000;

/// A plan of `steps` steps as a dispatch builds it, scored right now.
pub(in crate::stats) fn plan(yes: &[&str], steps: usize) -> DispatchPlan {
    let mut assessment = test_assessment(yes);
    assessment["reason"] = "why".into();
    let step = serde_json::json!({"do": "a", "how": "b", "verify": "c"});
    crate::agent::brief::plan_from_value(
        &serde_json::json!({
            "goals": [{"goal": "secret goal", "acceptance": "secret acceptance"}],
            "plan": {"steps": vec![step; steps], "assessment": assessment}
        }),
        "",
    )
    .unwrap()
}

fn path() -> std::path::PathBuf {
    crate::stats::db_path().unwrap()
}

fn change(c: Change) -> Result<String, String> {
    change_lines(&path(), &c).map(|l| l.join("\n"))
}

fn set(key: &str, value: &str) -> Result<String, String> {
    change(Change::Set {
        key: key.into(),
        value: value.into(),
    })
}

fn propose(rubric: u32) {
    let part = Part {
        results: 50,
        before: 0.5,
        after: 0.6,
    };
    let p = Proposal {
        at: NOW,
        rubric,
        changes: vec![PointChange {
            id: "new_tests".into(),
            from: 1,
            to: 2,
            yes: 20,
            no: 20,
        }],
        fit: part,
        check: part,
        level_changes: 0,
        recent: 0,
    };
    let s = Store::open(&path()).unwrap();
    set_state_json(&s.conn, "pending", Some(to_json(&p).unwrap())).unwrap();
}

fn pending() -> Option<Proposal> {
    state_json(&Store::open(&path()).unwrap().conn, "pending").unwrap()
}

#[test]
fn an_older_store_gains_the_tables_and_a_retry_is_not_recorded_twice() {
    let dir = tempfile::tempdir().unwrap();
    let db = crate::stats::db_path_in(dir.path());
    let s = Store::open(&db).unwrap();
    s.conn
        .execute_batch(
            "DROP TABLE difficulty_records; DROP TABLE difficulty_rubrics;
             DROP TABLE difficulty_state;
             INSERT INTO goal_tags VALUES ('kept', 1, 1);",
        )
        .unwrap();
    drop(s);
    assert_eq!(
        load(&db),
        Ok(None),
        "read-only on a store without the tables"
    );
    let s = Store::open(&db).unwrap();
    record(&s, "r", "a1", &plan(&["deploy"], 1), NOW).unwrap();
    record(&s, "r", "a1", &plan(&[], 1), NOW + 1).unwrap();
    record(&s, "r", "a2", &DispatchPlan::default(), NOW).unwrap();
    let row: (i64, u32, u32, String, String, String) = s
        .conn
        .query_row(
            "SELECT at, rubric, score, difficulty, reason, answers FROM difficulty_records",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!((row.0, row.1, row.2), (NOW, 1, 4));
    assert_eq!((&*row.3, &*row.4), ("medium", "why"));
    assert!(row.5.contains("\"deploy\":true") && !row.5.contains("secret"));
    let count = |sql: &str| -> i64 { s.conn.query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(count("SELECT COUNT(*) FROM difficulty_records"), 1);
    assert_eq!(count("SELECT COUNT(*) FROM goal_tags"), 1);
}

#[test]
fn every_kind_of_key_can_be_set() {
    let _home = TempNanopiHome::new();
    for (i, (key, value, line)) in [
        ("new_tests", "2", "new_tests 1 → 2"),
        ("files_changed.4", "2", "files_changed.4 1 → 2"),
        ("steps.5", "5", "steps.5 4 → 5"),
        ("medium_from", "5", "medium_from 4 → 5"),
        ("hard_from", "9", "hard_from 8 → 9"),
    ]
    .into_iter()
    .enumerate()
    {
        let out = set(key, value).unwrap();
        let version = i as u32 + 2;
        assert!(
            out.contains(&format!("v{version} is now active")) && out.contains(line),
            "{out}"
        );
        assert!(out.contains("prompt cache restarts once"), "{out}");
        assert_eq!(active_rubric().version, version);
        let stored = load(&path()).unwrap().unwrap();
        assert_eq!(stored, *active_rubric());
        assert!(stored
            .values()
            .contains(&(key.into(), value.parse().unwrap())));
    }
}

#[test]
fn bad_values_are_refused_and_change_nothing() {
    let _home = TempNanopiHome::new();
    for (key, value, why) in [
        ("nonsense", "1", "unknown key"),
        ("files_changed.5", "1", "unknown key"),
        ("steps", "1", "unknown key"),
        ("deploy", "21", "whole number from 0 to 20"),
        ("deploy", "-1", "whole number from 0 to 20"),
        ("deploy", "1.5", "whole number from 0 to 20"),
        ("deploy", "4", "already 4"),
        ("medium_from", "0", "at least 1"),
        ("medium_from", "8", "below hard_from"),
        ("hard_from", "4", "below hard_from"),
        ("files_changed.4", "3", "must not decrease"),
        ("steps.9", "3", "must not decrease"),
    ] {
        let e = set(key, value).unwrap_err();
        assert!(e.contains(why), "{key} {value}: {e}");
    }
    assert!(change(Change::Apply).unwrap_err().contains("no pending"));
    assert!(change(Change::Dismiss).unwrap_err().contains("no pending"));
    assert!(change(Change::Rollback)
        .unwrap_err()
        .contains("no previous"));
    assert_eq!(load(&path()), Ok(None));
    assert_eq!(active_rubric(), built_in_rubric());
}

#[test]
fn risky_values_are_accepted_with_a_warning() {
    let _home = TempNanopiHome::new();
    let out = set("deploy", "3").unwrap();
    assert!(
        out.contains("only answers yes to deploy can now rate easy"),
        "{out}"
    );
    assert!(!out.contains("step points alone"), "{out}");
    let out = set("steps.5", "3").unwrap();
    assert!(out.contains("no longer rate 5-8 steps medium"), "{out}");
    assert!(!out.contains("yes to deploy"), "already said: {out}");
    assert!(!set("new_tests", "2").unwrap().contains("yes to"));
}

#[test]
fn apply_dismiss_rollback_and_history() {
    let _home = TempNanopiHome::new();
    propose(1);
    assert!(change(Change::Dismiss).unwrap().contains("v1 stays active"));
    assert_eq!(pending(), None);
    propose(1);
    let out = change(Change::Apply).unwrap();
    assert!(
        out.contains("v2 is now active (was v1): new_tests 1 → 2"),
        "{out}"
    );
    assert!(!out.contains("dropped"), "{out}");
    // A manual change drops a proposal made against the older version.
    propose(2);
    let out = set("hard_from", "9").unwrap();
    assert!(out.contains("made against v2 and was dropped"), "{out}");
    assert_eq!(pending(), None);
    // One written late against an old version cannot be applied.
    propose(2);
    assert!(change(Change::Apply).unwrap_err().contains("against v2"));
    // Rollback walks back, and nothing is deleted.
    assert!(change(Change::Rollback)
        .unwrap()
        .contains("hard_from 9 → 8"));
    assert_eq!(active_rubric().version, 2);
    change(Change::Rollback).unwrap();
    assert_eq!(active_rubric(), built_in_rubric());
    assert!(change(Change::Rollback).is_err());
    let history = crate::stats::calibration::stats_lines(true);
    assert_eq!(history.len(), 4, "{history:?}");
    assert!(
        history[1].contains("v3 ·") && history[1].contains("manual · from v2: hard_from 8 → 9")
    );
    assert!(history[2].contains("calibration · from v1: new_tests 1 → 2"));
    assert!(history[3].contains("v1 (active)") && history[3].contains("built-in"));
}

#[test]
fn a_dispatch_uses_the_active_version_and_stored_ones_stay() {
    let _home = TempNanopiHome::new();
    let before = plan(&["deploy"], 1);
    let dir = tempfile::tempdir().unwrap();
    crate::agent::brief::write_plan(dir.path(), &before).unwrap();
    record(&Store::open(&path()).unwrap(), "r", "a1", &before, NOW).unwrap();
    let out = set("deploy", "8").unwrap();
    assert!(
        out.contains("1 of the 1 most recent recorded tasks"),
        "{out}"
    );
    let a = plan(&["deploy"], 1).assessment.unwrap();
    assert_eq!((a.rubric, a.result.score), (2, 8));
    assert_eq!(a.result.difficulty, Difficulty::Hard);
    assert_eq!(crate::agent::brief::load_plan(dir.path()), Some(before));
    let kept: (u32, String) = Store::open(&path())
        .unwrap()
        .conn
        .query_row(
            "SELECT score, difficulty FROM difficulty_records",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(kept, (4, "medium".into()));
}

/// Another process's change is seen by the next dispatch; an unreadable
/// store leaves the last rubric read, or the built-in one, without waiting.
#[test]
fn an_unreadable_store_falls_back_quickly() {
    let _home = TempNanopiHome::new();
    set("deploy", "5").unwrap();
    let conn = Connection::open(path()).unwrap();
    conn.execute("UPDATE difficulty_state SET active = 1", [])
        .unwrap();
    assert_eq!(active_rubric().version, 2, "no database read");
    assert_eq!(refresh_rubric().version, 1);
    conn.execute("UPDATE difficulty_state SET active = 2", [])
        .unwrap();
    assert_eq!(refresh_rubric().version, 2);
    conn.execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE;")
        .ok();
    let start = std::time::Instant::now();
    assert_eq!(refresh_rubric().version, 2);
    assert!(start.elapsed() < Duration::from_secs(1));
    drop(conn);
    std::fs::write(path(), "not a database").unwrap();
    assert_eq!(refresh_rubric().version, 2);
}

/// `nanopi stats` is reachable from the model's shell, so it refuses.
#[test]
fn the_command_line_cannot_change_the_rubric() {
    let _home = TempNanopiHome::new();
    propose(1);
    for arg in ["apply", "dismiss", "rollback", "set deploy 5"] {
        let (out, ok) = crate::stats::command_lines(&format!("difficulty {arg}"), Path::new("/"));
        assert!(!ok && out[0].contains("only the user"), "{out:?}");
    }
    assert!(pending().is_some());
    assert_eq!(load(&path()), Ok(None));
    assert!(crate::stats::command_lines("difficulty", Path::new("/")).1);
    assert!(!crate::stats::command_lines("difficulty set deploy", Path::new("/")).1);
}
