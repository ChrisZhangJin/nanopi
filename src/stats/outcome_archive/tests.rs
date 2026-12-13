use super::*;

fn archive(
    state: &str,
    done: u32,
    total: u32,
    extra_brief: &str,
) -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("20261212-224135-d579ae6f").join("a3");
    std::fs::create_dir_all(dir.join("steps")).unwrap();
    std::fs::write(
        dir.join("brief.md"),
        format!(
            "---\nid: a3\nmodel: anthropic/m\nstate: {state}\nstarted: 2026-12-13T00:00:00+08:00\naccount: office\ndifficulty: easy\n{extra_brief}---\n\n# Brief\n"
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("report.md"),
        format!("---\nid: a3\nstate: {state}\nended: 2026-12-13T00:05:00+08:00\nturns: 2\ntokens: 1000\n---\n\n# Report\n"),
    )
    .unwrap();
    let steps: Vec<_> = (1..=total)
        .map(|i| serde_json::json!({"text": format!("s{i}"), "goal": 1}))
        .collect();
    std::fs::write(
        dir.join("plan.json"),
        serde_json::json!({"v": 2, "steps": steps}).to_string(),
    )
    .unwrap();
    for i in 1..=done {
        std::fs::write(
            dir.join("steps").join(format!("{i:02}.md")),
            "# Step\n\n## Checks\n\n- build exit 0\n",
        )
        .unwrap();
    }
    (tmp, dir)
}

#[test]
fn done_all_steps_scores_one() {
    let (_t, dir) = archive("done", 3, 3, "");
    let row = outcome_from_archive(&dir).unwrap();
    assert_eq!(row.score, Some(1.0));
    assert_eq!(
        (row.run.as_str(), row.agent.as_str()),
        ("20261212-224135-d579ae6f", "a3")
    );
    assert_eq!(
        (row.steps_done, row.steps_total, row.turns, row.tokens),
        (3, 3, 2, 1000)
    );
    assert_eq!(row.duration_ms, 300_000);
    assert_eq!(
        (
            row.account.as_str(),
            row.model.as_str(),
            row.difficulty.as_str()
        ),
        ("office", "anthropic/m", "easy")
    );
}

#[test]
fn limit_reached_half_scores_quarter() {
    let (_t, dir) = archive("limit_reached", 2, 4, "");
    assert_eq!(outcome_from_archive(&dir).unwrap().score, Some(0.25));
}

#[test]
fn user_stop_is_not_a_sample() {
    let (_t, dir) = archive("stopped", 1, 3, "stop_by: user\n");
    let row = outcome_from_archive(&dir).unwrap();
    assert_eq!(row.stop_by.as_deref(), Some("user"));
    assert_eq!(row.score, None);
}

#[test]
fn verify_failed_scores_point_two() {
    let (_t, dir) = archive("done", 3, 3, "worktree_outcome: verify_failed\n");
    assert_eq!(outcome_from_archive(&dir).unwrap().score, Some(0.2));
}

#[test]
fn no_report_or_non_terminal_is_none() {
    let (_t, dir) = archive("running", 0, 2, "");
    assert!(outcome_from_archive(&dir).is_none());
    std::fs::remove_file(dir.join("report.md")).unwrap();
    assert!(outcome_from_archive(&dir).is_none());
}

#[test]
fn failed_last_check_and_provider_fault() {
    let (_t, dir) = archive("done", 2, 2, "");
    std::fs::write(
        dir.join("steps").join("02.md"),
        "# Step\n\n## Checks\n\n- cargo test → exit 101\n- grep foo → exit 1 (none left)\n- build exit 0\n\n## Other\n- exit 3\n",
    )
    .unwrap();
    let row = outcome_from_archive(&dir).unwrap();
    assert_eq!((row.checks_failed, row.score), (1, Some(0.2)));
    std::fs::write(
        dir.join("events.jsonl"),
        "{\"at\":1,\"kind\":\"provider_failure\"}\n",
    )
    .unwrap();
    let row = outcome_from_archive(&dir).unwrap();
    assert!(row.provider_fault);
    assert_eq!(row.score, None);
}

#[test]
fn backfill_records_scored_archives_idempotently() {
    let _home = crate::TempNanopiHome::new();
    let (tmp, _dir) = archive("done", 2, 2, "");
    let run = tmp.path().join("20261212-224135-d579ae6f");
    // A second, non-terminal agent and a user stop (not a sample).
    for (id, state, extra) in [("a4", "running", ""), ("a5", "stopped", "stop_by: user\n")] {
        let d = run.join(id);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("brief.md"),
            format!("---\nid: {id}\nmodel: m\n{extra}---\n"),
        )
        .unwrap();
        std::fs::write(
            d.join("report.md"),
            format!("---\nid: {id}\nstate: {state}\n---\n"),
        )
        .unwrap();
    }
    std::fs::create_dir_all(run.join("not-an-agent")).unwrap();
    let mut s = crate::stats::tool_durations::Store::open_default().unwrap();
    let want = BackfillCounts {
        scanned: 3,
        recorded: 1,
        skipped: 2,
    };
    assert_eq!(backfill(&mut s, tmp.path()).unwrap(), want);
    assert_eq!(backfill(&mut s, tmp.path()).unwrap(), want, "rerun");
    assert_eq!(
        backfill(&mut s, &run).unwrap(),
        want,
        "a run directory works too"
    );
    let n: i64 = s
        .conn_for_test()
        .query_row("SELECT COUNT(*) FROM dispatch_outcomes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(
        s.outcome("20261212-224135-d579ae6f", "a3")
            .unwrap()
            .unwrap()
            .score,
        Some(1.0)
    );
    let lines = backfill_lines(Some(tmp.path().to_str().unwrap()), Path::new("/"));
    assert_eq!(
        lines,
        ["scanned 3, recorded 1, skipped 2 (not terminal / unscored)"]
    );
}
