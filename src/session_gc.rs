//! Session-file retention for `~/.nanopi/sessions/`.
//!
//! Session transcripts are append-only (compaction appends a
//! `Compaction` entry and never rewrites earlier ones) and a bare
//! `nanopi` resumes the cwd's last session, so without pruning the
//! directory grows without bound. This module lists the session files
//! and deletes old ones under a [`SessionConfig`] policy (`[session]`
//! in config.toml), both at startup ([`startup_prune`]) and on demand
//! (`/sessions clean` in the TUI).
//!
//! What is considered at all: regular files directly in the sessions
//! dir named `<id>.jsonl`, where `<id>` passes
//! [`crate::session::validate_session_id`]. Symlinks, directories, the
//! `active` index and anything else are never touched.
//!
//! What is never deleted ([`Protection`]):
//!   - the session file of the current process;
//!   - every session listed in `active` (each project's last session,
//!     which a bare `nanopi` resumes);
//!   - sessions the user named with `/name`;
//!   - any file modified within [`RECENT_GRACE`] — another nanopi
//!     process may still be writing it.
//!
//! Age is judged by file mtime, not the header timestamp: the header
//! records when a session was *created*, but a session resumed every
//! day for a month is in active use, and every append bumps the mtime.

use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::config::SessionConfig;
use crate::session::{validate_session_id, SessionEntry};

/// Files modified more recently than this are never deleted.
pub const RECENT_GRACE: Duration = Duration::from_secs(60 * 60);

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const MIB: u64 = 1024 * 1024;

/// Why a session file must not be deleted. Ordered by how strong the
/// reason is; a file with several reasons reports the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Protection {
    /// The session this process is using.
    Current,
    /// Listed in `active`: some project's last session.
    Active,
    /// Has a user-given `/name`.
    Named,
    /// Modified within [`RECENT_GRACE`].
    Recent,
}

impl Protection {
    pub fn label(self) -> &'static str {
        match self {
            Protection::Current => "current",
            Protection::Active => "active",
            Protection::Named => "named",
            Protection::Recent => "recent",
        }
    }
}

/// One session file on disk.
#[derive(Debug, Clone)]
pub struct SessionFile {
    pub path: PathBuf,
    /// File stem; a valid session id.
    pub id: String,
    pub size: u64,
    pub mtime: SystemTime,
    /// `cwd` from the header, `None` if the header is unreadable.
    pub cwd: Option<PathBuf>,
    /// User-given name from the header (non-empty), if any.
    pub name: Option<String>,
    /// `Some` when the file must never be deleted.
    pub protection: Option<Protection>,
}

/// What a prune should delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanMode {
    /// The configured policy: age rule, then size cap.
    Policy(SessionConfig),
    /// Only the age rule, with this many days (`0` means every
    /// unprotected file, whatever its age).
    OlderThanDays(u64),
    /// Every unprotected session.
    AllButActive,
}

/// One deleted file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedSession {
    pub id: String,
    pub name: Option<String>,
    pub cwd: Option<PathBuf>,
    pub size: u64,
}

/// Outcome of [`prune`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub removed: Vec<RemovedSession>,
    pub removed_bytes: u64,
    /// Session files left, and their total size.
    pub kept: usize,
    pub kept_bytes: u64,
    /// `active` lines dropped because their target no longer exists.
    pub active_lines_dropped: usize,
    /// Per-file failures (a failed delete never aborts the rest).
    pub errors: Vec<String>,
}

/// Is `name` a file this module may manage: `<valid session id>.jsonl`?
fn session_id_of(name: &str) -> Option<&str> {
    let id = name.strip_suffix(".jsonl")?;
    validate_session_id(id).ok()?;
    Some(id)
}

/// Header fields that matter here, read from the first line only (a
/// session file can be many MiB; the rest is not needed).
fn read_header(path: &Path) -> (Option<PathBuf>, Option<String>) {
    let Ok(f) = std::fs::File::open(path) else {
        return (None, None);
    };
    let mut line = String::new();
    if BufReader::new(f).read_line(&mut line).is_err() {
        return (None, None);
    }
    match serde_json::from_str::<SessionEntry>(line.trim()) {
        Ok(SessionEntry::Header { cwd, name, .. }) => (
            Some(PathBuf::from(cwd)),
            name.filter(|n| !n.trim().is_empty()),
        ),
        _ => (None, None),
    }
}

/// Canonical form for comparing paths, falling back to the path as
/// given when it does not resolve (e.g. it no longer exists).
fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Session paths listed in `dir/active`, canonicalized.
fn active_targets(dir: &Path) -> Vec<PathBuf> {
    let Ok(text) = std::fs::read_to_string(dir.join("active")) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(_, p)| canon(&crate::session::active_target(dir, p)))
        .collect()
}

/// List every managed session file in `dir`, newest first, with its
/// protection status as of `now`. A missing dir is an empty list.
pub fn list_at(dir: &Path, current: Option<&Path>, now: SystemTime) -> io::Result<Vec<SessionFile>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let canon_dir = canon(dir);
    let current = current.map(canon);
    let active = active_targets(dir);
    let mut out = Vec::new();
    for entry in entries.filter_map(|e| e.ok()) {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(id) = session_id_of(name) else {
            continue;
        };
        // `DirEntry::file_type` does not follow symlinks.
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let mtime = meta.modified().unwrap_or(now);
        let (cwd, session_name) = read_header(&path);
        let key = canon_dir.join(name);
        let recent = now.duration_since(mtime).map(|age| age < RECENT_GRACE).unwrap_or(true);
        let protection = if current.as_deref() == Some(key.as_path()) {
            Some(Protection::Current)
        } else if active.iter().any(|a| *a == key) {
            Some(Protection::Active)
        } else if session_name.is_some() {
            Some(Protection::Named)
        } else if recent {
            Some(Protection::Recent)
        } else {
            None
        };
        out.push(SessionFile {
            path,
            id: id.to_string(),
            size: meta.len(),
            mtime,
            cwd,
            name: session_name,
            protection,
        });
    }
    out.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| a.id.cmp(&b.id)));
    Ok(out)
}

/// [`list_at`] as of now.
pub fn list(dir: &Path, current: Option<&Path>) -> io::Result<Vec<SessionFile>> {
    list_at(dir, current, SystemTime::now())
}

/// Delete session files in `dir` per `mode`, never a protected one,
/// then drop `active` lines whose target no longer exists.
///
/// `Policy`: files whose mtime is at least `keep_days` old go first
/// (skipped when `keep_days == 0`); then, while the total of all
/// session files is above `max_total_mb` MiB (skipped when 0), the
/// oldest unprotected files go. Protected files count toward the total
/// but are never deleted, so the cap is best-effort.
pub fn prune_at(dir: &Path, mode: CleanMode, current: Option<&Path>, now: SystemTime) -> io::Result<Report> {
    let mut files = list_at(dir, current, now)?;
    // Oldest first for both rules.
    files.reverse();
    let mut total: u64 = files.iter().map(|f| f.size).sum();
    let older_than = |f: &SessionFile, days: u64| {
        now.duration_since(f.mtime)
            .map(|age| age.as_secs() >= days.saturating_mul(DAY.as_secs()))
            .unwrap_or(false)
    };

    let mut doomed = vec![false; files.len()];
    match mode {
        CleanMode::AllButActive => {
            for (i, f) in files.iter().enumerate() {
                doomed[i] = f.protection.is_none();
            }
        }
        CleanMode::OlderThanDays(days) => {
            for (i, f) in files.iter().enumerate() {
                doomed[i] = f.protection.is_none() && older_than(f, days);
            }
        }
        CleanMode::Policy(cfg) => {
            if cfg.keep_days > 0 {
                for (i, f) in files.iter().enumerate() {
                    if f.protection.is_none() && older_than(f, cfg.keep_days) {
                        doomed[i] = true;
                        total -= f.size;
                    }
                }
            }
            if cfg.max_total_mb > 0 {
                let cap = cfg.max_total_mb.saturating_mul(MIB);
                for (i, f) in files.iter().enumerate() {
                    if total <= cap {
                        break;
                    }
                    if f.protection.is_none() && !doomed[i] {
                        doomed[i] = true;
                        total -= f.size;
                    }
                }
            }
        }
    }

    let mut report = Report::default();
    for (f, doom) in files.into_iter().zip(doomed) {
        if doom {
            // Re-check right before deleting: still a regular file, not
            // swapped for a symlink since it was listed.
            let still_plain = std::fs::symlink_metadata(&f.path)
                .map(|m| m.file_type().is_file())
                .unwrap_or(false);
            if still_plain {
                match std::fs::remove_file(&f.path) {
                    Ok(()) => {
                        report.removed_bytes += f.size;
                        report.removed.push(RemovedSession {
                            id: f.id,
                            name: f.name,
                            cwd: f.cwd,
                            size: f.size,
                        });
                        continue;
                    }
                    Err(e) => report.errors.push(format!("{}: {e}", f.path.display())),
                }
            }
        }
        report.kept += 1;
        report.kept_bytes += f.size;
    }

    match drop_dangling_active(dir) {
        Ok(n) => report.active_lines_dropped = n,
        Err(e) => report.errors.push(format!("{}: {e}", dir.join("active").display())),
    }
    Ok(report)
}

/// [`prune_at`] as of now.
pub fn prune(dir: &Path, mode: CleanMode, current: Option<&Path>) -> io::Result<Report> {
    prune_at(dir, mode, current, SystemTime::now())
}

/// Rewrite `dir/active` without lines whose session file no longer
/// exists. Malformed lines (no tab) are kept untouched. Written
/// atomically, and only when something changed. Returns the number of
/// lines dropped.
fn drop_dangling_active(dir: &Path) -> io::Result<usize> {
    let path = dir.join("active");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut kept: Vec<&str> = Vec::new();
    let mut dropped = 0;
    for line in text.lines() {
        match line.split_once('\t') {
            Some((_, target)) if !crate::session::active_target(dir, target).exists() => dropped += 1,
            _ => kept.push(line),
        }
    }
    if dropped > 0 {
        let mut body = kept.join("\n");
        if !body.is_empty() {
            body.push('\n');
        }
        crate::tool::file_state::atomic_write(&path, body.as_bytes())?;
    }
    Ok(dropped)
}

/// Best-effort prune at startup, once this run's session is known.
/// Never fails: errors are reported as `nanopi: debug:` lines on
/// stderr, like the agent-archive auto-prune. Does nothing when both
/// rules are disabled or there is no sessions dir.
pub fn startup_prune(cfg: SessionConfig, current: Option<&Path>) -> Option<Report> {
    if cfg.keep_days == 0 && cfg.max_total_mb == 0 {
        return None;
    }
    let dir = crate::session::sessions_dir()?;
    match prune(&dir, CleanMode::Policy(cfg), current) {
        Ok(report) => {
            for e in &report.errors {
                eprintln!("nanopi: debug: session prune: {e}");
            }
            Some(report)
        }
        Err(e) => {
            eprintln!("nanopi: debug: session prune({}): {e}", dir.display());
            None
        }
    }
}

// ── Display helpers (used by `/sessions`) ───────────────────────────

/// Compact age: `just now`, `42m`, `5h`, `12d`.
pub fn format_age(mtime: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(mtime).map(|d| d.as_secs()).unwrap_or(0);
    match secs {
        0..=59 => "just now".to_string(),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// `~`-relative, and cut to its tail (`…/a/b`) when longer than `max`
/// characters.
pub fn shorten_cwd(cwd: &Path, home: Option<&Path>, max: usize) -> String {
    let s = match home.and_then(|h| cwd.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => cwd.display().to_string(),
    };
    let n = s.chars().count();
    if n <= max || max < 2 {
        return s;
    }
    let tail: String = s.chars().skip(n - (max - 1)).collect();
    format!("…{tail}")
}

pub(crate) fn format_list_rows(files: &[SessionFile], now: SystemTime, home: Option<&Path>) -> Vec<String> {
    let mut out = Vec::with_capacity(files.len());
    for f in files {
        let marker = f.protection.map(|p| p.label()).unwrap_or("");
        let cwd = f
            .cwd
            .as_deref()
            .map(|c| shorten_cwd(c, home, 36))
            .unwrap_or_else(|| "(unreadable header)".to_string());
        let mut line = format!(
            "{:<8}  {:>9}  {:>8}  {:<7}  {}",
            f.id.chars().take(8).collect::<String>(),
            crate::archive::format_bytes(f.size),
            format_age(f.mtime, now),
            marker,
            cwd,
        );
        if let Some(n) = &f.name {
            line.push_str(&format!("  \"{n}\""));
        }
        out.push(line.trim_end().to_string());
    }
    out
}

pub(crate) struct SessionSummary {
    pub count: usize,
    pub total_bytes: u64,
    pub protected: usize,
    pub keep: String,
    pub cap: String,
}

impl SessionSummary {
    pub(crate) fn new(files: &[SessionFile], cfg: SessionConfig) -> Self {
        let policy = |v: u64, unit: &str| {
            if v == 0 { "off".to_string() } else { format!("{v}{unit}") }
        };
        Self {
            count: files.len(),
            total_bytes: files.iter().map(|f| f.size).sum(),
            protected: files.iter().filter(|f| f.protection.is_some()).count(),
            keep: policy(cfg.keep_days, "d"),
            cap: policy(cfg.max_total_mb, " MiB"),
        }
    }
}

/// One line per session, newest first, then a total. `files` must
/// already be sorted newest first (as [`list`] returns them).
#[cfg(test)]
pub fn format_list(files: &[SessionFile], now: SystemTime, home: Option<&Path>, cfg: SessionConfig) -> Vec<String> {
    let mut out = format_list_rows(files, now, home);
    if out.is_empty() {
        out.push("No sessions on this machine yet.".to_string());
    }
    let summary = SessionSummary::new(files, cfg);
    out.push(format!(
        "{} session(s), {} total, {} protected · policy: keep {}, cap {}",
        summary.count, crate::archive::format_bytes(summary.total_bytes), summary.protected,
        summary.keep, summary.cap,
    ));
    out
}

/// `/sessions clean` result, one line per removed session plus a
/// summary.
pub fn format_report(report: &Report, home: Option<&Path>) -> Vec<String> {
    let mut out = Vec::new();
    for r in &report.removed {
        let cwd = r
            .cwd
            .as_deref()
            .map(|c| shorten_cwd(c, home, 36))
            .unwrap_or_default();
        out.push(
            format!(
                "  removed {:<8}  {:>9}  {}",
                r.id.chars().take(8).collect::<String>(),
                crate::archive::format_bytes(r.size),
                cwd
            )
            .trim_end()
            .to_string(),
        );
    }
    out.push(format!(
        "Removed {} session(s), {} freed; {} left ({})",
        report.removed.len(),
        crate::archive::format_bytes(report.removed_bytes),
        report.kept,
        crate::archive::format_bytes(report.kept_bytes),
    ));
    if report.active_lines_dropped > 0 {
        out.push(format!(
            "Dropped {} stale line(s) from the active index",
            report.active_lines_dropped
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    const NAMED: &str = "named";

    fn now() -> SystemTime {
        SystemTime::now()
    }

    fn days_ago(d: u64) -> SystemTime {
        now() - DAY * d as u32
    }

    /// Write `<id>.jsonl` with a v2 header (optionally named), padded to
    /// at least `size` bytes, with the given mtime.
    fn session(dir: &Path, id: &str, size: usize, mtime: SystemTime, name: Option<&str>) -> PathBuf {
        let header = SessionEntry::Header {
            version: 2,
            id: id.to_string(),
            parent_id: None,
            timestamp: "2026-01-01T00:00:00Z".into(),
            cwd: "/home/u/proj".into(),
            model: "m".into(),
            base_url: "http://x".into(),
            name: name.map(str::to_string),
        };
        let mut body = serde_json::to_string(&header).unwrap();
        body.push('\n');
        while body.len() < size {
            body.push_str("{\"type\":\"model_change\",\"timestamp\":\"t\",\"from\":\"a\",\"to\":\"b\"}\n");
        }
        let path = dir.join(format!("{id}.jsonl"));
        std::fs::write(&path, body).unwrap();
        set_mtime(&path, mtime);
        path
    }

    fn set_mtime(path: &Path, t: SystemTime) {
        File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
    }

    fn write_active(dir: &Path, lines: &[(&str, &Path)]) {
        let body: String = lines
            .iter()
            .map(|(cwd, p)| format!("{cwd}\t{}\n", p.display()))
            .collect();
        std::fs::write(dir.join("active"), body).unwrap();
    }

    fn policy(keep_days: u64, max_total_mb: u64) -> CleanMode {
        CleanMode::Policy(SessionConfig { keep_days, max_total_mb })
    }

    fn removed_ids(r: &Report) -> Vec<String> {
        let mut v: Vec<String> = r.removed.iter().map(|x| x.id.clone()).collect();
        v.sort();
        v
    }

    #[test]
    fn age_rule_deletes_only_old_files() {
        let d = tempfile::tempdir().unwrap();
        let old = session(d.path(), "old", 100, days_ago(31), None);
        let mid = session(d.path(), "mid", 100, days_ago(29), None);
        let r = prune(d.path(), policy(30, 0), None).unwrap();
        assert_eq!(removed_ids(&r), ["old"]);
        assert!(!old.exists() && mid.exists());
        assert_eq!(r.removed_bytes, r.removed[0].size);
        assert!(r.removed_bytes >= 100);
        assert_eq!(r.kept, 1);
    }

    #[test]
    fn size_cap_deletes_oldest_first_until_under() {
        let d = tempfile::tempdir().unwrap();
        // Just under 1 MiB each, so padding never tips two over the cap.
        let mb = MIB as usize - 1024;
        session(d.path(), "a", mb, days_ago(5), None);
        session(d.path(), "b", mb, days_ago(4), None);
        session(d.path(), "c", mb, days_ago(3), None);
        session(d.path(), "d", mb, days_ago(2), None);
        // ~4 MiB on disk, cap 2 MiB, age rule off -> the two oldest go.
        let r = prune(d.path(), policy(0, 2), None).unwrap();
        assert_eq!(removed_ids(&r), ["a", "b"]);
        assert!(r.kept_bytes <= 2 * MIB, "{}", r.kept_bytes);
        assert_eq!(r.kept, 2);
    }

    #[test]
    fn size_cap_applies_after_the_age_rule() {
        let d = tempfile::tempdir().unwrap();
        let mb = MIB as usize - 1024;
        session(d.path(), "ancient", mb, days_ago(90), None);
        session(d.path(), "b", mb, days_ago(10), None);
        session(d.path(), "c", mb, days_ago(9), None);
        // Age rule removes `ancient`; 2 MiB left > 1 MiB cap -> `b` goes.
        let r = prune(d.path(), policy(30, 1), None).unwrap();
        assert_eq!(removed_ids(&r), ["ancient", "b"]);
    }

    #[test]
    fn disabled_settings_delete_nothing() {
        let d = tempfile::tempdir().unwrap();
        session(d.path(), "old", MIB as usize, days_ago(400), None);
        let r = prune(d.path(), policy(0, 0), None).unwrap();
        assert!(r.removed.is_empty());
        assert!(d.path().join("old.jsonl").exists());
        // And startup_prune short-circuits without touching anything.
        assert!(startup_prune(SessionConfig { keep_days: 0, max_total_mb: 0 }, None).is_none());
    }

    #[test]
    fn current_session_is_protected() {
        let d = tempfile::tempdir().unwrap();
        let cur = session(d.path(), "cur", 100, days_ago(100), None);
        let r = prune(d.path(), CleanMode::AllButActive, Some(&cur)).unwrap();
        assert!(r.removed.is_empty());
        assert!(cur.exists());
        let l = list(d.path(), Some(&cur)).unwrap();
        assert_eq!(l[0].protection, Some(Protection::Current));
    }

    #[test]
    fn active_sessions_are_protected() {
        let d = tempfile::tempdir().unwrap();
        let a = session(d.path(), "proj-a", 100, days_ago(100), None);
        let b = session(d.path(), "proj-b", 100, days_ago(100), None);
        let c = session(d.path(), "other", 100, days_ago(100), None);
        write_active(d.path(), &[("/p/a", &a), ("/p/b", &b)]);
        let r = prune(d.path(), policy(30, 0), None).unwrap();
        assert_eq!(removed_ids(&r), ["other"]);
        assert!(a.exists() && b.exists() && !c.exists());
    }

    #[test]
    fn named_sessions_are_protected() {
        let d = tempfile::tempdir().unwrap();
        let n = session(d.path(), "n", 100, days_ago(100), Some(NAMED));
        // An empty name is no name.
        let e = session(d.path(), "e", 100, days_ago(100), Some("  "));
        let r = prune(d.path(), CleanMode::AllButActive, None).unwrap();
        assert_eq!(removed_ids(&r), ["e"]);
        assert!(n.exists() && !e.exists());
    }

    #[test]
    fn recently_modified_files_are_protected_even_over_the_cap() {
        let d = tempfile::tempdir().unwrap();
        let fresh = session(d.path(), "fresh", 2 * MIB as usize, now() - Duration::from_secs(30 * 60), None);
        let r = prune(d.path(), policy(30, 1), None).unwrap();
        assert!(r.removed.is_empty());
        assert!(fresh.exists());
        let r = prune(d.path(), CleanMode::OlderThanDays(0), None).unwrap();
        assert!(r.removed.is_empty(), "the grace period beats --older-than 0d");
        // Just past the grace period it is fair game.
        set_mtime(&fresh, now() - RECENT_GRACE - Duration::from_secs(60));
        let r = prune(d.path(), policy(30, 1), None).unwrap();
        assert_eq!(removed_ids(&r), ["fresh"]);
    }

    #[test]
    fn older_than_mode_ignores_the_cap() {
        let d = tempfile::tempdir().unwrap();
        session(d.path(), "a", 100, days_ago(8), None);
        session(d.path(), "b", 100, days_ago(6), None);
        let r = prune(d.path(), CleanMode::OlderThanDays(7), None).unwrap();
        assert_eq!(removed_ids(&r), ["a"]);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_foreign_files_are_never_touched() {
        let d = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = session(outside.path(), "victim", 100, days_ago(100), None);
        // A symlink with a valid session name, pointing outside.
        let link = d.path().join("link.jsonl");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        // Foreign files, all old.
        let foreign = [
            "notes.txt",
            ".hidden.jsonl",
            "-dash.jsonl",
            "x.jsonl.bak",
            "history.txt",
        ];
        for f in foreign {
            let p = d.path().join(f);
            std::fs::write(&p, "x").unwrap();
            set_mtime(&p, days_ago(100));
        }
        // A directory with a session-shaped name.
        std::fs::create_dir(d.path().join("dir.jsonl")).unwrap();
        // The active index itself, old.
        write_active(d.path(), &[]);
        set_mtime(&d.path().join("active"), days_ago(100));

        let r = prune(d.path(), CleanMode::AllButActive, None).unwrap();
        assert!(r.removed.is_empty(), "{r:?}");
        assert!(link.symlink_metadata().is_ok() && target.exists());
        for f in foreign {
            assert!(d.path().join(f).exists(), "{f}");
        }
        assert!(d.path().join("dir.jsonl").is_dir());
        assert!(d.path().join("active").exists());
        assert!(list(d.path(), None).unwrap().is_empty());
    }

    #[test]
    fn dangling_active_lines_are_dropped() {
        let d = tempfile::tempdir().unwrap();
        let keep = session(d.path(), "keep", 100, days_ago(1), None);
        let gone = d.path().join("gone.jsonl");
        std::fs::write(
            d.path().join("active"),
            format!(
                "/p/keep\t{}\n/p/gone\t{}\nmalformed-line\n",
                keep.display(),
                gone.display()
            ),
        )
        .unwrap();
        let r = prune(d.path(), policy(30, 0), None).unwrap();
        assert_eq!(r.active_lines_dropped, 1);
        let text = std::fs::read_to_string(d.path().join("active")).unwrap();
        assert_eq!(text, format!("/p/keep\t{}\nmalformed-line\n", keep.display()));
        // No stray temp files from the atomic write.
        let names: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
    }

    #[test]
    fn active_line_for_a_deleted_session_goes_too() {
        // A session removed by hand leaves its `active` line behind;
        // the next prune tidies it even when it deletes nothing itself.
        let d = tempfile::tempdir().unwrap();
        let s = session(d.path(), "s", 100, days_ago(1), None);
        write_active(d.path(), &[("/p", &s)]);
        std::fs::remove_file(&s).unwrap();
        let r = prune(d.path(), policy(30, 500), None).unwrap();
        assert_eq!(r.active_lines_dropped, 1);
        assert_eq!(std::fs::read_to_string(d.path().join("active")).unwrap(), "");
    }

    #[test]
    fn missing_dir_is_an_empty_report() {
        let d = tempfile::tempdir().unwrap();
        let missing = d.path().join("nope");
        let r = prune(&missing, policy(30, 500), None).unwrap();
        assert_eq!(r, Report::default());
        assert!(list(&missing, None).unwrap().is_empty());
        assert!(!missing.exists(), "prune must not create the dir");
    }

    #[test]
    fn unreadable_header_is_listed_and_still_subject_to_age() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("junk.jsonl");
        std::fs::write(&p, "not json\n").unwrap();
        set_mtime(&p, days_ago(40));
        let l = list(d.path(), None).unwrap();
        assert_eq!(l.len(), 1);
        assert!(l[0].cwd.is_none() && l[0].protection.is_none());
        let r = prune(d.path(), policy(30, 0), None).unwrap();
        assert_eq!(removed_ids(&r), ["junk"]);
    }

    #[test]
    fn list_is_newest_first_with_header_fields() {
        let d = tempfile::tempdir().unwrap();
        session(d.path(), "older", 100, days_ago(3), None);
        session(d.path(), "newer", 100, days_ago(2), Some("refactor"));
        let l = list(d.path(), None).unwrap();
        let ids: Vec<_> = l.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["newer", "older"]);
        assert_eq!(l[0].name.as_deref(), Some("refactor"));
        assert_eq!(l[0].protection, Some(Protection::Named));
        assert_eq!(l[0].cwd.as_deref(), Some(Path::new("/home/u/proj")));
    }

    #[test]
    fn formatting_helpers() {
        let t = now();
        assert_eq!(format_age(t, t), "just now");
        assert_eq!(format_age(t - Duration::from_secs(120), t), "2m");
        assert_eq!(format_age(t - Duration::from_secs(7200), t), "2h");
        assert_eq!(format_age(t - DAY * 3, t), "3d");
        let home = Path::new("/home/u");
        assert_eq!(shorten_cwd(Path::new("/home/u/proj"), Some(home), 40), "~/proj");
        assert_eq!(shorten_cwd(Path::new("/home/u"), Some(home), 40), "~");
        assert_eq!(shorten_cwd(Path::new("/srv/x"), Some(home), 40), "/srv/x");
        assert_eq!(shorten_cwd(Path::new("/a/very/long/path/name"), None, 10), "…path/name");

        let d = tempfile::tempdir().unwrap();
        session(d.path(), "0190aaaa-bbbb", 100, days_ago(2), Some("refactor"));
        let l = list(d.path(), None).unwrap();
        let out = format_list(&l, now(), Some(home), SessionConfig::default());
        assert!(out[0].starts_with("0190aaaa"), "{out:?}");
        assert!(out[0].contains("named") && out[0].contains("~/proj") && out[0].contains("\"refactor\""));
        assert!(out[1].contains("1 session(s)") && out[1].contains("keep 30d, cap 500 MiB"), "{out:?}");
        let off = format_list(&[], now(), None, SessionConfig { keep_days: 0, max_total_mb: 0 });
        assert!(off[1].contains("keep off, cap off"), "{off:?}");
    }
}
