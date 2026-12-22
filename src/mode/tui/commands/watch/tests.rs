use super::*;
use crate::watch::{Throttle, WatchOptions, WatchSpec};
use std::time::Duration;

fn status(name: &str, state: RunState, failures: u32) -> WatchStatus {
    WatchStatus {
        name: name.into(),
        command_label: "WB_TOKEN=$WB_WATCH_TOKEN wb inbox --watch".into(),
        state,
        interval: Duration::from_secs(5),
        last_poll_ago: Some(Duration::from_secs(3)),
        last_duration: Some(Duration::from_millis(120)),
        last_count: Some(2),
        notified_pending: 2,
        notices_last_hour: 1,
        max_notices_per_hour: 20,
        consecutive_failures: failures,
        last_error: None,
        throttled: None,
    }
}

#[test]
fn parses_every_form_and_rejects_the_rest() {
    assert_eq!(parse_watch_args(""), Ok(WatchCmd::List));
    assert_eq!(parse_watch_args(" list "), Ok(WatchCmd::List));
    assert_eq!(
        parse_watch_args("pause wb"),
        Ok(WatchCmd::Pause("wb".into()))
    );
    assert_eq!(
        parse_watch_args("pause all"),
        Ok(WatchCmd::Pause("all".into()))
    );
    assert_eq!(
        parse_watch_args("resume all"),
        Ok(WatchCmd::Resume("all".into()))
    );
    assert_eq!(
        parse_watch_args("run work_bench-2"),
        Ok(WatchCmd::Run("work_bench-2".into()))
    );
    for bad in [
        "pause",
        "resume",
        "run",
        "run all",
        "pause Wb",
        "pause a b",
        "stop wb",
        "run $(x)",
    ] {
        assert_eq!(parse_watch_args(bad), Err(WATCH_USAGE.to_string()), "{bad}");
    }
}

#[test]
fn slash_watch_dispatches_to_the_watch_actions() {
    assert!(matches!(
        dispatch_slash(SlashCmd::Watch, "pause wb".into()),
        KeyAction::Watch(WatchCmd::Pause(n)) if n == "wb"
    ));
    assert!(matches!(
        dispatch_slash(SlashCmd::Watch, "bogus".into()),
        KeyAction::WatchUsage(_)
    ));
    assert_eq!(
        turn_policy::classify(&KeyAction::Watch(WatchCmd::List)),
        turn_policy::TurnClass::Immediate
    );
}

#[test]
fn status_line_has_every_column() {
    let line = watch_status_line(&status("workbench", RunState::Idle, 0), true);
    for part in [
        "workbench",
        "running, held",
        "last 3.0s ago (120ms)",
        "count 2",
        "notices 1/20/h",
        "pending 2",
        "fails 0",
        "WB_TOKEN=$WB_WATCH_TOKEN wb inbox --watch",
    ] {
        assert!(line.contains(part), "{part:?} missing in {line:?}");
    }
    let never = WatchStatus {
        last_poll_ago: None,
        last_duration: None,
        last_count: None,
        ..status("w", RunState::Paused(PauseReason::Failures), 5)
    };
    let line = watch_status_line(&never, false);
    assert!(
        line.contains("paused (failures)")
            && line.contains("last never")
            && line.contains("count -")
    );
    assert_eq!(state_word(RunState::Backoff), "backoff");
    assert_eq!(state_word(RunState::Polling), "running");
}

#[test]
fn badge_only_when_held_paused_or_failing() {
    let quiet = [
        status("a", RunState::Idle, 0),
        status("b", RunState::Polling, 0),
    ];
    assert_eq!(watch_badge(&quiet, 0), None);
    assert_eq!(watch_badge(&[], 0), None);
    assert_eq!(
        watch_badge(&quiet, 1),
        Some(("◉ watch 1 held".into(), false))
    );
    let mixed = [
        status("a", RunState::Paused(PauseReason::Manual), 0),
        status("b", RunState::Backoff, 2),
        status("c", RunState::Paused(PauseReason::Failures), 5),
    ];
    assert_eq!(
        watch_badge(&mixed, 1),
        Some(("◉ watch 1 held · 2 paused · 1 failing".into(), true))
    );
    // A throttled watch with nothing queued is not news.
    let throttled = WatchStatus {
        throttled: Some(Throttle::Cooldown {
            retry_in: Duration::from_secs(9),
        }),
        ..status("a", RunState::Idle, 0)
    };
    assert_eq!(watch_badge(&[throttled], 0), None);
}

#[test]
fn badge_spans_put_watch_before_jobs_and_hide_when_none() {
    let mut app = crate::mode::tui::tests::mkapp();
    let now = std::time::Instant::now();
    assert!(badge_spans(&app, now).is_empty());
    // No watch set at all: refresh keeps it hidden.
    assert!(!refresh_watch_badge(&mut app));
    assert!(app.watch_badge.is_none());
    app.watch_badge = Some(("◉ watch 1 held".into(), false));
    let spans = badge_spans(&app, now);
    assert_eq!(spans[0].0, "◉ watch 1 held");
    assert_eq!(spans[0].1.fg, Some(Color::Indexed(180)));
    app.watch_badge = Some(("◉ watch 1 paused".into(), true));
    assert_eq!(badge_spans(&app, now)[0].1.fg, Some(Color::Yellow));
}

#[test]
fn without_a_watch_set_every_command_says_so() {
    for cmd in [
        WatchCmd::List,
        WatchCmd::Pause("all".into()),
        WatchCmd::Run("w".into()),
    ] {
        let lines = watch_command_lines(&cmd, None, &[]);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].0.starts_with("no [[watch]] running"));
    }
}

#[tokio::test]
async fn commands_drive_a_real_watch_set() {
    let dir = tempfile::tempdir().unwrap();
    let spec = WatchSpec {
        name: "wb".into(),
        command: r#"echo '{"count":0}'"#.into(),
        interval: Duration::from_secs(3600),
        timeout: Duration::from_secs(10),
        guidance: Some("{count} new".into()),
        cooldown: Duration::ZERO,
        max_notices_per_hour: 20,
        enabled: true,
    };
    let opts = WatchOptions {
        global_max_per_hour: 60,
        kill_grace: Duration::from_millis(300),
    };
    let (set, _rx) = WatchSet::start_with(vec![spec], dir.path(), opts);
    let texts = |cmd: WatchCmd, held: &[&str]| -> Vec<String> {
        watch_command_lines(&cmd, Some(&set), held)
            .into_iter()
            .map(|(t, _)| t)
            .collect()
    };
    let list = texts(WatchCmd::List, &["wb"]);
    assert_eq!(list.len(), 1);
    assert!(
        list[0].contains("wb") && list[0].contains("held"),
        "{list:?}"
    );
    assert_eq!(
        texts(WatchCmd::Pause("nope".into()), &[]),
        ["no watch named nope"]
    );
    assert_eq!(
        texts(WatchCmd::Pause("all".into()), &[]),
        ["watch all paused"]
    );
    assert_eq!(
        texts(WatchCmd::Pause("wb".into()), &[]),
        ["watch wb: already paused"]
    );
    assert!(texts(WatchCmd::List, &[])[0].contains("paused"));
    assert_eq!(
        watch_badge(&set.status(), 0),
        Some(("◉ watch 1 paused".into(), true))
    );
    assert!(texts(WatchCmd::Resume("wb".into()), &[])[0].starts_with("watch wb resumed"));
    assert_eq!(
        texts(WatchCmd::Resume("wb".into()), &[]),
        ["watch wb: not paused"]
    );
    assert!(texts(WatchCmd::Run("wb".into()), &[])[0].contains("polling now"));
    set.shutdown();
}
