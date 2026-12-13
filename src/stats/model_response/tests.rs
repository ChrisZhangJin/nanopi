use super::*;

fn sample(model: &str, ok: bool, total_ms: u64, headers: Option<u64>, body: Option<u64>) -> Sample {
    Sample {
        model: model.into(),
        ok,
        total_ms,
        timing: Timing {
            headers_ms: headers,
            body_ms: body,
            retries: 0,
            retry_wait_ms: 0,
        },
    }
}

fn row(model: &str, ok: bool, total_ms: u64) -> Row {
    Row {
        at: 0,
        model: model.into(),
        ok,
        total_ms,
        headers_ms: None,
        body_ms: None,
        retries: 0,
        retry_wait_ms: 0,
    }
}

/// Mean, p50 (nearest rank) and p95 over successes; failures are
/// counted in their own column and never enter a time figure.
#[test]
fn summary_separates_failures_and_computes_percentiles() {
    let mut rows: Vec<Row> = (1..=20).map(|i| row("a/m", true, i * 100)).collect();
    rows.push(row("a/m", false, 90_000));
    rows.push(row("A/M", false, 95_000));
    let s = &summarize(&rows)[0];
    assert_eq!((s.ok, s.failed), (20, 2), "case variants are one model");
    assert_eq!(s.mean_ms, Some(1050.0));
    assert_eq!(s.p50_ms, Some(1000));
    assert_eq!(s.p95_ms, Some(1900));
    // Only failures: no time figure at all, not zero.
    let only_failed = &summarize(&[row("b/m", false, 5_000)])[0];
    assert_eq!((only_failed.ok, only_failed.failed), (0, 1));
    assert_eq!(
        (only_failed.mean_ms, only_failed.p50_ms, only_failed.p95_ms),
        (None, None, None)
    );
    let out = format_model_stats(&[row("b/m", false, 5_000)], None);
    let data = &out[1];
    assert!(
        data.contains('—') && !data.contains("5000") && !data.contains("0ms"),
        "{out:?}"
    );
}

/// A part nobody measured is empty (`—`) and does not drag a mean to
/// zero; the mean only covers requests that have it.
#[test]
fn missing_samples_are_empty_not_zero() {
    let rows = vec![
        Row {
            headers_ms: Some(200),
            body_ms: None,
            ..row("a/m", true, 1_000)
        },
        Row {
            headers_ms: Some(400),
            body_ms: None,
            ..row("a/m", true, 3_000)
        },
        row("a/m", true, 2_000),
    ];
    let s = &summarize(&rows)[0];
    assert_eq!(
        s.mean_headers_ms,
        Some(300.0),
        "the unmeasured request is not a zero"
    );
    assert_eq!(s.mean_body_ms, None);
    assert_eq!(s.mean_retry_wait_ms, None, "nothing retried");
    let out = format_model_stats(&rows, None);
    let cols: Vec<&str> = out[1].split_whitespace().collect();
    // model ok failed avg p50 p95 headers body retries retry-wait
    assert_eq!(cols[0], "a/m");
    assert_eq!(cols[6], "300ms");
    assert_eq!(cols[7], "—", "{out:?}");
    assert_eq!(cols[9], "—", "{out:?}");
    assert!(out.last().unwrap().contains("— = no sample"));
}

/// The store round-trips samples, keeps NULL as NULL, orders by volume.
#[test]
fn store_records_and_aggregates_across_models() {
    let _home = crate::TempNanopiHome::new();
    assert!(stats_lines(None)[0].starts_with("no model responses recorded yet"));
    assert!(
        !crate::stats::db_path().unwrap().exists(),
        "/stats never creates the store"
    );
    let mut s = Store::open_default().unwrap();
    let mut retried = sample("alpha/fast", true, 4_000, Some(300), Some(3_000));
    retried.timing.retries = 2;
    retried.timing.retry_wait_ms = 1_500;
    s.record_model_responses(
        &[
            sample("alpha/fast", true, 1_000, Some(100), Some(800)),
            retried,
            sample("alpha/fast", false, 60_000, None, None),
            sample("beta/slow", true, 20_000, Some(5_000), Some(15_000)),
        ],
        1_000,
    )
    .unwrap();
    let rows = s.model_responses(None).unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[2].headers_ms, None, "unmeasured stays NULL");
    assert!(!rows[2].ok);
    let out = stats_lines(None);
    assert!(
        out[0].starts_with("model") && out[0].contains("p95") && out[0].contains("failed"),
        "{out:?}"
    );
    assert!(
        out[1].starts_with("alpha/fast"),
        "most requests first: {out:?}"
    );
    let cols: Vec<&str> = out[1].split_whitespace().collect();
    assert_eq!(
        &cols[1..9],
        ["2", "1", "2.5s", "1.0s", "4.0s", "200ms", "1.9s", "2"],
        "{out:?}"
    );
    assert_eq!(cols[9], "1.5s");
    assert!(
        out[2].starts_with("beta/slow") && out[2].contains("20.0s"),
        "{out:?}"
    );
    let out = stats_lines(Some("BETA"));
    assert_eq!(out.len(), 3, "{out:?}");
    assert!(stats_lines(Some("zzz"))[0].contains("no model responses matching `zzz`"));
}

/// Retention (30 days) and the row cap trim old samples on write.
#[test]
fn old_samples_expire_and_the_row_cap_holds() {
    let _home = crate::TempNanopiHome::new();
    let mut s = Store::open_default().unwrap();
    let day = 86_400_000i64;
    s.record_model_responses(&[sample("old/m", true, 1, None, None)], 0)
        .unwrap();
    s.record_model_responses(&[sample("new/m", true, 2, None, None)], 31 * day)
        .unwrap();
    let rows = s.model_responses(None).unwrap();
    assert_eq!(
        rows.iter().map(|r| r.model.as_str()).collect::<Vec<_>>(),
        ["new/m"],
        "31-day-old sample is gone"
    );
    s.record_model_responses(
        &[sample("edge/m", true, 3, None, None)],
        31 * day + 30 * day - 1,
    )
    .unwrap();
    assert_eq!(
        s.model_responses(None).unwrap().len(),
        2,
        "29.99 days old is kept"
    );

    let many: Vec<Sample> = (0..(MAX_ROWS as usize + 10))
        .map(|i| sample("cap/m", true, i as u64, None, None))
        .collect();
    s.record_model_responses(&many, 100 * day).unwrap();
    let rows = s.model_responses(Some("cap")).unwrap();
    assert_eq!(rows.len(), MAX_ROWS as usize);
    assert_eq!(
        rows.last().unwrap().total_ms,
        MAX_ROWS as u64 + 9,
        "the newest are kept"
    );
    assert_eq!(rows[0].total_ms, 10, "the oldest went first");
}

/// A v1 store (tool durations only) upgrades in place: data stays, the
/// new tables appear, and the version moves to the current one.
#[test]
fn v1_store_upgrades_to_current_keeping_tool_durations() {
    let _home = crate::TempNanopiHome::new();
    let path = crate::stats::db_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE tool_durations (
                    repo TEXT NOT NULL, tool TEXT NOT NULL, class TEXT NOT NULL,
                    calls INTEGER NOT NULL, total_ms INTEGER NOT NULL, avg_ms REAL NOT NULL,
                    max_ms INTEGER NOT NULL, last_ms INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                    PRIMARY KEY (repo, tool, class));
                 INSERT INTO tool_durations VALUES ('r','bash','cargo test',1,10,10,10,10,1);
                 PRAGMA user_version = 1;",
        )
        .unwrap();
    }
    let mut s = Store::open_default().unwrap();
    assert_eq!(s.tool_durations(None, None, 10).unwrap().len(), 1);
    s.record_model_responses(&[sample("a/m", true, 5, None, None)], 1)
        .unwrap();
    let v: i64 = s
        .conn_for_test()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, crate::stats::tool_durations::SCHEMA_VERSION);
}

/// The collector sees only the final try's headers/body, sums retries
/// and waits, and is a no-op outside a scope.
#[tokio::test]
async fn collector_keeps_the_final_try_and_sums_retries() {
    note_headers(1);
    note_retry(5);
    let (out, t) = collect(async {
        begin_try();
        note_headers(900);
        note_retry(2_000);
        begin_try();
        note_headers(120);
        note_body(3_400);
        note_retry(500);
        begin_try();
        note_headers(80);
        7
    })
    .await;
    assert_eq!(out, 7);
    assert_eq!(
        t,
        Timing {
            headers_ms: Some(80),
            body_ms: None,
            retries: 2,
            retry_wait_ms: 2_500
        }
    );
}
