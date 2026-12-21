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

use std::fs;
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
pub fn list_at(
    dir: &Path,
    current: Option<&Path>,
    now: SystemTime,
) -> io::Result<Vec<SessionFile>> {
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
        let recent = now
            .duration_since(mtime)
            .map(|age| age < RECENT_GRACE)
            .unwrap_or(true);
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
pub fn prune_at(
    dir: &Path,
    mode: CleanMode,
    current: Option<&Path>,
    now: SystemTime,
) -> io::Result<Report> {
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
        Err(e) => report
            .errors
            .push(format!("{}: {e}", dir.join("active").display())),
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
            Some((_, target)) if !crate::session::active_target(dir, target).exists() => {
                dropped += 1
            }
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

/// Entries and depth checked when sizing `feedback/reviews` for the
/// legacy-feedback hint. Bounded so a huge tree never delays startup.
const LEGACY_FEEDBACK_WALK_LIMIT: usize = 20_000;
const LEGACY_FEEDBACK_WALK_DEPTH: usize = 8;

/// One-line hint for the removed `feedback/` feature's leftover
/// `<home>/feedback/reviews` directory, which nothing prunes. Returns
/// `None` unless `<home>/feedback/reviews` is a directory; never deletes
/// anything. The size is included only when a bounded walk succeeds.
pub fn legacy_feedback_hint(home: &Path) -> Option<String> {
    let dir = home.join("feedback").join("reviews");
    let meta = fs::symlink_metadata(&dir).ok()?;
    if !meta.is_dir() {
        return None;
    }
    let size = walk_size_bounded(&dir, LEGACY_FEEDBACK_WALK_LIMIT, LEGACY_FEEDBACK_WALK_DEPTH)
        .ok()
        .map(crate::archive::format_bytes);
    let path = dir.display();
    Some(match size {
        Some(size) => format!(
            "nanopi: legacy feedback/reviews ({size}, from a removed feature) can be deleted: rm -rf {path}"
        ),
        None => format!(
            "nanopi: legacy feedback/reviews (from a removed feature) can be deleted: rm -rf {path}"
        ),
    })
}

/// Print [`legacy_feedback_hint`] to stderr at startup, if any.
pub fn report_legacy_feedback(home: &Path) {
    if let Some(line) = legacy_feedback_hint(home) {
        eprintln!("{line}");
    }
}

/// Add up regular-file sizes under `dir` without following symlinks.
/// Fails when the tree cannot be walked fully or exceeds the limits, so
/// the caller omits the size rather than printing a misleading one.
fn walk_size_bounded(dir: &Path, max_entries: usize, max_depth: usize) -> io::Result<u64> {
    fn walk(
        dir: &Path,
        depth: usize,
        max_depth: usize,
        entries_left: &mut usize,
    ) -> io::Result<u64> {
        if depth > max_depth {
            return Err(io::Error::new(io::ErrorKind::Other, "depth limit"));
        }
        let mut total = 0u64;
        for entry in fs::read_dir(dir)? {
            if *entries_left == 0 {
                return Err(io::Error::new(io::ErrorKind::Other, "entry limit"));
            }
            *entries_left -= 1;
            let entry = entry?;
            let meta = fs::symlink_metadata(entry.path())?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_file() {
                total += meta.len();
            } else if meta.is_dir() {
                total += walk(&entry.path(), depth + 1, max_depth, entries_left)?;
            }
        }
        Ok(total)
    }
    let mut left = max_entries;
    walk(dir, 0, max_depth, &mut left)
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

pub(crate) fn format_list_rows(
    files: &[SessionFile],
    now: SystemTime,
    home: Option<&Path>,
) -> Vec<String> {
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
            if v == 0 {
                "off".to_string()
            } else {
                format!("{v}{unit}")
            }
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
pub fn format_list(
    files: &[SessionFile],
    now: SystemTime,
    home: Option<&Path>,
    cfg: SessionConfig,
) -> Vec<String> {
    let mut out = format_list_rows(files, now, home);
    if out.is_empty() {
        out.push("No sessions on this machine yet.".to_string());
    }
    let summary = SessionSummary::new(files, cfg);
    out.push(format!(
        "{} session(s), {} total, {} protected · policy: keep {}, cap {}",
        summary.count,
        crate::archive::format_bytes(summary.total_bytes),
        summary.protected,
        summary.keep,
        summary.cap,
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
mod tests;
