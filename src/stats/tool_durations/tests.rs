use super::*;

fn sample(repo: &str, tool: &str, class: &str, ms: u64) -> ToolSample {
    ToolSample {
        repo: repo.into(),
        tool: tool.into(),
        class: class.into(),
        ms,
    }
}

/// One UPSERT per call: calls + 1, total + ms, max, last, and an EMA
/// average (the first call sets it, then avg × 0.9 + ms × 0.1).
#[test]
fn tool_duration_upsert_counts_totals_ema_max_and_last() {
    let _home = crate::TempNanopiHome::new();
    let mut s = Store::open_default().unwrap();
    assert_eq!(
        s.tool_duration("nanopi", "bash", "cargo test").unwrap(),
        None
    );
    s.record_tool_durations(&[sample("nanopi", "bash", "cargo test", 10_000)], 100)
        .unwrap();
    let r = s
        .tool_duration("nanopi", "bash", "cargo test")
        .unwrap()
        .unwrap();
    assert_eq!(
        (r.calls, r.total_ms, r.max_ms, r.last_ms, r.updated_at),
        (1, 10_000, 10_000, 10_000, 100)
    );
    assert!(
        (r.avg_ms - 10_000.0).abs() < 1e-9,
        "first call sets the average"
    );
    s.record_tool_durations(
        &[
            sample("nanopi", "bash", "cargo test", 20_000),
            sample("nanopi", "bash", "cargo test", 5_000),
        ],
        200,
    )
    .unwrap();
    let r = s
        .tool_duration("nanopi", "bash", "cargo test")
        .unwrap()
        .unwrap();
    assert_eq!(
        (r.calls, r.total_ms, r.max_ms, r.last_ms, r.updated_at),
        (3, 35_000, 20_000, 5_000, 200)
    );
    // 10000 → 10000×0.9 + 20000×0.1 = 11000 → 11000×0.9 + 5000×0.1 = 10400.
    assert!((r.avg_ms - 10_400.0).abs() < 1e-6, "{}", r.avg_ms);
    // Other keys are separate rows.
    s.record_tool_durations(
        &[
            sample("other", "bash", "cargo test", 1),
            sample("nanopi", "read", "read", 2),
        ],
        300,
    )
    .unwrap();
    assert_eq!(
        s.tool_duration("nanopi", "bash", "cargo test")
            .unwrap()
            .unwrap()
            .calls,
        3
    );
    assert_eq!(s.tool_durations(None, None, 50).unwrap().len(), 3);
}

/// The store file is 0600 inside a 0700 directory, and the schema
/// version is set.
#[test]
fn store_file_and_dir_permissions() {
    let _home = crate::TempNanopiHome::new();
    let s = Store::open_default().unwrap();
    let path = super::super::db_path().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    let v: i64 = s
        .conn_for_test()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, SCHEMA_VERSION);
}

/// A newer schema is refused instead of silently misread.
#[test]
fn newer_schema_is_refused() {
    let _home = crate::TempNanopiHome::new();
    let path = super::super::db_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("PRAGMA user_version = 99")
        .unwrap();
    assert!(Store::open_default().err().unwrap().contains("newer"));
}

/// `/stats tools` parsing.
#[test]
fn stats_args_parse_tools_all_and_filter() {
    assert_eq!(
        parse_stats_args("tools"),
        StatsCmd::Tools {
            all: false,
            filter: None
        }
    );
    assert_eq!(
        parse_stats_args(" tools --all "),
        StatsCmd::Tools {
            all: true,
            filter: None
        }
    );
    assert_eq!(
        parse_stats_args("tools cargo"),
        StatsCmd::Tools {
            all: false,
            filter: Some("cargo".into())
        }
    );
    assert_eq!(
        parse_stats_args("tools --all test"),
        StatsCmd::Tools {
            all: true,
            filter: Some("test".into())
        }
    );
    assert_eq!(
        parse_stats_args("tools test --all"),
        StatsCmd::Tools {
            all: true,
            filter: Some("test".into())
        }
    );
    assert!(matches!(parse_stats_args(""), StatsCmd::Usage(m) if m == STATS_USAGE));
    assert_eq!(
        parse_stats_args("model-response"),
        StatsCmd::ModelResponse { filter: None }
    );
    assert_eq!(
        parse_stats_args(" model-response  opus "),
        StatsCmd::ModelResponse {
            filter: Some("opus".into())
        }
    );
    assert_eq!(
        parse_stats_args("outcomes"),
        StatsCmd::Outcomes { filter: None }
    );
    assert_eq!(
        parse_stats_args("outcomes office/glm"),
        StatsCmd::Outcomes {
            filter: Some("office/glm".into())
        }
    );
    assert!(
        matches!(parse_stats_args("outcomes a b"), StatsCmd::Usage(m) if m.contains("one filter word"))
    );
    assert!(
        matches!(parse_stats_args("outcomes --x"), StatsCmd::Usage(m) if m.contains("unknown option"))
    );
    assert_eq!(
        parse_stats_args("backfill-outcomes"),
        StatsCmd::BackfillOutcomes { dir: None }
    );
    assert_eq!(
        parse_stats_args("backfill-outcomes some/dir"),
        StatsCmd::BackfillOutcomes {
            dir: Some("some/dir".into())
        }
    );
    assert!(
        matches!(parse_stats_args("backfill-outcomes a b"), StatsCmd::Usage(m) if m.contains("one directory"))
    );
    assert!(
        matches!(parse_stats_args("model-response --all"), StatsCmd::Usage(m) if m.contains("unknown option"))
    );
    assert!(
        matches!(parse_stats_args("model-response a b"), StatsCmd::Usage(m) if m.contains("one filter word"))
    );
    assert!(
        matches!(parse_stats_args("models"), StatsCmd::Usage(m) if m.contains("unknown subcommand"))
    );
    assert!(
        matches!(parse_stats_args("tools --bogus"), StatsCmd::Usage(m) if m.contains("unknown option"))
    );
    assert!(
        matches!(parse_stats_args("tools a b"), StatsCmd::Usage(m) if m.contains("one filter word"))
    );
}

/// `/stats tools` output: current repo by default, by total time,
/// class substring filter, `--all` with a repo column, a friendly line
/// with no data, and at most 50 rows. Reading never creates the store.
#[test]
fn stats_tools_lists_filters_and_spans_repos() {
    let _home = crate::TempNanopiHome::new();
    assert!(stats_lines("nanopi", false, None)[0]
        .starts_with("no tool calls recorded yet for repo `nanopi`"));
    assert!(
        !super::super::db_path().unwrap().exists(),
        "/stats never creates the store"
    );
    let mut s = Store::open_default().unwrap();
    s.record_tool_durations(
        &[
            sample("nanopi", "bash", "cargo test", 72_000),
            sample("nanopi", "bash", "cargo test", 72_000),
            sample("nanopi", "bash", "cargo build", 30_000),
            sample("nanopi", "read", "read", 120),
            sample("webapp", "bash", "npm test", 500_000),
        ],
        1,
    )
    .unwrap();
    let out = stats_lines("nanopi", false, None);
    assert!(
        out[0].starts_with("tool ") && out[0].contains("class") && out[0].contains("calls"),
        "{out:?}"
    );
    assert!(
        !out[0].contains("repo"),
        "no repo column for one repo: {out:?}"
    );
    assert_eq!(out.len(), 1 + 3 + 1, "{out:?}");
    assert!(
        out[1].contains("cargo test") && out[1].contains("2") && out[1].contains("1m12s"),
        "{out:?}"
    );
    assert!(out[2].contains("cargo build"), "{out:?}");
    assert!(out[3].contains("read"), "{out:?}");
    assert!(
        out.iter().all(|l| !l.contains("npm test")),
        "other repos hidden: {out:?}"
    );
    assert!(out.last().unwrap().starts_with("repo `nanopi`"));

    let out = stats_lines("nanopi", false, Some("test"));
    assert_eq!(out.len(), 3, "{out:?}");
    assert!(out[1].contains("cargo test"));
    let out = stats_lines("nanopi", false, Some("zzz"));
    assert_eq!(out.len(), 1);
    assert!(
        out[0].contains("no tool calls matching `zzz`") && out[0].contains("--all"),
        "{out:?}"
    );

    let out = stats_lines("nanopi", true, None);
    assert!(out[0].starts_with("repo "), "{out:?}");
    assert!(
        out[1].starts_with("webapp") && out[1].contains("npm test") && out[1].contains("8m20s"),
        "{out:?}"
    );
    assert_eq!(out.len(), 1 + 4 + 1);
    assert!(out.last().unwrap().starts_with("all repos"));
    let out = stats_lines("nanopi", true, Some("test"));
    assert_eq!(out.len(), 1 + 2 + 1, "{out:?}");

    let many: Vec<ToolSample> = (0..60)
        .map(|i| sample("nanopi", "bash", &format!("tool{i:02}"), 1_000 + i))
        .collect();
    s.record_tool_durations(&many, 2).unwrap();
    assert_eq!(
        s.tool_durations(Some("nanopi"), None, TOOL_STATS_LIMIT)
            .unwrap()
            .len(),
        TOOL_STATS_LIMIT
    );
    assert_eq!(
        stats_lines("nanopi", false, None).len(),
        TOOL_STATS_LIMIT + 2
    );
}

/// The old ratings database is renamed (with its `-wal`/`-shm`) to a
/// timestamped backup on first open, the two legacy JSON files are
/// removed, other files stay, and a second open backs up nothing new.
#[test]
fn first_open_backs_up_the_old_ratings_db_and_json_baseline() {
    let _home = crate::TempNanopiHome::new();
    let home = crate::paths::nanopi_home().unwrap();
    let feedback = home.join("feedback");
    std::fs::create_dir_all(&feedback).unwrap();
    std::fs::write(feedback.join("ratings.db"), "old ratings").unwrap();
    std::fs::write(feedback.join("ratings.db-wal"), "wal").unwrap();
    let cache = home.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("tool-durations.json"), "{}").unwrap();
    std::fs::write(cache.join("baseline.key"), [7u8; 32]).unwrap();
    std::fs::write(cache.join("other.json"), "keep").unwrap();

    let mut s = Store::open_default().unwrap();
    s.record_tool_durations(&[sample("nanopi", "bash", "cargo test", 1_000)], 1)
        .unwrap();
    drop(s);
    assert!(!feedback.join("ratings.db").exists(), "old db renamed");
    let mut backups: Vec<String> = std::fs::read_dir(&feedback)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    backups.sort();
    assert_eq!(backups.len(), 2, "backup + its wal live here: {backups:?}");
    assert!(
        backups.iter().all(|n| n.starts_with(".ratings.db.backup-")),
        "{backups:?}"
    );
    let backup_db = feedback.join(backups.iter().find(|n| !n.ends_with("-wal")).unwrap());
    assert_eq!(std::fs::read_to_string(&backup_db).unwrap(), "old ratings");
    assert!(backups.iter().any(|n| n.ends_with("-wal")));
    assert!(!cache.join("tool-durations.json").exists());
    assert!(!cache.join("baseline.key").exists());
    assert_eq!(
        std::fs::read_to_string(cache.join("other.json")).unwrap(),
        "keep",
        "only the two files go"
    );

    // Reopening neither renames nor removes again.
    std::fs::write(feedback.join("unrelated"), "x").unwrap();
    let s = Store::open_default().unwrap();
    assert_eq!(
        s.tool_durations(None, None, 10).unwrap().len(),
        1,
        "data persists"
    );
    let mut names: Vec<String> = std::fs::read_dir(&feedback)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names.len(), 3, "no new backups on reopen: {names:?}");
}

/// No old database: opening still works and removes only the two JSON
/// files when they exist.
#[test]
fn first_open_without_an_old_db_is_fine() {
    let _home = crate::TempNanopiHome::new();
    let cache = crate::paths::nanopi_home().unwrap().join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("tool-durations.json"), "{}").unwrap();
    assert!(Store::open_default().is_ok());
    assert!(!cache.join("tool-durations.json").exists());
}

/// A locked stats DB fails fast (busy timeout), never hanging the caller.
#[test]
fn locked_database_fails_within_the_busy_timeout() {
    let _home = crate::TempNanopiHome::new();
    let path = super::super::db_path().unwrap();
    drop(Store::open_default().unwrap());
    let blocker = rusqlite::Connection::open(&path).unwrap();
    blocker.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    let started = std::time::Instant::now();
    let result = Store::open_with_timeout(&path, std::time::Duration::from_millis(250))
        .and_then(|mut s| s.record_tool_durations(&[sample("r", "t", "c", 1)], 1));
    assert!(result.is_err());
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    blocker.execute_batch("COMMIT;").unwrap();
}
