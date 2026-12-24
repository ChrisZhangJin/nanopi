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
    "usage: /stats tools [--all] [filter] | /stats model-response [filter] | /stats compaction [filter] | /stats outcomes [--unknown] [filter] | /stats difficulty [history | set <key> <value> | apply | dismiss | rollback] | /stats backfill-outcomes [dir]";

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
    /// `/stats compaction [filter]`: recent passes, filtered by target model.
    Compaction { filter: Option<String> },
    /// `/stats outcomes [filter]`: smoothed dispatch success per
    /// account/model × difficulty (`filter` keeps `account/model`
    /// containing it). `unknown` (`--unknown`) lists instead the rows with
    /// a missing identity that the table hides, by kind.
    Outcomes {
        filter: Option<String>,
        unknown: bool,
    },
    /// `/stats difficulty [history]`: the rubric, its calibration and
    /// versions.
    Difficulty { history: bool },
    /// `/stats difficulty set | apply | dismiss | rollback`: for the user,
    /// so only the TUI runs it.
    ChangeDifficulty(super::rubric::Change),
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
        Some(sub @ ("model-response" | "compaction" | "outcomes" | "backfill-outcomes")) => {
            let mut filter: Option<String> = None;
            let mut unknown = false;
            for w in words {
                if sub == "outcomes" && w == "--unknown" {
                    unknown = true;
                } else if w.starts_with("--") {
                    return StatsCmd::Usage(format!("stats: unknown option `{w}`\n{STATS_USAGE}"));
                } else if filter.is_some() {
                    let what = if sub == "backfill-outcomes" {
                        "directory"
                    } else {
                        "filter word"
                    };
                    return StatsCmd::Usage(format!("stats: one {what} only\n{STATS_USAGE}"));
                } else {
                    filter = Some(w.to_string());
                }
            }
            match sub {
                "model-response" => StatsCmd::ModelResponse { filter },
                "compaction" => StatsCmd::Compaction { filter },
                "outcomes" => StatsCmd::Outcomes { filter, unknown },
                _ => StatsCmd::BackfillOutcomes { dir: filter },
            }
        }
        Some("difficulty") => {
            use super::rubric::Change;
            let change = StatsCmd::ChangeDifficulty;
            match words.collect::<Vec<_>>()[..] {
                [] => StatsCmd::Difficulty { history: false },
                ["history"] => StatsCmd::Difficulty { history: true },
                ["apply"] => change(Change::Apply),
                ["dismiss"] => change(Change::Dismiss),
                ["rollback"] => change(Change::Rollback),
                ["set", key, value] => change(Change::Set {
                    key: key.into(),
                    value: value.into(),
                }),
                _ => StatsCmd::Usage(format!(
                    "stats: difficulty takes nothing, history, set <key> <value>, apply, \
                     dismiss or rollback\n{STATS_USAGE}"
                )),
            }
        }
        None => StatsCmd::Usage(STATS_USAGE.into()),
        Some(other) => StatsCmd::Usage(format!(
            "stats: unknown subcommand `{other}`\n{STATS_USAGE}"
        )),
    }
}

use super::sql_err;

pub struct Store {
    /// Shared with the sibling statistics modules (`impl Store` blocks).
    pub(super) conn: rusqlite::Connection,
}

/// Schema version of `stats.db`; only additive changes bump it.
/// v1: `tool_durations`; v2: adds `model_responses`; v3: adds
/// `dispatch_outcomes` and `usage_daily`; v4: adds `dispatch_outcomes.tag`.
pub const SCHEMA_VERSION: i64 = 4;

/// Schema v1: the watchdog's tool duration baseline.
const TOOL_DURATIONS_V1: &str = "CREATE TABLE IF NOT EXISTS tool_durations (
    repo TEXT NOT NULL, tool TEXT NOT NULL, class TEXT NOT NULL,
    calls INTEGER NOT NULL, total_ms INTEGER NOT NULL, avg_ms REAL NOT NULL,
    max_ms INTEGER NOT NULL, last_ms INTEGER NOT NULL, updated_at INTEGER NOT NULL,
    PRIMARY KEY (repo, tool, class));
CREATE INDEX IF NOT EXISTS tool_durations_class ON tool_durations(tool, class);";

impl Store {
    /// Create `stats.db` with mode 0600 *only if it does not exist yet*.
    ///
    /// On POSIX, closing any fd of a file releases ALL of this process's
    /// advisory locks on it — including those held by live SQLite
    /// connections. Opening an existing db here therefore silently drops the
    /// locks of long-lived stores, another process then believes it is the
    /// last connection, checkpoints and deletes the live `-wal`/`-shm`, and
    /// the orphaned WAL reads back as "database disk image is malformed".
    /// (SQLite docs: "How To Corrupt An SQLite Database", POSIX advisory
    /// lock cancellation.) So: `create_new` while the file is still absent
    /// (no connection can exist then, dropping that fd is safe), and chmod
    /// by path — `set_permissions` opens no fd at all.
    #[cfg(unix)]
    fn precreate_private(path: &Path) {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        // If this fails (race lost, read-only dir, ...), SQLite creates the
        // file itself; only the 0600 mode below might then be missing.
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path);
        // Path-based, so this opens no fd and cannot drop SQLite locks.
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }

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
            Self::precreate_private(path);
        }
        let conn = rusqlite::Connection::open(path).map_err(sql_err)?;
        Self::ensure_wal(&conn, busy)?;
        let mut s = Self { conn };
        s.migrate(path.parent())?;
        // An older v4 store may lack this additive table. Don't issue DDL
        // on normal opens of an already initialized store.
        if !s.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'goal_tags')",
            [],
            |row| row.get::<_, bool>(0),
        ).map_err(sql_err)? {
            super::outcome::ensure_goal_tags(&s.conn)?;
        }
        super::rotation::ensure_tables(&s.conn)?;
        super::rubric::ensure_tables(&s.conn)?;
        // `ensure_wal` left only the rest of the time for the steps above.
        s.conn.busy_timeout(busy).map_err(sql_err)?;
        Ok(s)
    }

    /// Switch the database to WAL unless it already is, within `busy`.
    ///
    /// The switch upgrades a read lock to an exclusive one. SQLite does not
    /// call the busy handler for that, so `busy_timeout` alone lets
    /// concurrent first opens fail at once; hence the retry here. Each
    /// attempt gets only the time left, because the statements that do honour
    /// the timeout would otherwise add their own full wait. On success the
    /// connection keeps the time left as its busy timeout.
    fn ensure_wal(conn: &rusqlite::Connection, busy: std::time::Duration) -> Result<(), String> {
        const RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(5);
        let started = std::time::Instant::now();
        let left = || busy.saturating_sub(started.elapsed());
        let is_wal = |mode: &str| mode.eq_ignore_ascii_case("wal");
        loop {
            conn.busy_timeout(left()).map_err(sql_err)?;
            // Read first: another connection may have switched it meanwhile.
            let mode = conn
                .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
                .and_then(|mode| {
                    if is_wal(&mode) {
                        return Ok(mode);
                    }
                    conn.busy_timeout(left())?;
                    conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
                });
            match mode {
                Ok(mode) if is_wal(&mode) => return conn.busy_timeout(left()).map_err(sql_err),
                Ok(mode) => {
                    return Err(format!(
                        "stats store: failed to enable WAL (journal_mode={mode})"
                    ))
                }
                Err(e) if super::is_contention(&e) && !left().is_zero() => {
                    std::thread::sleep(RETRY_DELAY.min(left()));
                }
                Err(e) => return Err(sql_err(e)),
            }
        }
    }

    /// Independent reader: never creates a database, migrates, or changes its
    /// journal mode. The write path handles initialization and WAL upgrades.
    pub(crate) fn open_read_only(path: &Path, busy: std::time::Duration) -> rusqlite::Result<Self> {
        let conn = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        conn.busy_timeout(busy)?;
        Ok(Self { conn })
    }

    /// Bring the schema to [`SCHEMA_VERSION`]. `home` is the directory
    /// holding the store: the legacy files of the very first open live there
    /// (never the process-wide home, which may be another one).
    fn migrate(&mut self, home: Option<&Path>) -> Result<(), String> {
        let version = |conn: &rusqlite::Connection| {
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .map_err(sql_err)
        };
        match version(&self.conn)? {
            SCHEMA_VERSION => return Ok(()),
            v if v > SCHEMA_VERSION => {
                return Err(format!(
                    "stats store schema v{v} is newer than this nanopi (v{SCHEMA_VERSION})"
                ))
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
                Err(format!(
                    "stats store schema v{version} is newer than this nanopi (v{SCHEMA_VERSION})"
                ))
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
        // Every statement is `IF NOT EXISTS` (the v4 column is added only when
        // missing): v0–v3 stores all end at v4.
        tx.execute_batch(TOOL_DURATIONS_V1).map_err(sql_err)?;
        tx.execute_batch(super::model_response::MODEL_RESPONSES_V2)
            .map_err(sql_err)?;
        tx.execute_batch(super::outcome::OUTCOMES_V3)
            .map_err(sql_err)?;
        super::outcome::add_tag_column(&tx)?;
        tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
            .map_err(sql_err)?;
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    /// Fold successful tool calls into `tool_durations`, one UPSERT per
    /// sample, all in one transaction: `calls + 1`, `total_ms + ms`,
    /// `max_ms = max`, `last_ms = ms`, `avg_ms` an EMA
    /// ([`TOOL_DURATION_EMA_ALPHA`]; the first call sets it).
    pub fn record_tool_durations(
        &mut self,
        samples: &[ToolSample],
        now_ms: i64,
    ) -> Result<usize, String> {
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
                stmt.execute(params![
                    s.repo,
                    s.tool,
                    s.class,
                    ms,
                    now_ms,
                    keep,
                    TOOL_DURATION_EMA_ALPHA
                ])
                .map_err(sql_err)?;
            }
        }
        tx.commit().map_err(sql_err)?;
        Ok(samples.len())
    }

    /// The row for one `(repo, tool, class)`, if any call was recorded.
    pub fn tool_duration(
        &self,
        repo: &str,
        tool: &str,
        class: &str,
    ) -> Result<Option<ToolDurationRow>, String> {
        self.conn
            .prepare_cached(
                "SELECT repo, tool, class, calls, total_ms, avg_ms, max_ms, last_ms, updated_at
                 FROM tool_durations WHERE repo = ?1 AND tool = ?2 AND class = ?3",
            )
            .and_then(|mut s| {
                s.query_row(params![repo, tool, class], tool_duration_row)
                    .optional()
            })
            .map_err(sql_err)
    }

    /// Rows by `total_ms` descending, at most `limit`. `repo: None` is every
    /// repo; `filter` keeps classes containing it (plain substring).
    pub fn tool_durations(
        &self,
        repo: Option<&str>,
        filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ToolDurationRow>, String> {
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
            .query_map(
                params![repo, filter, limit.min(i64::MAX as usize) as i64],
                tool_duration_row,
            )
            .map_err(sql_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)
    }
}

fn clip_chars(s: &str, max: usize) -> String {
    crate::util::text::clip(&crate::util::text::collapse_ws(s), max)
}

/// `/stats tools` table. `repo` is the current repo (`None` with `--all`,
/// which adds a repo column); `filter` only phrases the empty-data hint.
pub fn format_tool_stats(
    rows: &[ToolDurationRow],
    repo: Option<&str>,
    filter: Option<&str>,
) -> Vec<String> {
    use crate::mode::agents_strip::display_safe;
    let duration = |ms: u64| {
        if ms < 1000 {
            format!("{ms}ms")
        } else {
            crate::watchdog::format_hms(ms)
        }
    };
    if rows.is_empty() {
        let scope = match repo {
            Some(r) => format!(" for repo `{}`", display_safe(r)),
            None => String::new(),
        };
        let what = match filter {
            Some(f) => format!(
                "no tool calls matching `{}` recorded yet{scope}",
                display_safe(f)
            ),
            None => format!("no tool calls recorded yet{scope}"),
        };
        let hint = if repo.is_some() {
            " (try /stats tools --all)"
        } else {
            ""
        };
        return vec![format!(
            "{what}{hint}; durations of successful agent tool calls are collected while background agents run"
        )];
    }
    const TOOL_COL: usize = 14;
    const CLASS_COL: usize = 28;
    const REPO_COL: usize = 20;
    let repo_w = rows
        .iter()
        .map(|r| r.repo.chars().count())
        .max()
        .unwrap_or(4)
        .clamp(4, REPO_COL);
    let tool_w = rows
        .iter()
        .map(|r| r.tool.chars().count())
        .max()
        .unwrap_or(4)
        .clamp(4, TOOL_COL);
    let class_w = rows
        .iter()
        .map(|r| r.class.chars().count())
        .max()
        .unwrap_or(5)
        .clamp(5, CLASS_COL);
    let line = |repo_cell: Option<String>, cells: [String; 6]| {
        let lead = repo_cell
            .map(|r| format!("{r:<repo_w$}  "))
            .unwrap_or_default();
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
    let scope = repo.map_or_else(
        || "all repos".to_string(),
        |r| format!("repo `{}`", display_safe(r)),
    );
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
        Some(p) if p.exists() => {
            match Store::open(&p).and_then(|s| s.tool_durations(scope, filter, TOOL_STATS_LIMIT)) {
                Ok(rows) => rows,
                Err(e) => return vec![format!("stats: {e}")],
            }
        }
        Some(_) => Vec::new(),
        None => return vec!["stats: cannot resolve NANOPI_HOME".into()],
    };
    format_tool_stats(&rows, scope, filter)
}

#[cfg(test)]
mod tests;
