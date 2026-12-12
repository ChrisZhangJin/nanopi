//! Per-class tool durations (design §3.2): the watchdog's local baseline,
//! one row per `(repo, tool, class)` in `~/.nanopi/stats.db`, plus `/stats
//! tools` parsing and rendering. `repo` is the repo root's directory name,
//! `class` the command class (`cargo build`) or the tool name; no command
//! text, arguments or paths are stored. The average is an exponential moving
//! average, so recent calls weigh more.

use rusqlite::{params, OptionalExtension};
use std::path::Path;

/// Weight of the newest sample in `avg_ms` (an exponential moving average:
/// the first call sets it, then `avg * 0.9 + ms * 0.1`).
pub const TOOL_DURATION_EMA_ALPHA: f64 = 0.1;

/// Most rows `/stats tools` shows.
pub const TOOL_STATS_LIMIT: usize = 50;

/// `/stats` usage text.
pub const STATS_USAGE: &str =
    "usage: /stats tools [--all] [filter] | /stats model-response [filter] | /stats outcomes [filter] | /stats backfill-outcomes [dir]";

/// One successful tool call to fold into `tool_durations`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSample {
    pub repo: String,
    pub tool: String,
    pub class: String,
    pub ms: u64,
}

/// One `tool_durations` row.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDurationRow {
    pub repo: String,
    pub tool: String,
    pub class: String,
    pub calls: u64,
    pub total_ms: u64,
    pub avg_ms: f64,
    pub max_ms: u64,
    pub last_ms: u64,
    /// Unix ms of the last update.
    pub updated_at: i64,
}

fn tool_duration_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ToolDurationRow> {
    let u = |i: usize| -> rusqlite::Result<u64> { r.get::<_, i64>(i).map(|v| v.max(0) as u64) };
    Ok(ToolDurationRow {
        repo: r.get(0)?,
        tool: r.get(1)?,
        class: r.get(2)?,
        calls: u(3)?,
        total_ms: u(4)?,
        avg_ms: r.get(5)?,
        max_ms: u(6)?,
        last_ms: u(7)?,
        updated_at: r.get(8)?,
    })
}

/// A parsed `/stats` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatsCmd {
    /// `/stats tools [--all] [filter]`: the tool duration baseline.
    /// `all` lists every repo; `filter` keeps classes containing it.
    Tools { all: bool, filter: Option<String> },
    /// `/stats model-response [filter]`: model response times across
    /// sessions, per model (`filter` keeps model ids containing it).
    ModelResponse { filter: Option<String> },
    /// `/stats outcomes [filter]`: smoothed dispatch success per
    /// account/model × difficulty (`filter` keeps `account/model`
    /// containing it).
    Outcomes { filter: Option<String> },
    /// `/stats backfill-outcomes [dir]`: import finished agent archives
    /// (default: the project's `.nanopi/agents`) into `dispatch_outcomes`.
    BackfillOutcomes { dir: Option<String> },
    /// Anything else: the message to show.
    Usage(String),
}

/// Parse the arguments after `/stats`.
pub fn parse_stats_args(arg: &str) -> StatsCmd {
    let mut words = arg.split_whitespace();
    match words.next() {
        Some("tools") => {
            let mut all = false;
            let mut filter: Option<String> = None;
            for w in words {
                if w == "--all" {
                    all = true;
                } else if w.starts_with("--") {
                    return StatsCmd::Usage(format!("stats: unknown option `{w}`\n{STATS_USAGE}"));
                } else if filter.is_some() {
                    return StatsCmd::Usage(format!("stats: one filter word only\n{STATS_USAGE}"));
                } else {
                    filter = Some(w.to_string());
                }
            }
            StatsCmd::Tools { all, filter }
        }
        Some(sub @ ("model-response" | "outcomes" | "backfill-outcomes")) => {
            let mut filter: Option<String> = None;
            for w in words {
                if w.starts_with("--") {
                    return StatsCmd::Usage(format!("stats: unknown option `{w}`\n{STATS_USAGE}"));
                } else if filter.is_some() {
                    let what = if sub == "backfill-outcomes" { "directory" } else { "filter word" };
                    return StatsCmd::Usage(format!("stats: one {what} only\n{STATS_USAGE}"));
                } else {
                    filter = Some(w.to_string());
                }
            }
            match sub {
                "model-response" => StatsCmd::ModelResponse { filter },
                "outcomes" => StatsCmd::Outcomes { filter },
                _ => StatsCmd::BackfillOutcomes { dir: filter },
            }
        }
        None => StatsCmd::Usage(STATS_USAGE.into()),
        Some(other) => StatsCmd::Usage(format!("stats: unknown subcommand `{other}`\n{STATS_USAGE}")),
    }
}

fn sql_err(e: rusqlite::Error) -> String {
    format!("stats store: {e}")
}

pub struct Store {
    /// Shared with the sibling statistics modules (`impl Store` blocks).
    pub(super) conn: rusqlite::Connection,
}

/// Schema version of `stats.db`; only additive changes bump it.
/// v1: `tool_durations`; v2: adds `model_responses`; v3: adds
/// `dispatch_outcomes` and `usage_daily`.
pub const SCHEMA_VERSION: i64 = 3;

/// Schema v1: the watchdog's tool duration baseline.
const TOOL_DURATIONS_V1: &str = "CREATE TABLE IF NOT EXISTS tool_durations (
    repo TEXT NOT NULL, tool TEXT NOT NULL, class TEXT NOT NULL,
    calls INTEGER NOT NULL, total_ms INTEGER NOT NULL, avg_ms REAL NOT NULL,
    max_ms INTEGER NOT NULL, last_ms INTEGER NOT NULL, updated_at INTEGER NOT NULL,
    PRIMARY KEY (repo, tool, class));
CREATE INDEX IF NOT EXISTS tool_durations_class ON tool_durations(tool, class);";

impl Store {
    /// Raw connection for tests that inspect tables directly.
    #[cfg(test)]
    pub(crate) fn conn_for_test(&self) -> &rusqlite::Connection {
        &self.conn
    }

    /// Open (creating) the store under `nanopi_home`.
    pub fn open_default() -> Result<Self, String> {
        Self::open(&super::db_path().ok_or("cannot resolve NANOPI_HOME")?)
    }

    pub fn open(path: &Path) -> Result<Self, String> {
        Self::open_with_timeout(path, std::time::Duration::from_secs(5))
    }

    /// As [`open`](Self::open), waiting at most `busy` on a locked database.
    pub fn open_with_timeout(path: &Path, busy: std::time::Duration) -> Result<Self, String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Create with 0600 before SQLite ever sees it.
            let _ = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(path);
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        let conn = rusqlite::Connection::open(path).map_err(sql_err)?;
        conn.busy_timeout(busy).map_err(sql_err)?;
        let mut s = Self { conn };
        s.migrate(path.parent())?;
        Ok(s)
    }

    /// Bring the schema to [`SCHEMA_VERSION`]. `home` is the directory
    /// holding the store: the legacy files of the very first open live there
    /// (never the process-wide home, which may be another one).
    fn migrate(&mut self, home: Option<&Path>) -> Result<(), String> {
        let version = |conn: &rusqlite::Connection| {
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).map_err(sql_err)
        };
        match version(&self.conn)? {
            SCHEMA_VERSION => return Ok(()),
            v if v > SCHEMA_VERSION => {
                return Err(format!("stats store schema v{v} is newer than this nanopi (v{SCHEMA_VERSION})"))
            }
            _ => {}
        }
        // Serialize upgrades and recheck inside the write lock: another
        // connection may have migrated after our first version read.
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        let version = version(&tx)?;
        if version >= SCHEMA_VERSION {
            tx.commit().map_err(sql_err)?;
            return if version == SCHEMA_VERSION {
                Ok(())
            } else {
                Err(format!("stats store schema v{version} is newer than this nanopi (v{SCHEMA_VERSION})"))
            };
        }
        tx.commit().map_err(sql_err)?;
        if version == 0 {
            // v0 → v1, the first open of the new store: before any table is
            // created here, move the old ratings database aside (renamed,
            // with its `-wal`/`-shm`) and remove the legacy JSON baseline
            // files. Releasing the write lock first: the renames need no
            // transaction.
            if let Some(home) = home {
                super::migrate_old_files(home);
            }
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(sql_err)?;
        // Every statement is `IF NOT EXISTS`: v0, v1 and v2 stores all end at v3.
        tx.execute_batch(TOOL_DURATIONS_V1).map_err(sql_err)?;
        tx.execute_batch(super::model_response::MODEL_RESPONSES_V2).map_err(sql_err)?;
        tx.execute_batch(super::outcome::OUTCOMES_V3).map_err(sql_err)?;
        tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}")).map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    /// Fold successful tool calls into `tool_durations`, one UPSERT per
    /// sample, all in one transaction: `calls + 1`, `total_ms + ms`,
    /// `max_ms = max`, `last_ms = ms`, `avg_ms` an EMA
    /// ([`TOOL_DURATION_EMA_ALPHA`]; the first call sets it).
    pub fn record_tool_durations(&mut self, samples: &[ToolSample], now_ms: i64) -> Result<usize, String> {
        if samples.is_empty() {
            return Ok(0);
        }
        let keep = 1.0 - TOOL_DURATION_EMA_ALPHA;
        let tx = self.conn.transaction().map_err(sql_err)?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO tool_durations (repo, tool, class, calls, total_ms, avg_ms, max_ms, last_ms, updated_at)
                     VALUES (?1, ?2, ?3, 1, ?4, ?4, ?4, ?4, ?5)
                     ON CONFLICT(repo, tool, class) DO UPDATE SET
                        calls = calls + 1,
                        total_ms = total_ms + excluded.last_ms,
                        avg_ms = avg_ms * ?6 + excluded.last_ms * ?7,
                        max_ms = MAX(max_ms, excluded.last_ms),
                        last_ms = excluded.last_ms,
                        updated_at = excluded.updated_at",
                )
                .map_err(sql_err)?;
            for s in samples {
                let ms = s.ms.min(i64::MAX as u64) as i64;
                stmt.execute(params![s.repo, s.tool, s.class, ms, now_ms, keep, TOOL_DURATION_EMA_ALPHA])
                    .map_err(sql_err)?;
            }
        }
        tx.commit().map_err(sql_err)?;
        Ok(samples.len())
    }

    /// The row for one `(repo, tool, class)`, if any call was recorded.
    pub fn tool_duration(&self, repo: &str, tool: &str, class: &str) -> Result<Option<ToolDurationRow>, String> {
        self.conn
            .prepare_cached(
                "SELECT repo, tool, class, calls, total_ms, avg_ms, max_ms, last_ms, updated_at
                 FROM tool_durations WHERE repo = ?1 AND tool = ?2 AND class = ?3",
            )
            .and_then(|mut s| s.query_row(params![repo, tool, class], tool_duration_row).optional())
            .map_err(sql_err)
    }

    /// Rows by `total_ms` descending, at most `limit`. `repo: None` is every
    /// repo; `filter` keeps classes containing it (plain substring).
    pub fn tool_durations(&self, repo: Option<&str>, filter: Option<&str>, limit: usize) -> Result<Vec<ToolDurationRow>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT repo, tool, class, calls, total_ms, avg_ms, max_ms, last_ms, updated_at
                 FROM tool_durations
                 WHERE (?1 IS NULL OR repo = ?1) AND (?2 IS NULL OR instr(class, ?2) > 0)
                 ORDER BY total_ms DESC, repo, tool, class LIMIT ?3",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![repo, filter, limit.min(i64::MAX as usize) as i64], tool_duration_row)
            .map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }
}

fn clip_chars(s: &str, max: usize) -> String {
    crate::util::text::clip(&crate::util::text::collapse_ws(s), max)
}

/// `/stats tools` table. `repo` is the current repo (`None` with `--all`,
/// which adds a repo column); `filter` only phrases the empty-data hint.
pub fn format_tool_stats(rows: &[ToolDurationRow], repo: Option<&str>, filter: Option<&str>) -> Vec<String> {
    use crate::mode::agents_strip::display_safe;
    let duration = |ms: u64| if ms < 1000 { format!("{ms}ms") } else { crate::watchdog::format_hms(ms) };
    if rows.is_empty() {
        let scope = match repo {
            Some(r) => format!(" for repo `{}`", display_safe(r)),
            None => String::new(),
        };
        let what = match filter {
            Some(f) => format!("no tool calls matching `{}` recorded yet{scope}", display_safe(f)),
            None => format!("no tool calls recorded yet{scope}"),
        };
        let hint = if repo.is_some() { " (try /stats tools --all)" } else { "" };
        return vec![format!(
            "{what}{hint}; durations of successful agent tool calls are collected while background agents run"
        )];
    }
    const TOOL_COL: usize = 14;
    const CLASS_COL: usize = 28;
    const REPO_COL: usize = 20;
    let repo_w = rows.iter().map(|r| r.repo.chars().count()).max().unwrap_or(4).clamp(4, REPO_COL);
    let tool_w = rows.iter().map(|r| r.tool.chars().count()).max().unwrap_or(4).clamp(4, TOOL_COL);
    let class_w = rows.iter().map(|r| r.class.chars().count()).max().unwrap_or(5).clamp(5, CLASS_COL);
    let line = |repo_cell: Option<String>, cells: [String; 6]| {
        let lead = repo_cell.map(|r| format!("{r:<repo_w$}  ")).unwrap_or_default();
        format!(
            "{lead}{:<tool_w$}  {:<class_w$}  {:>6}  {:>7}  {:>7}  {:>7}",
            cells[0], cells[1], cells[2], cells[3], cells[4], cells[5]
        )
    };
    let all = repo.is_none();
    let header = ["tool", "class", "calls", "avg", "max", "last"].map(String::from);
    let mut out = vec![line(all.then(|| "repo".to_string()), header)];
    for r in rows {
        out.push(line(
            all.then(|| clip_chars(&display_safe(&r.repo), REPO_COL - 1)),
            [
                clip_chars(&display_safe(&r.tool), TOOL_COL - 1),
                clip_chars(&display_safe(&r.class), CLASS_COL - 1),
                r.calls.to_string(),
                duration(r.avg_ms.max(0.0).round() as u64),
                duration(r.max_ms),
                duration(r.last_ms),
            ],
        ));
    }
    let scope = repo.map_or_else(|| "all repos".to_string(), |r| format!("repo `{}`", display_safe(r)));
    out.push(format!(
        "{scope}; successful calls only, by total time; avg = moving average (recent calls weigh more); \
         last = most recent call; at most {TOOL_STATS_LIMIT} rows"
    ));
    out
}

/// Run `/stats tools`: `repo` is the current repo's name (ignored with
/// `--all`). Reads the store only if it exists; never creates it.
pub fn stats_lines(repo: &str, all: bool, filter: Option<&str>) -> Vec<String> {
    let scope = (!all).then_some(repo);
    let rows = match super::db_path() {
        Some(p) if p.exists() => match Store::open(&p).and_then(|s| s.tool_durations(scope, filter, TOOL_STATS_LIMIT)) {
            Ok(rows) => rows,
            Err(e) => return vec![format!("stats: {e}")],
        },
        Some(_) => Vec::new(),
        None => return vec!["stats: cannot resolve NANOPI_HOME".into()],
    };
    format_tool_stats(&rows, scope, filter)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(repo: &str, tool: &str, class: &str, ms: u64) -> ToolSample {
        ToolSample { repo: repo.into(), tool: tool.into(), class: class.into(), ms }
    }

    /// One UPSERT per call: calls + 1, total + ms, max, last, and an EMA
    /// average (the first call sets it, then avg × 0.9 + ms × 0.1).
    #[test]
    fn tool_duration_upsert_counts_totals_ema_max_and_last() {
        let _home = crate::TempNanopiHome::new();
        let mut s = Store::open_default().unwrap();
        assert_eq!(s.tool_duration("nanopi", "bash", "cargo test").unwrap(), None);
        s.record_tool_durations(&[sample("nanopi", "bash", "cargo test", 10_000)], 100).unwrap();
        let r = s.tool_duration("nanopi", "bash", "cargo test").unwrap().unwrap();
        assert_eq!((r.calls, r.total_ms, r.max_ms, r.last_ms, r.updated_at), (1, 10_000, 10_000, 10_000, 100));
        assert!((r.avg_ms - 10_000.0).abs() < 1e-9, "first call sets the average");
        s.record_tool_durations(
            &[sample("nanopi", "bash", "cargo test", 20_000), sample("nanopi", "bash", "cargo test", 5_000)],
            200,
        )
        .unwrap();
        let r = s.tool_duration("nanopi", "bash", "cargo test").unwrap().unwrap();
        assert_eq!((r.calls, r.total_ms, r.max_ms, r.last_ms, r.updated_at), (3, 35_000, 20_000, 5_000, 200));
        // 10000 → 10000×0.9 + 20000×0.1 = 11000 → 11000×0.9 + 5000×0.1 = 10400.
        assert!((r.avg_ms - 10_400.0).abs() < 1e-6, "{}", r.avg_ms);
        // Other keys are separate rows.
        s.record_tool_durations(&[sample("other", "bash", "cargo test", 1), sample("nanopi", "read", "read", 2)], 300)
            .unwrap();
        assert_eq!(s.tool_duration("nanopi", "bash", "cargo test").unwrap().unwrap().calls, 3);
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
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        }
        let v: i64 = s.conn_for_test().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
    }

    /// A newer schema is refused instead of silently misread.
    #[test]
    fn newer_schema_is_refused() {
        let _home = crate::TempNanopiHome::new();
        let path = super::super::db_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        rusqlite::Connection::open(&path).unwrap().execute_batch("PRAGMA user_version = 99").unwrap();
        assert!(Store::open_default().err().unwrap().contains("newer"));
    }

    /// `/stats tools` parsing.
    #[test]
    fn stats_args_parse_tools_all_and_filter() {
        assert_eq!(parse_stats_args("tools"), StatsCmd::Tools { all: false, filter: None });
        assert_eq!(parse_stats_args(" tools --all "), StatsCmd::Tools { all: true, filter: None });
        assert_eq!(parse_stats_args("tools cargo"), StatsCmd::Tools { all: false, filter: Some("cargo".into()) });
        assert_eq!(parse_stats_args("tools --all test"), StatsCmd::Tools { all: true, filter: Some("test".into()) });
        assert_eq!(parse_stats_args("tools test --all"), StatsCmd::Tools { all: true, filter: Some("test".into()) });
        assert!(matches!(parse_stats_args(""), StatsCmd::Usage(m) if m == STATS_USAGE));
        assert_eq!(parse_stats_args("model-response"), StatsCmd::ModelResponse { filter: None });
        assert_eq!(parse_stats_args(" model-response  opus "), StatsCmd::ModelResponse { filter: Some("opus".into()) });
        assert_eq!(parse_stats_args("outcomes"), StatsCmd::Outcomes { filter: None });
        assert_eq!(parse_stats_args("outcomes office/glm"), StatsCmd::Outcomes { filter: Some("office/glm".into()) });
        assert!(matches!(parse_stats_args("outcomes a b"), StatsCmd::Usage(m) if m.contains("one filter word")));
        assert!(matches!(parse_stats_args("outcomes --x"), StatsCmd::Usage(m) if m.contains("unknown option")));
        assert_eq!(parse_stats_args("backfill-outcomes"), StatsCmd::BackfillOutcomes { dir: None });
        assert_eq!(parse_stats_args("backfill-outcomes some/dir"), StatsCmd::BackfillOutcomes { dir: Some("some/dir".into()) });
        assert!(matches!(parse_stats_args("backfill-outcomes a b"), StatsCmd::Usage(m) if m.contains("one directory")));
        assert!(matches!(parse_stats_args("model-response --all"), StatsCmd::Usage(m) if m.contains("unknown option")));
        assert!(matches!(parse_stats_args("model-response a b"), StatsCmd::Usage(m) if m.contains("one filter word")));
        assert!(matches!(parse_stats_args("models"), StatsCmd::Usage(m) if m.contains("unknown subcommand")));
        assert!(matches!(parse_stats_args("tools --bogus"), StatsCmd::Usage(m) if m.contains("unknown option")));
        assert!(matches!(parse_stats_args("tools a b"), StatsCmd::Usage(m) if m.contains("one filter word")));
    }

    /// `/stats tools` output: current repo by default, by total time,
    /// class substring filter, `--all` with a repo column, a friendly line
    /// with no data, and at most 50 rows. Reading never creates the store.
    #[test]
    fn stats_tools_lists_filters_and_spans_repos() {
        let _home = crate::TempNanopiHome::new();
        assert!(stats_lines("nanopi", false, None)[0].starts_with("no tool calls recorded yet for repo `nanopi`"));
        assert!(!super::super::db_path().unwrap().exists(), "/stats never creates the store");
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
        assert!(out[0].starts_with("tool ") && out[0].contains("class") && out[0].contains("calls"), "{out:?}");
        assert!(!out[0].contains("repo"), "no repo column for one repo: {out:?}");
        assert_eq!(out.len(), 1 + 3 + 1, "{out:?}");
        assert!(out[1].contains("cargo test") && out[1].contains("2") && out[1].contains("1m12s"), "{out:?}");
        assert!(out[2].contains("cargo build"), "{out:?}");
        assert!(out[3].contains("read"), "{out:?}");
        assert!(out.iter().all(|l| !l.contains("npm test")), "other repos hidden: {out:?}");
        assert!(out.last().unwrap().starts_with("repo `nanopi`"));

        let out = stats_lines("nanopi", false, Some("test"));
        assert_eq!(out.len(), 3, "{out:?}");
        assert!(out[1].contains("cargo test"));
        let out = stats_lines("nanopi", false, Some("zzz"));
        assert_eq!(out.len(), 1);
        assert!(out[0].contains("no tool calls matching `zzz`") && out[0].contains("--all"), "{out:?}");

        let out = stats_lines("nanopi", true, None);
        assert!(out[0].starts_with("repo "), "{out:?}");
        assert!(out[1].starts_with("webapp") && out[1].contains("npm test") && out[1].contains("8m20s"), "{out:?}");
        assert_eq!(out.len(), 1 + 4 + 1);
        assert!(out.last().unwrap().starts_with("all repos"));
        let out = stats_lines("nanopi", true, Some("test"));
        assert_eq!(out.len(), 1 + 2 + 1, "{out:?}");

        let many: Vec<ToolSample> = (0..60).map(|i| sample("nanopi", "bash", &format!("tool{i:02}"), 1_000 + i)).collect();
        s.record_tool_durations(&many, 2).unwrap();
        assert_eq!(s.tool_durations(Some("nanopi"), None, TOOL_STATS_LIMIT).unwrap().len(), TOOL_STATS_LIMIT);
        assert_eq!(stats_lines("nanopi", false, None).len(), TOOL_STATS_LIMIT + 2);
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
        s.record_tool_durations(&[sample("nanopi", "bash", "cargo test", 1_000)], 1).unwrap();
        drop(s);
        assert!(!feedback.join("ratings.db").exists(), "old db renamed");
        let mut backups: Vec<String> =
            std::fs::read_dir(&feedback).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        backups.sort();
        assert_eq!(backups.len(), 2, "backup + its wal live here: {backups:?}");
        assert!(backups.iter().all(|n| n.starts_with(".ratings.db.backup-")), "{backups:?}");
        let backup_db = feedback.join(backups.iter().find(|n| !n.ends_with("-wal")).unwrap());
        assert_eq!(std::fs::read_to_string(&backup_db).unwrap(), "old ratings");
        assert!(backups.iter().any(|n| n.ends_with("-wal")));
        assert!(!cache.join("tool-durations.json").exists());
        assert!(!cache.join("baseline.key").exists());
        assert_eq!(std::fs::read_to_string(cache.join("other.json")).unwrap(), "keep", "only the two files go");

        // Reopening neither renames nor removes again.
        std::fs::write(feedback.join("unrelated"), "x").unwrap();
        let s = Store::open_default().unwrap();
        assert_eq!(s.tool_durations(None, None, 10).unwrap().len(), 1, "data persists");
        let mut names: Vec<String> =
            std::fs::read_dir(&feedback).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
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
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
        blocker.execute_batch("COMMIT;").unwrap();
    }
}
