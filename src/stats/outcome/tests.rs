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
fn worker_last_used_ignores_synthetic_and_groups_all_difficulties() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("stats.db")).unwrap();
    let older = row("r", "a1", "model", "easy", NOW - 1000, Some(1.0));
    let mut later = row("r", "a2", "model", "hard", NOW, None);
    later.tokens = 0;
    store.record_outcome(&older).unwrap();
    store.record_outcome(&later).unwrap();
    let times = store.query_worker_last_used().unwrap();
    assert_eq!(
        times.get(&("office".into(), "model".into())),
        Some(&(NOW - 1000))
    );
    later.tokens = 1;
    store.record_outcome(&later).unwrap();
    assert_eq!(
        store
            .query_worker_last_used()
            .unwrap()
            .get(&("office".into(), "model".into())),
        Some(&NOW)
    );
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
    // The old row has duration_ms = 0, which is not plausible, so the
    // averages cover the good row only while `n` still counts both.
    assert!((easy.avg_turns - 10.0).abs() < 1e-9);
    assert!((easy.avg_tokens - 1000.0).abs() < 1e-9);
    assert!((easy.avg_duration_ms - 60_000.0).abs() < 1e-9);
    let hard = &stats[2];
    assert!((hard.w_succ - 0.125).abs() < 1e-9 && (hard.w_fail - 0.125).abs() < 1e-9);
}

/// Broken rows (`tokens = 0`, a 3 h stuck duration) stay in `n` and the
/// success weights but never enter the averages routing reads (0.19.3 #1).
#[test]
fn outcome_stats_averages_skip_broken_rows_but_count_them() {
    let _home = crate::TempNanopiHome::new();
    let mut s = Store::open_default().unwrap();
    let mut good1 = row("r", "a1", "m1", "medium", NOW, Some(1.0));
    good1.turns = 10;
    good1.tokens = 1000;
    good1.duration_ms = 60_000;
    s.record_outcome(&good1).unwrap();
    let mut good2 = row("r", "a2", "m1", "medium", NOW, Some(0.0));
    good2.turns = 30;
    good2.tokens = 3000;
    good2.duration_ms = 180_000;
    s.record_outcome(&good2).unwrap();
    // The real broken record: no tokens, three hours of wall time.
    let mut stuck = row("r", "a3", "m1", "medium", NOW, Some(1.0));
    stuck.turns = 0;
    stuck.tokens = 0;
    stuck.duration_ms = 10_800_000;
    s.record_outcome(&stuck).unwrap();

    let agg = s
        .outcome_stats(NOW, OUTCOME_HALF_LIFE_DAYS)
        .unwrap()
        .into_iter()
        .find(|a| a.difficulty == "medium")
        .expect("medium group");
    // Averages cover the two good rows only.
    assert!((agg.avg_turns - 20.0).abs() < 1e-9);
    assert!((agg.avg_tokens - 2000.0).abs() < 1e-9);
    assert!((agg.avg_duration_ms - 120_000.0).abs() < 1e-9);
    // `n` and the success weights still see every row: a stuck run is
    // still an outcome.
    assert_eq!(agg.n, 3);
    assert!((agg.w_succ - 2.0).abs() < 1e-9);
    assert!((agg.w_fail - 1.0).abs() < 1e-9);
}

/// A group whose only row is broken averages to 0, which routing's
/// `measured` closure (`is_finite && > 0`) reads as "no data" (`None`).
#[test]
fn outcome_stats_broken_only_group_averages_to_zero() {
    let _home = crate::TempNanopiHome::new();
    let mut s = Store::open_default().unwrap();
    let mut stuck = row("r", "a1", "m1", "medium", NOW, Some(1.0));
    stuck.tokens = 0;
    stuck.duration_ms = 10_800_000;
    s.record_outcome(&stuck).unwrap();

    let aggs = s.outcome_stats(NOW, OUTCOME_HALF_LIFE_DAYS).unwrap();
    let agg = aggs.iter().find(|a| a.model == "m1").expect("group");
    assert_eq!(agg.n, 1, "the broken row still counts as an outcome");
    assert_eq!(agg.avg_tokens, 0.0);
    assert_eq!(agg.avg_duration_ms, 0.0);
    // The exact predicate src/worker_routing.rs applies to these averages.
    let measured = |v: f64| (v.is_finite() && v > 0.0).then_some(v);
    assert_eq!(measured(agg.avg_tokens), None);
    assert_eq!(measured(agg.avg_duration_ms), None);
}

/// Exactly [`MAX_PLAUSIBLE_DURATION_MS`] (6 h) is plausible; a millisecond
/// over is not.
#[test]
fn outcome_stats_duration_boundary_is_six_hours() {
    let _home = crate::TempNanopiHome::new();
    let mut s = Store::open_default().unwrap();
    let six_hours = MAX_PLAUSIBLE_DURATION_MS as u64;
    let mut edge = row("r", "a1", "m1", "medium", NOW, Some(1.0));
    edge.duration_ms = six_hours;
    edge.tokens = 2000;
    s.record_outcome(&edge).unwrap();
    let mut fine = row("r", "a2", "m2", "medium", NOW, Some(1.0));
    fine.duration_ms = 60_000;
    fine.tokens = 1000;
    s.record_outcome(&fine).unwrap();
    let mut over = row("r", "a3", "m2", "medium", NOW, Some(1.0));
    over.duration_ms = six_hours + 1;
    over.tokens = 999_999;
    s.record_outcome(&over).unwrap();

    let aggs = s.outcome_stats(NOW, OUTCOME_HALF_LIFE_DAYS).unwrap();
    let get = |m: &str| aggs.iter().find(|a| a.model == m).expect("group");
    let edge = get("m1");
    assert!((edge.avg_duration_ms - MAX_PLAUSIBLE_DURATION_MS).abs() < 1e-9);
    assert!((edge.avg_tokens - 2000.0).abs() < 1e-9);
    let over = get("m2");
    assert_eq!(over.n, 2, "the over-6h row still counts as an outcome");
    assert!(
        (over.avg_duration_ms - 60_000.0).abs() < 1e-9,
        "only the in-bound row averages"
    );
    assert!((over.avg_tokens - 1000.0).abs() < 1e-9);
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
    // Title + header + 3 rows + 2 notes; no long names, so no full-name list.
    assert_eq!(out.len(), 7, "{out:?}");
    assert!(out[0].starts_with("Dispatch outcomes"), "{out:?}");
    let words = |l: &str| l.split_whitespace().map(str::to_string).collect::<Vec<_>>();
    assert_eq!(
        words(&out[1]),
        [
            "Account/Model",
            "Difficulty",
            "Success",
            "Samples",
            "Avg",
            "turns",
            "Avg",
            "tokens",
            "Avg",
            "time"
        ],
        "{out:?}"
    );
    assert_eq!(
        words(&out[2]),
        ["office/m1", "hard", "0.60", "2", "4.0", "1.2M", "6m"],
        "{out:?}"
    );
    assert!(
        out[3].starts_with("office/m1") && words(&out[3])[1..3] == ["easy", "0.72"],
        "{out:?}"
    );
    assert!(out[4].starts_with("office/m2"), "{out:?}");
    assert!(
        out[5].starts_with("Success is an estimate") && out[5].contains("half-life"),
        "{out:?}"
    );
    assert!(
        out[6].contains("Samples = scored dispatches")
            && out[6].contains("easy 0–4, medium 5–8, hard 9+"),
        "{out:?}"
    );
    // Model filter keeps the sort and the notes.
    let only = format_outcome_stats(
        &s.outcome_stats(NOW, OUTCOME_HALF_LIFE_DAYS).unwrap(),
        Some("m2"),
    );
    assert_eq!(only.len(), 5, "{only:?}");
    assert!(only[2].starts_with("office/m2"), "{only:?}");
    let none = format_outcome_stats(&[], None);
    assert_eq!(none.len(), 1, "{none:?}");
    assert!(none[0].contains("backfill-outcomes"), "{none:?}");
    let none = format_outcome_stats(&[], Some("m9"));
    assert!(none[0].contains("matching `m9`"), "{none:?}");
}

/// `/stats outcomes` columns line up: numbers are right-aligned and a long
/// or wide (CJK) name is cut, with the full name listed under the table.
#[test]
fn outcome_stats_columns_stay_aligned() {
    use crate::mode::agents_strip::display_width;
    let agg = |account: &str, model: &str, difficulty: &str, n: u64| OutcomeAgg {
        account: account.into(),
        model: model.into(),
        difficulty: difficulty.into(),
        w_succ: n as f64,
        w_fail: 0.0,
        n,
        avg_turns: 12.5,
        avg_tokens: 1_234_567.0,
        avg_duration_ms: 7_200_000.0,
        avg_cache_input: 0.0,
    };
    let long = format!("vendor/{}", "very-long-model-name-".repeat(4));
    let out = format_outcome_stats(
        &[
            agg("office", &long, "hard", 120),
            agg("办公室", "模型", "easy", 3),
            agg("office", "m1", "medium", 7),
        ],
        None,
    );
    let table = &out[1..5];
    let w = display_width(&table[0]);
    assert!(
        table.iter().all(|l| display_width(l) == w),
        "every row as wide as the header: {out:?}"
    );
    // Right-aligned: the sample counts end at the header's `Samples`.
    let end = |l: &str, s: &str| display_width(&l[..l.find(s).unwrap() + s.len()]);
    let samples_end = end(&table[0], "Samples");
    assert_eq!(end(&table[1], " 120 "), samples_end + 1, "{out:?}");
    assert_eq!(end(&table[2], " 7 "), samples_end + 1, "{out:?}");
    assert!(
        table[0].ends_with("Avg time") && table[1].ends_with("2.0h"),
        "{out:?}"
    );
    assert!(table[1].starts_with("office/vendor/very-long") && table[1].contains('…'));
    let full = format!("office/{long}");
    assert!(!table.iter().any(|l| l.contains(&full)), "{out:?}");
    let at = out
        .iter()
        .position(|l| l == "Full names:")
        .expect("full names");
    assert_eq!(out[at + 1], format!("  {full}"), "{out:?}");
    assert!(
        table.iter().any(|l| l.starts_with("办公室/模型 ")),
        "{out:?}"
    );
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

/// Todo 0.19.1 #3: the history backfill takes trusted outcome tags and
/// archived plan tags, skips test/unknown identities, normalises and
/// dedups, never overwrites a newer row, and a rerun inserts nothing.
#[test]
fn goal_tag_backfill_is_trusted_deduped_and_idempotent() {
    let _home = crate::TempNanopiHome::new();
    let mut s = Store::open_default().unwrap();
    let tagged = |run: &str, account: &str, model: &str, at: i64, tag: &str| {
        let mut r = row(run, "a1", model, "easy", at, Some(1.0));
        r.account = account.into();
        r.tag = Some(tag.into());
        r
    };
    for r in [
        tagged("r1", "office", "m", 100, "coding"),
        tagged("r2", "office", "m", 300, "Coding"),
        tagged("r3", "fixture", "fake-model", 400, "fixture-only"),
        tagged("r4", "", "m", 500, "unknown-only"),
        tagged("r5", "office", "(inherit)", 600, "inherit-only"),
    ] {
        s.record_outcome(&r).unwrap();
    }
    // A tag a new dispatch already recorded keeps its own timestamps.
    s.record_goal_tags(&["docs".into()], 9000).unwrap();
    let archived = vec![
        ("review".to_string(), 200),
        ("docs".to_string(), 50),
        ("  ".to_string(), 70),
    ];
    assert_eq!(
        s.backfill_goal_tags(&archived).unwrap(),
        2,
        "coding + review"
    );
    assert_eq!(s.known_goal_tags(10).unwrap(), ["docs", "coding", "review"]);
    let times = |s: &Store, tag: &str| -> (i64, i64) {
        s.conn
            .query_row(
                "SELECT first_seen_ms, last_seen_ms FROM goal_tags WHERE tag = ?1",
                params![tag],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    assert_eq!(times(&s, "coding"), (100, 300), "normalised, merged span");
    assert_eq!(times(&s, "docs"), (9000, 9000), "existing row untouched");
    // Rerun: nothing new, nothing changed.
    assert_eq!(s.backfill_goal_tags(&archived).unwrap(), 0);
    assert_eq!(s.known_goal_tags(10).unwrap(), ["docs", "coding", "review"]);
}

/// Todo 0.19.1 #6: only exact fixture pairs are test data; a missing
/// account or model (empty, `(inherit)`) is unknown, never test data.
#[test]
fn outcome_identity_separates_known_test_and_unknown() {
    use OutcomeIdentity::*;
    assert_eq!(outcome_identity("office", "claude-opus-5-5"), Known);
    assert_eq!(outcome_identity("fixture", "fake-model"), Test);
    assert_eq!(outcome_identity("beta", "org/fake-worker"), Test);
    assert_eq!(
        outcome_identity("office", "fake-model"),
        Known,
        "exact pair only"
    );
    assert_eq!(outcome_identity("", "(inherit)"), Unknown);
    assert_eq!(outcome_identity("", ""), Unknown);
    assert_eq!(outcome_identity("office", "(inherit)"), Unknown);
    assert_eq!(outcome_identity("", "m1"), Unknown);
    assert!(routable_identity("office", "m1"));
    assert!(!routable_identity("fixture", "fake-model"));
    assert!(!routable_identity("", "(inherit)"));
}

/// `/stats outcomes` shows only known identities; test and unknown rows
/// are hidden from the table but stay in the store.
#[test]
fn outcome_stats_hide_test_and_unknown_identities() {
    let _home = crate::TempNanopiHome::new();
    let mut s = Store::open_default().unwrap();
    let mut rows = Vec::new();
    for (i, (acct, m)) in [
        ("fixture", "fake-model"),
        ("fixture", "fake-model"),
        ("", "(inherit)"),
        ("", ""),
        ("office", "m1"),
    ]
    .iter()
    .enumerate()
    {
        let mut r = row("r", &format!("a{i}"), m, "", NOW, Some(1.0));
        r.account = acct.to_string();
        rows.push(r);
    }
    for r in &rows {
        s.record_outcome(r).unwrap();
    }
    let aggs = s.outcome_stats(NOW, OUTCOME_HALF_LIFE_DAYS).unwrap();
    let out = format_outcome_stats(&aggs, None);
    // Title + header + the one known row + 2 notes.
    assert_eq!(out.len(), 5, "{out:?}");
    assert!(out[2].starts_with("office/m1 "), "{out:?}");
    // Missing difficulty is shown as unrated, not easy.
    assert_eq!(out[2].split_whitespace().nth(1), Some("unrated"), "{out:?}");
    assert!(
        !out.iter().any(|l| l.contains("fixture")
            || l.contains("fake-model")
            || l.contains("(inherit)")
            || l.starts_with('/')),
        "{out:?}"
    );
    // Only abnormal rows: same as no data.
    let odd: Vec<_> = aggs
        .iter()
        .filter(|a| a.account != "office")
        .cloned()
        .collect();
    assert_eq!(odd.len(), aggs.len() - 1, "{aggs:?}");
    let empty = format_outcome_stats(&odd, None);
    assert_eq!(empty.len(), 1, "{empty:?}");
    assert!(empty[0].starts_with("no dispatch outcomes"), "{empty:?}");
    // Hidden, not deleted.
    let kept = s.outcome("r", "a0").unwrap().expect("fixture row kept");
    assert_eq!(
        (kept.account.as_str(), kept.model.as_str()),
        ("fixture", "fake-model")
    );
}

fn store_with_mixed_identities() -> Store {
    let mut s = Store::open_default().unwrap();
    for (i, (acct, m, diff)) in [
        ("", "(inherit)", ""),
        ("", "(inherit)", ""),
        ("", "(inherit)", "easy"),
        ("", "", ""),
        ("office", "(inherit)", "easy"),
        ("fixture", "fake-model", ""),
        ("office", "m1", "easy"),
    ]
    .iter()
    .enumerate()
    {
        let mut r = row("r", &format!("a{i}"), m, diff, NOW, Some(1.0));
        r.account = acct.to_string();
        s.record_outcome(&r).unwrap();
    }
    s
}

/// `/stats outcomes --unknown` tells the hidden rows apart by what is
/// missing and by difficulty, counts samples, and changes nothing.
#[test]
fn unknown_view_distinguishes_missing_and_inherit_rows() {
    let _home = crate::TempNanopiHome::new();
    let s = store_with_mixed_identities();
    let aggs = s.outcome_stats(NOW, OUTCOME_HALF_LIFE_DAYS).unwrap();
    let out = format_unknown_outcome_stats(&aggs, None);
    // Title + header + 4 groups + note.
    assert_eq!(out.len(), 7, "{out:?}");
    fn cells(l: &str) -> Vec<&str> {
        l.split("  ")
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .collect()
    }
    assert_eq!(
        cells(&out[2]),
        ["account missing, model (inherit)", "unrated", "2"],
        "{out:?}"
    );
    let rest: Vec<_> = out[3..6].iter().map(|l| cells(l)).collect();
    for want in [
        ["account and model missing", "unrated", "1"],
        ["account missing, model (inherit)", "easy", "1"],
        ["model (inherit)", "easy", "1"],
    ] {
        assert!(rest.iter().any(|c| c == &want), "{want:?} in {out:?}");
    }
    assert!(out[6].contains("excluded from routing"), "{out:?}");
    // Known and test rows are not listed.
    assert!(
        !out.iter()
            .any(|l| l.contains("m1") || l.contains("fixture")),
        "{out:?}"
    );
    assert_eq!(unknown_identity_kind("office", "m1"), None);
    assert_eq!(unknown_identity_kind("fixture", "fake-model"), None);
    // Filter matches the raw account/model; no match is a single line.
    let none = format_unknown_outcome_stats(&aggs, Some("zzz"));
    assert_eq!(none, ["no unknown-identity dispatch outcomes recorded"]);
    let only = format_unknown_outcome_stats(&aggs, Some("office/(inherit)"));
    assert_eq!(only.len(), 4, "{only:?}");
    // Read-only: every row is still there.
    let n: i64 = s
        .conn_for_test()
        .query_row("SELECT COUNT(*) FROM dispatch_outcomes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 7);
}

/// One `/stats outcomes` command prints its table exactly once: the
/// title, header and both notes each appear once, no line repeats, a second
/// run is identical, and the unknown rows add nothing to it. Offline: a
/// scratch store only. (The "two repeated statistic blocks" in the trial
/// paste were not reproduced; this pins the single-command behaviour.)
#[test]
fn outcomes_command_prints_its_output_once() {
    let _home = crate::TempNanopiHome::new();
    let _s = store_with_mixed_identities();
    let cwd = std::env::temp_dir();
    let (out, ok) = crate::stats::command_lines("outcomes", &cwd);
    assert!(ok, "{out:?}");
    let count = |p: &str| out.iter().filter(|l| l.starts_with(p)).count();
    assert_eq!(count("Dispatch outcomes by account/model"), 1, "{out:?}");
    assert_eq!(count("Account/Model"), 1, "{out:?}");
    assert_eq!(count("Success is an estimate"), 1, "{out:?}");
    assert_eq!(count("Samples = scored"), 1, "{out:?}");
    // 4 table lines (title, header, one known row) + 2 notes = 5, no repeats.
    assert_eq!(out.len(), 5, "{out:?}");
    let mut seen = std::collections::HashSet::new();
    assert!(
        out.iter().all(|l| seen.insert(l.clone())),
        "repeated line: {out:?}"
    );
    assert_eq!(crate::stats::command_lines("outcomes", &cwd).0, out);
    // The diagnostic is its own output: `--unknown` prints one block and
    // never the table; the default view never mentions the hidden rows.
    let (unk, ok) = crate::stats::command_lines("outcomes --unknown", &cwd);
    assert!(ok, "{unk:?}");
    assert_eq!(
        unk.iter()
            .filter(|l| l.starts_with("Dispatch outcomes"))
            .count(),
        1,
        "{unk:?}"
    );
    assert!(
        !unk.iter().any(|l| l.starts_with("Account/Model")),
        "{unk:?}"
    );
    assert!(
        !out.iter()
            .any(|l| l.contains("unknown") || l.contains("(inherit)")),
        "{out:?}"
    );
}

/// `avg_cache_input` averages `cache_input` over the same plausible rows
/// as `avg_tokens`; implausible rows (no tokens, over 6 h) stay out.
#[test]
fn outcome_stats_average_cache_input_over_plausible_rows() {
    let _home = crate::TempNanopiHome::new();
    let mut s = Store::open_default().unwrap();
    let mut a = row("r", "a1", "m1", "easy", NOW, Some(1.0));
    a.tokens = 2000;
    a.cache_input = 1500;
    s.record_outcome(&a).unwrap();
    let mut b = row("r", "a2", "m1", "easy", NOW, Some(1.0));
    b.tokens = 1000;
    b.cache_input = 500;
    s.record_outcome(&b).unwrap();
    let mut stuck = row("r", "a3", "m1", "easy", NOW, Some(0.0));
    stuck.tokens = 0;
    stuck.cache_input = 9_000_000;
    s.record_outcome(&stuck).unwrap();
    let mut long = row("r", "a4", "m1", "easy", NOW, Some(1.0));
    long.duration_ms = MAX_PLAUSIBLE_DURATION_MS as u64 + 1;
    long.cache_input = 9_000_000;
    s.record_outcome(&long).unwrap();
    let aggs = s.outcome_stats(NOW, OUTCOME_HALF_LIFE_DAYS).unwrap();
    let agg = aggs.iter().find(|a| a.model == "m1").expect("group");
    assert_eq!(agg.n, 4);
    assert!((agg.avg_tokens - 1500.0).abs() < 1e-9);
    assert!((agg.avg_cache_input - 1000.0).abs() < 1e-9, "{agg:?}");
}
