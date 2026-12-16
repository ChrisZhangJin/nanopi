use super::*;

const NOW: i64 = 1_800_000_000_000;

fn row(run: &str, agent: &str, model: &str, diff: &str, at: i64, score: Option<f64>) -> OutcomeRow {
    OutcomeRow {
        run: run.into(),
        agent: agent.into(),
        at,
        account: "office".into(),
        model: model.into(),
        difficulty: diff.into(),
        steps_total: 4,
        steps_done: 4,
        state: "done".into(),
        worktree_outcome: None,
        checks_failed: 0,
        stop_by: None,
        provider_fault: false,
        superseded_by: None,
        score,
        turns: 10,
        tokens: 1000,
        duration_ms: 60_000,
        cache_hits: 1,
        cache_input: 2,
        tag: None,
    }
}

#[test]
fn score_follows_the_design_table() {
    let s = |state, k, n, wt, cf, by, pf| outcome_score(state, k, n, wt, cf, by, pf);
    assert_eq!(s("done", 4, 4, None, 0, None, false), Some(1.0));
    assert_eq!(s("done", 4, 4, Some("merged"), 0, None, false), Some(1.0));
    assert_eq!(
        s("done", 0, 0, None, 0, None, false),
        Some(1.0),
        "no plan: done is complete"
    );
    assert_eq!(s("done", 2, 4, None, 0, None, false), Some(0.25));
    assert_eq!(s("limit_reached", 3, 4, None, 0, None, false), Some(0.375));
    assert_eq!(s("limit_reached", 0, 4, None, 0, None, false), Some(0.0));
    assert_eq!(
        s("done", 4, 4, Some("verify_failed"), 0, None, false),
        Some(0.2)
    );
    assert_eq!(s("done", 4, 4, Some("conflict"), 0, None, false), Some(0.2));
    assert_eq!(s("done", 4, 4, Some("error"), 0, None, false), Some(0.2));
    assert_eq!(
        s("done", 4, 4, None, 1, None, false),
        Some(0.2),
        "failed checks are not success"
    );
    assert_eq!(s("failed", 2, 4, None, 0, None, false), Some(0.0));
    assert_eq!(
        s("failed", 2, 4, Some("conflict"), 0, None, false),
        Some(0.0)
    );
    assert_eq!(
        s("stopped", 1, 4, None, 0, Some("orchestrator"), false),
        Some(0.0)
    );
    assert_eq!(
        s("stopped", 1, 4, None, 0, Some("watchdog"), false),
        Some(0.0)
    );
    // Not samples.
    assert_eq!(s("stopped", 1, 4, None, 0, Some("user"), false), None);
    assert_eq!(
        s("stopped", 1, 4, None, 0, None, false),
        None,
        "unknown stop source"
    );
    assert_eq!(s("interrupted", 1, 4, None, 0, None, false), None);
    assert_eq!(
        s("failed", 0, 4, None, 0, None, true),
        None,
        "provider fault"
    );
    assert_eq!(s("done", 4, 4, None, 0, Some("user"), false), None);
    assert_eq!(s("running", 1, 4, None, 0, None, false), None);
}

#[test]
fn record_overwrites_and_supersede_applies_once() {
    let _home = crate::TempNanopiHome::new();
    let mut s = Store::open_default().unwrap();
    s.record_outcome(&row("r1", "a1", "m", "easy", NOW, Some(0.5)))
        .unwrap();
    s.record_outcome(&row("r1", "a1", "m", "easy", NOW, Some(1.0)))
        .unwrap();
    let n: i64 = s
        .conn_for_test()
        .query_row("SELECT COUNT(*) FROM dispatch_outcomes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1, "same (run, agent) is replaced");
    assert_eq!(s.outcome("r1", "a1").unwrap().unwrap().score, Some(1.0));

    assert!(s.mark_superseded("r1", "a1", "a2").unwrap());
    assert!(
        !s.mark_superseded("r1", "a1", "a3").unwrap(),
        "only the first mark counts"
    );
    assert!(!s.mark_superseded("r1", "zz", "a3").unwrap());
    let got = s.outcome("r1", "a1").unwrap().unwrap();
    assert_eq!(got.superseded_by.as_deref(), Some("a2"));
    assert!((got.score.unwrap() - 0.3).abs() < 1e-9);

    // A rerun backfill keeps the supersede and its penalty.
    s.record_outcome(&row("r1", "a1", "m", "easy", NOW, Some(1.0)))
        .unwrap();
    let got = s.outcome("r1", "a1").unwrap().unwrap();
    assert_eq!(got.superseded_by.as_deref(), Some("a2"));
    assert!((got.score.unwrap() - 0.3).abs() < 1e-9);

    // A NULL score stays NULL when superseded.
    s.record_outcome(&row("r1", "a9", "m", "easy", NOW, None))
        .unwrap();
    assert!(s.mark_superseded("r1", "a9", "a10").unwrap());
    assert_eq!(s.outcome("r1", "a9").unwrap().unwrap().score, None);
}

#[test]
fn stats_decay_group_and_skip_unscored() {
    let _home = crate::TempNanopiHome::new();
    let mut s = Store::open_default().unwrap();
    let day = 86_400_000;
    s.record_outcome(&row("r", "a1", "m1", "easy", NOW, Some(1.0)))
        .unwrap();
    let mut old = row("r", "a2", "m1", "easy", NOW - 30 * day, Some(0.0));
    old.turns = 30;
    old.tokens = 3000;
    old.duration_ms = 0;
    s.record_outcome(&old).unwrap();
    s.record_outcome(&row("r", "a3", "m1", "easy", NOW, None))
        .unwrap();
    s.record_outcome(&row("r", "a4", "m1", "hard", NOW - 60 * day, Some(0.5)))
        .unwrap();
    let mut other = row("r", "a5", "m1", "easy", NOW, Some(1.0));
    other.account = "home".into();
    s.record_outcome(&other).unwrap();

    let stats = s.outcome_stats(NOW, OUTCOME_HALF_LIFE_DAYS).unwrap();
    let keys: Vec<_> = stats
        .iter()
        .map(|a| (a.account.as_str(), a.difficulty.as_str()))
        .collect();
    assert_eq!(
        keys,
        [("home", "easy"), ("office", "easy"), ("office", "hard")]
    );
    let easy = &stats[1];
    assert_eq!(easy.n, 2, "the NULL score is not a sample");
    assert!((easy.w_succ - 1.0).abs() < 1e-9);
    assert!((easy.w_fail - 0.5).abs() < 1e-9, "30 days = one half-life");
    assert!((easy.avg_turns - 20.0).abs() < 1e-9);
    assert!((easy.avg_tokens - 2000.0).abs() < 1e-9);
    assert!((easy.avg_duration_ms - 30_000.0).abs() < 1e-9);
    let hard = &stats[2];
    assert!((hard.w_succ - 0.125).abs() < 1e-9 && (hard.w_fail - 0.125).abs() < 1e-9);
}

#[test]
fn usage_accumulates_per_day_and_account() {
    let _home = crate::TempNanopiHome::new();
    let mut s = Store::open_default().unwrap();
    s.add_usage("2026-12-01", "office", "m1", 100, 10, 1)
        .unwrap();
    s.add_usage("2026-12-01", "office", "m1", 50, 5, 2).unwrap();
    s.add_usage("2026-12-02", "office", "m2", 7, 3, 1).unwrap();
    s.add_usage("2026-11-30", "office", "m1", 1000, 1000, 9)
        .unwrap();
    s.add_usage("2026-12-05", "home", "m1", 1, 2, 3).unwrap();
    let n: i64 = s
        .conn_for_test()
        .query_row("SELECT COUNT(*) FROM usage_daily", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 4);
    assert_eq!(
        s.usage_since("office", "2026-12-01").unwrap(),
        UsageTotals {
            input: 157,
            output: 18,
            requests: 4
        }
    );
    assert_eq!(
        s.usage_since("nobody", "2026-12-01").unwrap(),
        UsageTotals::default()
    );
    assert_eq!(
        s.usage_since_by_account("2026-12-01").unwrap(),
        vec![
            (
                "home".to_string(),
                UsageTotals {
                    input: 1,
                    output: 2,
                    requests: 3
                }
            ),
            (
                "office".to_string(),
                UsageTotals {
                    input: 157,
                    output: 18,
                    requests: 4
                }
            ),
        ]
    );
    assert_eq!(local_day(NOW).len(), 10);
}

#[test]
fn usage_since_model_filters_account_model_and_day() {
    let _home = crate::TempNanopiHome::new();
    let mut s = Store::open_default().unwrap();
    s.add_usage("2026-12-01", "office", "m1", 100, 10, 1)
        .unwrap();
    s.add_usage("2026-12-03", "office", "m1", 50, 5, 2).unwrap();
    s.add_usage("2026-12-02", "office", "m2", 7, 3, 1).unwrap();
    s.add_usage("2026-11-30", "office", "m1", 1000, 1000, 9)
        .unwrap();
    s.add_usage("2026-12-05", "home", "m1", 1, 2, 3).unwrap();
    assert_eq!(
        s.usage_since_model("office", "m1", "2026-12-01").unwrap(),
        UsageTotals {
            input: 150,
            output: 15,
            requests: 3
        }
    );
    assert_eq!(
        s.usage_since_model("office", "m1", "0000-01-01").unwrap(),
        UsageTotals {
            input: 1150,
            output: 1015,
            requests: 12
        }
    );
    assert_eq!(
        s.usage_since_model("office", "m3", "2026-12-01").unwrap(),
        UsageTotals::default()
    );
    assert_eq!(
        s.usage_since_model("home", "m1", "2026-12-06").unwrap(),
        UsageTotals::default()
    );
}

/// A v2 store upgrades to v3 in place, keeping its data.
#[test]
fn v2_store_upgrades_to_v3() {
    let _home = crate::TempNanopiHome::new();
    let path = crate::stats::db_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(super::super::model_response::MODEL_RESPONSES_V2)
            .unwrap();
        c.execute_batch(
            "INSERT INTO model_responses (at, model, ok, total_ms, retries, retry_wait_ms)
                    VALUES (1, 'a/m', 1, 5, 0, 0);
                 PRAGMA user_version = 2;",
        )
        .unwrap();
    }
    let mut s = Store::open_default().unwrap();
    assert_eq!(s.model_responses(None).unwrap().len(), 1);
    s.record_outcome(&row("r", "a1", "m", "easy", NOW, Some(1.0)))
        .unwrap();
    s.add_usage("2026-12-01", "office", "m", 1, 1, 1).unwrap();
    let v: i64 = s
        .conn_for_test()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, crate::stats::tool_durations::SCHEMA_VERSION);
}

#[test]
fn smoothed_success_shrinks_towards_prior() {
    assert!((smoothed_success(0.0, 0.0, 0.7) - 0.7).abs() < 1e-12);
    assert!((smoothed_success(4.0, 0.0, 0.5) - 0.75).abs() < 1e-12);
    assert!((smoothed_success(0.0, 4.0, 0.5) - 0.25).abs() < 1e-12);
    assert!((smoothed_success(96.0, 0.0, 0.0) - 0.96).abs() < 1e-12);
    assert_eq!(tier_prior("claude-opus-5-5"), 0.85);
    assert_eq!(tier_prior("totally-unknown-model-xyz"), 0.65);
}

#[test]
fn outcome_stats_render_groups_by_model_and_n() {
    let _home = crate::TempNanopiHome::new();
    let mut s = Store::open_default().unwrap();
    for (i, (m, d, sc)) in [
        ("m1", "easy", 1.0),
        ("m1", "hard", 0.0),
        ("m1", "hard", 1.0),
        ("m2", "easy", 1.0),
    ]
    .iter()
    .enumerate()
    {
        let mut r = row("r", &format!("a{i}"), m, d, NOW, Some(*sc));
        r.turns = 4;
        r.tokens = 1_200_000;
        r.duration_ms = 360_000;
        s.record_outcome(&r).unwrap();
    }
    let out = format_outcome_stats(&s.outcome_stats(NOW, OUTCOME_HALF_LIFE_DAYS).unwrap(), None);
    assert_eq!(out.len(), 4, "{out:?}");
    assert!(
        out[0].starts_with("office/m1") && out[0].contains("hard"),
        "{out:?}"
    );
    assert!(
        out[0].contains("success 0.60  n 2  turns 4.0  tokens 1.2M  time 6m"),
        "{out:?}"
    );
    assert!(
        out[1].starts_with("office/m1")
            && out[1].contains("easy  ")
            && out[1].contains("success 0.72"),
        "{out:?}"
    );
    assert!(out[2].starts_with("office/m2"), "{out:?}");
    let only = format_outcome_stats(
        &s.outcome_stats(NOW, OUTCOME_HALF_LIFE_DAYS).unwrap(),
        Some("m2"),
    );
    assert_eq!(only.len(), 2);
    let none = format_outcome_stats(&[], None);
    assert!(none[0].contains("backfill-outcomes"), "{none:?}");
}

/// Design §6.1–§6.2: the task tag is stored with the outcome, old rows
/// stay untagged, and the candidates list counts tags most used first.
#[test]
fn outcome_records_tag_and_tags_are_counted() {
    let _home = crate::TempNanopiHome::new();
    let mut s = Store::open_default().unwrap();
    let tagged = |agent: &str, tag: &str, at: i64, score: f64| OutcomeRow {
        tag: Some(tag.into()),
        ..row("r", agent, "m", "easy", at, Some(score))
    };
    s.record_outcome(&tagged("a1", "coding", NOW - 1000, 1.0))
        .unwrap();
    s.record_outcome(&tagged("a2", "coding", NOW, 0.0)).unwrap();
    s.record_outcome(&tagged("a3", "docs", NOW, 1.0)).unwrap();
    s.record_outcome(&row("r", "a4", "m", "easy", NOW, Some(1.0)))
        .unwrap();
    assert_eq!(
        s.outcome("r", "a1").unwrap().unwrap().tag.as_deref(),
        Some("coding")
    );
    assert_eq!(s.outcome("r", "a4").unwrap().unwrap().tag, None);
    let tags = s.tag_counts(10).unwrap();
    assert_eq!(
        tags,
        [
            TagCount {
                tag: "coding".into(),
                count: 2,
                last_at: NOW
            },
            TagCount {
                tag: "docs".into(),
                count: 1,
                last_at: NOW
            },
        ]
    );
    let o = s
        .tag_outcomes("coding", NOW, OUTCOME_HALF_LIFE_DAYS)
        .unwrap();
    assert_eq!(o.len(), 1);
    assert_eq!((o[0].n, o[0].account.as_str()), (2, "office"));
    assert!((o[0].w_succ - 1.0).abs() < 1e-6 && (o[0].w_fail - 1.0).abs() < 1e-6);
}

/// T4-1 (todo 0.19.1 #3): goal tags are recorded with dedup and re-arming
/// `last_seen_ms`, and read back most recently used first.
#[test]
fn goal_tags_record_dedup_and_read_back() {
    let _home = crate::TempNanopiHome::new();
    let mut s = Store::open_default().unwrap();
    s.record_goal_tags(&["coding".into(), "docs".into()], 1000)
        .unwrap();
    // Repeat plus a blank entry: no new row, `coding` becomes the newest.
    s.record_goal_tags(&["coding".into(), "  ".into(), "docs".into()], 2000)
        .unwrap();
    let tags = s.known_goal_tags(10).unwrap();
    assert_eq!(
        tags,
        ["coding", "docs"],
        "repeat refreshes, never duplicates"
    );
    // Unknown/blank entries only are a no-op that still succeeds.
    s.record_goal_tags(&["".into(), "  ".into()], 3000).unwrap();
    assert_eq!(s.known_goal_tags(10).unwrap(), ["coding", "docs"]);
    // Most recently used first; the limit applies.
    s.record_goal_tags(&["review".into()], 4000).unwrap();
    assert_eq!(s.known_goal_tags(10).unwrap(), ["review", "coding", "docs"]);
    assert_eq!(s.known_goal_tags(2).unwrap(), ["review", "coding"]);
}

/// T4-4 (todo 0.19.1 #3): goal tags survive closing and reopening the
/// store (`known_goal_tags_in` reads a fresh connection like the panel
/// does). A home whose store was never opened offers nothing.
#[test]
fn goal_tags_persist_across_reopen() {
    let home = crate::TempNanopiHome::new();
    {
        let mut s = Store::open_default().unwrap();
        s.record_goal_tags(&["coding".into(), "docs".into()], 1000)
            .unwrap();
    }
    assert_eq!(
        known_goal_tags_in(home.path(), 100),
        ["coding", "docs"],
        "fresh open still sees the tags"
    );
}
