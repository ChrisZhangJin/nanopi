//! Independent statistics module (`crate::stats`): time statistics with one
//! SQLite store, `~/.nanopi/stats.db` (file 0600, dir 0700), schema version
//! via `PRAGMA user_version`. First dataset: the watchdog's per-class tool
//! duration baseline ([`tool_durations`], `/stats tools`) and per-request model
//! response samples ([`model_response`], `/stats model-response`). Later
//! statistics each get their own submodule and table here.

pub mod model_response;
pub mod outcome;
pub mod outcome_archive;
pub mod tool_durations;

use std::path::{Path, PathBuf};

/// Run a `/stats …` argument string for a session in `cwd` (shared by the
/// TUI and `nanopi stats`). The bool is false for a usage error or a
/// `stats:` failure line.
pub fn command_lines(arg: &str, cwd: &Path) -> (Vec<String>, bool) {
    use tool_durations::StatsCmd;
    let lines = match tool_durations::parse_stats_args(arg) {
        StatsCmd::Tools { all, filter } => {
            tool_durations::stats_lines(&crate::watchdog::repo_name(cwd), all, filter.as_deref())
        }
        StatsCmd::ModelResponse { filter } => model_response::stats_lines(filter.as_deref()),
        StatsCmd::Outcomes { filter } => outcome::stats_lines(filter.as_deref()),
        StatsCmd::BackfillOutcomes { dir } => outcome_archive::backfill_lines(dir.as_deref(), cwd),
        StatsCmd::Usage(msg) => {
            return (msg.lines().map(str::to_string).collect(), arg.trim().is_empty());
        }
    };
    let ok = !lines.first().is_some_and(|l| l.starts_with("stats:"));
    (lines, ok)
}

/// Where the statistics store lives: `<nanopi_home>/stats.db`.
pub fn db_path() -> Option<PathBuf> {
    Some(db_path_in(&crate::paths::nanopi_home()?))
}

/// The store inside an explicit home directory.
pub fn db_path_in(home: &Path) -> PathBuf {
    home.join("stats.db")
}

/// A store error as the `stats store: …` line every submodule reports.
pub(crate) fn sql_err(e: rusqlite::Error) -> String {
    format!("stats store: {e}")
}

/// `v` as an SQLite INTEGER, saturating at `i64::MAX`.
pub(crate) fn clamp_i64(v: u64) -> i64 {
    v.min(i64::MAX as u64) as i64
}

/// Rename `src` (with its possible `-wal` / `-shm` companions) to a
/// non-clobbering timestamped backup next to itself. Best-effort: a missing
/// file is not an error, failures are debug-logged, startup never fails here.
/// The old database is kept, never deleted.
fn backup_sqlite_file(src: &Path) {
    let Ok(meta) = std::fs::metadata(src) else { return };
    if !meta.is_file() {
        return;
    }
    let (dir, name) = match (src.parent(), src.file_name().and_then(|n| n.to_str())) {
        (Some(d), Some(n)) => (d, n.to_owned()),
        _ => return,
    };
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    // First choice `.<name>.backup-<stamp>`, then `.2`, `.3`, …: never overwrite.
    let mut target = dir.join(format!(".{name}.backup-{stamp}"));
    let mut n = 1;
    while target.exists() {
        n += 1;
        target = dir.join(format!(".{name}.backup-{stamp}.{n}"));
    }
    if let Err(e) = std::fs::rename(src, &target) {
        crate::note!("nanopi: debug: cannot back up {}: {e}", src.display());
        return;
    }
    // A stale `-wal`/`-shm` of the old database would corrupt a future
    // `ratings.db`; move it next to the backup. Missing companions are fine.
    let Some(backup) = target.file_name().and_then(|f| f.to_str()) else { return };
    for suffix in ["-wal", "-shm"] {
        let old = dir.join(format!("{name}{suffix}"));
        if old.is_file() {
            let _ = std::fs::rename(&old, dir.join(format!("{backup}{suffix}")));
        }
    }
}

/// First open of the new store: rename the old ratings database (kept, never
/// deleted) and remove the two legacy JSON baseline files. Missing files are
/// fine; failures never block startup.
fn migrate_old_files(home: &Path) {
    backup_sqlite_file(&home.join("feedback").join("ratings.db"));
    // Pre-SQLite baseline cache: only these two files, a missing one is fine.
    let cache = home.join("cache");
    let _ = std::fs::remove_file(cache.join("tool-durations.json"));
    let _ = std::fs::remove_file(cache.join("baseline.key"));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The backup name is timestamped and never overwrites: a second file
    /// placed after the first rename survives a second rename in the same
    /// second.
    #[test]
    fn backup_never_overwrites_and_moves_companions() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ratings.db");
        std::fs::write(&db, "one").unwrap();
        backup_sqlite_file(&db);
        assert!(!db.exists());
        std::fs::write(&db, "two").unwrap();
        std::fs::write(dir.path().join("ratings.db-wal"), "w").unwrap();
        backup_sqlite_file(&db);
        let mut names: Vec<String> =
            std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names.len(), 3, "backup 1, backup 2, its wal, nothing else: {names:?}");
        assert!(names.iter().all(|n| n.starts_with(".ratings.db.backup-")), "{names:?}");
        let second = names.iter().find(|n| n.ends_with(".2")).expect("the clashing name gains .2");
        assert_eq!(std::fs::read_to_string(dir.path().join(second)).unwrap(), "two");
        assert!(names.iter().any(|n| n.ends_with("-wal")), "wal moved next to its backup: {names:?}");
    }

    /// A missing file, a directory in its place and a non-UTF-8 name are all
    /// quietly skipped.
    #[test]
    #[cfg(unix)]
    fn backup_ignores_missing_and_odd_files() {
        let dir = tempfile::tempdir().unwrap();
        backup_sqlite_file(&dir.path().join("missing.db"));
        let as_dir = dir.path().join("adir.db");
        std::fs::create_dir_all(&as_dir).unwrap();
        backup_sqlite_file(&as_dir);
        assert!(as_dir.is_dir(), "a directory is never renamed");
        let non_utf8 = dir.path().join(std::ffi::OsStr::from_bytes(b"bad\xff.db"));
        std::fs::write(&non_utf8, "x").unwrap();
        backup_sqlite_file(&non_utf8);
        assert!(non_utf8.exists(), "a non-UTF-8 name is skipped, not destroyed");
    }

    use std::os::unix::ffi::OsStrExt;
}
