use super::*;

fn state(id: &str, cwd: &str, started: u64) -> BgState {
    BgState {
        session_id: id.into(),
        session_path: PathBuf::from("/s"),
        cwd: PathBuf::from(cwd),
        profile: "default".into(),
        pid: None,
        started_unix: started,
        updated_unix: started,
        status: Status::Running,
        note: None,
        goal: None,
        goal_done: None,
        loop_: None,
        needs_eval: false,
        last_tool_calls: 0,
        next_goal_prompt: None,
        worker_turns: 0,
        log_path: PathBuf::from("/l"),
    }
}

/// A goal snapshot written before agreements existed still loads,
/// and an agreement survives the round trip.
#[test]
fn a_goal_snapshot_keeps_its_agreement_and_an_old_one_still_loads() {
    let old = r#"{"condition":"tests pass","elapsed_secs":5,"turns_evaluated":1,
            "spent_tokens":10,"last_reason":null,"paused":null,"no_progress":0,
            "retries":0,"retry_in_secs":null}"#;
    let snap: GoalSnap = serde_json::from_str(old).expect("old snapshots must load");
    assert!(snap.agreement.is_none());
    assert_eq!(snap.condition, "tests pass");
    let now = Instant::now();
    let back = snap.to_goal(now, Duration::ZERO, 0, 1);
    assert!(back.agreement.is_none());
    // The worker's next prompt is the plain one.
    assert!(!back.turn_prompt().contains("Goal agreement"));

    let agreement = crate::goal::Agreement {
        outcome: "tests pass".into(),
        out_of_scope: vec!["commits".into()],
        assumptions: vec![],
        criteria: vec![crate::goal::Criterion {
            requirement: "tests pass".into(),
            evidence: "`cargo test`: 0 failed".into(),
        }],
        confirmed: true,
    };
    let mut g = Goal::new("tests pass".into(), 0, 1);
    g.agreement = Some(agreement.clone());
    let snap = GoalSnap::of(&g, now, 0);
    let json = serde_json::to_string(&snap).unwrap();
    let parsed: GoalSnap = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.agreement.as_ref(), Some(&agreement));
    let restored = parsed.to_goal(now, Duration::ZERO, 0, 7);
    assert_eq!(restored.agreement, Some(agreement));
    assert!(restored.turn_prompt().contains("`cargo test`: 0 failed"));
}

#[test]
fn goal_snapshot_round_trips_and_keeps_running_time() {
    let now = Instant::now();
    let mut g = Goal::new("tests pass".into(), 100, 3);
    g.started = now - Duration::from_secs(50);
    g.turns_evaluated = 2;
    g.eval_tokens = 7;
    g.last_reason = Some("r".into());
    g.no_progress = 1;
    g.retry_at = Some(now + Duration::from_secs(30));
    let snap = GoalSnap::of(&g, now, 150);
    assert_eq!(snap.elapsed_secs, 50);
    assert_eq!(snap.spent_tokens, 57);
    assert_eq!(snap.retry_in_secs, Some(30));
    // Restored 10 s later, in a process whose token count is 1000.
    let back = snap.to_goal(now, Duration::from_secs(10), 1000, 9);
    assert_eq!(now.duration_since(back.started).as_secs(), 60);
    assert_eq!(back.spent(1000), 57);
    assert_eq!(back.turns_evaluated, 2);
    assert_eq!(back.no_progress, 1);
    assert_eq!(back.generation, 9);
    assert_eq!(back.retry_at.unwrap().duration_since(now).as_secs(), 20);
}

#[test]
fn loop_snapshot_round_trips() {
    let now = Instant::now();
    let mut l = LoopState::new(Some("p".into()), Pace::Fixed(Duration::from_secs(300)), now);
    l.fired(now);
    let snap = LoopSnap::of(&l, now);
    assert_eq!(
        (snap.fixed_secs, snap.next_in_secs, snap.iterations),
        (Some(300), Some(300), 1)
    );
    let back = snap.to_state(now, Duration::from_secs(100));
    assert_eq!(back.pace, Pace::Fixed(Duration::from_secs(300)));
    assert_eq!(back.next_fire.unwrap().duration_since(now).as_secs(), 200);
    assert_eq!(back.iterations, 1);
    // Overdue: due at once. Mid-iteration (None): due at once.
    assert!(snap.to_state(now, Duration::from_secs(1000)).due(now));
    let mut sp = LoopState::new(None, Pace::SelfPaced, now);
    sp.fired(now);
    let s = LoopSnap::of(&sp, now);
    assert_eq!((s.fixed_secs, s.next_in_secs), (None, None));
    assert!(s.to_state(now, Duration::ZERO).due(now));
}

#[test]
fn state_file_write_read_list_remove() {
    let home = tempfile::tempdir().unwrap();
    let mut a = state("aaaa1111-x", "/w1", 10);
    a.goal = Some(GoalSnap::of(
        &Goal::new("c".into(), 0, 1),
        Instant::now(),
        0,
    ));
    write_in(home.path(), &a).unwrap();
    write_in(home.path(), &state("bbbb2222-y", "/w2", 20)).unwrap();
    let back = read_in(home.path(), "aaaa1111-x").unwrap();
    assert_eq!(back.goal, a.goal);
    assert!(back.updated_unix > 0);
    let all = list_in(home.path());
    assert_eq!(
        all.iter().map(|s| s.short_id()).collect::<Vec<_>>(),
        ["bbbb2222", "aaaa1111"]
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(state_path_in(home.path(), "aaaa1111-x"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(m & 0o777, 0o600);
    }
    remove_in(home.path(), "aaaa1111-x");
    assert_eq!(list_in(home.path()).len(), 1);
}

#[test]
fn picking_for_foreground() {
    let states = vec![
        state("aaaa1111", "/w1", 30),
        state("aaab2222", "/w2", 20),
        state("cccc3333", "/w1", 10),
    ];
    assert_eq!(
        pick(&states, Some("cccc"), Path::new("/x"))
            .unwrap()
            .session_id,
        "cccc3333"
    );
    assert!(pick(&states, Some("aaa"), Path::new("/x"))
        .unwrap_err()
        .contains("matches 2"));
    assert!(pick(&states, Some("zz"), Path::new("/x")).is_err());
    // Newest from this directory.
    assert_eq!(
        pick(&states, None, Path::new("/w1")).unwrap().session_id,
        "aaaa1111"
    );
    assert!(pick(&states, None, Path::new("/x")).is_err());
    assert_eq!(
        pick(&states[..1], None, Path::new("/x"))
            .unwrap()
            .session_id,
        "aaaa1111"
    );
    assert!(pick(&[], None, Path::new("/x")).is_err());
}

#[test]
fn listing() {
    assert_eq!(list_lines(&[], 0, |_| true), ["no background sessions"]);
    let mut s = state("aaaa1111-zz", "/w", 100);
    s.goal = Some(GoalSnap::of(
        &Goal::new("tests pass".into(), 0, 1),
        Instant::now(),
        0,
    ));
    s.note = Some("not yet: 2 fail".into());
    let lines = list_lines(std::slice::from_ref(&s), 160, |_| true);
    assert!(
        lines[1].contains("aaaa1111")
            && lines[1].contains("running")
            && lines[1].contains("goal: tests pass"),
        "{lines:?}"
    );
    assert!(lines[1].contains("1m00s ago"));
    assert!(lines[2].contains("not yet: 2 fail"));
    // A dead worker that never wrote a final status.
    assert!(list_lines(&[s], 160, |_| false)[1].contains("exited"));
}

#[test]
fn work_left() {
    let mut s = state("a", "/w", 0);
    assert!(!s.has_work());
    let mut g = GoalSnap::of(&Goal::new("c".into(), 0, 1), Instant::now(), 0);
    s.goal = Some(g.clone());
    assert!(s.has_work());
    g.paused = Some("x".into());
    s.goal = Some(g);
    assert!(!s.has_work());
    s.loop_ = Some(LoopSnap::of(
        &LoopState::new(None, Pace::SelfPaced, Instant::now()),
        Instant::now(),
    ));
    assert!(s.has_work());
}

#[test]
fn restore_slot_is_taken_once() {
    set_restore(state("r", "/w", 0));
    assert_eq!(take_restore().unwrap().session_id, "r");
    assert!(take_restore().is_none());
}
