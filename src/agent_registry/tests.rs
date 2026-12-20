use super::*;

/// `descendant_groups` never reports the root's own group, our group, or a
/// process that is not below the root.
#[cfg(target_os = "linux")]
#[test]
fn descendant_groups_excludes_root_ours_and_strangers() {
    use std::os::unix::process::CommandExt;
    let mut root = std::process::Command::new("sh");
    root.args(["-c", "sleep 30 & wait"]).process_group(0);
    let mut root = root.spawn().unwrap();
    let rpid = root.id() as libc::pid_t;
    let mut stranger = std::process::Command::new("sleep");
    stranger.arg("30").process_group(0);
    let mut stranger = stranger.spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let found = descendant_groups(rpid);
    assert!(
        !found.contains(&rpid) && !found.contains(&unsafe { libc::getpgrp() }),
        "{found:?}"
    );
    assert!(
        !found.contains(&(stranger.id() as libc::pid_t)),
        "{found:?}"
    );
    let _ = root.kill();
    let _ = stranger.kill();
    let _ = root.wait();
    let _ = stranger.wait();
}

use std::time::Duration;

fn cfg(max_live: usize, max_concurrency: usize) -> AgentConfig {
    AgentConfig {
        max_live,
        max_concurrency,
        ..AgentConfig::default()
    }
}

#[test]
fn run_id_matches_archive_format_and_ids_sequential() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::new(&cfg(8, 4));
    let id = reg.run_id();
    assert!(
        id.len() == 24
            && id.as_bytes()[8] == b'-'
            && id[..8].bytes().all(|b| b.is_ascii_digit())
            && id[9..15].bytes().all(|b| b.is_ascii_digit())
            && id[16..].bytes().all(|b| b.is_ascii_hexdigit()),
        "run id {id} does not match YYYYMMDD-HHMMSS-<8 hex>"
    );
    for want in ["a1", "a2", "a3"] {
        let (id, dir) = reg.reserve(tmp.path()).unwrap();
        assert_eq!(id, want);
        assert!(dir.is_dir());
        assert_eq!(dir, tmp.path().join(reg.run_id()).join(want));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(tmp.path().join(reg.run_id()).join("a1"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(m & 0o777, 0o700);
    }
}

#[test]
fn max_live_cap_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::new(&cfg(2, 4));
    reg.reserve(tmp.path()).unwrap();
    reg.reserve(tmp.path()).unwrap();
    let err = reg.reserve(tmp.path()).unwrap_err();
    assert_eq!(err, "agent limit reached: 2 live agents (max_live)");
}

#[test]
fn finishing_frees_live_slot() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::new(&cfg(1, 4));
    let (id, _) = reg.reserve(tmp.path()).unwrap();
    assert!(reg.reserve(tmp.path()).is_err());
    reg.set_state(&id, AgentState::Completed);
    let (id2, _) = reg.reserve(tmp.path()).unwrap();
    assert_eq!(id2, "a2");
    let snap = reg.snapshot();
    assert_eq!(snap.len(), 2);
    assert_eq!(snap[0].state, AgentState::Completed);
}

#[test]
fn reserve_writes_run_pid_once() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::new(&cfg(8, 4));
    let (_, _) = reg.reserve(tmp.path()).unwrap();
    let run_dir = tmp.path().join(reg.run_id());
    assert!(run_dir.join("run.pid").is_file());
    let pid: u32 = std::fs::read_to_string(run_dir.join("run.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(pid, std::process::id());
}

#[test]
fn set_state_persists_to_brief_and_index() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::new(&cfg(8, 4));
    let (id, dir) = reg.reserve(tmp.path()).unwrap();
    let brief = crate::agent::brief::render_brief_with_meta(
        &crate::agent::brief::BriefSpec::default(),
        &crate::agent::brief::BriefMeta {
            route: Default::default(),
            id: id.clone(),
            state: "queued".into(),
            started: "2024-01-01T00:00:00Z".into(),
            parent: reg.run_id().to_string(),
            label: None,
            worktree: None,
            branch: None,
            name: None,
            personality: None,
        },
    );
    std::fs::write(dir.join("brief.md"), brief).unwrap();
    reg.set_state(&id, AgentState::Completed);
    let content = std::fs::read_to_string(dir.join("brief.md")).unwrap();
    assert_eq!(
        crate::agent::brief::front_matter_get(&content, "state").as_deref(),
        Some("done")
    );
    let index = std::fs::read_to_string(tmp.path().join(reg.run_id()).join("index.md")).unwrap();
    assert!(index.contains(&id));
    assert!(index.contains("done"));
}

#[tokio::test]
async fn m4_account_and_frontier_permits_queue_and_release() {
    let reg = AgentRegistry::new(&cfg(8, 4));
    let p1 = reg.acquire_worker(Some(("a", 1)), Some(1)).await;
    let acquire = |account, frontier| {
        tokio::time::timeout(
            Duration::from_millis(25),
            reg.acquire_worker(Some((account, 1)), frontier),
        )
    };
    assert!(acquire("a", None).await.is_err(), "same account must queue");
    assert!(
        acquire("b", Some(1)).await.is_err(),
        "other frontier must queue"
    );
    assert!(
        acquire("b", None).await.is_ok(),
        "non-frontier on another account is free"
    );
    drop(p1);
    assert!(acquire("a", Some(1)).await.is_ok());
}

#[test]
fn running_on_counts_live_entries_of_one_model() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::new(&cfg(8, 4));
    let route = |a: &str, m: &str| RouteRecord {
        account: Some(a.into()),
        model: Some(m.into()),
        ..Default::default()
    };
    let (a1, _) = reg.reserve(tmp.path()).unwrap();
    let (a2, _) = reg.reserve(tmp.path()).unwrap();
    let (a3, _) = reg.reserve(tmp.path()).unwrap();
    reg.record_route(&a1, route("x", "m"), true);
    reg.record_route(&a2, route("x", "m"), true);
    reg.record_route(&a3, route("x", "other"), true);
    reg.set_state(&a1, AgentState::Running);
    assert_eq!(reg.running_on("x", "m"), 2, "running + queued");
    reg.set_state(&a2, AgentState::Completed);
    assert_eq!(reg.running_on("x", "m"), 1);
    assert_eq!(reg.running_on("y", "m"), 0);
}

#[test]
fn m4_account_breaker_expires_and_is_per_registry() {
    let reg = AgentRegistry::new(&cfg(8, 4));
    reg.trip_account("a");
    assert!(reg.account_down("a") && !reg.account_down("b"));
    assert!(!AgentRegistry::new(&cfg(8, 4)).account_down("a"));
    reg.worker_ledger()
        .down_until
        .insert("a".into(), Instant::now());
    assert!(!reg.account_down("a"));
}

#[tokio::test]
async fn concurrency_semaphore_blocks_second() {
    let reg = AgentRegistry::new(&cfg(8, 1));
    let p1 = reg.acquire_run().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), reg.acquire_run())
            .await
            .is_err()
    );
    drop(p1);
    assert!(
        tokio::time::timeout(Duration::from_millis(500), reg.acquire_run())
            .await
            .is_ok()
    );
}

#[cfg(unix)]
fn spawn_group(pidfile: &Path) -> std::process::Child {
    use std::os::unix::process::CommandExt;
    std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("sleep 300 & echo $! > {}; wait", pidfile.display()))
        .process_group(0)
        .spawn()
        .unwrap()
}

#[cfg(unix)]
fn read_pid(pidfile: &Path) -> i32 {
    for _ in 0..200 {
        if let Ok(s) = std::fs::read_to_string(pidfile) {
            if let Ok(p) = s.trim().parse() {
                return p;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("pidfile never written");
}

#[cfg(unix)]
fn wait_gone(pid: i32) -> bool {
    for _ in 0..200 {
        // SAFETY: signal 0 only probes existence.
        if unsafe { libc::kill(pid, 0) } != 0 {
            return true;
        }
        // An orphaned, killed process may linger as a zombie if
        // PID 1 doesn't reap (containers); that still counts as dead.
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            if stat
                .rsplit(')')
                .next()
                .map(|r| r.trim_start().starts_with('Z'))
                == Some(true)
            {
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

#[cfg(unix)]
#[test]
fn child_guard_drop_kills_group() {
    let tmp = tempfile::tempdir().unwrap();
    let pf = tmp.path().join("pid");
    let mut child = spawn_group(&pf);
    let sleep_pid = read_pid(&pf);
    drop(ChildGuard::new(Some(child.id())));
    child.wait().unwrap();
    assert!(wait_gone(sleep_pid), "backgrounded sleep survived");
}

#[cfg(unix)]
#[test]
fn kill_all_kills_registered_groups() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::new(&cfg(8, 4));
    let mut kids = Vec::new();
    for i in 0..2 {
        let (id, _) = reg.reserve(tmp.path()).unwrap();
        let pf = tmp.path().join(format!("pid{i}"));
        let child = spawn_group(&pf);
        reg.set_pid(&id, child.id());
        reg.set_state(&id, AgentState::Running);
        kids.push((child, read_pid(&pf)));
    }
    reg.kill_all();
    for (mut child, sleep_pid) in kids {
        child.wait().unwrap();
        assert!(wait_gone(sleep_pid), "backgrounded sleep survived");
    }
    assert!(reg
        .snapshot()
        .iter()
        .all(|e| e.state == AgentState::Stopped));
}

// --- CTL-06 gap closure (plan 04-06) ---

fn write_brief_state(dir: &Path, id: &str, state: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let brief = crate::agent::brief::render_brief_with_meta(
        &crate::agent::brief::BriefSpec::default(),
        &crate::agent::brief::BriefMeta {
            route: Default::default(),
            id: id.into(),
            state: state.into(),
            started: "2026-01-01T00:00:00Z".into(),
            parent: "run".into(),
            label: None,
            worktree: None,
            branch: None,
            name: None,
            personality: None,
        },
    );
    std::fs::write(dir.join("brief.md"), brief).unwrap();
}

#[test]
fn mark_stop_source_writes_only_live_agents() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::new(&cfg(8, 4));
    let (a, da) = reg.reserve(tmp.path()).unwrap();
    let (b, db) = reg.reserve(tmp.path()).unwrap();
    write_brief_state(&da, &a, "queued");
    write_brief_state(&db, &b, "queued");
    reg.set_state(&b, AgentState::Completed);
    assert_eq!(reg.dir_of(&a).as_deref(), Some(da.as_path()));
    reg.mark_stop_source("all", "user");
    reg.mark_stop_source(&b, "orchestrator");
    let get = |d: &Path| {
        crate::agent::brief::front_matter_get(
            &std::fs::read_to_string(d.join("brief.md")).unwrap(),
            "stop_by",
        )
    };
    assert_eq!(get(&da).as_deref(), Some("user"));
    assert_eq!(get(&db), None, "a terminal agent is never marked");
}

#[test]
fn with_run_id_uses_exact_string() {
    let reg = AgentRegistry::with_run_id(&cfg(8, 4), "20261004-101010-deadbeef".to_string());
    assert_eq!(reg.run_id(), "20261004-101010-deadbeef");
}

#[test]
fn run_id_from_env_value_accepts_shaped_rejects_garbage() {
    assert_eq!(
        AgentRegistry::run_id_from_env_value(Some("20261004-101010-deadbeef")),
        Some("20261004-101010-deadbeef".to_string())
    );
    assert_eq!(AgentRegistry::run_id_from_env_value(Some("garbage")), None);
    assert_eq!(AgentRegistry::run_id_from_env_value(Some("")), None);
    assert_eq!(AgentRegistry::run_id_from_env_value(Some("   ")), None);
    assert_eq!(AgentRegistry::run_id_from_env_value(None), None);
    assert_eq!(
        AgentRegistry::run_id_from_env_value(Some("../../etc/passwd")),
        None
    );
}

#[test]
fn adopt_from_disk_reconstructs_terminal_entry_then_reactivate_ok() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::with_run_id(&cfg(8, 4), "run1".to_string());
    let run_dir = tmp.path().join("run1");
    write_brief_state(&run_dir.join("a1"), "a1", "done");

    let entry = reg.adopt_from_disk(tmp.path(), "a1").unwrap();
    assert_eq!(entry.id, "a1");
    assert_eq!(entry.state, AgentState::Completed);
    assert_eq!(entry.pid, None);
    assert_eq!(entry.dir, run_dir.join("a1"));

    let snap = reg.snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].id, "a1");

    reg.reactivate("a1").unwrap();
}

#[test]
fn adopt_from_disk_rejects_non_terminal_states() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::with_run_id(&cfg(8, 4), "run1".to_string());
    let run_dir = tmp.path().join("run1");
    for (id, state) in [("a1", "running"), ("a2", "queued"), ("a3", "interrupted")] {
        write_brief_state(&run_dir.join(id), id, state);
        let err = reg.adopt_from_disk(tmp.path(), id).unwrap_err();
        assert!(err.contains("not continuable"), "{err}");
        assert!(err.contains(state), "{err}");
        assert!(
            reg.snapshot().iter().all(|e| e.id != id),
            "must not insert {id}"
        );
    }
}

#[test]
fn adopt_from_disk_missing_or_malformed_is_no_such_agent() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::with_run_id(&cfg(8, 4), "run1".to_string());
    let run_dir = tmp.path().join("run1");

    // missing dir entirely
    assert_eq!(
        reg.adopt_from_disk(tmp.path(), "a9").unwrap_err(),
        "no such agent: a9"
    );

    // dir exists, no brief.md
    std::fs::create_dir_all(run_dir.join("a8")).unwrap();
    assert_eq!(
        reg.adopt_from_disk(tmp.path(), "a8").unwrap_err(),
        "no such agent: a8"
    );

    // brief.md without front matter
    std::fs::create_dir_all(run_dir.join("a7")).unwrap();
    std::fs::write(run_dir.join("a7").join("brief.md"), "no front matter here").unwrap();
    assert_eq!(
        reg.adopt_from_disk(tmp.path(), "a7").unwrap_err(),
        "no such agent: a7"
    );

    // front-matter id mismatch (brief for a6 claims to be a5)
    write_brief_state(&run_dir.join("a6"), "a5", "done");
    assert_eq!(
        reg.adopt_from_disk(tmp.path(), "a6").unwrap_err(),
        "no such agent: a6"
    );

    assert!(reg.snapshot().is_empty());
}

#[test]
fn adopt_from_disk_rejects_path_traversal_shaped_ids() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::with_run_id(&cfg(8, 4), "run1".to_string());
    for bad in ["../x", "a", "b1", "a1/../a2", "", "a01", "a-1"] {
        let err = reg.adopt_from_disk(tmp.path(), bad).unwrap_err();
        assert_eq!(err, format!("no such agent: {bad}"), "id={bad:?}");
    }
}

#[test]
fn adopt_from_disk_is_idempotent_for_already_tracked_id() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::with_run_id(&cfg(8, 4), "run1".to_string());
    let run_dir = tmp.path().join("run1");
    write_brief_state(&run_dir.join("a1"), "a1", "done");

    let e1 = reg.adopt_from_disk(tmp.path(), "a1").unwrap();
    let e2 = reg.adopt_from_disk(tmp.path(), "a1").unwrap();
    assert_eq!(e1.id, e2.id);
    assert_eq!(reg.snapshot().len(), 1, "no duplicate insert");
}

#[test]
fn reserve_after_adopt_never_reuses_on_disk_id() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::with_run_id(&cfg(8, 4), "run1".to_string());
    let run_dir = tmp.path().join("run1");
    write_brief_state(&run_dir.join("a1"), "a1", "done");
    write_brief_state(&run_dir.join("a2"), "a2", "done");
    write_brief_state(&run_dir.join("a3"), "a3", "done");

    reg.adopt_from_disk(tmp.path(), "a3").unwrap();
    let (id, _) = reg.reserve(tmp.path()).unwrap();
    assert_eq!(
        id, "a4",
        "must skip every on-disk id, not just the adopted one"
    );
}

#[test]
fn reserve_seeds_from_joined_run_dir_without_any_adopt() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::with_run_id(&cfg(8, 4), "run1".to_string());
    let run_dir = tmp.path().join("run1");
    write_brief_state(&run_dir.join("a1"), "a1", "done");
    write_brief_state(&run_dir.join("a2"), "a2", "running");

    let (id, _) = reg.reserve(tmp.path()).unwrap();
    assert_eq!(id, "a3");
}

#[test]
fn adopt_from_disk_falls_back_to_report_state_when_brief_lacks_it() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::with_run_id(&cfg(8, 4), "run1".to_string());
    let run_dir = tmp.path().join("run1").join("a1");
    std::fs::create_dir_all(&run_dir).unwrap();
    // brief.md has the id but no state (legacy-shaped front matter).
    std::fs::write(run_dir.join("brief.md"), "---\nid: a1\n---\ntask\n").unwrap();
    std::fs::write(
        run_dir.join("report.md"),
        "---\nstate: done\n---\nreport body\n",
    )
    .unwrap();

    let entry = reg.adopt_from_disk(tmp.path(), "a1").unwrap();
    assert_eq!(entry.state, AgentState::Completed);
}

#[test]
fn global_roundtrip() {
    let reg = AgentRegistry::new(&cfg(8, 4));
    set_global(Arc::clone(&reg));
    assert!(global().is_some());
}

#[tokio::test]
async fn push_report_batches_into_one_string_then_drains() {
    let reg = AgentRegistry::new(&cfg(8, 4));
    reg.push_report("a1", AgentState::Completed, "first report");
    reg.push_report("a2", AgentState::Failed, "second report");
    let batch = reg.take_reports().expect("one batched string");
    assert!(batch.contains("[agent a1 finished: done] first report"));
    assert!(batch.contains("[agent a2 finished: failed] second report"));
    assert!(reg.take_reports().is_none(), "drained, so None next time");
}

#[test]
fn reactivate_moves_terminal_entry_back_to_queued() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::new(&cfg(8, 4));
    let (id, dir) = reg.reserve(tmp.path()).unwrap();
    reg.set_state(&id, AgentState::Completed);
    reg.reactivate(&id).unwrap();
    let snap = reg.snapshot();
    let e = snap.iter().find(|e| e.id == id).unwrap();
    assert_eq!(e.state, AgentState::Queued);
    assert_eq!(e.dir, dir, "reactivated in place, same dir");
}

/// `/agents` shows a finished agent's total duration, which needs the
/// moment it finished: set once on the first terminal state, never
/// moved by a later one, cleared when the agent runs again.
#[test]
fn finished_is_stamped_once_and_cleared_on_reactivate() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::new(&cfg(8, 4));
    let (id, _) = reg.reserve(tmp.path()).unwrap();
    let get = |reg: &AgentRegistry| reg.snapshot().into_iter().find(|e| e.id == id).unwrap();
    assert!(get(&reg).finished.is_none());
    reg.set_state(&id, AgentState::Running);
    assert!(get(&reg).finished.is_none(), "running is not finished");
    reg.set_state(&id, AgentState::Failed);
    let first = get(&reg).finished.expect("stamped when it ended");
    reg.set_state(&id, AgentState::Stopped);
    assert_eq!(
        get(&reg).finished,
        Some(first),
        "a later terminal state keeps the stamp"
    );
    reg.reactivate(&id).unwrap();
    assert!(get(&reg).finished.is_none(), "running again, not finished");
}

#[test]
fn kill_all_stamps_the_agents_it_stops() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::new(&cfg(8, 4));
    let (id, _) = reg.reserve(tmp.path()).unwrap();
    reg.set_state(&id, AgentState::Running);
    reg.kill_all();
    let e = reg.snapshot().into_iter().find(|e| e.id == id).unwrap();
    assert_eq!(e.state, AgentState::Stopped);
    assert!(e.finished.is_some());
}

#[test]
fn reactivate_rejects_unknown_or_non_terminal() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::new(&cfg(8, 4));
    assert!(reg.reactivate("a1").is_err(), "unknown id");
    let (id, _) = reg.reserve(tmp.path()).unwrap();
    assert!(reg.reactivate(&id).is_err(), "still Queued, non-terminal");
}

#[cfg(unix)]
#[tokio::test]
async fn stop_cancels_token_and_kills_group() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::new(&cfg(8, 4));
    let (id, _) = reg.reserve(tmp.path()).unwrap();
    let pf = tmp.path().join("pid");
    let child = spawn_group(&pf);
    let sleep_pid = read_pid(&pf);
    reg.set_pid(&id, child.id());
    reg.set_state(&id, AgentState::Running);

    let token = CancellationToken::new();
    let t2 = token.clone();
    let handle = tokio::spawn(async move {
        t2.cancelled().await;
    });
    reg.track_background(&id, handle, token.clone());

    reg.stop(&id).unwrap();
    assert!(token.is_cancelled(), "stop must cancel the token");
    assert!(wait_gone(sleep_pid as i32), "stop must kill the group");

    let mut child = child;
    let _ = child.wait();
}

#[test]
fn stop_rejects_unknown_or_terminal_id() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::new(&cfg(8, 4));
    assert!(reg.stop("a1").is_err(), "unknown id");
    let (id, _) = reg.reserve(tmp.path()).unwrap();
    reg.set_state(&id, AgentState::Completed);
    assert!(reg.stop(&id).is_err(), "already terminal");
}

#[cfg(unix)]
#[tokio::test]
async fn stop_all_stops_every_non_terminal_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::new(&cfg(8, 4));
    let mut pids = Vec::new();
    for i in 0..2 {
        let (id, _) = reg.reserve(tmp.path()).unwrap();
        let pf = tmp.path().join(format!("pid{i}"));
        let child = spawn_group(&pf);
        let sleep_pid = read_pid(&pf);
        reg.set_pid(&id, child.id());
        reg.set_state(&id, AgentState::Running);
        let token = CancellationToken::new();
        let t2 = token.clone();
        let handle = tokio::spawn(async move {
            t2.cancelled().await;
        });
        reg.track_background(&id, handle, token);
        pids.push((child, sleep_pid));
    }
    let stopped = reg.stop_all();
    assert_eq!(stopped.len(), 2);
    for (mut child, sleep_pid) in pids {
        assert!(wait_gone(sleep_pid as i32));
        let _ = child.wait();
    }
}

#[tokio::test]
async fn wait_background_awaits_tracked_and_newly_registered_handles() {
    let reg = AgentRegistry::new(&cfg(8, 4));
    let ran = Arc::new(AtomicU64::new(0));
    let r2 = Arc::clone(&ran);
    let token1 = CancellationToken::new();
    let h1 = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        r2.fetch_add(1, Ordering::SeqCst);
    });
    reg.track_background("a1", h1, token1);

    // Register a second handle slightly later, from another task, to
    // exercise the "registered during the wait" guarantee.
    let reg2 = Arc::clone(&reg);
    let r3 = Arc::clone(&ran);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let token2 = CancellationToken::new();
        let h2 = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            r3.fetch_add(1, Ordering::SeqCst);
        });
        reg2.track_background("a2", h2, token2);
    });

    reg.wait_background().await;
    assert_eq!(
        ran.load(Ordering::SeqCst),
        2,
        "both handles must be awaited"
    );
}
