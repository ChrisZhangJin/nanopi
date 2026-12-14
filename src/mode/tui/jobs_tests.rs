use super::*;
use crate::mode::tui::tests::mkapp;
use crate::tool::job::{JobManager, JobTail};

fn manager() -> (Arc<JobManager>, crate::ScratchPath) {
    let dir = crate::ScratchPath::dir("nanopi-jobs-tui-");
    (Arc::new(JobManager::for_test_in(dir.to_path_buf())), dir)
}

async fn start(m: &Arc<JobManager>, command: &str) -> String {
    use crate::tool::Tool;
    let ctx = crate::tool::ToolContext {
        cwd: std::env::temp_dir(),
    };
    let out = crate::tool::job::JobStartTool::new(m.clone())
        .execute(serde_json::json!({"command": command}), &ctx)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&out.content).unwrap();
    v["job"].as_str().unwrap().to_string()
}

async fn finished(m: &JobManager, id: &str) {
    for _ in 0..500 {
        if m.view_of(id).is_some_and(|v| v.state.is_terminal()) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("job {id} never finished");
}

fn texts(lines: &[(String, Color)]) -> String {
    lines
        .iter()
        .map(|(t, _)| t.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn jobs_parse_accepts_the_documented_forms_only() {
    assert_eq!(parse_jobs_args(""), Ok(JobsCmd::List));
    assert_eq!(parse_jobs_args("list"), Ok(JobsCmd::List));
    assert_eq!(parse_jobs_args("clean"), Ok(JobsCmd::Clean));
    assert_eq!(
        parse_jobs_args("J-1A2B"),
        Ok(JobsCmd::Show("j-1a2b".into()))
    );
    assert_eq!(
        parse_jobs_args("cancel all"),
        Ok(JobsCmd::Cancel(JobsCancelTarget::All))
    );
    assert_eq!(
        parse_jobs_args("cancel j-1234"),
        Ok(JobsCmd::Cancel(JobsCancelTarget::Id("j-1234".into())))
    );
    for bad in [
        "cancel",
        "clean now",
        "a b",
        "cancel a b",
        "j-1;rm",
        "wait j-1",
    ] {
        assert_eq!(parse_jobs_args(bad), Err(JOBS_USAGE.to_string()), "{bad}");
    }
}

/// T-J5 (TUI side): `/jobs <id>` on a job whose spill file is gone prints
/// the hint, not an error.
#[tokio::test]
async fn tj5_show_after_cleanup_prints_a_hint() {
    let (m, _dir) = manager();
    let id = start(&m, "printf hi").await;
    finished(&m, &id).await;
    let shown = jobs_command_lines(&JobsCmd::Show(id.clone()), Some(&m), &[], 80);
    assert_eq!(texts(&shown), "hi");
    std::fs::remove_file(m.spill_path_of(&id).unwrap()).unwrap();
    let shown = jobs_command_lines(&JobsCmd::Show(id.clone()), Some(&m), &[], 80);
    assert!(
        texts(&shown).contains("output cleaned up"),
        "{}",
        texts(&shown)
    );
    assert_eq!(m.tail_lines(&id, 40), JobTail::Cleaned);
    let unknown = jobs_command_lines(&JobsCmd::Show("j-zzzz".into()), Some(&m), &[], 80);
    assert!(texts(&unknown).contains("no job"));
}

/// T-J6: while a turn streams, `cancel` needs a confirmation (and a `y`
/// is what cancels); the read-only forms and `clean` never ask.
#[tokio::test]
async fn tj6_streaming_cancel_asks_first_readonly_does_not() {
    let list = JobsCmd::List;
    let show = JobsCmd::Show("j-1".into());
    let clean = JobsCmd::Clean;
    let cancel = JobsCmd::Cancel(JobsCancelTarget::All);
    for streaming in [false, true] {
        assert_eq!(jobs_gate(&list, streaming), JobsGate::Run);
        assert_eq!(jobs_gate(&show, streaming), JobsGate::Run);
        assert_eq!(jobs_gate(&clean, streaming), JobsGate::Run);
    }
    assert_eq!(jobs_gate(&cancel, false), JobsGate::Run);
    assert_eq!(jobs_gate(&cancel, true), JobsGate::Confirm);

    // The answer is read through the same modal key path as other y/N
    // prompts: `y` confirms, anything declining clears it, noise is ignored.
    let mut app = mkapp();
    let key = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    app.jobs_confirm = Some(JobsCancelTarget::All);
    assert!(matches!(
        interpret_key(&mut app, key('x')),
        KeyAction::Nothing
    ));
    assert!(app.jobs_confirm.is_some());
    assert!(matches!(
        interpret_key(&mut app, key('y')),
        KeyAction::JobsCancelConfirmed(JobsCancelTarget::All)
    ));
    assert!(app.jobs_confirm.is_none());
    app.jobs_confirm = Some(JobsCancelTarget::Id("j-1".into()));
    assert!(matches!(
        interpret_key(&mut app, key('n')),
        KeyAction::JobsCancelDeclined
    ));
    assert!(app.jobs_confirm.is_none());

    // And the confirmed path really cancels.
    let (m, _dir) = manager();
    let id = start(&m, "sleep 30").await;
    let out = jobs_command_lines(
        &JobsCmd::Cancel(JobsCancelTarget::Id(id.clone())),
        Some(&m),
        &[],
        80,
    );
    assert!(texts(&out).contains("cancelling"), "{}", texts(&out));
    finished(&m, &id).await;
    assert_eq!(
        m.view_of(&id).unwrap().state,
        crate::tool::job::JobState::Cancelled
    );
}

/// T-J7 (TUI side): `/jobs clean` leaves the running job in the table.
#[tokio::test]
async fn tj7_clean_command_keeps_the_running_job_listed() {
    let (m, _dir) = manager();
    let done = start(&m, "printf x").await;
    let running = start(&m, "sleep 30 # TABLE_LABEL").await;
    finished(&m, &done).await;
    let before = texts(&jobs_command_lines(&JobsCmd::List, Some(&m), &[], 100));
    assert!(
        before.contains("TABLE_LABEL") && before.contains("done"),
        "{before}"
    );
    let cleaned = texts(&jobs_command_lines(&JobsCmd::Clean, Some(&m), &[], 100));
    assert!(cleaned.contains("cleaned 1"), "{cleaned}");
    let after = texts(&jobs_command_lines(
        &JobsCmd::List,
        Some(&m),
        &[("a3".into(), 1), ("a5".into(), 0)],
        100,
    ));
    assert!(
        after.contains("running") && after.contains("TABLE_LABEL"),
        "{after}"
    );
    assert!(!after.contains("done"), "{after}");
    assert!(after.ends_with("workers: a3 1 running · a5 0"), "{after}");
    m.request_cancel_all();
    finished(&m, &running).await;
}

#[test]
fn no_manager_means_an_empty_listing() {
    let out = jobs_command_lines(&JobsCmd::List, None, &[], 80);
    assert_eq!(texts(&out), "no background jobs");
}

#[test]
fn badge_follows_running_flash_and_failure() {
    use crate::mode::tui::jobs_indicator::JobsIndicator;
    use crate::tool::job::{JobState, JobView};
    let view = |id: &str, state, exit, ago: Option<u64>| JobView {
        short_id: id.into(),
        job_id: id.into(),
        corr: None,
        state,
        elapsed_ms: 1000,
        quiet_ms: 0,
        out_bytes: 0,
        exit_code: exit,
        outcome: None,
        label: None,
        ended_ago_ms: ago,
        dismissed: false,
    };
    let now = std::time::Instant::now();
    let mut ind = JobsIndicator::default();
    ind.refresh(&[], now);
    assert!(!ind.visible() && ind.width(now) == 0);
    let run = [
        view("j-1", JobState::Running, None, None),
        view("j-2", JobState::Running, None, None),
    ];
    ind.refresh(&run, now);
    assert_eq!(ind.spans(now)[0].0, "⚙ 2 jobs");
    let fail = [
        view("j-1", JobState::Running, None, None),
        view("j-2", JobState::Exited, Some(101), Some(10)),
    ];
    ind.refresh(&fail, now);
    let spans = ind.spans(now);
    assert_eq!(spans[0].0, "⚙ j-2 failed (exit 101)");
    assert_eq!(spans[0].1.fg, Some(Color::Red));
    assert_eq!(spans[1].0, " !");
    let later = now + std::time::Duration::from_secs(6);
    ind.refresh(&fail, later);
    let spans = ind.spans(later);
    assert_eq!(spans[0].0, "⚙ 1 job");
    assert_eq!(spans[1].0, " !");
}
