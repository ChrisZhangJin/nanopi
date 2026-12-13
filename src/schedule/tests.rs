use super::*;
use std::path::PathBuf;

fn ctx() -> ToolContext {
    ToolContext {
        cwd: PathBuf::from("."),
    }
}

#[tokio::test]
async fn tool_returns_at_once_with_id_and_due_time() {
    let s = Schedule::new();
    let started = Instant::now();
    let out = s
        .tool()
        .execute(
            json!({"delay_seconds": 240, "task": "check the deploy", "reason": "rollout"}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "no waiting in the turn"
    );
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["id"], 1);
    assert_eq!(v["due_in"], "4m");
    assert!(v["due_at"].as_str().unwrap().len() == 19, "{v}");
    assert!(v["note"].as_str().unwrap().contains("End your turn"));
    let p = s.pending();
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].task, "check the deploy");
    assert_eq!(p[0].reason.as_deref(), Some("rollout"));
    assert_eq!(
        p[0].due.duration_since(p[0].created),
        Duration::from_secs(240)
    );
}

#[tokio::test]
async fn delay_limits_and_pending_cap() {
    let s = Schedule::new();
    let tool = s.tool();
    for bad in [
        json!(59),
        json!(86_401),
        json!(0),
        json!(-5),
        json!(90.5),
        json!("120"),
    ] {
        let err = tool
            .execute(json!({"delay_seconds": bad, "task": "x"}), &ctx())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("60") && err.to_string().contains("86400"),
            "{err}"
        );
    }
    assert!(
        tool.execute(json!({"task": "x"}), &ctx()).await.is_err(),
        "delay is required"
    );
    assert!(tool
        .execute(json!({"delay_seconds": 60, "task": "  "}), &ctx())
        .await
        .is_err());
    assert!(s.is_empty(), "nothing refused was recorded");
    for d in [60, 86_400, 120, 300, 600] {
        tool.execute(json!({"delay_seconds": d, "task": "t"}), &ctx())
            .await
            .unwrap();
    }
    let err = tool
        .execute(json!({"delay_seconds": 60, "task": "sixth"}), &ctx())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("5 tasks are already pending"),
        "{err}"
    );
    assert_eq!(s.len(), MAX_PENDING);
    // A freed slot can be reused; ids are not.
    assert!(s.cancel(3).is_some());
    let t = s
        .add(Duration::from_secs(60), "again", None, Instant::now())
        .unwrap();
    assert_eq!(t.id, 6);
}

#[test]
fn due_tasks_come_out_once_soonest_first() {
    let s = Schedule::new();
    let t0 = Instant::now();
    s.add(Duration::from_secs(300), "late", None, t0).unwrap();
    s.add(Duration::from_secs(120), "early", None, t0).unwrap();
    assert_eq!(s.take_due(t0 + Duration::from_secs(119)), None);
    let later = t0 + Duration::from_secs(400);
    let a = s.take_due(later).unwrap();
    assert_eq!((a.id, a.task.as_str()), (2, "early"));
    let b = s.take_due(later).unwrap();
    assert_eq!(b.id, 1);
    assert_eq!(s.take_due(later), None, "each fires once");
    assert_eq!(
        fire_prompt(&a, t0 + Duration::from_secs(240)),
        "[Scheduled task #2, set 4m ago] early"
    );
    let r = ScheduledTask {
        reason: Some("CI".into()),
        ..a
    };
    assert!(fire_prompt(&r, t0).ends_with("\n(Scheduled because: CI)"));
}

#[test]
fn countdown_list_and_cancel() {
    let s = Schedule::new();
    let t0 = Instant::now();
    assert_eq!(footer_segment(&s.pending(), t0), None);
    assert_eq!(status_lines(&s.pending(), t0)[0], "No scheduled tasks.");
    s.add(Duration::from_secs(600), "a", None, t0).unwrap();
    s.add(Duration::from_secs(220), "b\nsecond line", None, t0)
        .unwrap();
    assert_eq!(
        footer_segment(&s.pending(), t0).as_deref(),
        Some("⏲ #2 in 3m40s +1")
    );
    let lines = status_lines(&s.pending(), t0);
    assert_eq!(lines[1], "  #2 in 3m40s · b second line");
    assert_eq!(lines[2], "  #1 in 10m00s · a");
    assert!(s.cancel(2).is_some());
    assert!(s.cancel(2).is_none());
    assert_eq!(
        footer_segment(&s.pending(), t0).as_deref(),
        Some("⏲ #1 in 10m00s")
    );
    assert_eq!(s.cancel_all(), 1);
    assert!(s.is_empty());
}

#[test]
fn args() {
    assert_eq!(parse_args(""), Ok(ScheduleCmd::List));
    assert_eq!(parse_args("list"), Ok(ScheduleCmd::List));
    assert_eq!(
        parse_args("cancel 2"),
        Ok(ScheduleCmd::Cancel(CancelTarget::Id(2)))
    );
    assert_eq!(
        parse_args("cancel #3"),
        Ok(ScheduleCmd::Cancel(CancelTarget::Id(3)))
    );
    assert_eq!(
        parse_args("cancel ALL"),
        Ok(ScheduleCmd::Cancel(CancelTarget::All))
    );
    assert!(parse_args("cancel").is_err());
    assert!(parse_args("cancel x").is_err());
    assert!(parse_args("frobnicate").is_err());
}

#[test]
fn coarse_labels() {
    assert_eq!(coarse(Duration::from_secs(45)), "45s");
    assert_eq!(coarse(Duration::from_secs(250)), "4m");
    assert_eq!(coarse(Duration::from_secs(3600)), "1h");
    assert_eq!(coarse(Duration::from_secs(3900)), "1h05m");
    assert_eq!(coarse(Duration::from_secs(86_400)), "1d");
}
