use super::*;

/// Marks a registry entry `Stopped` if the dispatch future is dropped
/// before it records a terminal state.
pub(super) struct StateGuard<'a> {
    pub(super) reg: &'a AgentRegistry,
    pub(super) id: String,
    pub(super) dir: PathBuf,
    pub(super) done: bool,
    /// ISO-02: carried so a dropped (stopped) dispatch still finishes
    /// its worktree — partial work must never be silently lost.
    pub(super) worktree: Option<crate::worktree::Worktree>,
    pub(super) merge: MergePolicy,
    pub(super) clock: WorkerClock,
    /// Economy: keeps the repo's integration round open until the worktree
    /// is finished (merged, or handed to a pending waiter).
    pub(super) round: Option<crate::tool::fast_rounds::Lease>,
    /// Timeline for this worker directory (design §1.2). Recorded here so a
    /// dropped (stopped) dispatch still closes its run and its child process.
    pub(super) timeline: crate::agent::worker_timeline::TimelineWriter,
    pub(super) dispatch: crate::agent::worker_timeline::Id,
    /// Random identity of the child process this dispatch started.
    pub(super) child: crate::agent::worker_timeline::Id,
    /// Whether `proc_exit` for `child` has not been written yet.
    pub(super) child_live: bool,
}

/// Accumulate only the time spent acquiring permits and running child
/// attempts. Routing, retry decisions and worktree operations are separate.
#[derive(Default)]
pub(super) struct WorkerClock {
    pub(super) queue: Option<Duration>,
    pub(super) execution: Option<Duration>,
    pub(super) active: Option<(WorkerPhase, Instant)>,
    /// Timeline writer and dispatch the queue/startup spans belong to
    /// (design §1.2: `queue` and `startup` come from these two points).
    pub(super) timeline: Option<(
        crate::agent::worker_timeline::TimelineWriter,
        crate::agent::worker_timeline::Id,
    )>,
    /// Writer clock at `start`, for the span's `from_mono`.
    pub(super) started_mono: Option<u64>,
}

#[derive(Clone, Copy)]
pub(super) enum WorkerPhase {
    Queue,
    Execution,
}

impl WorkerClock {
    pub(super) fn start(&mut self, phase: WorkerPhase) {
        debug_assert!(self.active.is_none());
        self.active = Some((phase, Instant::now()));
        self.started_mono = Some(crate::agent::worker_timeline::mono_now());
    }

    pub(super) fn stop(&mut self) {
        if let Some((phase, started)) = self.active.take() {
            let total = match phase {
                WorkerPhase::Queue => &mut self.queue,
                WorkerPhase::Execution => &mut self.execution,
            };
            *total = Some(total.unwrap_or_default().saturating_add(started.elapsed()));
            // Timeline: the permit wait is the `queue` bucket (design §1.2).
            // The execution window is NOT written from here — it is the whole
            // child run, and only `startup` (spawn handshake) belongs to the
            // supervisor; everything else is the child's own spans.
            let from = self.started_mono.take();
            if let (Some((writer, dispatch)), Some(from), WorkerPhase::Queue) =
                (&self.timeline, from, phase)
            {
                writer.complete_span(
                    crate::agent::worker_timeline::Phase::Queue,
                    crate::agent::worker_timeline::Ids::new().with_dispatch(*dispatch),
                    from,
                    crate::agent::worker_timeline::mono_now(),
                    crate::agent::worker_timeline::Outcome::Ok,
                    Default::default(),
                );
            }
        }
    }

    pub(super) fn timings(&self) -> LifecycleTimings {
        LifecycleTimings {
            queue_ms: self.queue.map(duration_ms),
            execution_ms: self.execution.map(duration_ms),
            ..Default::default()
        }
    }
}

impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        // Q2a: a detached child is still running and will write its own
        // report; stopping it here (report, worktree finish) would clobber
        // its work. Its worktree is left for the reattach (Q2c).
        if !self.done && self.reg.is_detached(&self.id) {
            self.done = true;
            self.worktree = None;
        }
        if !self.done {
            // Timeline: a dropped (stopped) dispatch must still close its
            // child and its run, so the journal has no phantom event that is
            // still running (design §5.4).
            if self.child_live {
                self.timeline.proc_exit(
                    self.dispatch,
                    self.child,
                    crate::agent::worker_timeline::Outcome::Interrupted,
                    None,
                );
                self.child_live = false;
            }
            self.timeline.end_run(
                self.dispatch,
                crate::agent::worker_timeline::Outcome::Interrupted,
            );
            // Never wait here: this Drop runs on a tokio worker, and the
            // writer may sit behind the child's `.timeline.lock` (finding 22).
            self.timeline.request_drain();
            self.clock.stop();
            let timings = self.clock.timings();
            if !timings.is_empty() {
                timings.publish(&self.dir, WORKER_TIMINGS);
            }
            ensure_report(
                &self.dir,
                &self.id,
                AgentState::Stopped,
                "stopped by parent",
            );
            if let Some(wt) = self.worktree.take() {
                let dir = self.dir.clone();
                let id = self.id.clone();
                let merge = self.merge.clone();
                let round = self.round.take();
                // WR-01: this `drop` runs synchronously on whatever tokio
                // worker thread is polling the cancelled/dropped future
                // (it is a plain `Drop::drop`, which cannot `.await`).
                // Calling the blocking `finish_worktree_and_record`
                // (several `git` subprocess calls) directly here would
                // block that worker — and, in the worst case, every
                // other task scheduled on it — for as long as those `git`
                // commands take. Hand it to the blocking-task pool
                // instead so only a dedicated blocking thread pays that
                // cost; `run_body`'s own normal-exit path already does
                // the same via `spawn_blocking`, so this just makes the
                // cancelled path match it rather than special-casing a
                // synchronous call. Fire-and-forget: nothing here needs
                // to observe completion (callers that care — e.g.
                // `wait_background()` — already poll `report.md`/state
                // for the terminal outcome instead of relying on this
                // drop having finished by the time it returns).
                let dispatch = self.dispatch;
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn_blocking(move || {
                        finish_worktree_and_record(
                            &dir,
                            &id,
                            &wt,
                            &merge,
                            round.as_ref(),
                            dispatch,
                        );
                    });
                } else {
                    // No runtime available (e.g. dropped outside any
                    // tokio context, such as a plain unit test) — fall
                    // back to the old synchronous behavior rather than
                    // silently losing the worktree.
                    finish_worktree_and_record(&dir, &id, &wt, &merge, round.as_ref(), dispatch);
                }
            }
            // Economy: a watched (unisolated) lease runs `git` when dropped.
            if let Some(r) = self.round.take() {
                match tokio::runtime::Handle::try_current() {
                    Ok(handle) if r.watching() => {
                        handle.spawn_blocking(move || drop(r));
                    }
                    _ => drop(r),
                }
            }
            self.reg.set_state(&self.id, AgentState::Stopped);
        }
    }
}

/// ISO-02: run `worktree::finish_with` (D-09..D-11, M5), append its
/// outcome line to `report.md`, and record `worktree_outcome:` in
/// `brief.md`'s front matter. A `pending` outcome (dirty main tree) gets a
/// background waiter that retries until `policy.wait` runs out. Blocking
/// (shells out to `git` and the verify command); every caller runs this
/// via `spawn_blocking` so it never blocks a tokio worker thread.
pub(super) fn finish_worktree_and_record(
    dir: &Path,
    id: &str,
    wt: &crate::worktree::Worktree,
    policy: &MergePolicy,
    round: Option<&crate::tool::fast_rounds::Lease>,
    dispatch: crate::agent::worker_timeline::Id,
) -> (crate::worktree::WorktreeOutcome, LifecycleTimings) {
    let opts = policy.options();
    let mut verify: Option<Duration> = None;
    let started = Instant::now();
    // Timeline: the pre-merge verify is measured by the observer, so its
    // span is exact; the rest of this call is the merge bucket (design §1.2
    // `merge` / `verify` around archive publication).
    let timeline = crate::agent::worker_timeline::TimelineWriter::for_dir(dir);
    let ids = crate::agent::worker_timeline::Ids::new().with_dispatch(dispatch);
    let merge_from = crate::agent::worker_timeline::mono_now();
    let mut verified: Option<(u64, u64)> = None;
    let outcome = crate::worktree::finish_with_verify_observer(wt, id, &opts, |elapsed| {
        verify = Some(elapsed);
        let to = crate::agent::worker_timeline::mono_now();
        verified = Some((to.saturating_sub(duration_ms(elapsed)), to));
    });
    let merge_to = crate::agent::worker_timeline::mono_now();
    match verified {
        Some((verify_from, verify_to)) => {
            timeline.complete_span(
                crate::agent::worker_timeline::Phase::Verify,
                ids,
                verify_from,
                verify_to,
                crate::agent::worker_timeline::Outcome::Ok,
                Default::default(),
            );
            // Merge is split around the verify window so the two buckets
            // never overlap (the sweep line gives merge the higher priority,
            // which would otherwise hide verification entirely).
            timeline.complete_span(
                crate::agent::worker_timeline::Phase::Merge,
                ids,
                merge_from,
                verify_from,
                crate::agent::worker_timeline::Outcome::Ok,
                Default::default(),
            );
            timeline.complete_span(
                crate::agent::worker_timeline::Phase::Merge,
                ids,
                verify_to,
                merge_to,
                crate::agent::worker_timeline::Outcome::Ok,
                Default::default(),
            );
        }
        None => timeline.complete_span(
            crate::agent::worker_timeline::Phase::Merge,
            ids,
            merge_from,
            merge_to,
            crate::agent::worker_timeline::Outcome::Ok,
            Default::default(),
        ),
    }
    // Includes Git preparation, lock wait and cleanup, but not verification
    // or any later pending/manual retry.
    let timings = LifecycleTimings {
        merge_ms: Some(duration_ms(
            started.elapsed().saturating_sub(verify.unwrap_or_default()),
        )),
        premerge_verify_ms: verify.map(duration_ms),
        ..Default::default()
    };
    timings.publish(dir, WORKTREE_TIMINGS);
    record_worktree_outcome(dir, wt, &outcome, round);
    if matches!(outcome, crate::worktree::WorktreeOutcome::Pending { .. }) && !policy.wait.is_zero()
    {
        spawn_pending_waiter(
            dir.to_path_buf(),
            id.to_string(),
            wt.clone(),
            policy.clone(),
            round.map(|r| r.share()),
        );
    }
    (outcome, timings)
}

/// Append the outcome line to `report.md` and set `worktree_outcome:`.
/// A landed merge joins the Economy integration round `round`, if any.
pub(super) fn record_worktree_outcome(
    dir: &Path,
    wt: &crate::worktree::Worktree,
    outcome: &crate::worktree::WorktreeOutcome,
    round: Option<&crate::tool::fast_rounds::Lease>,
) {
    // A late retry (the pending waiter and `/agents merge` racing) finds
    // the worktree already gone; never let that bury a landed merge.
    if matches!(outcome, crate::worktree::WorktreeOutcome::Error(_))
        && matches!(
            recorded_worktree_outcome(dir).as_deref(),
            Some("merged" | "removed")
        )
    {
        return;
    }
    if let (Some(round), crate::worktree::WorktreeOutcome::Merged { .. }) = (round, outcome) {
        round.merged(Some(dir));
    }
    let line = wt.report_line(outcome);
    let report_path = dir.join("report.md");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&report_path)
    {
        use std::io::Write as _;
        let _ = writeln!(f, "\n{line}");
    }
    // Locked read-modify-write + atomic replace: a concurrent
    // `set_agent_state` (or amendment) can no longer be overwritten.
    let _ = crate::agent::brief::update_front_matter(dir, &[("worktree_outcome", outcome.key())]);
}

pub(super) fn recorded_worktree_outcome(dir: &Path) -> Option<String> {
    let brief = std::fs::read_to_string(dir.join("brief.md")).ok()?;
    crate::agent::brief::front_matter_get(&brief, "worktree_outcome")
}

/// How often a pending worktree retries its merge.
pub(super) const PENDING_POLL: Duration = Duration::from_secs(15);

/// Retry a pending merge until it lands, stops being pending (e.g. the
/// user ran `/agents merge`), or the wait window closes. The final
/// outcome, if it changed, is recorded and sent to the orchestrator.
pub(super) fn spawn_pending_waiter(
    dir: PathBuf,
    id: String,
    wt: crate::worktree::Worktree,
    policy: MergePolicy,
    round: Option<crate::tool::fast_rounds::Lease>,
) {
    let _ = std::thread::Builder::new().name(format!("nanopi-merge-{id}")).spawn(move || {
        let deadline = std::time::Instant::now() + policy.wait;
        let still_pending = || recorded_worktree_outcome(&dir).as_deref() == Some("pending");
        let out = crate::worktree::wait_pending(&wt, &id, &policy.options(), deadline, PENDING_POLL, still_pending);
        let Some(out) = out else { return };
        if !matches!(out, crate::worktree::WorktreeOutcome::Pending { .. }) {
            record_worktree_outcome(&dir, &wt, &out, round.as_ref());
        }
        let line = match &out {
            crate::worktree::WorktreeOutcome::Pending { .. } => format!(
                "worktree: {} still pending after {} min (main tree not clean); run `/agents merge {id}` when ready",
                wt.branch, policy.wait.as_secs() / 60
            ),
            other => wt.report_line(other),
        };
        if let Some(reg) = agent_registry::global() {
            reg.push_entry(format!("[agent {id} worktree] {line}"));
        }
        drop(round);
    });
}

/// The agent's worktree, rebuilt from its brief, plus its recorded outcome.
pub(super) fn agent_worktree(
    reg: &AgentRegistry,
    id: &str,
) -> Result<(PathBuf, crate::worktree::Worktree, String), String> {
    let entry = reg
        .snapshot()
        .into_iter()
        .find(|e| e.id == id)
        .ok_or_else(|| format!("no agent {id} in this run"))?;
    if !entry.state.is_terminal() {
        return Err(format!(
            "agent {id} is still running; its worktree is merged when it finishes"
        ));
    }
    let brief = std::fs::read_to_string(entry.dir.join("brief.md"))
        .map_err(|e| format!("cannot read brief of {id}: {e}"))?;
    let get = |k| crate::agent::brief::front_matter_get(&brief, k);
    let (Some(path), Some(branch)) = (get("worktree"), get("branch")) else {
        return Err(format!("agent {id} did not run in a worktree"));
    };
    let wt = crate::worktree::from_front_matter(&path, &branch)?;
    Ok((entry.dir, wt, get("worktree_outcome").unwrap_or_default()))
}

/// `/agents merge <id>`: put a kept worktree (pending, verify_failed,
/// conflict fixed by hand or by `/agents resolve`) back through the merge
/// queue now. Blocking: git plus the verify command.
pub(crate) fn merge_agent_now(reg: &Arc<AgentRegistry>, id: &str) -> Result<String, String> {
    merge_agent_with(reg, &installed_launch_spec().unwrap_or_default(), id)
}

pub(super) fn merge_agent_with(
    reg: &Arc<AgentRegistry>,
    spec: &ChildLaunchSpec,
    id: &str,
) -> Result<String, String> {
    let (dir, wt) = check_mergeable(reg, id)?;
    // Economy: a manual merge is integration activity too; after settling it
    // starts (or joins) a round.
    let round = spec.fast_round(&wt.repo_root, Some(reg));
    let out = crate::worktree::retry(&wt, id, &spec.merge.options());
    record_worktree_outcome(&dir, &wt, &out, round.as_ref());
    Ok(wt.report_line(&out))
}

/// The kept worktree of `id`, if it is in a state `/agents merge` can retry.
pub(crate) fn check_mergeable(
    reg: &AgentRegistry,
    id: &str,
) -> Result<(PathBuf, crate::worktree::Worktree), String> {
    let (dir, wt, outcome) = agent_worktree(reg, id)?;
    if !matches!(outcome.as_str(), "pending" | "verify_failed" | "conflict") {
        return Err(format!(
            "its worktree is {}; nothing to merge",
            if outcome.is_empty() {
                "not finished"
            } else {
                &outcome
            }
        ));
    }
    Ok((dir, wt))
}

/// Brief for the user-triggered conflict-fix agent (`/agents resolve`).
pub(super) fn resolve_brief(
    wt: &crate::worktree::Worktree,
    main: &str,
    detail: &str,
    verify: Option<&str>,
) -> String {
    let verify_line = verify.map_or_else(String::new, |c| {
        format!("\n4. Run `{c}` in the worktree and fix what fails.")
    });
    format!(
        "Resolve the merge conflict between branch `{branch}` and the main branch `{main}`.\n\n\
         Your working directory is the git worktree {path} (branch `{branch}`). Work ONLY there: never edit, \
         checkout, merge or commit in the main tree {root}.\n\n\
         Last merge/verify failure:\n```\n{detail}\n```\n\n\
         Steps:\n1. `git merge {main}` inside the worktree.\n2. Resolve every conflict, keeping the intent of both sides \
         (read both versions; do not just pick one).\n3. Commit the merge (`git commit --no-edit`).{verify_line}\n\n\
         When done, nanopi merges the branch into the main tree through its merge queue. Report what conflicted and how you resolved it.",
        branch = wt.branch, path = wt.path.display(), root = wt.repo_root.display(),
    )
}

/// `/agents resolve <id>`: dispatch a conflict-fix agent in the kept
/// worktree (never automatic), then put the branch back through the merge
/// queue. Must be called inside a tokio runtime.
pub(crate) fn resolve_agent_conflict(reg: &Arc<AgentRegistry>, id: &str) -> Result<String, String> {
    let (dir, wt, outcome) = agent_worktree(reg, id)?;
    if !matches!(outcome.as_str(), "conflict" | "verify_failed") {
        return Err(format!(
            "agent {id}'s worktree is {}; only a conflict or failed verify needs resolving",
            if outcome.is_empty() {
                "not finished"
            } else {
                &outcome
            }
        ));
    }
    if !wt.path.exists() {
        return Err(format!("worktree {} no longer exists", wt.path.display()));
    }
    let handle = tokio::runtime::Handle::try_current()
        .map_err(|_| "no async runtime to run the resolver".to_string())?;
    let report = std::fs::read_to_string(dir.join("report.md")).unwrap_or_default();
    let detail = report
        .lines()
        .rev()
        .find(|l| l.starts_with("worktree: "))
        .unwrap_or("(no detail recorded)")
        .to_string();
    let main = crate::worktree::current_branch(&wt.repo_root).unwrap_or_else(|| "HEAD".into());
    let l = Launcher {
        registry: Arc::clone(reg),
        spec: installed_launch_spec().unwrap_or_default(),
        program: ChildProgram::default(),
    };
    let task = resolve_brief(
        &wt,
        &main,
        &detail,
        l.spec
            .merge
            .stage_command(l.spec.merge.premerge_command.as_deref()),
    );
    let cfg = AgentConfig::general_purpose();
    // Archived and gitignored under the main tree, but run in the worktree.
    let mut prepared = prepare_routed_run(
        &l,
        &cfg,
        &task,
        &wt.repo_root,
        Some(&format!("resolve {id} conflict")),
        None,
        None,
        Some("conflict resolver"),
        None,
        false,
    )
    .map_err(|o| o.content)?;
    prepared.command.current_dir(&wt.path);
    if let Some(plan) = prepared.plan.as_mut() {
        plan.cwd = wt.path.clone();
    }
    let fixer = prepared.id.clone();
    let fixer_task = fixer.clone();
    let reg2 = Arc::clone(reg);
    let (id2, policy) = (id.to_string(), l.spec.merge.clone());
    // Economy: the round stays open from the resolver's start to the re-merge.
    let round = l.spec.fast_round(&wt.repo_root, Some(reg));
    let id_for_note = id.to_string();
    let path_display = wt.path.display().to_string();
    handle.spawn(async move {
        let mut round = round;
        let out = spawn_detached(&reg2, prepared).result().await;
        let line = if out.is_error {
            format!(
                "resolver {fixer_task} failed; branch {} kept, not merged",
                wt.branch
            )
        } else {
            let (dir, wt2) = (dir.clone(), wt.clone());
            let held = round.take();
            let (line, held) = tokio::task::spawn_blocking(move || {
                let out = crate::worktree::retry(&wt2, &id2, &policy.options());
                record_worktree_outcome(&dir, &wt2, &out, held.as_ref());
                (wt2.report_line(&out), held)
            })
            .await
            .unwrap_or_else(|e| (format!("worktree: error — {e}"), None));
            round = held;
            line
        };
        reg2.push_entry(format!(
            "[agent {orig} worktree, after resolve by {fixer_task}] {line}",
            orig = id_for_note
        ));
        drop(round);
    });
    Ok(format!("resolver {fixer} dispatched in {}; the branch goes through the merge queue again when it finishes", path_display))
}

/// cwds that have already had `.nanopi/agents/` registered in
/// `.gitignore` this process (D-07; one attempt per cwd is enough).
pub(super) fn gitignored_cwds() -> &'static Mutex<HashSet<PathBuf>> {
    static SEEN: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    SEEN.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(super) fn ensure_gitignore_once(cwd: &Path) {
    let mut seen = gitignored_cwds().lock().unwrap_or_else(|e| e.into_inner());
    if seen.contains(cwd) {
        return;
    }
    match archive::ensure_gitignore(cwd) {
        Ok(_) => {
            seen.insert(cwd.to_path_buf());
        }
        Err(e) => crate::note!("nanopi: debug: ensure_gitignore({}): {e}", cwd.display()),
    }
    // T-04-14: `.nanopi/worktrees/` holds a clone of the repo's own
    // tracked files per isolated agent — keep it out of the user's `git
    // status`/`git add -A` the same way `.nanopi/agents/` already is.
    if let Some(root) = crate::worktree::detect(cwd) {
        ensure_gitignore_entry(&root, ".nanopi/worktrees/");
    }
}

/// Append `entry` to `root/.gitignore` if an equivalent line isn't
/// already present. Append-only, never truncates. Best-effort: errors
/// are logged, never surfaced.
pub(super) fn ensure_gitignore_entry(root: &Path, entry: &str) {
    let path = root.join(".gitignore");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let bare = entry.trim_end_matches('/');
    if existing.lines().any(|l| {
        let l = l.trim();
        if matches!(l, e if e == entry || e == bare || e == format!("/{entry}") || e == format!("/{bare}"))
        {
            return true;
        }
        // WR-03: a broader existing entry that is a prefix directory of
        // `entry` already covers it (e.g. `.nanopi/` already ignores
        // `.nanopi/worktrees/`) — don't append a more specific redundant
        // line on top of it. Normalize the existing line the same way
        // (strip a leading `/` anchor and any trailing `/`) before the
        // prefix check.
        let l_bare = l.strip_prefix('/').unwrap_or(l).trim_end_matches('/');
        !l_bare.is_empty() && bare.starts_with(l_bare) && bare[l_bare.len()..].starts_with('/')
    }) {
        return;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o644);
    }
    use std::io::Write as _;
    let Ok(mut f) = opts.open(&path) else {
        return;
    };
    if !existing.is_empty() && !existing.ends_with('\n') {
        let _ = f.write_all(b"\n");
    }
    let _ = f.write_all(entry.as_bytes());
    let _ = f.write_all(b"\n");
}

/// D-04: if the child left no `report.md` (killed, crashed, stopped,
/// timed out), write one atomically so the parent always has something
/// to return / show. A parent stop supersedes a report left by a prior
/// attempt or a worker that finished while cancellation was being delivered.
pub(super) fn ensure_report(dir: &Path, id: &str, state: AgentState, error_text: &str) {
    let report = dir.join("report.md");
    if state != AgentState::Stopped && std::fs::metadata(&report).is_ok_and(|m| m.len() > 0) {
        return;
    }
    let ended = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let summary = if error_text.trim().is_empty() {
        "agent ended without a report".to_string()
    } else {
        error_text.to_string()
    };
    let body = render_report(
        dir,
        &ReportMeta {
            id: id.to_string(),
            state: state.as_str().to_string(),
            ended,
            turns: None,
            tokens: None,
            limit: None,
            worktree: None,
            branch: None,
        },
        &summary,
        &[],
        &[summary.clone()],
        &[],
    );
    if let Err(e) = write_private(&report, &body) {
        crate::note!("nanopi: debug: ensure_report({}): {e}", report.display());
    }
}

/// Private atomic write (0600 from creation, fsync, rename): never a
/// window where the file is world-readable or half-written.
pub(super) fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    crate::agent::brief::write_private_atomic(path, text)
}
