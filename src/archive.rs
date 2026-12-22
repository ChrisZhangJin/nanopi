//! On-disk side of the agent archive (ARC-01, ARC-03, ARC-04): run-id
//! format, durable state in brief.md front-matter, derived index.md,
//! startup interrupted-marking, run liveness, and `.gitignore`
//! registration (D-01, D-05, D-06, D-07).

use std::io;
use std::path::{Path, PathBuf};

use crate::agent::brief::{front_matter_get, update_front_matter_with};
use crate::tool::file_state::atomic_write;

/// States that no longer count as "live" (D-05). `waiting_permission` is
/// accepted by the parser and treated as live, but nothing sets it in the
/// child-process architecture because RT-07 resolves permissions at
/// dispatch time and a child process never prompts interactively.
pub const TERMINAL_STATES: &[&str] = &["done", "failed", "stopped", "limit_reached", "interrupted"];

/// True if `s` is one of [`TERMINAL_STATES`].
pub fn is_terminal_state(s: &str) -> bool {
    TERMINAL_STATES.contains(&s)
}

/// New run id: `YYYYMMDD-HHMMSS-<8 hex>`. The 8 hex chars are the LAST 8
/// hex digits of a UUIDv7 (its leading chars are timestamp-derived, so the
/// random tail is what gives us uniqueness here).
pub fn new_run_id() -> String {
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let full = uuid::Uuid::now_v7().simple().to_string();
    let tail: String = full
        .chars()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{ts}-{tail}")
}

/// Parse the `YYYYMMDD-HHMMSS` prefix of a run id into a local naive
/// datetime. `None` if the prefix doesn't parse.
pub fn run_started(run_id: &str) -> Option<chrono::NaiveDateTime> {
    let prefix: String = run_id.chars().take(15).collect();
    chrono::NaiveDateTime::parse_from_str(&prefix, "%Y%m%d-%H%M%S").ok()
}

/// Rewrite only the `state` front-matter field of `agent_dir/brief.md`,
/// atomically, under `brief_write_lock` so it can never race a concurrent
/// amendment append. Missing brief.md is not an error (nothing to
/// update). After the rewrite, the parent run dir's `index.md` is
/// regenerated.
pub fn set_agent_state(agent_dir: &Path, state: &str) -> io::Result<()> {
    // Only an existing `state:` key is rewritten (never inserted), via the
    // shared locked read-modify-write + private atomic replace.
    let updated = update_front_matter_with(agent_dir, |content| {
        Ok(if front_matter_get(content, "state").is_some() {
            vec![("state".to_string(), state.to_string())]
        } else {
            Vec::new()
        })
    });
    match updated {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    if let Some(run_dir) = agent_dir.parent() {
        regenerate_index(run_dir)?;
    }
    Ok(())
}

fn escape_cell(s: &str) -> String {
    s.replace('|', "\\|")
}

/// Numeric suffix of an agent dir name like `a12` -> `12`, used only for
/// sort ordering; non-matching names sort last, in lexical order among
/// themselves.
fn agent_sort_key(name: &str) -> (u64, String) {
    if let Some(rest) = name.strip_prefix('a') {
        if let Ok(n) = rest.parse::<u64>() {
            return (n, String::new());
        }
    }
    (u64::MAX, name.to_string())
}

/// Rebuild `run_dir/index.md` from the `brief.md` front-matter of every
/// child agent directory. Fully derived — never read before being
/// overwritten. Created mode 0600 on unix.
pub fn regenerate_index(run_dir: &Path) -> io::Result<()> {
    let run_id = run_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut rows: Vec<(String, String, String, String)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(run_dir) {
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort_by_key(|n| agent_sort_key(n));
        for name in names {
            let brief_path = run_dir.join(&name).join("brief.md");
            let Ok(content) = std::fs::read_to_string(&brief_path) else {
                continue;
            };
            // Phase 1 legacy briefs without front-matter are skipped, not
            // crashed on.
            let id = match front_matter_get(&content, "id") {
                Some(v) => v,
                None => continue,
            };
            let state = front_matter_get(&content, "state").unwrap_or_default();
            let role = front_matter_get(&content, "role").unwrap_or_default();
            let started = front_matter_get(&content, "started").unwrap_or_default();
            let _ = &name;
            rows.push((id, state, role, started));
        }
    }

    let mut out =
        format!("# Run {run_id}\n\n| id | state | role | started |\n| --- | --- | --- | --- |\n");
    for (id, state, role, started) in &rows {
        out.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            escape_cell(id),
            escape_cell(state),
            escape_cell(role),
            escape_cell(started)
        ));
    }

    let index_path = run_dir.join("index.md");
    if !index_path.exists() {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        // Create empty so atomic_write's perm-copy picks up 0600; the
        // content is replaced immediately below.
        let _ = opts.open(&index_path)?;
    }
    atomic_write(&index_path, out.as_bytes())
}

/// Write `run.pid` in `run_dir` with this process's pid.
pub fn write_run_pid(run_dir: &Path) -> io::Result<()> {
    let pid = std::process::id();
    atomic_or_create(&run_dir.join("run.pid"), pid.to_string().as_bytes())
}

fn atomic_or_create(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if !path.exists() {
        std::fs::write(path, bytes)?;
        return Ok(());
    }
    atomic_write(path, bytes)
}

/// Whether `run_dir/run.pid` names a live process. Missing or garbled
/// file -> false.
pub fn run_is_live(run_dir: &Path) -> bool {
    let Ok(content) = std::fs::read_to_string(run_dir.join("run.pid")) else {
        return false;
    };
    let Ok(pid) = content.trim().parse::<u32>() else {
        return false;
    };
    if pid == std::process::id() {
        return true;
    }
    #[cfg(unix)]
    {
        // Signal 0: existence check only, no signal delivered.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Whether `agent_dir` holds a `detached.json` (Q2a) whose pid is alive:
/// a child kept running past its nanopi's quit, not an interrupted one.
fn detached_alive(agent_dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(agent_dir.join("detached.json")) else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v["pid"].as_u64())
        .and_then(|p| u32::try_from(p).ok())
        .is_some_and(crate::background::pid_alive)
}

/// Mark every non-terminal agent brief in every run other than
/// `current_run` (and not currently live) as `interrupted` (D-06). Never
/// spawns anything. Returns the count rewritten. Missing `agents_root` ->
/// `Ok(0)`.
pub fn mark_interrupted(agents_root: &Path, current_run: &str) -> io::Result<usize> {
    let mut count = 0usize;
    let entries = match std::fs::read_dir(agents_root) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let run_dir = entry.path();
        if !run_dir.is_dir() {
            continue;
        }
        let run_name = entry.file_name().to_string_lossy().into_owned();
        if run_name == current_run {
            continue;
        }
        if run_is_live(&run_dir) {
            continue;
        }
        let agent_entries = match std::fs::read_dir(&run_dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for agent_entry in agent_entries.filter_map(|e| e.ok()) {
            let agent_dir = agent_entry.path();
            if !agent_dir.is_dir() {
                continue;
            }
            let brief_path = agent_dir.join("brief.md");
            let Ok(content) = std::fs::read_to_string(&brief_path) else {
                continue;
            };
            let Some(state) = front_matter_get(&content, "state") else {
                // Legacy brief without front-matter: skip, not crash.
                continue;
            };
            if is_terminal_state(&state) {
                continue;
            }
            if detached_alive(&agent_dir) {
                // Q2c: kept running at a keep-quit; it outlived its run.
                continue;
            }
            set_agent_state(&agent_dir, "interrupted")?;
            count += 1;
        }
    }
    Ok(count)
}

/// The `.nanopi/agents/` entry forms that already count as "covered" in a
/// `.gitignore`, keyed by the relative prefix (empty at the repo root).
fn covered_forms(rel_prefix: &str) -> Vec<String> {
    let base = if rel_prefix.is_empty() {
        ".nanopi/agents".to_string()
    } else {
        format!("{rel_prefix}/.nanopi/agents")
    };
    let parent = if rel_prefix.is_empty() {
        ".nanopi".to_string()
    } else {
        format!("{rel_prefix}/.nanopi")
    };
    vec![
        format!("{base}/"),
        base.clone(),
        format!("/{base}/"),
        format!("/{base}"),
        format!("{parent}/"),
        parent.clone(),
        format!("/{parent}/"),
        format!("/{parent}"),
    ]
}

/// Find the git repo root (dir containing a `.git` dir or file) by
/// walking up from `cwd`, at most 64 ancestors. Never uses
/// `std::env::current_dir`; the caller supplies `cwd`.
fn find_repo_root(cwd: &Path) -> Option<PathBuf> {
    let mut dir = cwd.to_path_buf();
    for _ in 0..64 {
        if dir.join(".git").exists() {
            return Some(dir);
        }
        match dir.parent() {
            Some(p) => dir = p.to_path_buf(),
            None => return None,
        }
    }
    None
}

/// Register `<rel>/.nanopi/agents/` in the enclosing git repo's
/// `.gitignore` (D-07). No-op outside a git repo or when an equivalent
/// entry is already present. Append-only — never truncates an existing
/// file. Returns `Ok(true)` iff a line was appended.
pub fn ensure_gitignore(cwd: &Path) -> io::Result<bool> {
    let Some(repo_root) = find_repo_root(cwd) else {
        return Ok(false);
    };
    let rel_prefix = match cwd.strip_prefix(&repo_root) {
        Ok(rel) if rel.as_os_str().is_empty() => String::new(),
        Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
        Err(_) => String::new(),
    };
    let entry = if rel_prefix.is_empty() {
        ".nanopi/agents/".to_string()
    } else {
        format!("{rel_prefix}/.nanopi/agents/")
    };

    let gitignore_path = repo_root.join(".gitignore");
    let existing = std::fs::read_to_string(&gitignore_path).unwrap_or_default();
    let covered = covered_forms(&rel_prefix);
    let already = existing
        .lines()
        .any(|line| covered.iter().any(|c| line.trim() == c));
    if already {
        return Ok(false);
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o644);
    }
    use std::io::Write;
    let mut f = opts.open(&gitignore_path)?;
    let needs_leading_newline = !existing.is_empty() && !existing.ends_with('\n');
    if needs_leading_newline {
        f.write_all(b"\n")?;
    }
    f.write_all(entry.as_bytes())?;
    f.write_all(b"\n")?;
    Ok(true)
}

/// True if `name` has the `YYYYMMDD-HHMMSS-<8 hex>` shape produced by
/// [`new_run_id`]. Used to scope deletion candidates to run dirs only
/// (T-02-14): anything else under `agents_root` is left alone. Also used
/// (CTL-06) to validate a caller-supplied `NANOPI_RUN_ID` before a process
/// may join an existing run with it.
pub fn is_run_id_shaped(name: &str) -> bool {
    let parts: Vec<&str> = name.splitn(3, '-').collect();
    parts.len() == 3
        && parts[0].len() == 8
        && parts[0].chars().all(|c| c.is_ascii_digit())
        && parts[1].len() == 6
        && parts[1].chars().all(|c| c.is_ascii_digit())
        && parts[2].len() == 8
        && parts[2].chars().all(|c| c.is_ascii_hexdigit())
}

/// Best-effort start time for a run dir: the timestamp encoded in its
/// name, falling back to the directory's mtime when that fails to parse.
fn run_effective_start(run_dir: &Path, name: &str) -> chrono::NaiveDateTime {
    if let Some(t) = run_started(name) {
        return t;
    }
    std::fs::symlink_metadata(run_dir)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| {
            let dur = t.duration_since(std::time::UNIX_EPOCH).ok()?;
            chrono::DateTime::<chrono::Utc>::from_timestamp(dur.as_secs() as i64, 0)
                .map(|dt| dt.naive_local())
        })
        .unwrap_or_else(|| chrono::Local::now().naive_local())
}

/// Whether `run_dir` must never be deleted: a live `run.pid`, or any
/// child agent brief in a non-terminal state (T-02-15).
fn run_is_protected(run_dir: &Path) -> bool {
    if run_is_live(run_dir) {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(run_dir) else {
        return false;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let agent_dir = entry.path();
        if !agent_dir.is_dir() {
            continue;
        }
        let brief_path = agent_dir.join("brief.md");
        let Ok(content) = std::fs::read_to_string(&brief_path) else {
            continue;
        };
        let Some(state) = front_matter_get(&content, "state") else {
            continue;
        };
        if !is_terminal_state(&state) {
            return true;
        }
    }
    false
}

/// Recursive size of `path` in bytes. Never follows symlinks (uses
/// `symlink_metadata`), so a symlinked file/dir inside a run contributes
/// nothing to the total and cannot be used to read or delete data outside
/// the archive (T-02-14).
fn dir_size(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if meta.is_dir() {
        let mut total = 0u64;
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.filter_map(|e| e.ok()) {
                total += dir_size(&entry.path());
            }
        }
        return total;
    }
    0
}

/// Selection strategy for [`clean_runs`] (D-10, ARC-05).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanMode {
    /// Remove every run except `current_run`.
    AllButCurrent,
    /// Remove runs whose start time is at least this many days in the
    /// past.
    OlderThanDays(u64),
    /// Keep only the `n` most recently started runs (plus `current_run`,
    /// which is always kept); remove the rest.
    KeepRecent(usize),
}

/// Result of a [`clean_runs`] / [`auto_prune`] call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanReport {
    pub removed_runs: usize,
    /// Runs [`auto_prune`] slimmed down to their core files instead of
    /// deleting (always 0 for an explicit [`clean_runs`]).
    pub slimmed_runs: usize,
    /// Bytes freed, by whole-run removal and by slimming alike.
    pub removed_bytes: u64,
    pub skipped_live: Vec<String>,
}

/// Delete run dirs under `agents_root` per `mode`, never touching
/// `current_run` and never a run that [`run_is_protected`] (a live
/// `run.pid` or a non-terminal agent brief) (D-10, ARC-05, T-02-15).
///
/// Only direct children of `agents_root` whose name is
/// [`is_run_id_shaped`] are considered; anything else (including
/// symlinks) is left alone (T-02-14). Missing `agents_root` -> an empty
/// report.
pub fn clean_runs(
    agents_root: &Path,
    current_run: &str,
    mode: CleanMode,
) -> io::Result<CleanReport> {
    clean_runs_in(agents_root, current_run, mode, &std::env::temp_dir())
}

/// [`clean_runs`] with an injectable temp root: the removed runs' per-worker
/// cargo build dirs are looked up under `temp_root` instead of the global
/// `std::env::temp_dir()`. Production callers use [`clean_runs`] (which
/// passes the real temp dir); tests pass their own `tempdir` so they never
/// write into the shared temp dir (parallel-test collisions, T-02-18).
pub fn clean_runs_in(
    agents_root: &Path,
    current_run: &str,
    mode: CleanMode,
    temp_root: &Path,
) -> io::Result<CleanReport> {
    prune_runs_in(agents_root, current_run, mode, temp_root, false)
}

/// Marker written into a run dir once [`slim_run`] reduced it to its core
/// files; such a run is skipped by later auto-prunes.
pub const SLIM_MARKER: &str = ".slim";

/// Files kept in each agent dir of a slimmed run: what `/agents` lists and
/// what offline analysis of worker runs needs.
pub const SLIM_KEEP_AGENT: &[&str] = &[
    "transcript.jsonl",
    "timeline.jsonl",
    "brief.md",
    "report.md",
    "plan.json",
    "steps",
];

/// Run-level files kept in a slimmed run (`index.md` for listing,
/// `run.pid` for liveness checks, the marker itself).
pub const SLIM_KEEP_RUN: &[&str] = &["index.md", "run.pid", SLIM_MARKER];

/// Shared selection for [`clean_runs_in`] (`slim == false`: delete whole
/// runs) and [`auto_prune`] (`slim == true`: keep core files, see
/// [`slim_run`]; already slimmed runs are skipped and not counted).
fn prune_runs_in(
    agents_root: &Path,
    current_run: &str,
    mode: CleanMode,
    temp_root: &Path,
    slim: bool,
) -> io::Result<CleanReport> {
    let entries = match std::fs::read_dir(agents_root) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(CleanReport::default()),
        Err(e) => return Err(e),
    };

    let mut report = CleanReport::default();
    let mut candidates: Vec<(String, PathBuf, chrono::NaiveDateTime)> = Vec::new();

    for entry in entries.filter_map(|e| e.ok()) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == current_run {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() || !file_type.is_dir() {
            continue;
        }
        if !is_run_id_shaped(&name) {
            continue;
        }
        let run_dir = entry.path();
        if slim && run_dir.join(SLIM_MARKER).exists() {
            continue;
        }
        if run_is_protected(&run_dir) {
            report.skipped_live.push(name);
            continue;
        }
        let started = run_effective_start(&run_dir, &name);
        candidates.push((name, run_dir, started));
    }

    let to_remove: Vec<(String, PathBuf)> = match mode {
        CleanMode::AllButCurrent => candidates.into_iter().map(|(n, p, _)| (n, p)).collect(),
        CleanMode::OlderThanDays(days) => {
            let cutoff = chrono::Local::now().naive_local() - chrono::Duration::days(days as i64);
            candidates
                .into_iter()
                .filter(|(_, _, started)| *started <= cutoff)
                .map(|(n, p, _)| (n, p))
                .collect()
        }
        CleanMode::KeepRecent(keep) => {
            let mut sorted = candidates;
            sorted.sort_by_key(|x| std::cmp::Reverse(x.2));
            sorted
                .into_iter()
                .skip(keep)
                .map(|(n, p, _)| (n, p))
                .collect()
        }
    };

    for (_, run_dir) in &to_remove {
        if slim {
            report.removed_bytes += slim_run(run_dir)?;
            report.slimmed_runs += 1;
            continue;
        }
        let bytes = dir_size(run_dir);
        std::fs::remove_dir_all(run_dir)?;
        report.removed_runs += 1;
        report.removed_bytes += bytes;
    }

    // The deleted runs' workers each got their own cargo build dir under
    // the temp dir (`tool::agent::child_env::worker_cargo_target_dir`); nothing else
    // ever cleans those and each can reach gigabytes. Remove them with the
    // run. Best-effort per run: a leftover there must never fail an
    // otherwise successful archive prune (T-02-18).
    for (name, _) in &to_remove {
        remove_run_target_dirs(name, temp_root);
    }

    Ok(report)
}

/// Reduce one run dir to its core files and mark it slimmed; returns the
/// bytes freed. Each agent dir (a directory holding `brief.md`) keeps
/// [`SLIM_KEEP_AGENT`]; the run dir keeps [`SLIM_KEEP_RUN`] plus its agent
/// dirs. Everything else, including any other subdirectory, is removed.
/// Symlinks are removed as links and never followed (T-02-14).
fn slim_run(run_dir: &Path) -> io::Result<u64> {
    let mut freed = 0u64;
    for entry in std::fs::read_dir(run_dir)?.filter_map(|e| e.ok()) {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() && path.join("brief.md").is_file() {
            for inner in std::fs::read_dir(&path)?.filter_map(|e| e.ok()) {
                let inner_name = inner.file_name().to_string_lossy().into_owned();
                if !SLIM_KEEP_AGENT.contains(&inner_name.as_str()) {
                    freed += remove_entry(&inner.path())?;
                }
            }
        } else if !SLIM_KEEP_RUN.contains(&name.as_str()) {
            freed += remove_entry(&path)?;
        }
    }
    atomic_or_create(&run_dir.join(SLIM_MARKER), b"")?;
    Ok(freed)
}

/// Remove a file, symlink or directory tree; returns its size.
fn remove_entry(path: &Path) -> io::Result<u64> {
    let bytes = dir_size(path);
    let meta = std::fs::symlink_metadata(path)?;
    if meta.is_dir() {
        std::fs::remove_dir_all(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    Ok(bytes)
}

/// Delete the `<tmp>/nanopi-target-<run>-*` build dirs of one removed run
/// (see [`crate::tool::agent::worker_target_dir_prefix`]). Only entries of
/// the temp dir matching the naming rule are considered, and symlinks are
/// never followed (T-02-14), so neither a `nanopi-target-*` symlink nor a
/// renamed user directory can be widened into a delete target. Per-run
/// best-effort: errors are ignored, so a leftover temp dir cannot fail the
/// prune that just succeeded.
fn remove_run_target_dirs(run: &str, temp_root: &Path) {
    let prefix = crate::tool::agent::worker_target_dir_prefix(run);
    let Ok(entries) = std::fs::read_dir(temp_root) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        if !entry.file_name().to_string_lossy().starts_with(&prefix) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let _ = std::fs::remove_dir_all(entry.path());
    }
}

/// Startup auto-prune per D-09: `keep_days == 0` disables pruning
/// entirely (empty report, no filesystem access beyond the check);
/// otherwise runs at least `keep_days` old are *slimmed*, not deleted:
/// each keeps its transcripts, timelines, briefs, reports, plans and
/// step records (see [`SLIM_KEEP_AGENT`]) and gets a [`SLIM_MARKER`] so
/// later prunes skip it. Their cargo build dirs are still removed.
/// Explicit `/agents clean` ([`clean_runs`]) still deletes whole runs.
pub fn auto_prune(
    agents_root: &Path,
    current_run: &str,
    keep_days: u64,
) -> io::Result<CleanReport> {
    auto_prune_in(agents_root, current_run, keep_days, &std::env::temp_dir())
}

/// [`auto_prune`] with an injectable temp root (see [`clean_runs_in`]).
pub fn auto_prune_in(
    agents_root: &Path,
    current_run: &str,
    keep_days: u64,
    temp_root: &Path,
) -> io::Result<CleanReport> {
    if keep_days == 0 {
        return Ok(CleanReport::default());
    }
    prune_runs_in(
        agents_root,
        current_run,
        CleanMode::OlderThanDays(keep_days),
        temp_root,
        true,
    )
}

/// Human-readable byte count: `B`, `KiB`, `MiB`, `GiB`, one decimal place
/// above `B`.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit_idx = 0;
    while value >= 1024.0 && unit_idx < UNITS.len() - 1 {
        value /= 1024.0;
        unit_idx += 1;
    }
    format!("{:.1} {}", value, UNITS[unit_idx])
}

#[cfg(test)]
mod tests;
