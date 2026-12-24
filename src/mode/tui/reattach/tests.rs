use super::*;

fn agent(pid: Option<u32>) -> QuitAgent {
    QuitAgent {
        id: "a1".into(),
        label: "x".into(),
        dir: "/tmp".into(),
        state: "detached".into(),
        pid,
    }
}

fn info(pid: u32, start: Option<u64>) -> DetachedInfo {
    DetachedInfo {
        pid: Some(pid),
        proc_start: start,
        acked: true,
        ..Default::default()
    }
}

#[test]
fn classify_running_finished_lost() {
    let me = std::process::id();
    let gone = u32::MAX - 7;
    let d = info(me, crate::agent_registry::proc_start(me));
    assert_eq!(
        classify(&agent(Some(me)), Some(&d), false, process_alive),
        Reattach::Running
    );
    assert_eq!(
        classify(&agent(Some(me)), Some(&d), true, process_alive),
        Reattach::Finished
    );
    let g = info(gone, None);
    assert_eq!(
        classify(&agent(Some(gone)), Some(&g), true, process_alive),
        Reattach::Finished
    );
    assert_eq!(
        classify(&agent(Some(gone)), Some(&g), false, process_alive),
        Reattach::Lost
    );
    assert_eq!(
        classify(&agent(None), None, false, process_alive),
        Reattach::Lost
    );
}

#[cfg(target_os = "linux")]
#[test]
fn classify_reused_pid_is_lost() {
    let me = std::process::id();
    let start = crate::agent_registry::proc_start(me).expect("linux has /proc");
    let d = info(me, Some(start + 1));
    assert_eq!(
        classify(&agent(Some(me)), Some(&d), false, process_alive),
        Reattach::Lost
    );
}

#[test]
fn read_detached_parses_record() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(read_detached(dir.path()), None);
    std::fs::write(
            dir.path().join(crate::agent_registry::DETACHED_JSON),
            r#"{"session_id":"s","agent_id":"a2","run_id":"r","pid":42,"proc_start":7,"acked":true,"label":null}"#,
        )
        .unwrap();
    let d = read_detached(dir.path()).unwrap();
    assert_eq!(
        (d.pid, d.proc_start, d.agent_id.as_str()),
        (Some(42), Some(7), "a2")
    );
}

fn registry() -> std::sync::Arc<crate::agent_registry::AgentRegistry> {
    crate::agent_registry::AgentRegistry::with_run_id(
        &crate::config::AgentConfig::default(),
        "20261214-180000-abcdef01".into(),
    )
}

fn kept(dir: &Path, pid: u32) -> QuitAgent {
    std::fs::write(
        dir.join("brief.md"),
        "---\nid: a3\nlabel: Curie\nstate: running\n---\n",
    )
    .unwrap();
    std::fs::write(
            dir.join(crate::agent_registry::DETACHED_JSON),
            serde_json::json!({"pid": pid, "proc_start": crate::agent_registry::proc_start(pid), "acked": true}).to_string(),
        )
        .unwrap();
    QuitAgent {
        id: "a3".into(),
        label: "Curie".into(),
        dir: dir.display().to_string(),
        state: "detached".into(),
        pid: Some(pid),
    }
}

#[test]
fn running_agent_reattaches_without_id_clash() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry();
    let (a1, _) = reg.reserve(home.path()).unwrap();
    assert_eq!(a1, "a1");
    let dir = tempfile::tempdir().unwrap();
    let mut out = ReattachOutcome::default();
    let poll = reattach_agents(
        &reg,
        &[kept(dir.path(), std::process::id())],
        "s2",
        process_alive,
        &mut out,
    );
    assert_eq!(poll.len(), 1);
    let id = &poll[0].0;
    assert_eq!(id, "p3");
    let snap = reg.snapshot();
    let e = snap.iter().find(|e| &e.id == id).expect("in snapshot");
    assert_eq!(e.state, crate::agent_registry::AgentState::Running);
    assert_eq!(e.pid, Some(std::process::id()));
    assert_eq!(e.dir, dir.path());
    assert_eq!(snap.iter().filter(|e| e.id == "a1").count(), 1);
    assert!(crate::mode::agent_detail::is_agent_id(id));
    assert!(!reg.has_pending_reports());
    // A second re-attach of the same dir keeps the one entry.
    assert_eq!(reg.reattach("a3", dir.path().to_path_buf(), 1), *id);
}

#[test]
fn report_is_delivered_once_even_across_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let agent = kept(dir.path(), u32::MAX - 7);
    std::fs::write(
        dir.path().join("report.md"),
        "---\nstate: done\n---\n# Report\nall good\n",
    )
    .unwrap();
    let reg = registry();
    let mut out = ReattachOutcome::default();
    let poll = reattach_agents(
        &reg,
        std::slice::from_ref(&agent),
        "s2",
        process_alive,
        &mut out,
    );
    assert!(poll.is_empty());
    assert_eq!(out.finished.len(), 1);
    let text = reg.take_reports().expect("delivered");
    assert!(text.starts_with("[agent p3 finished: done]"), "{text}");
    assert!(text.contains("all good"));
    assert!(dir.path().join(COLLECTED_JSON).is_file());
    // The poll path and a later resume both see collected.json.
    assert!(!deliver(&reg, "p3", dir.path(), "s3"));
    let reg2 = registry();
    let mut out2 = ReattachOutcome::default();
    reattach_agents(&reg2, &[agent], "s3", process_alive, &mut out2);
    assert_eq!(out2, ReattachOutcome::default());
    assert!(reg2.take_reports().is_none());
    assert!(reg2.snapshot().is_empty());
}

#[test]
fn dead_agent_without_report_is_lost() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry();
    let mut out = ReattachOutcome::default();
    reattach_agents(
        &reg,
        &[kept(dir.path(), u32::MAX - 7)],
        "s2",
        process_alive,
        &mut out,
    );
    assert_eq!(out.lost.len(), 1);
    assert!(reg.snapshot().is_empty());
    assert!(outcome_lines(&out)[0].starts_with("✗ kept agent a3 Curie was lost"));
}

#[test]
fn last_keep_quit_needs_keep_and_no_later_message() {
    use crate::session::SessionEntry;
    let keep = SessionEntry::QuitState {
        timestamp: "t".into(),
        mode: "keep".into(),
        agents: vec![QuitAgent::default()],
        tasks: vec![],
        jobs_stopped: 0,
    };
    let mut stop = keep.clone();
    if let SessionEntry::QuitState { mode, .. } = &mut stop {
        *mode = "stop".into();
    }
    assert!(last_keep_quit(std::slice::from_ref(&keep)).is_some());
    assert!(last_keep_quit(&[stop]).is_none());
    let msg = SessionEntry::Message {
        id: "m".into(),
        timestamp: "t".into(),
        role: "user".into(),
        content: "hi".into(),
        model: None,
    };
    assert!(last_keep_quit(&[keep, msg]).is_none());
}

#[test]
fn tasks_restore_with_late_mark_and_limit() {
    let sched = crate::schedule::Schedule::new();
    let now = std::time::Instant::now();
    let wall = 1_800_000_000;
    let mut tasks: Vec<crate::session::QuitTask> = (1..=6)
        .map(|i| crate::session::QuitTask {
            id: i,
            text: format!("t{i}"),
            due_unix: wall + 600,
        })
        .collect();
    tasks[0].due_unix = wall - 300;
    let mut out = ReattachOutcome::default();
    restore_tasks(&sched, &tasks, wall, now, &mut out);
    assert_eq!(out.tasks, [1, 2, 3, 4, 5]);
    assert_eq!(out.tasks_skipped, [6]);
    let pending = sched.pending();
    assert_eq!(pending.len(), crate::schedule::MAX_PENDING);
    assert_eq!(pending[0].task, "[late by 5m] t1");
    assert!(pending[0].due <= now);
    assert_eq!(pending[1].due, now + std::time::Duration::from_secs(600));
    let fired = sched.take_due(now).unwrap();
    assert!(crate::schedule::fire_prompt(&fired, now)
        .starts_with("[Scheduled task #1, set 0s ago] [late by 5m] t1"));
    assert!(outcome_lines(&out)
        .iter()
        .any(|l| l.contains("not restored") && l.contains("#6")));
}
