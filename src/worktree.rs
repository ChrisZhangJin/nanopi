//! Git worktree primitive for isolated background agent runs (ISO-01, ISO-02).
//!
//! Self-contained: no dependency on `agent_registry` or dispatch. Shells
//! out to the `git` CLI only (no new crates), per CONTEXT's discretion.
//! All arguments are passed as argv to `std::process::Command`, never
//! through a shell, so there is no injection surface even though
//! `run`/`id` ultimately come from the registry (T-04-04).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A created worktree: its path, branch, the base commit it was created
/// from, and the root of the repo it belongs to.
#[derive(Debug, Clone)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
    pub repo_root: PathBuf,
}

/// Outcome of [`finish`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeOutcome {
    /// No changes relative to base: worktree and branch removed.
    Removed,
    /// Changes merged cleanly into the main tree; worktree and branch removed.
    Merged { branch: String },
    /// Merge conflicted (or the main tree was dirty and blocked the
    /// merge); the merge was aborted, and the worktree + branch are
    /// kept so nothing is lost.
    Conflict {
        branch: String,
        path: PathBuf,
        detail: String,
    },
    /// The main tree had uncommitted changes (the user is editing), so
    /// the merge was not attempted; branch + worktree kept and the merge
    /// is retried later (wait window or `/agents merge <id>`).
    Pending {
        branch: String,
        path: PathBuf,
        detail: String,
    },
    /// The `[verify]` command failed in the worktree; not merged, branch
    /// + worktree kept.
    VerifyFailed {
        branch: String,
        path: PathBuf,
        detail: String,
    },
    /// A git command failed in a way that isn't a merge conflict.
    Error(String),
}

impl WorktreeOutcome {
    /// Key recorded as `worktree_outcome:` in the brief front matter.
    pub fn key(&self) -> &'static str {
        match self {
            WorktreeOutcome::Removed => "removed",
            WorktreeOutcome::Merged { .. } => "merged",
            WorktreeOutcome::Conflict { .. } => "conflict",
            WorktreeOutcome::Pending { .. } => "pending",
            WorktreeOutcome::VerifyFailed { .. } => "verify_failed",
            WorktreeOutcome::Error(_) => "error",
        }
    }
}

impl Worktree {
    /// A line for the agent's report describing what happened.
    pub fn report_line(&self, outcome: &WorktreeOutcome) -> String {
        match outcome {
            WorktreeOutcome::Removed => {
                format!("worktree: no changes, removed {}", self.branch)
            }
            WorktreeOutcome::Merged { branch } => {
                format!("worktree: merged {branch} into main tree")
            }
            WorktreeOutcome::Conflict {
                branch,
                path,
                detail,
            } => {
                format!(
                    "worktree: CONFLICT merging {branch} — merge aborted, branch and worktree kept at {} ({detail}); ask the user how to proceed (`/agents resolve <id>` dispatches a conflict-fix agent)",
                    path.display()
                )
            }
            WorktreeOutcome::Pending { branch, path, detail } => format!(
                "worktree: PENDING merge of {branch} — the main tree has uncommitted changes ({detail}); branch and worktree kept at {}; it merges once the tree is clean, or on `/agents merge`",
                path.display()
            ),
            WorktreeOutcome::VerifyFailed { branch, path, detail } => format!(
                "worktree: VERIFY FAILED for {branch} — not merged, branch and worktree kept at {} ({detail})",
                path.display()
            ),
            WorktreeOutcome::Error(e) => format!("worktree: error — {e}"),
        }
    }
}

/// Detect whether `dir` is inside a git repo with `git` available on
/// PATH. Returns the repo root, or `None` if `git` is missing or `dir`
/// is not inside a repo. A caller that requires isolation must refuse
/// to launch without a worktree.
pub fn detect(dir: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .arg("rev-parse")
        .arg("--show-toplevel")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(PathBuf::from(s))
    }
}

/// Reject run/id components that could escape the intended worktree
/// path or be used to inject extra git arguments (T-04-04). Ids are
/// registry-generated, but this is defence in depth.
fn validate_component(s: &str, label: &str) -> Result<(), String> {
    if s.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if s.contains('/') || s.contains("..") || s.chars().any(char::is_whitespace) {
        return Err(format!(
            "{label} {s:?} must not contain '/', '..' or whitespace"
        ));
    }
    Ok(())
}

fn git_stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).trim().to_string()
}

/// Create a worktree at `root/.nanopi/worktrees/<run>-<id>` on branch
/// `nanopi/<run>/<id>`, based on current HEAD (D-09).
pub fn create(root: &Path, run: &str, id: &str) -> Result<Worktree, String> {
    validate_component(run, "run")?;
    validate_component(id, "id")?;

    let base_output = Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("rev-parse")
        .arg("HEAD")
        .output()
        .map_err(|e| format!("failed to spawn git: {e}"))?;
    if !base_output.status.success() {
        return Err(format!(
            "git rev-parse HEAD failed: {}",
            git_stderr(&base_output)
        ));
    }
    let base = String::from_utf8_lossy(&base_output.stdout).trim().to_string();

    let branch = format!("nanopi/{run}/{id}");
    let dir_name = format!("{run}-{id}");
    let path = root.join(".nanopi").join("worktrees").join(&dir_name);

    let add_output = Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("worktree")
        .arg("add")
        .arg("-b")
        .arg(&branch)
        .arg(&path)
        .arg(&base)
        .output()
        .map_err(|e| format!("failed to spawn git: {e}"))?;
    if !add_output.status.success() {
        return Err(format!(
            "git worktree add failed: {}",
            git_stderr(&add_output)
        ));
    }

    Ok(Worktree {
        path,
        branch,
        base,
        repo_root: root.to_path_buf(),
    })
}

/// A retry is safe only if git can positively confirm the original HEAD
/// and no staged, unstaged, untracked, or ignored changes in this checkout.
pub(crate) fn unchanged(wt: &Worktree) -> bool {
    let git = |args: &[&str]| Command::new("git").arg("-C").arg(&wt.path).args(args).output().ok()
        .filter(|o| o.status.success());
    git(&["rev-parse", "HEAD"]).is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == wt.base)
        && git(&["status", "--porcelain", "--untracked-files=all", "--ignored=matching", "--ignore-submodules=none"])
            .is_some_and(|o| o.stdout.is_empty())
}

pub const DEFAULT_VERIFY_TIMEOUT: Duration = Duration::from_secs(600);

/// Settings for the pre-merge check in [`finish_with`].
#[derive(Debug, Clone, Default)]
pub struct MergeOptions {
    /// The effective pre-merge command: run in the worktree; a
    /// non-zero exit keeps the branch and reports `VerifyFailed`.
    pub verify: Option<String>,
    /// Upper bound for one verify run (`None` = 10 minutes).
    pub verify_timeout: Option<Duration>,
}

impl MergeOptions {
    fn timeout(&self) -> Duration {
        self.verify_timeout.unwrap_or(DEFAULT_VERIFY_TIMEOUT)
    }
}

/// Run-wide merge queue: one lock per repo root, shared by every thread
/// of the process, so `git merge`/`worktree remove` into a main tree are
/// strictly serialized (concurrent merges race on `index.lock` and the
/// `HEAD` ref otherwise). Only the parent process merges, so an
/// in-process lock is sufficient.
fn merge_lock(root: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let key = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut map = LOCKS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key).or_default().clone()
}

/// Run `f` while holding the merge queue for `root`.
pub fn with_merge_lock<T>(root: &Path, f: impl FnOnce() -> T) -> T {
    let lock = merge_lock(root);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

/// Result of one verify run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyResult {
    pub ok: bool,
    /// Exit status / timeout plus the tail of the combined output.
    pub detail: String,
}

/// Run the `[verify]` command via `sh -c` in `dir`, bounded by `timeout`.
/// The command is the user's own config, so a shell is intended here.
/// Agent-identity variables are removed so a nested `cargo test` behaves
/// like it would in the user's terminal, and the worker credential
/// variable never reaches it.
pub fn run_verify(command: &str, dir: &Path, timeout: Duration) -> VerifyResult {
    use std::io::Read as _;
    let mut child = match Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(dir)
        .env_remove("NANOPI_PARENT_PID")
        .env_remove("NANOPI_AGENT_ID")
        .env_remove("NANOPI_ROLE")
        .env_remove("OPENAI_API_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return VerifyResult { ok: false, detail: format!("cannot spawn verify command: {e}") },
    };
    let pipe = |r: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = r { let _ = r.read_to_end(&mut buf); }
            buf
        })
    };
    let out = pipe(child.stdout.take().map(|r| Box::new(r) as Box<dyn std::io::Read + Send>));
    let err = pipe(child.stderr.take().map(|r| Box::new(r) as Box<dyn std::io::Read + Send>));
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => break None,
        }
    };
    let mut text = out.join().unwrap_or_default();
    text.extend(err.join().unwrap_or_default());
    let text = String::from_utf8_lossy(&text);
    let tail: String = {
        let t = text.trim_end();
        let chars: Vec<char> = t.chars().collect();
        chars[chars.len().saturating_sub(1500)..].iter().collect()
    };
    match status {
        Some(s) if s.success() => VerifyResult { ok: true, detail: format!("`{command}` passed") },
        Some(s) => VerifyResult { ok: false, detail: format!("`{command}` failed ({s}): {tail}") },
        None => VerifyResult { ok: false, detail: format!("`{command}` timed out after {}s: {tail}", timeout.as_secs()) },
    }
}

fn git_in(dir: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    Command::new("git").arg("-C").arg(dir).args(args).output()
        .map_err(|e| format!("failed to spawn git: {e}"))
}

/// Commit any outstanding changes in the worktree (own index, no lock).
fn commit_outstanding(wt: &Worktree, agent_id: &str) -> Result<(), String> {
    let status = git_in(&wt.path, &["status", "--porcelain"])?;
    if !status.status.success() {
        return Err(format!("git status failed: {}", git_stderr(&status)));
    }
    if String::from_utf8_lossy(&status.stdout).trim().is_empty() {
        return Ok(());
    }
    let add = git_in(&wt.path, &["add", "-A"])?;
    if !add.status.success() {
        return Err(format!("git add failed: {}", git_stderr(&add)));
    }
    let commit = git_in(&wt.path, &["commit", "-m", &format!("nanopi agent {agent_id}")])?;
    if !commit.status.success() {
        return Err(format!("git commit failed: {}", git_stderr(&commit)));
    }
    Ok(())
}

/// Commits on the branch that `base` does not have.
fn commits_ahead(dir: &Path, base: &str, branch: &str) -> Result<u64, String> {
    let o = git_in(dir, &["rev-list", &format!("{base}..{branch}"), "--count"])?;
    if !o.status.success() {
        return Err(format!("git rev-list failed: {}", git_stderr(&o)));
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().parse().unwrap_or(0))
}

/// Paths with uncommitted tracked changes (staged or not) in the main
/// tree. Any of them blocks the merge: `git merge --abort` cannot always
/// restore uncommitted changes after a conflict, so the user's work in
/// progress is never mixed into a merge. Untracked files only matter if
/// the merge would overwrite them; git reports that and it maps to
/// `Pending` too.
fn dirty_paths(root: &Path) -> Result<Vec<String>, String> {
    let o = git_in(root, &["status", "--porcelain", "--untracked-files=no"])?;
    if !o.status.success() {
        return Err(format!("git status failed: {}", git_stderr(&o)));
    }
    // nanopi's own worktrees are never the user's work in progress (they
    // only show up here if one was committed as a gitlink).
    Ok(String::from_utf8_lossy(&o.stdout).lines().filter_map(|l| l.get(3..))
        .filter(|p| !p.starts_with(".nanopi/worktrees/"))
        .map(str::to_string).collect())
}

/// git refused to start the merge because of local changes (no merge
/// state was created): that is the user's work in progress, not a
/// conflict between branches.
fn blocked_by_local_changes(stderr: &str) -> bool {
    stderr.contains("would be overwritten by merge")
        || stderr.contains("Please commit your changes or stash them")
        || stderr.contains("Your local changes to the following files")
        || stderr.contains("untracked working tree files would be")
}

/// `Pending` if the main tree has uncommitted tracked changes (or an
/// `Error` if git cannot tell), else `None`.
fn dirty_pending(wt: &Worktree) -> Option<WorktreeOutcome> {
    match dirty_paths(&wt.repo_root) {
        Ok(paths) if paths.is_empty() => None,
        Ok(paths) => {
            let mut shown = paths.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
            if paths.len() > 5 { shown.push_str(", …"); }
            Some(pending(wt, format!("main tree has uncommitted changes: {shown}")))
        }
        Err(e) => Some(WorktreeOutcome::Error(e)),
    }
}

fn pending(wt: &Worktree, detail: impl Into<String>) -> WorktreeOutcome {
    WorktreeOutcome::Pending { branch: wt.branch.clone(), path: wt.path.clone(), detail: detail.into() }
}

/// Finish a worktree with the default options (no verify).
pub fn finish(wt: &Worktree, agent_id: &str) -> WorktreeOutcome {
    finish_with(wt, agent_id, &MergeOptions::default())
}

/// Finish a worktree: commit any outstanding changes, then remove it
/// (unchanged), run the verify command in it, and merge it through the
/// run-wide queue (D-10, D-11, Addendum 3, M5). A dirty main tree yields
/// `Pending`; a real conflict aborts and keeps the branch.
pub fn finish_with(wt: &Worktree, agent_id: &str, opts: &MergeOptions) -> WorktreeOutcome {
    finish_with_verify_observer(wt, agent_id, opts, |_| {})
}

/// Report the verify command's wall time, if it ran, separately from the
/// surrounding Git work and wait for the repo's merge lock.
pub(crate) fn finish_with_verify_observer(
    wt: &Worktree, agent_id: &str, opts: &MergeOptions, verified: impl FnOnce(Duration),
) -> WorktreeOutcome {
    if let Err(e) = commit_outstanding(wt, agent_id) {
        return WorktreeOutcome::Error(e);
    }
    let ahead = match commits_ahead(&wt.path, &wt.base, &wt.branch) {
        Ok(n) => n,
        Err(e) => return WorktreeOutcome::Error(e),
    };
    if ahead == 0 {
        return with_merge_lock(&wt.repo_root, || remove_worktree_and_branch(wt));
    }
    if let Some(cmd) = opts.verify.as_deref().filter(|c| !c.trim().is_empty()) {
        // Don't pay for a verify run the merge would refuse anyway.
        if let Some(p) = dirty_pending(wt) {
            return p;
        }
        let started = Instant::now();
        let v = run_verify(cmd, &wt.path, opts.timeout());
        verified(started.elapsed());
        if !v.ok {
            return WorktreeOutcome::VerifyFailed {
                branch: wt.branch.clone(),
                path: wt.path.clone(),
                detail: v.detail,
            };
        }
    }
    merge_into_main(wt)
}

/// The queued half: under the repo's merge lock, refuse a dirty main tree
/// (`Pending`), merge, and clean up. Never waits.
pub fn merge_into_main(wt: &Worktree) -> WorktreeOutcome {
    with_merge_lock(&wt.repo_root, || {
        if let Some(p) = dirty_pending(wt) {
            return p;
        }
        let merge = match git_in(&wt.repo_root, &["merge", "--no-edit", &wt.branch]) {
            Ok(o) => o,
            Err(e) => return WorktreeOutcome::Error(e),
        };
        if merge.status.success() {
            return match remove_worktree_and_branch(wt) {
                WorktreeOutcome::Removed | WorktreeOutcome::Error(_) => {
                    WorktreeOutcome::Merged { branch: wt.branch.clone() }
                }
                other => other,
            };
        }
        let detail = git_stderr(&merge);
        let detail = if detail.is_empty() { String::from_utf8_lossy(&merge.stdout).trim().to_string() } else { detail };
        // Abort whatever merge state resulted (ignored if none started).
        let _ = git_in(&wt.repo_root, &["merge", "--abort"]);
        if blocked_by_local_changes(&detail) {
            return pending(wt, detail);
        }
        WorktreeOutcome::Conflict { branch: wt.branch.clone(), path: wt.path.clone(), detail }
    })
}

/// Retry a `Pending`/`VerifyFailed`/resolved worktree (user-triggered
/// `/agents merge`, or the pending waiter): commit leftovers, verify,
/// merge. A branch already contained in the main tree is just cleaned up.
pub fn retry(wt: &Worktree, agent_id: &str, opts: &MergeOptions) -> WorktreeOutcome {
    if !wt.path.exists() {
        return WorktreeOutcome::Error(format!("worktree {} no longer exists", wt.path.display()));
    }
    let head = match git_in(&wt.repo_root, &["rev-parse", "HEAD"]) {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        Ok(o) => return WorktreeOutcome::Error(format!("git rev-parse HEAD failed: {}", git_stderr(&o))),
        Err(e) => return WorktreeOutcome::Error(e),
    };
    let wt = Worktree { base: head, ..wt.clone() };
    finish_with(&wt, agent_id, opts)
}

/// Background waiter for a `Pending` worktree: sleep `poll`, retry, and
/// repeat while still pending, until `deadline`. `keep_going` is checked
/// before each retry (e.g. the user already ran `/agents merge`); `None`
/// when it said stop, else the last outcome (still `Pending` on expiry).
pub fn wait_pending(
    wt: &Worktree, agent_id: &str, opts: &MergeOptions, deadline: Instant, poll: Duration,
    keep_going: impl Fn() -> bool,
) -> Option<WorktreeOutcome> {
    loop {
        std::thread::sleep(poll.min(deadline.saturating_duration_since(Instant::now())));
        if !keep_going() {
            return None;
        }
        let out = retry(wt, agent_id, opts);
        if !matches!(out, WorktreeOutcome::Pending { .. }) || Instant::now() >= deadline {
            return Some(out);
        }
    }
}

/// Rebuild the worktree handle of a finished agent from its brief's
/// `worktree:`/`branch:` front matter. The path must have the shape
/// [`create`] gives it (`<root>/.nanopi/worktrees/<name>`), which is
/// also how the repo root is recovered; `base` is left empty (callers go
/// through [`retry`], which bases on the main tree's HEAD).
pub fn from_front_matter(worktree: &str, branch: &str) -> Result<Worktree, String> {
    let path = PathBuf::from(worktree);
    let parent = path.parent();
    let ok = parent.and_then(Path::file_name).is_some_and(|n| n == "worktrees")
        && parent.and_then(Path::parent).and_then(Path::file_name).is_some_and(|n| n == ".nanopi");
    if !ok || !branch.starts_with("nanopi/") || branch.contains("..") || branch.chars().any(char::is_whitespace) {
        return Err(format!("not a nanopi worktree: {worktree} ({branch})"));
    }
    let repo_root = parent.and_then(Path::parent).and_then(Path::parent).unwrap().to_path_buf();
    Ok(Worktree { path, branch: branch.to_string(), base: String::new(), repo_root })
}

/// Verify and reopen an existing kept worktree for continuation. Never
/// reconstruct a missing checkout: the branch alone may omit local work.
pub(crate) fn reopen(wt: &Worktree) -> Result<Worktree, String> {
    let git = |cwd: &Path, args: &[&str]| {
        let out = git_in(cwd, args)?;
        if out.status.success() { Ok(out.stdout) } else { Err(git_stderr(&out)) }
    };
    let unavailable = || "original worktree is not registered on its recorded branch".to_string();
    let path = wt.path.canonicalize().map_err(|_| unavailable())?;
    let branch = format!("refs/heads/{}", wt.branch);
    let listed = git(&wt.repo_root, &["worktree", "list", "--porcelain", "-z"])?;
    let registered = listed.split(|b| *b == 0).fold((false, false), |(current, found), field| {
        if let Some(p) = field.strip_prefix(b"worktree ") {
            (p == path.to_string_lossy().as_bytes(), found)
        } else {
            (current, found || (current && field.strip_prefix(b"branch ") == Some(branch.as_bytes())))
        }
    }).1;
    let checked_out = git(&path, &["symbolic-ref", "HEAD"])?;
    if !registered || checked_out.strip_suffix(b"\n") != Some(branch.as_bytes())
        || detect(&path).as_deref() != Some(path.as_path()) {
        return Err(unavailable());
    }
    let base = git(&wt.repo_root, &["rev-parse", "HEAD"])?;
    let base = String::from_utf8_lossy(&base).trim().to_string();
    Ok(Worktree { base, ..wt.clone() })
}

/// Name of the branch checked out in the main tree (for the resolver brief).
pub fn current_branch(root: &Path) -> Option<String> {
    let o = git_in(root, &["rev-parse", "--abbrev-ref", "HEAD"]).ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

fn remove_worktree_and_branch(wt: &Worktree) -> WorktreeOutcome {
    let remove = Command::new("git")
        .arg("-C")
        .arg(&wt.repo_root)
        .arg("worktree")
        .arg("remove")
        .arg("--force")
        .arg(&wt.path)
        .output();
    match remove {
        Ok(o) if o.status.success() => {}
        Ok(o) => return WorktreeOutcome::Error(format!("worktree remove failed: {}", git_stderr(&o))),
        Err(e) => return WorktreeOutcome::Error(format!("failed to spawn git: {e}")),
    }

    let branch_del = Command::new("git")
        .arg("-C")
        .arg(&wt.repo_root)
        .arg("branch")
        .arg("-D")
        .arg(&wt.branch)
        .output();
    match branch_del {
        Ok(o) if o.status.success() => WorktreeOutcome::Removed,
        Ok(o) => WorktreeOutcome::Error(format!("branch delete failed: {}", git_stderr(&o))),
        Err(e) => WorktreeOutcome::Error(format!("failed to spawn git: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn git_available() -> bool {
        Command::new("git")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// tempdir, `git init`, local user.name/email, one commit.
    fn init_fixture_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .expect("spawn git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-q"]);
        run(&["config", "user.name", "nanopi-test"]);
        run(&["config", "user.email", "nanopi-test@example.com"]);
        fs::write(dir.path().join("README.md"), "init\n").expect("write README");
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "init"]);
        dir
    }

    /// M5: several agents finishing at once must not race on the main
    /// tree's index/HEAD. Every branch lands and the tree ends clean.
    #[test]
    fn concurrent_finishes_are_serialized() {
        if !git_available() {
            eprintln!("skip: git not available");
            return;
        }
        let repo = init_fixture_repo();
        let n = 6;
        let wts: Vec<Worktree> = (0..n)
            .map(|i| {
                let wt = create(repo.path(), "race", &format!("a{i}")).expect("create");
                fs::write(wt.path.join(format!("f{i}.txt")), format!("{i}\n")).expect("write");
                wt
            })
            .collect();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(n));
        let handles: Vec<_> = wts
            .into_iter()
            .enumerate()
            .map(|(i, wt)| {
                let b = barrier.clone();
                std::thread::spawn(move || {
                    b.wait();
                    finish(&wt, &format!("a{i}"))
                })
            })
            .collect();
        for h in handles {
            let out = h.join().expect("thread");
            assert!(matches!(out, WorktreeOutcome::Merged { .. }), "{out:?}");
        }
        for i in 0..n {
            assert!(repo.path().join(format!("f{i}.txt")).exists(), "f{i} missing");
        }
        let status = Command::new("git").arg("-C").arg(repo.path())
            .args(["status", "--porcelain", "--untracked-files=no"]).output().expect("status");
        assert!(status.stdout.is_empty(), "{}", String::from_utf8_lossy(&status.stdout));
    }

    #[test]
    fn detect_returns_root_inside_repo() {
        if !git_available() {
            eprintln!("skip: git not available");
            return;
        }
        let repo = init_fixture_repo();
        let root = detect(repo.path()).expect("should detect repo");
        // Resolve symlinks (macOS /tmp -> /private/tmp) before comparing.
        let expected = fs::canonicalize(repo.path()).expect("canonicalize");
        let actual = fs::canonicalize(&root).expect("canonicalize");
        assert_eq!(actual, expected);
    }

    #[test]
    fn detect_returns_none_outside_repo() {
        if !git_available() {
            eprintln!("skip: git not available");
            return;
        }
        let non_repo = tempfile::tempdir().expect("tempdir");
        assert_eq!(detect(non_repo.path()), None);
    }

    #[test]
    fn create_makes_path_and_branch() {
        if !git_available() {
            eprintln!("skip: git not available");
            return;
        }
        let repo = init_fixture_repo();
        let wt = create(repo.path(), "r1", "a1").expect("create worktree");
        assert_eq!(
            wt.path,
            repo.path().join(".nanopi").join("worktrees").join("r1-a1")
        );
        assert_eq!(wt.branch, "nanopi/r1/a1");
        assert!(wt.path.exists());

        let branch_list = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .arg("branch")
            .arg("--list")
            .arg("nanopi/r1/a1")
            .output()
            .expect("git branch --list");
        assert!(!String::from_utf8_lossy(&branch_list.stdout).trim().is_empty());
    }

    #[test]
    fn create_rejects_bad_run_or_id() {
        if !git_available() {
            eprintln!("skip: git not available");
            return;
        }
        let repo = init_fixture_repo();
        assert!(create(repo.path(), "r/1", "a1").is_err());
        assert!(create(repo.path(), "r1", "..").is_err());
        assert!(create(repo.path(), "r1", "a 1").is_err());
    }

    #[test]
    fn unchanged_worktree_removed_with_branch() {
        if !git_available() {
            eprintln!("skip: git not available");
            return;
        }
        let repo = init_fixture_repo();
        let wt = create(repo.path(), "r2", "a1").expect("create worktree");
        let outcome = finish(&wt, "a1");
        assert_eq!(outcome, WorktreeOutcome::Removed);
        assert!(!wt.path.exists());
        let branch_list = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .arg("branch")
            .arg("--list")
            .arg(&wt.branch)
            .output()
            .expect("git branch --list");
        assert!(String::from_utf8_lossy(&branch_list.stdout).trim().is_empty());
    }

    #[test]
    fn committed_then_reverted_counts_as_changed() {
        if !git_available() {
            eprintln!("skip: git not available");
            return;
        }
        let repo = init_fixture_repo();
        let wt = create(repo.path(), "r3", "a1").expect("create worktree");

        // Add a file and commit it.
        fs::write(wt.path.join("new.txt"), "temp\n").expect("write file");
        let run = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(&wt.path)
                .args(args)
                .output()
                .expect("spawn git")
        };
        run(&["add", "-A"]);
        let out = run(&["commit", "-q", "-m", "add"]);
        assert!(out.status.success());

        // Revert the tree to net-empty while keeping the commit.
        fs::remove_file(wt.path.join("new.txt")).expect("remove file");
        run(&["add", "-A"]);
        let out = run(&["commit", "-q", "-m", "revert"]);
        assert!(out.status.success());

        // Net-empty tree, but 1+ commits ahead of base => treated as
        // changed (Addendum 3): finish merges rather than removing.
        let outcome = finish(&wt, "a1");
        match outcome {
            WorktreeOutcome::Merged { .. } => {}
            other => panic!("expected Merged, got {other:?}"),
        }
    }

    #[test]
    fn merge_no_conflict() {
        if !git_available() {
            eprintln!("skip: git not available");
            return;
        }
        let repo = init_fixture_repo();
        let wt = create(repo.path(), "r4", "a1").expect("create worktree");

        fs::write(wt.path.join("feature.txt"), "feature\n").expect("write file");

        let outcome = finish(&wt, "a1");
        assert_eq!(
            outcome,
            WorktreeOutcome::Merged {
                branch: wt.branch.clone()
            }
        );
        assert!(repo.path().join("feature.txt").exists());
        assert!(!wt.path.exists());
        let branch_list = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .arg("branch")
            .arg("--list")
            .arg(&wt.branch)
            .output()
            .expect("git branch --list");
        assert!(String::from_utf8_lossy(&branch_list.stdout).trim().is_empty());
    }

    #[test]
    fn merge_conflict_keeps_both() {
        if !git_available() {
            eprintln!("skip: git not available");
            return;
        }
        let repo = init_fixture_repo();
        let wt = create(repo.path(), "r5", "a1").expect("create worktree");

        // Edit the same line in the worktree.
        fs::write(wt.path.join("README.md"), "worktree change\n").expect("write file");

        // Edit + commit the same line in main tree.
        fs::write(repo.path().join("README.md"), "main change\n").expect("write file");
        let run = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(repo.path())
                .args(args)
                .output()
                .expect("spawn git")
        };
        run(&["add", "-A"]);
        let out = run(&["commit", "-q", "-m", "main edit"]);
        assert!(out.status.success());

        let outcome = finish(&wt, "a1");
        match &outcome {
            WorktreeOutcome::Conflict { branch, path, .. } => {
                assert_eq!(branch, &wt.branch);
                assert_eq!(path, &wt.path);
            }
            other => panic!("expected Conflict, got {other:?}"),
        }
        // No merge in progress in main tree.
        let status = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .arg("status")
            .output()
            .expect("git status");
        let status_text = String::from_utf8_lossy(&status.stdout);
        assert!(!status_text.contains("You have unmerged paths"));
        // Worktree and branch still exist.
        assert!(wt.path.exists());
        let branch_list = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .arg("branch")
            .arg("--list")
            .arg(&wt.branch)
            .output()
            .expect("git branch --list");
        assert!(!String::from_utf8_lossy(&branch_list.stdout).trim().is_empty());

        let report = wt.report_line(&outcome);
        assert!(report.contains(&wt.branch));
        assert!(report.contains(&wt.path.display().to_string()));
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output().expect("spawn git");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn branch_exists(repo: &Path, branch: &str) -> bool {
        let o = Command::new("git").arg("-C").arg(repo).args(["branch", "--list", branch]).output().expect("git");
        !String::from_utf8_lossy(&o.stdout).trim().is_empty()
    }

    /// M5: the user's uncommitted edits block the merge as `Pending`, not
    /// `Conflict`; their edit is untouched and the branch is kept. Once
    /// the tree is clean, `retry` lands it.
    #[test]
    fn dirty_main_tree_is_pending_then_merges_on_retry() {
        if !git_available() {
            eprintln!("skip: git not available");
            return;
        }
        let repo = init_fixture_repo();
        let wt = create(repo.path(), "r6", "a1").expect("create worktree");
        fs::write(wt.path.join("README.md"), "worktree change\n").expect("write file");
        // Even an unrelated tracked edit keeps the user's WIP out of merges.
        fs::write(repo.path().join("notes.txt"), "x\n").expect("write");
        git_ok(repo.path(), &["add", "notes.txt"]);
        git_ok(repo.path(), &["commit", "-q", "-m", "notes"]);
        fs::write(repo.path().join("notes.txt"), "user is editing\n").expect("write");

        let outcome = finish(&wt, "a1");
        match &outcome {
            WorktreeOutcome::Pending { branch, detail, .. } => {
                assert_eq!(branch, &wt.branch);
                assert!(detail.contains("notes.txt"), "{detail}");
            }
            other => panic!("expected Pending (dirty main tree), got {other:?}"),
        }
        assert_eq!(outcome.key(), "pending");
        assert!(wt.report_line(&outcome).contains("PENDING"));
        assert!(wt.path.exists());
        assert!(branch_exists(repo.path(), &wt.branch));
        assert_eq!(fs::read_to_string(repo.path().join("notes.txt")).unwrap(), "user is editing\n");
        assert_eq!(fs::read_to_string(repo.path().join("README.md")).unwrap(), "init\n");

        // Still dirty: retry stays pending.
        assert!(matches!(retry(&wt, "a1", &MergeOptions::default()), WorktreeOutcome::Pending { .. }));
        // User commits their work; the retry now merges.
        git_ok(repo.path(), &["commit", "-qam", "user work"]);
        let out = retry(&wt, "a1", &MergeOptions::default());
        assert_eq!(out, WorktreeOutcome::Merged { branch: wt.branch.clone() });
        assert_eq!(fs::read_to_string(repo.path().join("README.md")).unwrap(), "worktree change\n");
        assert!(!wt.path.exists());
        assert!(!branch_exists(repo.path(), &wt.branch));
    }

    /// Untracked files the merge would overwrite: git refuses, mapped to
    /// `Pending` (the user's file is not lost and no merge state remains).
    #[test]
    fn untracked_file_in_the_way_is_pending() {
        if !git_available() {
            eprintln!("skip: git not available");
            return;
        }
        let repo = init_fixture_repo();
        let wt = create(repo.path(), "r7", "a1").expect("create worktree");
        fs::write(wt.path.join("new.txt"), "agent\n").expect("write");
        fs::write(repo.path().join("new.txt"), "user\n").expect("write");
        let outcome = finish(&wt, "a1");
        assert!(matches!(outcome, WorktreeOutcome::Pending { .. }), "{outcome:?}");
        assert_eq!(fs::read_to_string(repo.path().join("new.txt")).unwrap(), "user\n");
        assert!(!repo.path().join(".git/MERGE_HEAD").exists());
    }

    #[test]
    fn pending_waiter_merges_once_clean_and_stops_when_told() {
        if !git_available() {
            eprintln!("skip: git not available");
            return;
        }
        let repo = init_fixture_repo();
        let wt = create(repo.path(), "r8", "a1").expect("create worktree");
        fs::write(wt.path.join("f.txt"), "agent\n").expect("write");
        fs::write(repo.path().join("README.md"), "dirty\n").expect("write");
        assert!(matches!(finish(&wt, "a1"), WorktreeOutcome::Pending { .. }));

        // Told to stop (e.g. `/agents merge` already handled it).
        let stopped = wait_pending(&wt, "a1", &MergeOptions::default(),
            Instant::now() + Duration::from_secs(5), Duration::from_millis(10), || false);
        assert_eq!(stopped, None);
        // Window closes while still dirty: Pending.
        let expired = wait_pending(&wt, "a1", &MergeOptions::default(),
            Instant::now() + Duration::from_millis(50), Duration::from_millis(10), || true);
        assert!(matches!(expired, Some(WorktreeOutcome::Pending { .. })), "{expired:?}");
        // Tree becomes clean during the window: merged.
        let root = repo.path().to_path_buf();
        let cleaner = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            // The waiter runs `git status`/`merge` on the main tree under the
            // repo's merge lock; take it too, or both race on `.git/index.lock`.
            with_merge_lock(&root, || git_ok(&root, &["checkout", "--", "README.md"]));
        });
        let merged = wait_pending(&wt, "a1", &MergeOptions::default(),
            Instant::now() + Duration::from_secs(10), Duration::from_millis(20), || true);
        cleaner.join().unwrap();
        assert_eq!(merged, Some(WorktreeOutcome::Merged { branch: wt.branch.clone() }));
        assert!(repo.path().join("f.txt").exists());
    }

    /// M5: a failing `[verify]` command keeps the change out of the main
    /// tree; a passing one lets it merge. Verify runs inside the worktree.
    #[test]
    fn verify_failure_blocks_merge_and_success_allows_it() {
        if !git_available() {
            eprintln!("skip: git not available");
            return;
        }
        let repo = init_fixture_repo();
        let wt = create(repo.path(), "r9", "a1").expect("create worktree");
        fs::write(wt.path.join("bad.txt"), "broken\n").expect("write");
        let opts = MergeOptions { verify: Some("test ! -f bad.txt || { echo 'bad.txt present' >&2; exit 3; }".into()), verify_timeout: None };
        let out = finish_with(&wt, "a1", &opts);
        match &out {
            WorktreeOutcome::VerifyFailed { branch, detail, .. } => {
                assert_eq!(branch, &wt.branch);
                assert!(detail.contains("bad.txt present"), "{detail}");
            }
            other => panic!("expected VerifyFailed, got {other:?}"),
        }
        assert_eq!(out.key(), "verify_failed");
        assert!(!repo.path().join("bad.txt").exists());
        assert!(wt.path.exists() && branch_exists(repo.path(), &wt.branch));

        // Fix it in the worktree; retry verifies again and merges.
        fs::remove_file(wt.path.join("bad.txt")).unwrap();
        fs::write(wt.path.join("good.txt"), "ok\n").unwrap();
        let out = retry(&wt, "a1", &opts);
        assert_eq!(out, WorktreeOutcome::Merged { branch: wt.branch.clone() });
        assert!(repo.path().join("good.txt").exists() && !repo.path().join("bad.txt").exists());
    }

    #[test]
    fn verify_times_out_and_strips_agent_env() {
        let dir = tempfile::tempdir().unwrap();
        let slow = run_verify("sleep 5", dir.path(), Duration::from_millis(200));
        assert!(!slow.ok && slow.detail.contains("timed out"), "{slow:?}");
        // Nested `cargo test` must not think it is a worker.
        let env = run_verify("test -z \"$NANOPI_AGENT_ID$NANOPI_PARENT_PID$OPENAI_API_KEY\"", dir.path(), Duration::from_secs(5));
        assert!(env.ok, "{env:?}");
    }

    #[test]
    fn front_matter_round_trip_only_accepts_nanopi_worktrees() {
        let wt = from_front_matter("/repo/.nanopi/worktrees/run-a3", "nanopi/run/a3").unwrap();
        assert_eq!(wt.repo_root, PathBuf::from("/repo"));
        assert!(from_front_matter("/repo/elsewhere/run-a3", "nanopi/run/a3").is_err());
        assert!(from_front_matter("/repo/.nanopi/worktrees/run-a3", "main").is_err());
        assert!(from_front_matter("/repo/.nanopi/worktrees/run-a3", "nanopi/../x").is_err());
    }
}
