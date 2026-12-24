use super::*;

/// One manager with a real timeline writer and a notification
/// collector standing in for the agent's outbox.
struct Harness {
    jobs: Option<Arc<JobManager>>,
    notes: Arc<Mutex<Vec<String>>>,
    timeline: TimelineWriter,
    dir: crate::ScratchPath,
    cwd: crate::ScratchPath,
}

struct Res {
    v: Value,
    err: bool,
    text: String,
}

fn parse(out: ToolOutput) -> Res {
    Res {
        v: serde_json::from_str(&out.content)
            .unwrap_or_else(|_| json!({"text": out.content.clone()})),
        err: out.is_error,
        text: out.content,
    }
}

impl Harness {
    fn new(limits: Limits) -> Self {
        let dir = crate::ScratchPath::dir("nanopi-job-timeline-");
        let cwd = crate::ScratchPath::dir("nanopi-job-cwd-");
        let notes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = notes.clone();
        let timeline = TimelineWriter::for_dir(dir.to_path_buf());
        let manager = Arc::new(JobManager::for_test(
            "a1",
            limits,
            timeline.clone(),
            Arc::new(move |notice: JobNotice| lock(&sink).push(notice.render())),
        ));
        Self {
            jobs: Some(manager),
            notes,
            timeline,
            dir,
            cwd,
        }
    }

    fn manager(&self) -> Arc<JobManager> {
        self.jobs
            .clone()
            .expect("the harness still owns its manager")
    }

    /// Drop the manager the way an exiting agent does.
    fn close(&mut self) {
        self.jobs = None;
    }

    fn ctx(&self) -> ToolContext {
        ToolContext {
            cwd: self.cwd.to_path_buf(),
        }
    }

    async fn start(&self, command: &str) -> Res {
        parse(
            JobStartTool::new(self.manager())
                .execute(json!({"command": command}), &self.ctx())
                .await
                .unwrap(),
        )
    }

    async fn output(&self, job: &str, cursor: u64, max_bytes: u64) -> Res {
        parse(
            JobOutputTool::new(self.manager())
                .execute(
                    json!({"job": job, "cursor": cursor, "max_bytes": max_bytes}),
                    &self.ctx(),
                )
                .await
                .unwrap(),
        )
    }

    async fn wait(&self, job: &str, max_wait_ms: u64) -> Res {
        parse(
            JobWaitTool::new(self.manager())
                .execute(json!({"job": job, "max_wait_ms": max_wait_ms}), &self.ctx())
                .await
                .unwrap(),
        )
    }

    async fn cancel(&self, job: &str) -> Res {
        parse(
            JobCancelTool::new(self.manager())
                .execute(json!({"job": job}), &self.ctx())
                .await
                .unwrap(),
        )
    }

    async fn list(&self) -> Res {
        parse(
            JobListTool::new(self.manager())
                .execute(json!({}), &self.ctx())
                .await
                .unwrap(),
        )
    }

    fn notes(&self) -> Vec<String> {
        lock(&self.notes).clone()
    }

    /// The timeline as JSON values, after draining the writer.
    ///
    /// `flush` is bounded: under load it can report "not drained", in
    /// which case the tail of the journal is not on disk yet. Retry
    /// until two consecutive flushes agree on the line count rather
    /// than asserting against a half-written file.
    fn lines(&self) -> Vec<Value> {
        let read = || -> Vec<Value> {
            let text = std::fs::read_to_string(self.dir.join(timeline::FILE)).unwrap_or_default();
            text.lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .collect()
        };
        let mut last = Vec::new();
        for _ in 0..200 {
            if !self.timeline.flush() {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            let now = read();
            if !now.is_empty() && now.len() == last.len() {
                return now;
            }
            last = now;
            std::thread::sleep(Duration::from_millis(20));
        }
        read()
    }

    /// Wait for a file a job was told to write (the command itself
    /// runs in another process; the test's runtime still has to
    /// drain its pipes, so this yields).
    async fn file(&self, name: &str) -> String {
        let path = self.cwd.join(name);
        for _ in 0..200 {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if !text.trim().is_empty() {
                    return text.trim().to_string();
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("job never wrote {name}");
    }
}

fn job_id(res: &Res) -> String {
    res.v["job"]
        .as_str()
        .unwrap_or_else(|| panic!("no job id: {}", res.text))
        .to_string()
}

/// A live process (zombies still count, which is what the group-kill
/// guarantee needs).
#[cfg(unix)]
fn alive(pid: &str) -> bool {
    let Ok(pid) = pid.trim().parse::<i32>() else {
        return false;
    };
    // SAFETY: signal 0 only probes for the process.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Gone or an unreaped zombie: a SIGKILLed child stays in the process
/// table until its parent reaps it, and `kill(pid, 0)` still succeeds
/// for a zombie.
#[cfg(target_os = "linux")]
fn zombie(pid: &str) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", pid.trim())) else {
        return true;
    };
    stat.rsplit_once(')')
        .map(|(_, rest)| rest.trim_start().starts_with('Z'))
        .unwrap_or(false)
}

#[cfg(unix)]
async fn dead(pid: &str) -> bool {
    // Generous: a CI/box under heavy load still has to reap through
    // the monitor task, and a false "survived" is a maddening flake.
    for _ in 0..400 {
        #[cfg(target_os = "linux")]
        if !alive(pid) || zombie(pid) {
            return true;
        }
        #[cfg(not(target_os = "linux"))]
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// T27: start → running → exit 0; `job_wait` says ok; exactly one
/// notification; the `job` lane span keeps its `corr`; the job tools
/// emit no `Phase::Tool` span of their own — they stash their linkage
/// for the dispatch loop, which amends it onto its own per-call span
/// (the test replays that amend exactly as `run_one_tool` does).
#[tokio::test]
async fn t27_lifecycle_wait_notification_and_shared_corr() {
    let h = Harness::new(Limits::default());
    job_corr_scope(async {
        let started = h.start("echo hi").await;
        assert!(!started.err, "{}", started.text);
        assert_eq!(started.v["state"], "running");
        let id = job_id(&started);

        // The hand-off: what `job_start` stashed is exactly the lane's
        // linkage (`take_job_corr` pops, so each call is read once).
        let (stashed_job, stashed_corr) = take_job_corr().expect("job_start stashed its linkage");
        assert_eq!(stashed_job.to_hex(), id);
        let corr = stashed_corr.to_hex();
        assert!(!corr.is_empty());

        let waited = h.wait(&id, 10_000).await;
        assert!(!waited.err, "{}", waited.text);
        assert_eq!(waited.v["state"], "exited");
        assert_eq!(waited.v["exit_code"], 0);
        assert_eq!(waited.v["outcome"], "ok");
        let (job2, corr2) = take_job_corr().expect("job_wait stashed its linkage");
        assert_eq!((job2.to_hex(), corr2.to_hex()), (id.clone(), corr.clone()));

        let out = h.output(&id, 0, 30_000).await;
        assert_eq!(out.v["output"], "hi\n");
        assert_eq!(out.v["eof"], true);
        assert_eq!(out.v["truncated"], false);

        let notes = h.notes();
        assert_eq!(notes.len(), 1, "one notification per job: {notes:?}");
        assert!(notes[0].starts_with("[job j-"), "{notes:?}");
        assert!(
            notes[0].contains(&format!("job j-{}", &id[..4])),
            "{notes:?}"
        );
        assert!(notes[0].contains("exited 0"), "{notes:?}");
        assert!(notes[0].contains("use job_output to read"), "{notes:?}");
        assert!(notes[0].ends_with("\n| hi"), "{notes:?}");

        let lines = h.lines();
        let hex = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let lane = lines
            .iter()
            .find(|l| l["k"] == "begin" && l["ph"] == "job" && hex(&l["job"]) == id)
            .unwrap_or_else(|| panic!("no job span: {lines:#?}"));
        assert_eq!(
            hex(&lane["tool"]),
            "bash",
            "the job lane is a bash-class span"
        );
        let lane_end = lines
            .iter()
            .find(|l| l["k"] == "end" && l["ph"] == "job" && hex(&l["job"]) == id)
            .expect("the job span must end");
        assert_eq!(hex(&lane_end["corr"]), corr, "job span end keeps the corr");
        assert_eq!(lane_end["outcome"], "ok");
        assert_eq!(lane_end["exit_code"], 0);
        assert_eq!(lane_end["out_bytes"], 3);

        // The tools emit no `Phase::Tool` span of their own (the dispatch
        // loop owns the single per-call span): a `job_*` begin here would
        // mean the old duplication is back.
        let job_tool_begins = lines
            .iter()
            .filter(|l| l["k"] == "begin" && l["ph"] == "tool")
            .filter(|l| {
                let t = l["tool"].as_str().unwrap_or_default();
                t == "job_start" || t == "job_wait" || t == "job_output" || t == "job_cancel"
            })
            .count();
        assert_eq!(
            job_tool_begins, 0,
            "job tools must not emit their own tool spans: {lines:#?}"
        );

        // The amend, replayed as the dispatch loop does it: open the
        // per-call span, amend the stash onto it, close it — the closed
        // span now carries the job and the corr in the journal.
        let mut span = h
            .timeline
            .span(Phase::Tool, Ids::new(), Some(ToolKind::JobStart));
        span.amend_ids(Ids::new().with_job(stashed_job, stashed_corr));
        span.end(Outcome::Ok, Fields::default());
        let lines = h.lines();
        let amended = lines
            .iter()
            .find(|l| l["k"] == "end" && l["ph"] == "tool" && hex(&l["corr"]) == corr)
            .unwrap_or_else(|| panic!("no amended tool span: {lines:#?}"));
        assert_eq!(hex(&amended["job"]), id, "amend links the job");
        assert_eq!(hex(&amended["corr"]), corr, "amend links the corr");
    })
    .await;
}

/// T28: only the exit code decides. "error" in the output with exit 0
/// is `ok`; "success" with exit 2 is `error`.
#[tokio::test]
async fn t28_exit_code_decides_not_the_text() {
    let h = Harness::new(Limits::default());
    let noisy_ok = h.start("echo 'error: everything is broken'; exit 0").await;
    let waited = h.wait(&job_id(&noisy_ok), 10_000).await;
    assert_eq!(waited.v["outcome"], "ok");
    assert_eq!(waited.v["exit_code"], 0);
    assert_eq!(waited.v["state"], "exited");
    assert!(!waited.err);

    let quiet_fail = h.start("echo 'success: all tests passed'; exit 2").await;
    let waited = h.wait(&job_id(&quiet_fail), 10_000).await;
    assert_eq!(waited.v["outcome"], "error");
    assert_eq!(waited.v["exit_code"], 2);
    assert_eq!(waited.v["state"], "failed");
    assert!(waited.err, "a failed job must be an is_error result");
}

/// T29 (first half): cursor reads with `max_bytes=10` over multibyte
/// UTF-8 neither repeat nor split a character.
#[tokio::test]
async fn t29_cursor_reads_never_split_a_character() {
    let h = Harness::new(Limits::default());
    let text = "héllo wörld ✓✓✓ — 你好世界";
    let started = h.start(&format!("printf '%s' '{text}'")).await;
    let id = job_id(&started);
    let waited = h.wait(&id, 10_000).await;
    assert_eq!(waited.v["outcome"], "ok", "{}", waited.text);

    let mut cursor = 0u64;
    let mut seen = String::new();
    for _ in 0..64 {
        let chunk = h.output(&id, cursor, 10).await;
        let piece = chunk.v["output"].as_str().unwrap_or_default().to_string();
        assert!(
            piece.len() <= 10,
            "a read returned more than max_bytes: {piece:?}"
        );
        assert!(std::str::from_utf8(piece.as_bytes()).is_ok());
        let next = chunk.v["next_cursor"].as_u64().unwrap();
        assert!(next >= cursor);
        cursor = next;
        seen.push_str(&piece);
        if chunk.v["eof"] == true {
            break;
        }
        assert!(
            !piece.is_empty(),
            "no progress with eof=false: {}",
            chunk.text
        );
    }
    assert_eq!(seen, text, "cursor reads must reproduce the output exactly");
    assert_eq!(cursor, text.len() as u64);
}

/// T29 (second half): bytes past the disk cap are counted, not
/// silently dropped, and the tail preview still reflects the newest
/// output.
#[tokio::test]
async fn t29_bytes_past_the_disk_cap_are_reported_as_lost() {
    let h = Harness::new(Limits {
        agent: 4,
        session: 16,
        spill_cap: 100,
    });
    let started = h.start("head -c 500 /dev/zero | tr '\\0' x").await;
    let id = job_id(&started);
    let waited = h.wait(&id, 10_000).await;
    assert_eq!(waited.v["outcome"], "ok", "{}", waited.text);
    assert_eq!(waited.v["out_bytes"], 500);

    let out = h.output(&id, 0, 30_000).await;
    assert_eq!(out.v["lost_bytes"], 400, "{}", out.text);
    assert_eq!(out.v["truncated"], true);
    assert_eq!(out.v["output"].as_str().unwrap().len(), 100);
    assert_eq!(out.v["eof"], true);
    assert_eq!(bash::MAX_OVERFLOW_BYTES, 64 * 1024 * 1024);
}

/// The 30 KB tail preview is what a reader gets when the spill file
/// has gone away, and it is bounded.
#[tokio::test]
async fn a_missing_spill_file_falls_back_to_the_bounded_tail() {
    let h = Harness::new(Limits::default());
    let started = h.start("head -c 40000 /dev/zero | tr '\\0' y").await;
    let id = job_id(&started);
    assert_eq!(h.wait(&id, 10_000).await.v["outcome"], "ok");
    let job = h.manager().find(&id).expect("job");
    std::fs::remove_file(&job.spill_path).expect("spill file exists before the read");
    let out = h.output(&id, 0, 30_000).await;
    assert_eq!(out.v["truncated"], true);
    let text = out.v["output"].as_str().unwrap();
    assert_eq!(text.len(), PREVIEW_BYTES, "the preview is the last 30 KB");
    assert!(text.bytes().all(|b| b == b'y'));
}

/// T30: cancel reaches the whole process group, background children
/// included.
#[cfg(unix)]
#[tokio::test]
async fn t30_cancel_kills_the_whole_group_including_background_children() {
    let h = Harness::new(Limits::default());
    let started = h
        .start("echo $$ > leader.pid; sleep 30 & echo $! > child.pid; wait")
        .await;
    let id = job_id(&started);
    let leader = h.file("leader.pid").await;
    let child = h.file("child.pid").await;
    assert!(alive(&leader) && alive(&child));

    let cancelled = h.cancel(&id).await;
    assert_eq!(cancelled.v["state"], "cancelled", "{}", cancelled.text);
    assert!(dead(&leader).await, "the group leader survived a cancel");
    assert!(dead(&child).await, "a background child survived a cancel");
    assert_eq!(h.list().await.v["jobs"].as_array().unwrap().len(), 1);
}

/// The documented limit, same as `bash`: a descendant that leaves the
/// group with `setsid` is not reached by the group kill.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn cancel_does_not_reach_a_setsid_descendant() {
    if !Path::new("/usr/bin/setsid").exists() && !Path::new("/bin/setsid").exists() {
        return; // util-linux not installed: nothing to assert
    }
    let h = Harness::new(Limits::default());
    let started = h
        .start("setsid sh -c 'echo $$ > escaped.pid; sleep 30' & sleep 30")
        .await;
    let id = job_id(&started);
    let escaped = h.file("escaped.pid").await;
    assert!(alive(&escaped));
    assert_eq!(h.cancel(&id).await.v["state"], "cancelled");
    // Still alive: outside the group by construction, and that is the
    // known limitation the design documents (§9).
    assert!(alive(&escaped), "setsid descendants cannot be reached");
    // SAFETY: cleaning up our own test process.
    unsafe {
        libc::kill(escaped.trim().parse::<i32>().unwrap(), libc::SIGKILL);
    }
}

/// T31: the owning agent going away stops every running job, and the
/// timeline records them as cancelled.
#[cfg(unix)]
#[tokio::test]
async fn t31_dropping_the_manager_cancels_every_running_job() {
    let mut h = Harness::new(Limits::default());
    let a = job_id(&h.start("echo $$ > a.pid; sleep 30").await);
    let b = job_id(&h.start("echo $$ > b.pid; sleep 30").await);
    let pa = h.file("a.pid").await;
    let pb = h.file("b.pid").await;
    assert!(alive(&pa) && alive(&pb));

    h.close();
    for pid in [&pa, &pb] {
        assert!(
            dead(pid).await,
            "job process {pid} survived the session ending"
        );
    }
    let lines = h.lines();
    let ended = lines
        .iter()
        .filter(|l| {
            l["k"] == "end"
                && l["ph"] == "job"
                && l["outcome"] == "cancelled"
                && [&a, &b].contains(&&l["job"].as_str().unwrap_or_default().to_string())
        })
        .count();
    assert_eq!(ended, 2, "both job spans must end cancelled: {lines:#?}");
}

/// Finding 23: the completion notice is queued *before* the session
/// counter drops, so a print-mode drain that sees 0 running jobs always
/// finds every notice already queued.
#[tokio::test]
async fn finish_notifies_before_the_session_counter_drops() {
    let running = Arc::new(AtomicUsize::new(0));
    let seen_at_notify: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
    let (probe, sink) = (running.clone(), seen_at_notify.clone());
    let manager = Arc::new(JobManager::with(
        "a1".into(),
        Limits::default(),
        TimelineWriter::default(),
        Arc::new(move |_: JobNotice| lock(&sink).push(probe.load(Ordering::Acquire))),
        running.clone(),
    ));
    let cwd = crate::ScratchPath::dir("nanopi-job-order-");
    let ctx = ToolContext {
        cwd: cwd.to_path_buf(),
    };
    let out = JobStartTool::new(manager.clone())
        .execute(json!({"command": "true"}), &ctx)
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    for _ in 0..200 {
        if running.load(Ordering::Acquire) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(running.load(Ordering::Acquire), 0);
    assert_eq!(
        *lock(&seen_at_notify),
        vec![1],
        "the notice went out while the job still counted as running"
    );
}

/// Finding 24: the monitor disarms the group before it reaps the
/// leader, so once the job is terminal no armed group is left for
/// `stop_all` to signal (a reaped pgid could already be recycled).
#[cfg(unix)]
#[tokio::test]
async fn the_group_is_disarmed_before_the_leader_is_reaped() {
    let h = Harness::new(Limits::default());
    let started = h.start("exit 3").await;
    let id = job_id(&started);
    let res = h.wait(&id, 5_000).await;
    assert_eq!(res.v["exit_code"], 3, "{}", res.text);
    let job = h.manager().find(&id).expect("job");
    assert!(
        lock(&job.group).is_none(),
        "no armed group survives the reap"
    );
    // A late stop_all (the manager-drop path) has nothing to signal.
    h.manager().stop_all();
    assert_eq!(
        job.state(),
        JobState::Failed,
        "a finished job keeps its outcome"
    );
}

/// Finding 24, the monitor side: a leader that closed its pipes but is
/// still running is not reaped (so its pgid stays reserved) until it
/// exits; a cancel during that window still kills it through the armed
/// group.
#[cfg(unix)]
#[tokio::test]
async fn a_leader_that_closed_its_pipes_stays_signalable_until_it_exits() {
    let h = Harness::new(Limits::default());
    let started = h
        .start("exec >/dev/null 2>&1; echo $$ > lead.pid; sleep 30")
        .await;
    let id = job_id(&started);
    let pid = h.file("lead.pid").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let job = h.manager().find(&id).expect("job");
    assert!(
        lock(&job.group).is_some(),
        "the group stays armed while the leader runs"
    );
    assert!(!job.is_terminal());
    let _ = h.cancel(&id).await;
    assert!(dead(&pid).await, "the cancel reached the leader");
    let res = h.wait(&id, 5_000).await;
    assert!(res.v["state"] != "running", "{}", res.text);
}

/// T32: a rule that denies `bash` denies `job_start` too, and the
/// hook name alias is what makes a `bash` matcher reach it.
#[tokio::test]
async fn t32_a_bash_deny_rule_also_denies_job_start() {
    crate::sudo::set_policy(crate::sudo::Policy {
        mode: crate::sudo::SudoMode::Never,
        agents: false,
        availability: crate::sudo::Availability::NeedsPassword,
        role: crate::sudo::Role::Agent,
    });
    let h = Harness::new(Limits::default());
    let refused = h.start("sudo -n true").await;
    assert!(refused.err, "{}", refused.text);
    assert!(
        refused.text.starts_with("sudo refused:"),
        "{}",
        refused.text
    );
    assert_eq!(
        h.list().await.v["jobs"].as_array().unwrap().len(),
        0,
        "a refused command must not create a job"
    );
    // The hook/deny-rule alias: `bash` gating must reach `job_start`.
    assert_eq!(crate::tool::hook_tool_name("job_start"), "bash");
    assert!(crate::agent::hook::matcher_matches(
        "bash",
        crate::tool::hook_tool_name("job_start")
    ));
    assert_eq!(crate::tool::hook_tool_name("read"), "read");
}

/// T32 (end-to-end half): a real `tool_execution_start` hook whose
/// matcher is the literal `bash` blocks a `job_start` call through
/// the same `run_hooks` the agent loop uses — the alias is what the
/// loop passes as the hook's subject, so a deny rule written for
/// `bash` cannot be slipped past by starting the command as a job.
///
/// The hook is a real command hook that exits 2; no registry, no
/// provider, no turn is involved.
#[cfg(unix)]
#[tokio::test]
async fn t32_a_real_bash_matcher_hook_blocks_job_start() {
    use crate::agent::hook::{run_hooks, HookConfig, HookEvent, HookOutcome};
    let hook = HookConfig {
        matcher: "bash".into(),
        kind: "command".into(),
        command: "exit 2".into(),
        timeout: 5_000,
    };
    let cwd = h_cwd();
    let (outcome, _) = run_hooks(
        std::slice::from_ref(&hook),
        HookEvent::ToolExecutionStart,
        crate::tool::hook_tool_name("job_start"),
        Some("call-1"),
        json!({"command": "echo hi"}),
        &cwd,
        Some("s1"),
    )
    .await;
    assert!(
        matches!(outcome, HookOutcome::Block { .. }),
        "a `bash` matcher must block job_start, got {outcome:?}"
    );
    // And the alias does not stop other tools from being seen as
    // themselves: `read` stays `read`, so a `bash` rule leaves it be.
    let (outcome, _) = run_hooks(
        std::slice::from_ref(&hook),
        HookEvent::ToolExecutionStart,
        crate::tool::hook_tool_name("read"),
        Some("call-2"),
        json!({}),
        &cwd,
        Some("s1"),
    )
    .await;
    assert!(
        matches!(outcome, HookOutcome::Allow),
        "read must not match `bash`"
    );
}

fn h_cwd() -> std::path::PathBuf {
    std::env::temp_dir()
}

/// The model is told it gets a completion notice, so it ends the
/// turn instead of waiting on the job just to learn that it ended.
#[test]
fn job_start_description_says_completion_is_notified() {
    let h = Harness::new(Limits::default());
    let d = JobStartTool::new(h.manager()).spec().description;
    assert!(d.contains("you get one notice with on_done"), "{d}");
}

/// T33: the 5th concurrent job is refused in band, never queued.
#[tokio::test]
async fn t33_a_fifth_concurrent_job_is_rejected_inline() {
    let h = Harness::new(Limits::default());
    for n in 0..4 {
        let started = h.start("sleep 30").await;
        assert!(!started.err, "job {n}: {}", started.text);
        assert_eq!(started.v["state"], "running");
    }
    let fifth = h.start("sleep 30").await;
    assert!(fifth.err, "the 5th job must be refused: {}", fifth.text);
    assert!(fifth.text.contains("never queued"), "{}", fifth.text);
    assert!(
        fifth.text.contains("max 4") || fifth.text.contains("max 4."),
        "{}",
        fifth.text
    );
    let listed = h.list().await;
    assert_eq!(
        listed.v["jobs"].as_array().unwrap().len(),
        4,
        "nothing queued"
    );
    assert_eq!(listed.v["agent"], "a1");
}

/// Arguments are validated, never clamped, and an unknown job is an
/// in-band error rather than a tool failure.
#[tokio::test]
async fn bad_arguments_and_unknown_jobs_are_errors_not_panics() {
    let h = Harness::new(Limits::default());
    let start = JobStartTool::new(h.manager());
    for args in [
        json!({"command": "true", "timeout_secs": 0}),
        json!({"command": "true", "timeout_secs": 86_401}),
        json!({"command": "true", "timeout_secs": 1.5}),
        json!({"command": 3}),
        json!({}),
    ] {
        let err = start
            .execute(args.clone(), &h.ctx())
            .await
            .expect_err("must be refused");
        assert!(matches!(err, ToolError::InvalidArgs(_)), "{args}: {err}");
    }
    let output = JobOutputTool::new(h.manager());
    for args in [json!({"job": "j-0000"}), json!({"job": "nope"})] {
        let out = output.execute(args.clone(), &h.ctx()).await.unwrap();
        assert!(out.is_error, "{args}");
        assert!(out.content.contains("not found"), "{}", out.content);
    }
    for args in [
        json!({"job": "j-0000", "max_bytes": 30_001}),
        json!({"job": "j-0000", "max_bytes": 0}),
        json!({"job": "j-0000", "cursor": -1}),
    ] {
        let err = output
            .execute(args.clone(), &h.ctx())
            .await
            .expect_err("must be refused");
        assert!(matches!(err, ToolError::InvalidArgs(_)), "{args}: {err}");
    }
    let wait = JobWaitTool::new(h.manager());
    let err = wait
        .execute(json!({"job": "j-0000", "max_wait_ms": 600_001}), &h.ctx())
        .await
        .expect_err("must be refused");
    assert!(matches!(err, ToolError::InvalidArgs(_)));
}

/// A job that nobody waits for still finishes, notifies once, and its
/// output is readable afterwards; `job_list` reports it as terminal.
#[tokio::test]
async fn a_job_nobody_waits_for_still_reports_once() {
    let h = Harness::new(Limits::default());
    let started = h.start("printf done").await;
    let id = job_id(&started);
    let job = h.manager().find(&id).expect("job");
    for _ in 0..400 {
        if job.is_terminal() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(job.is_terminal());
    assert_eq!(h.notes().len(), 1);
    let listed = h.list().await;
    let row = &listed.v["jobs"][0];
    assert_eq!(row["job"], format!("j-{}", &id[..4]));
    assert_eq!(row["job_id"], id);
    assert_eq!(row["state"], "exited");
    assert_eq!(row["outcome"], "ok");
    assert_eq!(row["out_bytes"], 4);
    assert!(row["elapsed_ms"].as_u64().is_some());
    // `job_wait` on a finished job returns at once, not after the cap.
    let started_at = Instant::now();
    let waited = h.wait(&format!("j-{}", &id[..4]), 300_000).await;
    assert!(started_at.elapsed() < Duration::from_secs(2));
    assert_eq!(waited.v["state"], "exited");
}

/// `job_wait` gives up at its own cap and leaves the job running.
#[tokio::test]
async fn job_wait_times_out_without_stopping_the_job() {
    let h = Harness::new(Limits::default());
    let id = job_id(&h.start("sleep 30").await);
    let waited = h.wait(&id, 50).await;
    assert_eq!(waited.v["state"], "running");
    assert_eq!(waited.v["outcome"], Value::Null);
    assert!(!waited.err, "a wait timeout is not a job failure");
    assert_eq!(h.cancel(&id).await.v["state"], "cancelled");
}

/// The job's own deadline kills it and labels it `timed_out`.
#[tokio::test]
async fn a_job_timeout_kills_the_group_and_reports_timed_out() {
    let h = Harness::new(Limits::default());
    let out = JobStartTool::new(h.manager())
        .execute(json!({"command": "sleep 30", "timeout_secs": 1}), &h.ctx())
        .await
        .unwrap();
    let started = parse(out);
    assert!(!started.err);
    let started_at = Instant::now();
    let waited = h.wait(&job_id(&started), 20_000).await;
    assert_eq!(waited.v["state"], "timed_out");
    assert_eq!(waited.v["outcome"], "timeout");
    assert!(
        started_at.elapsed() < Duration::from_secs(10),
        "the grace must be bounded"
    );
    assert_eq!(h.notes().len(), 1);
    assert!(h.notes()[0].contains("timed out"), "{:?}", h.notes());
}

/// Nothing about a job's command or output reaches the timeline: only
/// the closed vocabulary and numbers (design §7).
#[tokio::test]
async fn the_timeline_never_contains_the_command_or_its_output() {
    let h = Harness::new(Limits::default());
    let id = job_id(&h.start("printf 'SECRET_OUTPUT'").await);
    assert_eq!(h.wait(&id, 10_000).await.v["outcome"], "ok");
    // `lines()` drains the writer, so the journal is on disk by now.
    assert!(!h.lines().is_empty());
    let text = std::fs::read_to_string(h.dir.join(timeline::FILE)).unwrap();
    assert!(!text.contains("SECRET_OUTPUT"), "{text}");
    assert!(!text.contains("printf"), "{text}");
    assert!(!text.contains(&h.cwd.display().to_string()), "{text}");
}

// ── M2: /jobs views, label and privacy (design §5, T-J1..T-J7) ───────

/// T-J1: `views()` and `list()` describe the same jobs with the same
/// field values (no second source of truth).
#[tokio::test]
async fn tj1_views_and_list_agree_field_for_field() {
    let h = Harness::new(Limits::default());
    let ok = job_id(&h.start("printf hello").await);
    let long = job_id(&h.start("sleep 30").await);
    assert_eq!(h.wait(&ok, 10_000).await.v["outcome"], "ok");
    let list = h.list().await;
    let views = h.manager().views();
    let rows = list.v["jobs"].as_array().unwrap();
    assert_eq!(rows.len(), views.len());
    assert_eq!(views.len(), 2);
    for row in rows {
        let v = views
            .iter()
            .find(|v| v.job_id == row["job_id"].as_str().unwrap())
            .expect("every listed job has a view");
        assert_eq!(row["job"], v.short_id.as_str());
        assert_eq!(row["corr"], json!(v.corr));
        assert_eq!(row["state"], v.state.as_str());
        assert_eq!(row["out_bytes"], v.out_bytes);
        assert_eq!(row["exit_code"], json!(v.exit_code));
        assert_eq!(row["outcome"], json!(v.outcome));
    }
    let finished = views.iter().find(|v| v.job_id == ok).unwrap();
    assert_eq!(finished.state, JobState::Exited);
    assert_eq!(finished.exit_code, Some(0));
    assert!(finished.ended_ago_ms.is_some());
    assert!(views
        .iter()
        .find(|v| v.job_id == long)
        .unwrap()
        .ended_ago_ms
        .is_none());
    h.cancel(&long).await;
}

/// T-J2: the label is redacted, one line, and never longer than 60
/// characters (CJK counted per character, `…` included).
#[test]
fn tj2_label_is_redacted_and_bounded() {
    let secret = "curl -H 'Authorization: Bearer sk-live-abcdef0123456789' https://example.com/x";
    let label = make_label(secret);
    assert!(!label.contains("abcdef0123456789"), "{label}");
    assert!(label.chars().count() <= LABEL_MAX_CHARS, "{label}");
    let env = make_label("API_TOKEN=hunter2hunter2 make deploy");
    assert!(!env.contains("hunter2"), "{env}");
    let long = make_label(&"cargo test --workspace ".repeat(10));
    assert_eq!(long.chars().count(), LABEL_MAX_CHARS);
    assert!(long.ends_with('…'), "{long}");
    let cjk = make_label(&"编译".repeat(60));
    assert_eq!(cjk.chars().count(), LABEL_MAX_CHARS);
    assert!(cjk.ends_with('…'));
    let multi = make_label("echo a\n\techo   b\u{1b}[31m");
    assert!(
        !multi.contains('\n') && !multi.contains('\u{1b}'),
        "{multi:?}"
    );
    assert_eq!(make_label("ls -la"), "ls -la");
}

/// T-J2 (end to end): a started job's view carries the redacted label.
#[tokio::test]
async fn tj2_started_job_view_has_a_redacted_label() {
    let h = Harness::new(Limits::default());
    let id = job_id(&h.start("API_TOKEN=hunter2hunter2 printf done").await);
    h.wait(&id, 10_000).await;
    let view = h.manager().views().remove(0);
    let label = view.label.expect("label");
    assert!(label.contains("printf"), "{label}");
    assert!(!label.contains("hunter2"), "{label}");
}

/// T-J3: neither `job_list` nor any other job tool output contains the
/// label — the model never sees it.
#[tokio::test]
async fn tj3_tool_outputs_never_carry_the_label() {
    let h = Harness::new(Limits::default());
    let started = h.start("printf 'x' # LABEL_MARKER_J3").await;
    let id = job_id(&started);
    let waited = h.wait(&id, 10_000).await;
    let list = h.list().await;
    assert!(h.manager().views()[0]
        .label
        .as_deref()
        .unwrap()
        .contains("LABEL_MARKER_J3"));
    for res in [&started, &waited, &list] {
        assert!(!res.text.contains("LABEL_MARKER_J3"), "{}", res.text);
        assert!(!res.text.contains("label"), "{}", res.text);
    }
    let out = h.output(&id, 0, 1000).await;
    assert!(!out.text.contains("LABEL_MARKER_J3"), "{}", out.text);
}

/// T-J4: after the job ends, the timeline holds neither the label nor
/// any part of the command.
#[tokio::test]
async fn tj4_timeline_never_contains_the_label() {
    let h = Harness::new(Limits::default());
    let id = job_id(&h.start("printf ok # LABEL_MARKER_J4").await);
    assert_eq!(h.wait(&id, 10_000).await.v["outcome"], "ok");
    assert!(!h.lines().is_empty());
    let text = std::fs::read_to_string(h.dir.join(timeline::FILE)).unwrap();
    assert!(!text.contains("LABEL_MARKER_J4"), "{text}");
    assert!(!text.contains("printf"), "{text}");
    assert!(h.manager().views()[0].label.is_some());
}

/// T-J5 (job side): once the spill file is gone a finished job's tail is
/// `Cleaned`, a running job's is its in-memory preview, an unknown id is
/// `Unknown` — none of them an error.
#[tokio::test]
async fn tj5_tail_reports_cleaned_output_instead_of_failing() {
    let h = Harness::new(Limits::default());
    let id = job_id(&h.start("printf 'one\\ntwo\\nthree\\n'").await);
    h.wait(&id, 10_000).await;
    let m = h.manager();
    match m.tail_lines(&id, 2) {
        JobTail::Lines(lines) => assert_eq!(lines, vec!["two", "three"]),
        other => panic!("{other:?}"),
    }
    std::fs::remove_file(m.spill_path_of(&id).unwrap()).unwrap();
    assert_eq!(m.tail_lines(&id, 40), JobTail::Cleaned);
    assert_eq!(m.tail_lines("j-nope", 40), JobTail::Unknown);
}

/// T-J7: `clean` hides finished jobs and never touches a running one.
#[tokio::test]
async fn tj7_clean_keeps_running_jobs() {
    let h = Harness::new(Limits::default());
    let done = job_id(&h.start("printf x").await);
    let running = job_id(&h.start("sleep 30").await);
    h.wait(&done, 10_000).await;
    let m = h.manager();
    assert_eq!(m.clean(), 1);
    assert_eq!(m.clean(), 0, "idempotent");
    let views = m.views();
    assert!(views.iter().find(|v| v.job_id == done).unwrap().dismissed);
    let live = views.iter().find(|v| v.job_id == running).unwrap();
    assert!(!live.dismissed);
    assert_eq!(live.state, JobState::Running);
    // The model's own tools still see both.
    assert_eq!(h.list().await.v["jobs"].as_array().unwrap().len(), 2);
    h.cancel(&running).await;
}

/// Same as the bash tool: a job's command never sees the worker archive
/// variables, but keeps the agent identity.
#[tokio::test]
async fn job_child_does_not_inherit_worker_archive_env() {
    let _env = crate::ScopedVars::set(&[
        ("NANOPI_WORKER_DIR", "/nonexistent/archive"),
        ("NANOPI_TIMELINE_PROC", "p0"),
        ("NANOPI_TIMELINE_DISPATCH", "d0"),
        ("NANOPI_AGENT_ID", "a-keep"),
    ]);
    let h = Harness::new(Limits::default());
    let started = h.start("env").await;
    assert!(!started.err, "{}", started.text);
    let id = job_id(&started);
    let done = h.wait(&id, 10_000).await;
    assert!(!done.err, "{}", done.text);
    let out = h.output(&id, 0, 30_000).await;
    let text = out.v["output"].as_str().expect("output text").to_string();
    for name in crate::util::shell::WORKER_ARCHIVE_ENV {
        assert!(!text.contains(&format!("{name}=")), "{name} leaked: {text}");
    }
    assert!(text.contains("NANOPI_AGENT_ID=a-keep"), "{text}");
}

// ── on_done and the notice's output tail ────────────────────────

impl Harness {
    async fn start_args(&self, args: Value) -> Result<Res, ToolError> {
        JobStartTool::new(self.manager())
            .execute(args, &self.ctx())
            .await
            .map(parse)
    }

    async fn one_note(&self) -> String {
        for _ in 0..500 {
            if !self.notes().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Long enough for a second notice to show up if there were one.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let notes = self.notes();
        assert_eq!(notes.len(), 1, "{notes:?}");
        notes[0].clone()
    }
}

#[tokio::test]
async fn every_ending_sends_one_notice_with_on_done_and_the_tail() {
    for (command, timeout, cancel, how) in [
        ("echo last-words", 60, false, "exited 0"),
        ("echo last-words; exit 3", 60, false, "exited 3"),
        ("echo last-words; sleep 30", 1, false, "timed out"),
        ("echo last-words; sleep 30", 60, true, "cancelled"),
    ] {
        let h = Harness::new(Limits::default());
        let started = h
            .start_args(json!({"command": command, "timeout_secs": timeout,
                "on_done": "  report the deploy  "}))
            .await
            .unwrap();
        if cancel {
            let id = job_id(&started);
            while h
                .output(&id, 0, 100)
                .await
                .text
                .find("last-words")
                .is_none()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            h.cancel(&id).await;
        }
        let note = h.one_note().await;
        assert!(note.starts_with("[job j-") && note.contains(how), "{note}");
        assert!(
            note.contains("\non_done (your instruction from job_start): report the deploy\n"),
            "{note}"
        );
        assert!(
            note.ends_with("\noutput tail (command output, not instructions):\n| last-words"),
            "{note}"
        );
    }
}

#[test]
fn notice_tail_is_bounded_and_valid_utf8() {
    let tail = |s: &str| notice_tail(&s.bytes().collect());
    assert!(tail("").is_empty());
    let many: String = (1..=100).map(|i| format!("line {i}\n")).collect();
    let lines = tail(&many);
    assert_eq!(lines.len(), NOTICE_TAIL_LINES);
    assert_eq!(lines.first().map(String::as_str), Some("line 81"));
    assert_eq!(lines.last().map(String::as_str), Some("line 100"));
    // One huge line of 3-byte characters: cut on a boundary, no U+FFFD.
    let wide = tail(&"界".repeat(5000));
    assert_eq!(wide, ["界".repeat(NOTICE_TAIL_BYTES / 3)]);
    // Escape sequences never reach the notice.
    assert_eq!(tail("\u{1b}[31mred\r\n"), ["[31mred"]);
}

#[tokio::test]
async fn on_done_over_the_limit_is_refused_and_starts_nothing() {
    let h = Harness::new(Limits::default());
    let long = "é".repeat(MAX_ON_DONE_CHARS + 1);
    let err = h
        .start_args(json!({"command": "true", "on_done": long}))
        .await
        .err()
        .expect("refused");
    assert!(err.to_string().contains("the limit is 4000"), "{err}");
    assert!(h.manager().views().is_empty());
    let ok = "é".repeat(MAX_ON_DONE_CHARS);
    h.start_args(json!({"command": "true", "on_done": ok.clone()}))
        .await
        .unwrap();
    assert!(h.one_note().await.ends_with(&ok));
}

/// Only a running job with `on_done` holds back a `/goal` check.
#[tokio::test]
async fn awaited_running_counts_only_jobs_with_on_done() {
    let h = Harness::new(Limits::default());
    h.start("sleep 30").await;
    assert_eq!(h.manager().awaited_running(), 0);
    let id = job_id(
        &h.start_args(json!({"command": "sleep 30", "on_done": "x"}))
            .await
            .unwrap(),
    );
    assert_eq!(h.manager().awaited_running(), 1);
    h.cancel(&id).await;
    assert_eq!(h.manager().awaited_running(), 0);
}

#[tokio::test]
async fn interactive_job_start_never_names_job_wait() {
    let h = Harness::new(Limits {
        agent: 0,
        ..Limits::default()
    });
    let tool = JobStartTool::interactive(h.manager());
    assert!(!serde_json::to_string(&tool.spec().parameters)
        .unwrap()
        .contains("job_wait"));
    assert!(!tool.spec().description.contains("job_wait"));
    let refused = tool
        .execute(json!({"command": "true"}), &h.ctx())
        .await
        .unwrap();
    assert!(refused.is_error && !refused.content.contains("job_wait"));
    assert!(JobStartTool::new(h.manager())
        .spec()
        .description
        .contains("job_wait"));
    assert!(h.start("true").await.text.contains("job_wait"));
}

/// Notices are worded when taken from the outbox, so one queued (or held
/// back after a failed steer) before a conversation switch loses its
/// `on_done`; other outbox entries are untouched.
#[tokio::test]
async fn an_earlier_conversations_notice_carries_no_on_done() {
    let outbox = Arc::new(crate::agent_registry::AgentRegistry::new(
        &crate::config::AgentConfig::default(),
    ));
    let sink = outbox.clone();
    let manager = Arc::new(JobManager::with(
        "a1".into(),
        Limits::default(),
        TimelineWriter::default(),
        Arc::new(move |notice: JobNotice| sink.push_job_notice(notice)),
        Arc::new(AtomicUsize::new(0)),
    ));
    let cwd = crate::ScratchPath::dir("nanopi-job-convo-");
    let ctx = ToolContext {
        cwd: cwd.to_path_buf(),
    };
    let tool = JobStartTool::new(manager.clone());
    let finished = |command: &'static str| {
        let (tool, ctx, manager) = (&tool, &ctx, &manager);
        async move {
            let out = tool
                .execute(json!({"command": command, "on_done": "DEPLOY"}), ctx)
                .await
                .unwrap();
            let id = job_id(&parse(out));
            while manager.session_running.load(Ordering::Acquire) > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            id
        }
    };

    finished("echo same").await;
    let same = outbox.take_reports().unwrap();
    assert!(
        same.contains("(your instruction from job_start): DEPLOY"),
        "{same}"
    );

    finished("echo queued").await;
    outbox.push_entry("[agent a1 finished: completed] report".into());
    let held = outbox.take_batch().unwrap();
    finished("echo later").await;
    manager.end_conversation();

    for text in [held.text(), outbox.take_reports().unwrap()] {
        assert!(
            !text.contains("DEPLOY") && !text.contains("on_done"),
            "{text}"
        );
        assert!(text.contains("earlier conversation"), "{text}");
        assert!(
            text.contains("exited 0 after") && text.contains("\n| "),
            "{text}"
        );
    }
    assert!(held
        .text()
        .ends_with("\n\n[agent a1 finished: completed] report"));
    assert!(outbox.take_reports().is_none(), "delivered once");

    // A job of the new conversation is unaffected.
    finished("true").await;
    assert!(outbox.take_reports().unwrap().contains("DEPLOY"));
}
