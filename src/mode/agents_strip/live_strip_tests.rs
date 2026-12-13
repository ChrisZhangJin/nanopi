//! Design §2 (M2): the live strip is driven by `LiveView`, not by the
//! 10-minute event decay. T16/T18/T19/T20.
use super::*;
use crate::agent::worker_timeline::{
    live_view, Fields, Id, Ids, Kind, LiveState, Outcome, Phase, TimelineLine, ToolKind,
};

fn id(n: u8) -> Id {
    let mut bytes = [0u8; 16];
    bytes[0] = n;
    bytes[15] = n;
    Id::from_hex(&bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()).unwrap()
}

/// Journal: request 9 gets a 429 at try 0, a 20 s retry wait, then try 1.
fn retried_request(proc: Id) -> Vec<TimelineLine> {
    vec![
        TimelineLine::new(Kind::Boot, proc, 1, 100),
        TimelineLine::new(Kind::Begin, proc, 2, 100)
            .span(0, Phase::Request)
            .ids(Ids {
                req: Some(9),
                ..Ids::default()
            }),
        TimelineLine::new(Kind::Begin, proc, 3, 100)
            .span(1, Phase::Headers)
            .ids(Ids {
                req: Some(9),
                try_: Some(0),
                ..Ids::default()
            }),
        TimelineLine::new(Kind::End, proc, 4, 5_000)
            .span(1, Phase::Headers)
            .ids(Ids {
                req: Some(9),
                try_: Some(0),
                ..Ids::default()
            })
            .outcome(Outcome::Error)
            .fields(Fields::failure(Some(429), None))
            .from_mono(100),
        TimelineLine::new(Kind::Begin, proc, 5, 5_000)
            .span(2, Phase::RetryWait)
            .ids(Ids {
                req: Some(9),
                try_: Some(0),
                ..Ids::default()
            })
            .fields(Fields {
                wait_ms: Some(20_000),
                status: Some(429),
                ..Fields::default()
            }),
        TimelineLine::new(Kind::End, proc, 6, 25_000)
            .span(2, Phase::RetryWait)
            .ids(Ids {
                req: Some(9),
                try_: Some(0),
                ..Ids::default()
            })
            .outcome(Outcome::Ok)
            .from_mono(5_000),
    ]
}

/// T16: after try 1 succeeds the strip must stop saying `provider unavailable`
/// even 9 minutes later, while a tool keeps running.
#[test]
fn t16_stale_retry_is_cleared_by_a_successful_try() {
    let proc = id(1);
    let mut lines = retried_request(proc);
    lines.push(
        TimelineLine::new(Kind::Recovered, proc, 7, 26_000).ids(Ids {
            req: Some(9),
            try_: Some(1),
            ..Ids::default()
        }),
    );
    lines.push(
        TimelineLine::new(Kind::End, proc, 8, 30_000)
            .span(0, Phase::Request)
            .ids(Ids {
                req: Some(9),
                ..Ids::default()
            })
            .outcome(Outcome::Ok)
            .from_mono(100),
    );
    lines.push(
        TimelineLine::new(Kind::Begin, proc, 9, 30_000)
            .span(3, Phase::Tool)
            .tool(ToolKind::Bash),
    );
    let view = live_view(&lines, 570_000);
    assert_eq!(view.state, LiveState::Tool);
    assert!(!view.provider_unavailable());
    let text = live_status_text(&view, 80);
    assert!(text.starts_with("▶ bash · "), "{text}");
    assert!(text.contains("· quiet "), "{text}");
    assert!(
        !text.contains("provider unavailable") && !text.contains("retry"),
        "{text}"
    );
}

/// T18: a retry recorded by a process that has since exited is not shown.
#[test]
fn t18_retry_from_exited_proc_is_not_shown() {
    let supervisor = id(9);
    let a = id(1);
    let b = id(2);
    let dispatch = id(7);
    let mut lines = vec![
        TimelineLine::new(Kind::RunStart, supervisor, 0, 0).dispatch(dispatch),
        TimelineLine::new(Kind::ProcStart, supervisor, 1, 100)
            .dispatch(dispatch)
            .target(a),
        TimelineLine::new(Kind::Boot, a, 2, 100),
        TimelineLine::new(Kind::Begin, a, 3, 1_000)
            .span(0, Phase::RetryWait)
            .ids(Ids {
                req: Some(3),
                try_: Some(0),
                ..Ids::default()
            })
            .fields(Fields::failure(Some(429), None)),
    ];
    lines.push(
        TimelineLine::new(Kind::ProcExit, supervisor, 4, 5_000)
            .dispatch(dispatch)
            .target(a)
            .outcome(Outcome::Interrupted),
    );
    lines.push(
        TimelineLine::new(Kind::ProcStart, supervisor, 5, 5_000)
            .dispatch(dispatch)
            .target(b)
            .ids(Ids {
                cont: Some(1),
                ..Ids::default()
            }),
    );
    lines.push(TimelineLine::new(Kind::Boot, b, 6, 5_100));
    lines.push(
        TimelineLine::new(Kind::Begin, b, 7, 5_100)
            .span(0, Phase::Tool)
            .tool(ToolKind::Bash),
    );
    let view = live_view(&lines, 60_000);
    assert!(view.retry.is_none());
    let text = live_status_text(&view, 80);
    assert!(
        !text.contains("provider unavailable") && !text.contains("retry"),
        "{text}"
    );
}

/// T19: exact strings at 80 and 40 columns for the states we can build
/// from a journal, plus the forbidden-word check on every one.
#[test]
fn t19_status_strings_match_the_design_table() {
    let proc = id(1);
    // Headers wait, no failure.
    let mut lines = vec![
        TimelineLine::new(Kind::Boot, proc, 1, 0),
        TimelineLine::new(Kind::Begin, proc, 2, 0)
            .span(0, Phase::Request)
            .ids(Ids {
                req: Some(1),
                ..Ids::default()
            }),
        TimelineLine::new(Kind::Begin, proc, 3, 0)
            .span(1, Phase::Headers)
            .ids(Ids {
                req: Some(1),
                try_: Some(0),
                ..Ids::default()
            }),
    ];
    let v = live_view(&lines, 41_000);
    assert_eq!(v.state, LiveState::Headers);
    assert_eq!(live_status_text(&v, 80), "waiting for response headers 41s");
    assert_eq!(live_status_text(&v, 40), "wait hdr 41s");

    // Receiving.
    lines.push(
        TimelineLine::new(Kind::End, proc, 4, 2_000)
            .span(1, Phase::Headers)
            .ids(Ids {
                req: Some(1),
                try_: Some(0),
                ..Ids::default()
            })
            .outcome(Outcome::Ok)
            .from_mono(0),
    );
    lines.push(
        TimelineLine::new(Kind::Begin, proc, 5, 2_000)
            .span(2, Phase::Body)
            .ids(Ids {
                req: Some(1),
                try_: Some(0),
                ..Ids::default()
            }),
    );
    lines.push(
        TimelineLine::new(Kind::Progress, proc, 6, 14_000)
            .span(2, Phase::Body)
            .fields(Fields {
                bytes: Some(48 * 1024),
                ..Fields::default()
            }),
    );
    let v = live_view(&lines, 14_000);
    assert_eq!(v.state, LiveState::Receiving);
    assert_eq!(live_status_text(&v, 80), "receiving 12s");
    assert_eq!(live_status_text(&v, 40), "recv 12s");

    // Tool with quiet >= 60s.
    let tool_proc = id(2);
    let tool_lines = vec![
        TimelineLine::new(Kind::Boot, tool_proc, 1, 0),
        TimelineLine::new(Kind::Begin, tool_proc, 2, 0)
            .span(3, Phase::Tool)
            .tool(ToolKind::Bash),
    ];
    let v = live_view(&tool_lines, 723_000);
    assert_eq!(v.state, LiveState::Tool);
    assert_eq!(live_status_text(&v, 80), "▶ bash · 12m03s · quiet 12m03s");
    assert_eq!(live_status_text(&v, 40), "▶ bash 12m quiet 12m");

    // Tool with quiet under 60s: no quiet suffix.
    let v = live_view(&tool_lines, 30_000);
    assert_eq!(live_status_text(&v, 80), "▶ bash · 30s");
    assert_eq!(live_status_text(&v, 40), "▶ bash 30s");

    // Two tools: the longest is named, the rest counted.
    let mut multi = tool_lines.clone();
    multi.push(
        TimelineLine::new(Kind::Begin, tool_proc, 3, 500)
            .span(4, Phase::Tool)
            .tool(ToolKind::Read),
    );
    let v = live_view(&multi, 10_000);
    assert_eq!(live_status_text(&v, 80), "▶ bash · 10s · +1 more");
    assert_eq!(live_status_text(&v, 40), "▶ bash +1 10s");

    // Paused and retry wait with an open request (status 429, try 1).
    let mut paused = vec![
        TimelineLine::new(Kind::Boot, proc, 1, 0),
        TimelineLine::new(Kind::Begin, proc, 2, 0).span(5, Phase::Pause),
    ];
    let v = live_view(&paused, 90_000);
    assert_eq!(v.state, LiveState::Paused);
    assert_eq!(live_status_text(&v, 80), "paused 1m30s");
    assert_eq!(live_status_text(&v, 40), "paused 1m");
    paused.clear();

    let proc_r = id(3);
    let retry_lines = retried_request(proc_r);
    let v = live_view(&retry_lines[..5], 6_000);
    assert_eq!(v.state, LiveState::RetryWait);
    assert_eq!(
        live_status_text(&v, 80),
        "provider unavailable · last: 429 · retry in 19s (try 1)"
    );
    assert_eq!(live_status_text(&v, 40), "retry in 19s");

    // Words that must never reach the strip.
    for text in [
        live_status_text(&live_view(&retry_lines[..5], 6_000), 80),
        live_status_text(&v, 40),
    ] {
        let lower = text.to_ascii_lowercase();
        for word in ["stuck", "hung", "deadlock", "thinking"] {
            assert!(!lower.contains(word), "{text}");
        }
    }
}

/// T17: a supervisor continuation cooldown shows `continuing …` while the
/// cooldown span is open, and the new process's `boot` clears it.
#[test]
fn t17_continuation_cooldown_clears_on_boot() {
    use crate::agent::worker_timeline::{Ids, TimelineLine};
    let supervisor = id(9);
    let child_a = id(1);
    let child_b = id(2);
    let dispatch = id(7);
    let mut lines = vec![
        TimelineLine::new(Kind::RunStart, supervisor, 0, 0).dispatch(dispatch),
        TimelineLine::new(Kind::ProcStart, supervisor, 1, 100)
            .dispatch(dispatch)
            .target(child_a),
        TimelineLine::new(Kind::Boot, child_a, 2, 100),
        TimelineLine::new(Kind::ProcExit, supervisor, 3, 5_000)
            .dispatch(dispatch)
            .target(child_a)
            .outcome(Outcome::Interrupted),
        // Supervisor cooldown before the continuation: a supervisor-level retry_wait span.
        TimelineLine::new(Kind::Begin, supervisor, 4, 5_000)
            .span(7, Phase::RetryWait)
            .dispatch(dispatch)
            .ids(Ids {
                cont: Some(2),
                ..Ids::default()
            })
            .fields(Fields {
                wait_ms: Some(30_000),
                ..Fields::default()
            }),
    ];
    let during = live_view(&lines, 15_000);
    assert_eq!(during.state, LiveState::Continuing, "the cooldown is open");
    assert!(
        live_status_text(&during, 80).starts_with("continuing"),
        "{}",
        live_status_text(&during, 80)
    );

    // The new process boots: the cooldown span is ended by the next process's start.
    lines.push(
        TimelineLine::new(Kind::End, supervisor, 5, 35_000)
            .span(7, Phase::RetryWait)
            .dispatch(dispatch)
            .outcome(Outcome::Ok)
            .from_mono(5_000),
    );
    lines.push(
        TimelineLine::new(Kind::ProcStart, supervisor, 6, 35_000)
            .dispatch(dispatch)
            .target(child_b),
    );
    lines.push(TimelineLine::new(Kind::Boot, child_b, 7, 35_100));
    let after = live_view(&lines, 36_000);
    assert_ne!(
        after.state,
        LiveState::Continuing,
        "boot clears the continuation"
    );
    assert!(!live_status_text(&after, 80).contains("continuing"));
}

/// T20: a worker without `timeline.jsonl` keeps the legacy `Phase`/`ProviderState`
/// text, exactly as before.
#[test]
fn t20_legacy_worker_without_a_timeline_keeps_the_old_text() {
    let now = Instant::now();
    let entry = AgentEntry {
        route: Default::default(),
        id: "a1".into(),
        pid: None,
        transcript_start: None,
        state: AgentState::Running,
        started: now,
        finished: None,
        dir: std::env::temp_dir().join(format!("nanopi-t20-{}", std::process::id())),
    };
    let mut view = AgentsView::new();
    view.refresh(&[entry], now);
    let info = &view.agents()[0];
    assert!(info.live.is_none(), "no timeline file means no live view");
    assert_eq!(status_text(info, now), "starting…");
}

/// A current watchdog info marker rides at the end of a running row's
/// status and disappears when cleared; it never shows on an ended row.
#[test]
fn watchdog_info_marker_follows_the_running_status() {
    let now = Instant::now();
    let entry = AgentEntry {
        route: Default::default(),
        id: "a1".into(),
        pid: None,
        transcript_start: None,
        state: AgentState::Running,
        started: now,
        finished: None,
        dir: std::env::temp_dir().join(format!("nanopi-wd-note-{}", std::process::id())),
    };
    let mut view = AgentsView::new();
    view.refresh(&[entry], now);
    view.agents_mut()[0].watch_note = Some("⊙ headers_slow 50s".into());
    assert_eq!(
        status_text(&view.agents()[0], now),
        "starting… · ⊙ headers_slow 50s"
    );
    view.agents_mut()[0].watch_note = None;
    assert_eq!(status_text(&view.agents()[0], now), "starting…");
    view.agents_mut()[0].watch_note = Some("⊙ headers_slow 50s".into());
    view.agents_mut()[0].state = AgentState::Completed;
    assert!(!status_text(&view.agents()[0], now).contains("⊙"));
}

/// The running tool's usual duration follows its elapsed time on a
/// wide running row, and is gone without a baseline or once it ended.
#[test]
fn tool_expect_hint_follows_the_running_tool() {
    use crate::agent::worker_timeline::{
        live_view, Fields, Id, Kind, Phase, TimelineLine, ToolKind,
    };
    let now = Instant::now();
    let entry = AgentEntry {
        route: Default::default(),
        id: "a1".into(),
        pid: None,
        transcript_start: None,
        state: AgentState::Running,
        started: now,
        finished: None,
        dir: std::env::temp_dir().join(format!("nanopi-wd-expect-{}", std::process::id())),
    };
    let p = Id::from_hex("01000000000000000000000000000001").unwrap();
    let lines = vec![
        TimelineLine::new(Kind::Boot, p, 1, 0),
        TimelineLine::new(Kind::Begin, p, 2, 0)
            .span(0, Phase::Tool)
            .tool(ToolKind::Bash),
        TimelineLine::new(Kind::Progress, p, 3, 40_000)
            .span(0, Phase::Tool)
            .fields(Fields {
                out_bytes: Some(1),
                ..Fields::default()
            }),
    ];
    let mut view = AgentsView::new();
    view.refresh(&[entry], now);
    view.agents_mut()[0].live = Some(live_view(&lines, 72_000));
    assert_eq!(status_text(&view.agents()[0], now), "▶ bash · 1m12s");
    view.agents_mut()[0].tool_expect = Some("expected ~45s".into());
    assert_eq!(
        status_text(&view.agents()[0], now),
        "▶ bash · 1m12s / expected ~45s"
    );
    assert!(
        !status_text_at(&view.agents()[0], now, 40).contains("expected"),
        "narrow rows skip it"
    );
    view.agents_mut()[0].state = AgentState::Completed;
    assert!(!status_text(&view.agents()[0], now).contains("expected"));
}
