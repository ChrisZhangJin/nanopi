use super::*;

fn start(i: Option<u64>, p: Option<&str>) -> LoopCmd {
    LoopCmd::Start {
        interval: i.map(Duration::from_secs),
        prompt: p.map(str::to_string),
    }
}

#[test]
fn args() {
    assert_eq!(parse_args(""), Ok(start(None, None)));
    assert_eq!(parse_args("stop"), Ok(LoopCmd::Stop));
    assert_eq!(parse_args("Cancel"), Ok(LoopCmd::Stop));
    assert_eq!(parse_args("status"), Ok(LoopCmd::Status));
    assert_eq!(
        parse_args("5m check the deploy"),
        Ok(start(Some(300), Some("check the deploy")))
    );
    assert_eq!(parse_args("15m"), Ok(start(Some(900), None)));
    assert_eq!(parse_args("30s ping"), Ok(start(Some(30), Some("ping"))));
    assert_eq!(parse_args("1d x"), Ok(start(Some(86_400), Some("x"))));
    assert_eq!(parse_args("2hours x"), Ok(start(Some(7200), Some("x"))));
    assert_eq!(
        parse_args("check the deploy"),
        Ok(start(None, Some("check the deploy")))
    );
    assert_eq!(
        parse_args("check the deploy every 2 hours"),
        Ok(start(Some(7200), Some("check the deploy")))
    );
    assert_eq!(
        parse_args("check CI, every hour."),
        Ok(start(Some(3600), Some("check CI")))
    );
    assert_eq!(
        parse_args("run tests every 10m"),
        Ok(start(Some(600), Some("run tests")))
    );
    // "every" that is not an interval stays in the prompt.
    assert_eq!(
        parse_args("fix every failing test"),
        Ok(start(None, Some("fix every failing test")))
    );
    assert_eq!(
        parse_args("/review-pr 12"),
        Ok(start(None, Some("/review-pr 12")))
    );
    assert!(parse_args("0m x").is_err());
    // A bare number or a word with digits is prompt text.
    assert_eq!(parse_args("5 things"), Ok(start(None, Some("5 things"))));
    assert_eq!(
        parse_args("v2 rollout"),
        Ok(start(None, Some("v2 rollout")))
    );
}

#[test]
fn clamping_and_names() {
    assert_eq!(clamp_interval(Duration::from_secs(30)).0, MIN_INTERVAL);
    assert!(clamp_interval(Duration::from_secs(30)).1.is_some());
    assert_eq!(
        clamp_interval(Duration::from_secs(300)),
        (Duration::from_secs(300), None)
    );
    assert_eq!(
        clamp_interval(Duration::from_secs(30 * 86_400)).0,
        MAX_INTERVAL
    );
    assert_eq!(human(Duration::from_secs(300)), "5m");
    assert_eq!(human(Duration::from_secs(7200)), "2h");
    assert_eq!(human(Duration::from_secs(86_400)), "1d");
    assert_eq!(human(Duration::from_secs(90)), "1m30s");
    assert_eq!(human(Duration::from_secs(45)), "45s");
}

#[test]
fn fixed_loop_schedules_from_the_fire_time() {
    let t0 = Instant::now();
    let mut l = LoopState::new(Some("p".into()), Pace::Fixed(Duration::from_secs(300)), t0);
    assert!(l.due(t0), "first iteration runs at once");
    // Fired late: the next one counts from the actual fire, no backlog.
    let late = t0 + Duration::from_secs(1000);
    l.fired(late);
    assert_eq!(l.iterations, 1);
    assert!(!l.due(late + Duration::from_secs(299)));
    assert!(l.due(late + Duration::from_secs(300)));
    assert!(!l.expired(t0 + Duration::from_secs(3600)));
    assert!(l.expired(t0 + EXPIRY));
}

#[test]
fn self_paced_wakeups_stop_and_fallback() {
    let t0 = Instant::now();
    let mut l = LoopState::new(Some("p".into()), Pace::SelfPaced, t0);
    l.fired(t0);
    assert!(
        l.next_fire.is_none(),
        "nothing due while the iteration runs"
    );
    let req = WakeupRequest::After {
        delay: Duration::from_secs(120),
        reason: "build".into(),
    };
    assert!(l.after_self_paced_iteration(Some(req), t0));
    assert_eq!(l.next_fire, Some(t0 + Duration::from_secs(120)));
    // No request: one fallback, then the loop ends.
    assert!(l.after_self_paced_iteration(None, t0));
    assert_eq!(l.next_fire, Some(t0 + FALLBACK_WAKEUP));
    assert!(!l.after_self_paced_iteration(None, t0));
    // A request after a fallback resets it.
    let mut l = LoopState::new(None, Pace::SelfPaced, t0);
    assert!(l.after_self_paced_iteration(None, t0));
    let req = WakeupRequest::After {
        delay: Duration::from_secs(60),
        reason: "r".into(),
    };
    assert!(l.after_self_paced_iteration(Some(req), t0));
    assert!(!l.on_fallback);
    assert!(!l.after_self_paced_iteration(Some(WakeupRequest::Stop { reason: None }), t0));
}

#[test]
fn iteration_prompts() {
    let p = iteration_prompt("check CI", Pace::Fixed(Duration::from_secs(300)), 3);
    assert!(p.starts_with("[/loop every 5m · iteration 3]\ncheck CI"));
    assert!(!p.contains(TOOL_NAME));
    assert!(
        p.contains(STOP_TOOL_NAME),
        "a fixed loop is told how to end itself"
    );
    let p = iteration_prompt("check CI", Pace::SelfPaced, 1);
    assert!(p.contains(TOOL_NAME) && p.contains("stop: true"));
    // A skill invocation stays first so it still expands.
    let five = Pace::Fixed(Duration::from_secs(300));
    assert_eq!(
        iteration_prompt("/skill:review 12", five, 2),
        "/skill:review 12"
    );
    let p = iteration_prompt("/skill:review 12", Pace::SelfPaced, 2);
    assert!(p.starts_with("/skill:review 12\n") && p.contains(TOOL_NAME));
}

#[test]
fn loop_md_project_then_user_then_builtin() {
    let g = crate::TempNanopiHome::new();
    let cwd = tempfile::tempdir().unwrap();
    assert_eq!(default_prompt(cwd.path()).0, MAINTENANCE_PROMPT);
    std::fs::write(g.path().join("loop.md"), "user loop\n").unwrap();
    assert_eq!(default_prompt(cwd.path()).0, "user loop");
    std::fs::create_dir(cwd.path().join(".nanopi")).unwrap();
    std::fs::write(
        cwd.path().join(".nanopi/loop.md"),
        "x".repeat(LOOP_MD_MAX_BYTES + 50),
    )
    .unwrap();
    let (p, src) = default_prompt(cwd.path());
    assert_eq!(p.len(), LOOP_MD_MAX_BYTES);
    assert!(src.ends_with(".nanopi/loop.md"));
}

#[tokio::test]
async fn stop_tool_and_tool_sync() {
    let ctx = ToolContext {
        cwd: PathBuf::from("."),
    };
    let _ = take_stop_request();
    StopLoopTool
        .execute(json!({"reason": "service is healthy"}), &ctx)
        .await
        .unwrap();
    assert_eq!(take_stop_request(), Some(Some("service is healthy".into())));
    assert_eq!(take_stop_request(), None);

    let mut reg = crate::tool::ToolRegistry::standard();
    let names = |r: &crate::tool::ToolRegistry| {
        (r.get(STOP_TOOL_NAME).is_some(), r.get(TOOL_NAME).is_some())
    };
    assert!(!sync_tools(&mut reg, None));
    assert_eq!(names(&reg), (false, false));
    assert!(sync_tools(
        &mut reg,
        Some(Pace::Fixed(Duration::from_secs(600)))
    ));
    assert_eq!(
        names(&reg),
        (true, false),
        "a fixed loop can be stopped, not rescheduled"
    );
    assert!(!sync_tools(
        &mut reg,
        Some(Pace::Fixed(Duration::from_secs(600)))
    ));
    assert!(sync_tools(&mut reg, Some(Pace::SelfPaced)));
    assert_eq!(names(&reg), (true, true));
    assert!(sync_tools(&mut reg, None));
    assert_eq!(names(&reg), (false, false));
}

#[tokio::test]
async fn wakeup_tool_records_and_clamps() {
    let ctx = ToolContext {
        cwd: PathBuf::from("."),
    };
    let _ = take_wakeup();
    let out = ScheduleWakeupTool
        .execute(json!({"delay_seconds": 5, "reason": "soon"}), &ctx)
        .await
        .unwrap();
    assert!(out.content.contains("clamped"));
    assert_eq!(
        take_wakeup(),
        Some(WakeupRequest::After {
            delay: Duration::from_secs(60),
            reason: "soon".into()
        })
    );
    assert_eq!(take_wakeup(), None, "taken once");
    ScheduleWakeupTool
        .execute(json!({"stop": true}), &ctx)
        .await
        .unwrap();
    assert_eq!(take_wakeup(), Some(WakeupRequest::Stop { reason: None }));
    assert!(ScheduleWakeupTool.execute(json!({}), &ctx).await.is_err());
}
