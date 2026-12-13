//! Economy-mode integration rounds.
//!
//! With the Economy work preference, the configured post-batch check does not
//! run after each `parallel`/`chain` batch. It runs once per repository,
//! after an integration round has settled: no Economy worker for that repo is
//! queued or running, no automatic pending merge is still waiting, and no
//! manual merge (`/agents merge`, `/agents resolve`) is in flight. Merges
//! from independent background dispatches and late merges count too.
//!
//! Each such activity holds a [`Lease`] on the repo's main tree. A merge
//! that lands while a lease is held is recorded on it. A write-capable
//! worker that runs directly in the main tree (no worktree) is watched: its
//! lease compares the tree's Git state before and after, and counts as a
//! change when they differ or either cannot be read.
//!
//! When the last lease is released and something changed, the check runs
//! on its own thread, without the merge lock, so later merges are never
//! blocked by it. A change that lands during the check supersedes that
//! result: it is reported as interim only, and the check runs again once
//! activity settles, so the final result is always for the final tree. The
//! results go to the agent outbox. A failed check changes nothing: the
//! merges stay and nothing is rolled back.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crate::agent::brief::{duration_ms, LifecycleTimings, POSTBATCH_TIMING};
use crate::agent_registry::AgentRegistry;

/// The check an Economy round runs on the main tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Check {
    pub command: String,
    pub timeout: Duration,
}

/// One change to the main tree a round has to cover.
#[derive(Debug, Clone)]
struct Landed {
    /// The agent directory of the change's author, if known.
    dir: Option<PathBuf>,
    /// Edited in place by an unisolated worker rather than merged.
    direct: bool,
}

#[derive(Default)]
struct Repo {
    /// Leases currently held for this repo.
    active: usize,
    /// Changes not yet covered by a started check.
    landed: Vec<Landed>,
    /// Changes covered by the running check, kept across superseded runs
    /// until a final result is reported.
    round: Vec<Landed>,
    verifying: bool,
    check: Option<Check>,
    outbox: Option<Arc<AgentRegistry>>,
}

fn repos() -> MutexGuard<'static, HashMap<PathBuf, Repo>> {
    static REPOS: OnceLock<Mutex<HashMap<PathBuf, Repo>>> = OnceLock::new();
    REPOS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Fingerprint of the main tree as Git sees it: HEAD, the index/worktree
/// status, tracked content changes and untracked (non-ignored) content.
/// `None` when any part cannot be read.
pub(crate) fn tree_state(repo: &Path) -> Option<u64> {
    let git = |args: &[&str]| -> Option<Vec<u8>> {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status.success().then_some(out.stdout)
    };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    // An unborn HEAD is a state too.
    git(&["rev-parse", "-q", "--verify", "HEAD"])
        .unwrap_or_default()
        .hash(&mut h);
    git(&["status", "--porcelain=v1", "-z", "--untracked-files=all"])?.hash(&mut h);
    git(&["diff", "HEAD", "--binary"])
        .or_else(|| git(&["diff", "--binary"]))?
        .hash(&mut h);
    let untracked = git(&["ls-files", "-o", "--exclude-standard", "-z"])?;
    if !untracked.is_empty() {
        use std::io::Write as _;
        let paths: Vec<u8> = untracked
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .flat_map(|p| p.iter().copied().chain(*b"\n"))
            .collect();
        let mut child = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["hash-object", "--stdin-paths"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        child.stdin.take()?.write_all(&paths).ok()?;
        let out = child.wait_with_output().ok()?;
        if !out.status.success() {
            return None;
        }
        out.stdout.hash(&mut h);
    }
    Some(h.finish())
}

/// One unit of Economy activity on a repo's main tree. Dropping it may start
/// the round's check.
pub(crate) struct Lease {
    repo: PathBuf,
    /// Unisolated write-capable worker: the tree state at its start and its
    /// agent dir. Compared on drop (blocking: runs `git`).
    watch: Option<(Option<u64>, Option<PathBuf>)>,
}

impl std::fmt::Debug for Lease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lease")
            .field("repo", &self.repo)
            .field("watch", &self.watch.is_some())
            .finish()
    }
}

impl Lease {
    /// Start an activity on `repo`. The latest `check` and `outbox` win.
    pub(crate) fn begin(repo: &Path, check: Check, outbox: Option<Arc<AgentRegistry>>) -> Self {
        let mut repos = repos();
        let st = repos.entry(repo.to_path_buf()).or_default();
        st.active += 1;
        st.check = Some(check);
        if outbox.is_some() {
            st.outbox = outbox;
        }
        Self {
            repo: repo.to_path_buf(),
            watch: None,
        }
    }

    /// Watch the main tree for direct edits by this activity (blocking:
    /// runs `git`). Any difference at release counts as a change.
    pub(crate) fn watch_tree(mut self, agent_dir: &Path) -> Self {
        self.watch = Some((tree_state(&self.repo), Some(agent_dir.to_path_buf())));
        self
    }

    /// Whether dropping this lease runs `git` (callers on an async
    /// executor should drop it on a blocking thread).
    pub(crate) fn watching(&self) -> bool {
        self.watch.is_some()
    }

    /// Another activity on the same repo (e.g. a pending-merge waiter that
    /// outlives the worker that started it).
    pub(crate) fn share(&self) -> Self {
        repos().entry(self.repo.clone()).or_default().active += 1;
        Self {
            repo: self.repo.clone(),
            watch: None,
        }
    }

    /// A merge landed on the main tree during this activity.
    pub(crate) fn merged(&self, agent_dir: Option<&Path>) {
        repos()
            .entry(self.repo.clone())
            .or_default()
            .landed
            .push(Landed {
                dir: agent_dir.map(Path::to_path_buf),
                direct: false,
            });
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Outside the lock: git may be slow.
        let direct = self.watch.take().and_then(|(before, dir)| {
            let after = tree_state(&self.repo);
            (before.is_none() || after.is_none() || before != after).then_some(dir)
        });
        let mut repos = repos();
        let Some(st) = repos.get_mut(&self.repo) else {
            return;
        };
        if let Some(dir) = direct {
            st.landed.push(Landed { dir, direct: true });
        }
        st.active = st.active.saturating_sub(1);
        if st.active > 0 || st.verifying {
            return;
        }
        if st.landed.is_empty() {
            repos.remove(&self.repo);
            return;
        }
        if st.check.is_some() {
            st.verifying = true;
            let repo = self.repo.clone();
            let spawned = std::thread::Builder::new()
                .name("nanopi-fast-round".into())
                .spawn(move || run_round(repo));
            if spawned.is_err() {
                st.verifying = false;
            }
        }
    }
}

/// "2 merge(s) and 1 direct change(s) (a1, a2, a3)"
fn describe(changes: &[Landed]) -> String {
    let direct = changes.iter().filter(|c| c.direct).count();
    let merges = changes.len() - direct;
    let mut s = format!("{merges} merge(s)");
    if direct > 0 {
        s.push_str(&format!(" and {direct} direct change(s)"));
    }
    let mut ids: Vec<String> = Vec::new();
    for id in changes
        .iter()
        .filter_map(|c| c.dir.as_deref()?.file_name())
        .map(|n| n.to_string_lossy().into_owned())
    {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    if !ids.is_empty() {
        s.push_str(&format!(" ({})", ids.join(", ")));
    }
    s
}

fn outcome(v: &crate::worktree::VerifyResult) -> String {
    if v.ok {
        format!("passed ({})", v.detail)
    } else {
        format!(
            "FAILED — changes were already merged; no rollback was performed. {}",
            v.detail
        )
    }
}

/// Run the check until a result covers the final tree, then report it.
fn run_round(repo: PathBuf) {
    loop {
        let (check, outbox) = {
            let mut repos = repos();
            let Some(st) = repos.get_mut(&repo) else {
                return;
            };
            let landed = std::mem::take(&mut st.landed);
            st.round.extend(landed);
            let Some(check) = st.check.clone() else {
                st.verifying = false;
                return;
            };
            (
                check,
                st.outbox.clone().or_else(crate::agent_registry::global),
            )
        };
        let started = Instant::now();
        let v = crate::worktree::run_verify(&check.command, &repo, check.timeout);
        let ms = duration_ms(started.elapsed());
        let mut repos = repos();
        let Some(st) = repos.get_mut(&repo) else {
            return;
        };
        if !st.landed.is_empty() {
            // Superseded: the tree changed under the check.
            let line = format!(
                "[integration verify, Economy round superseded] main tree {}: interim result after {}: {} [{ms} ms] — \
                 NOT final: {} landed during the check; it runs again on the final tree once activity settles",
                repo.display(), describe(&st.round), outcome(&v), describe(&st.landed)
            );
            let again = st.active == 0;
            if !again {
                // The last lease to go starts the next run.
                st.verifying = false;
            }
            drop(repos);
            if let Some(reg) = &outbox {
                reg.push_entry(line);
            }
            if again {
                continue;
            }
            return;
        }
        st.verifying = false;
        let changes = std::mem::take(&mut st.round);
        if st.active == 0 {
            repos.remove(&repo);
        }
        drop(repos);
        let timings = LifecycleTimings {
            postbatch_verify_ms: Some(ms),
            ..Default::default()
        };
        for dir in changes.iter().filter_map(|c| c.dir.as_deref()) {
            timings.publish(dir, POSTBATCH_TIMING);
        }
        let line = format!(
            "[integration verify, Economy round] main tree {} after {}: {} [{ms} ms]",
            repo.display(),
            describe(&changes),
            outcome(&v)
        );
        if let Some(reg) = outbox {
            reg.push_entry(line);
        }
        return;
    }
}
