use super::*;
use std::io::Write as _;
use std::time::Duration;

/// [`detailed_strip_height_at`] at the width of the last draw.
fn detailed_strip_height(view: &AgentsView) -> u16 {
    detailed_strip_height_at(view, view.wrap_width.get())
}

/// The first row of [`running_detail_rows`], with no continuation rows.
fn running_detail(
    info: &AgentInfo,
    width: usize,
    content_col: usize,
    now: Instant,
) -> ratatui::text::Line<'static> {
    running_detail_rows(info, width, content_col, now, 0).swap_remove(0)
}

#[test]
fn sanitize_drops_bidi_and_zero_width_but_keeps_plain_text() {
    let hostile = "evil\u{202e}txt.exe\u{2066}x\u{2069}\u{200b}\u{200d}\u{feff}\u{1b}[31m\u{9b}\u{7}\u{2028}y\tz";
    let out = sanitize(hostile);
    assert_eq!(out, "eviltxt.exex[31my z");
    assert!(!out.chars().any(|c| c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}' | '\u{2028}' | '\u{2029}')));
    for plain in [
        "~/作業/project  name",
        "feat/東京-branch",
        "claude-opus-5-5",
        "a·b — c ✓",
        "",
    ] {
        assert_eq!(sanitize(plain), plain);
    }
}

fn entry(id: &str, state: AgentState, started: Instant, dir: PathBuf) -> AgentEntry {
    AgentEntry {
        route: Default::default(),
        id: id.to_string(),
        pid: None,
        transcript_start: None,
        state,
        started,
        finished: None,
        dir,
    }
}

fn tmp_dir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[test]
fn worker_strip_shows_actual_model_and_updates_after_failover() {
    let now = Instant::now();
    let dir = tmp_dir();
    std::fs::write(dir.path().join("brief.md"),
        "---\nid: a1\nname: Fourier\nlabel: a verbose task description that is optional\nmodel: stale-brief-model\n---\n").unwrap();
    let mut worker = entry("a1", AgentState::Running, now, dir.path().to_path_buf());
    let mut view = AgentsView::new();
    let draw = |view: &AgentsView, w| {
        let area = Rect::new(0, 0, w, 2);
        let mut buf = Buffer::empty(area);
        draw_agents_strip(
            &mut buf,
            area,
            view,
            &StripOpts {
                expanded: false,
                term_rows: 40,
                toggle_key_label: "Ctrl+G".into(),
                now,
            },
        );
        strip_text(&buf).pop().unwrap()
    };
    view.refresh(&[worker.clone()], now);
    assert!(view.agents()[0].model.is_none());
    assert!(!draw(&view, 80).contains("stale-brief-model"));

    worker.route.model = Some("gateway/claude-opus-5-5".into());
    view.refresh(&[worker.clone()], now);
    let wide = draw(&view, 80);
    assert!(
        wide.contains("Fourier a1 · 0s  claude-opus-5-5  a verbose"),
        "{wide}"
    );
    let narrow = draw(&view, 30);
    assert!(narrow.contains("Fourier a1  claude-opus-5-5"), "{narrow}");
    assert!(!narrow.contains("verbose"), "{narrow}");
    let tiny = agent_row(&view.agents()[0], 24, 20, now, 0).to_string();
    assert!(
        tiny.contains("a1  claude-o") && tiny.ends_with('…'),
        "{tiny}"
    );

    worker.route.model = Some("gateway/軽量モデル-2026".into());
    worker.route.source = Some("fallback".into());
    view.refresh(&[worker.clone()], now);
    let switched = draw(&view, 50);
    assert!(
        switched.replace(' ', "").contains("軽量モデル-2026") && !switched.contains("claude"),
        "{switched}"
    );
    assert!(expanded_detail_lines(&view, 40, now)[0].contains("軽量モデル-2026"));
    for width in 0..80 {
        let line = agent_row(&view.agents()[0], 24, width, now, 0);
        assert!(line.width() <= width, "{width}: {line}");
    }
    worker.route = Default::default();
    view.refresh(&[worker], now);
    assert!(view.agents()[0].model.is_none());
}

fn fixture_plan(dir: &std::path::Path, n: usize) {
    let steps: Vec<_> = (1..=n)
        .map(|i| serde_json::json!({"text": format!("step {i}"), "goal": 1}))
        .collect();
    let plan =
        serde_json::json!({"v": 2, "goals": [{"goal": "g", "acceptance": "a"}], "steps": steps});
    std::fs::write(dir.join("plan.json"), plan.to_string()).unwrap();
    std::fs::create_dir(dir.join("steps")).unwrap();
}

/// A running agent's progress is the count of its archived deliveries.
#[test]
fn running_agent_row_shows_submitted_progress() {
    let now = Instant::now();
    let d = tmp_dir();
    std::fs::write(d.path().join("brief.md"), "---\nid: a1\nlabel: list_calls\n---\n\n# Brief\n\n## Task\n\nfix it in prose\n\n## Role\n\n(default)\n").unwrap();
    let mut e = entry("a1", AgentState::Running, now, d.path().to_path_buf());
    e.pid = Some(4242);
    fixture_plan(d.path(), 4);
    let mut view = AgentsView::new();
    view.refresh(&[e.clone()], now);
    let line = agent_line(&view.agents()[0], 10, 100, now);
    assert!(line.contains("0/4"), "{line}");
    std::fs::write(d.path().join("steps/03.md"), "done out of order").unwrap();
    view.refresh(&[e.clone()], now + std::time::Duration::from_secs(2));
    let line = agent_line(&view.agents()[0], 10, 100, now);
    assert!(line.contains("██░░░░░░ 1/4"), "{line}");
    let detail = expanded_detail_lines(&view, 100, now).join("\n");
    assert!(
        detail.contains("✓ 3. step 3") && detail.contains("○ 1. step 1"),
        "{detail}"
    );
}

fn watch_view(state: AgentState) -> (tempfile::TempDir, AgentsView) {
    let d = tmp_dir();
    let e = entry("a1", state, Instant::now(), d.path().to_path_buf());
    let mut view = AgentsView::new();
    view.refresh(&[e], Instant::now());
    (d, view)
}

fn watch_draw(view: &AgentsView, area: Rect, term_rows: u16) -> Buffer {
    let mut buf = Buffer::empty(area);
    let opts = StripOpts {
        expanded: false,
        term_rows,
        toggle_key_label: "Ctrl+G".into(),
        now: Instant::now(),
    };
    draw_agents_strip(&mut buf, area, view, &opts);
    buf
}

/// A finding shows as `watchdog HH:MM · <text>`; Warn is yellow, the
/// rest grey; a newer line replaces it; with none the heartbeat shows.
#[test]
fn watch_row_shows_latest_finding_or_heartbeat() {
    use crate::watchdog::Tone;
    let t0 = Instant::now();
    let mut w = WatchStatus::default();
    assert_eq!(w.line(), None, "nothing before the first scan");
    // Heartbeat, singular and plural.
    w.record(&[], None, false, 1, t0, "11:04");
    assert_eq!(
        w.line(),
        Some(("watchdog ✓ 11:04 · checked 1 agent".into(), false))
    );
    w.record(&[], None, false, 2, t0, "11:05");
    assert_eq!(
        w.line(),
        Some(("watchdog ✓ 11:05 · checked 2 agents".into(), false))
    );
    // A current info finding.
    w.record(
        &[],
        Some("a1: headers_slow 62s".into()),
        true,
        1,
        t0,
        "11:06",
    );
    assert_eq!(
        w.line(),
        Some(("watchdog 11:06 · a1: headers_slow 62s".into(), false))
    );
    // A warning line: yellow, glyph dropped; held while still current.
    let warn = vec![("⊙ a1: no heartbeat for 3m01s".to_string(), Tone::Warn)];
    w.record(&warn, None, true, 1, t0, "11:07");
    assert_eq!(
        w.line(),
        Some(("watchdog 11:07 · a1: no heartbeat for 3m01s".into(), true))
    );
    let later = t0 + WATCH_EVENT_HOLD + std::time::Duration::from_secs(1);
    w.record(&[], None, true, 1, later, "11:09");
    assert_eq!(w.line().unwrap().1, true, "a current warning stays shown");
    // Cleared: grey, then the heartbeat once the hold has passed.
    w.record(
        &[("⊙ a1: process_dead cleared".into(), Tone::Info)],
        None,
        false,
        1,
        later,
        "11:10",
    );
    assert_eq!(
        w.line(),
        Some(("watchdog 11:10 · a1: process_dead cleared".into(), false))
    );
    w.record(
        &[],
        None,
        false,
        1,
        later + std::time::Duration::from_secs(5),
        "11:10",
    );
    assert!(w.line().unwrap().0.contains("cleared"), "held for a moment");
    w.record(&[], None, false, 1, later + WATCH_EVENT_HOLD, "11:11");
    assert_eq!(
        w.line(),
        Some(("watchdog ✓ 11:11 · checked 1 agent".into(), false))
    );
}

/// Drawn on the bottom row, yellow for a warning; counted in the
/// detailed height exactly when drawn; hidden with no running agent.
#[test]
fn watch_row_is_drawn_last_and_counted_in_the_height() {
    use crate::watchdog::Tone;
    let (_d, mut view) = watch_view(AgentState::Running);
    let without = detailed_strip_height_at(&view, 80);
    assert_eq!(view.watch_rows(), 0, "no row before the first scan");
    view.watch_mut().record(
        &[("⊙ a1: no heartbeat for 3m01s".into(), Tone::Warn)],
        None,
        true,
        1,
        Instant::now(),
        "11:04",
    );
    let h = detailed_strip_height_at(&view, 80);
    assert_eq!(h, without + 1);
    let area = Rect::new(0, 0, 80, h);
    let buf = watch_draw(&view, area, 40);
    let rows = strip_text(&buf);
    assert!(
        rows[h as usize - 1].starts_with("watchdog 11:04 · a1: no heartbeat"),
        "{rows:#?}"
    );
    assert_eq!(buf[(0, h - 1)].fg, Color::Yellow);
    assert!(
        rows[..h as usize - 1]
            .iter()
            .all(|r| !r.contains("watchdog")),
        "{rows:#?}"
    );
    // One row short: the watchdog row goes first, the agent rows stay.
    let short = watch_draw(&view, Rect::new(0, 0, 80, h - 1), 40);
    let short_rows = strip_text(&short);
    assert!(
        !short_rows.iter().any(|r| r.contains("watchdog")),
        "{short_rows:#?}"
    );
    let mut plain = view.clone();
    *plain.watch_mut() = WatchStatus::default();
    assert_eq!(
        short_rows,
        strip_text(&watch_draw(&plain, Rect::new(0, 0, 80, h - 1), 40)),
        "agent rows drawn exactly as without the watchdog row"
    );
    // A short terminal never shows it.
    assert!(!strip_text(&watch_draw(&view, Rect::new(0, 0, 80, h), 20))
        .iter()
        .any(|r| r.contains("watchdog")));
    // Heartbeat is grey.
    view.watch_mut().record(
        &[],
        None,
        false,
        1,
        Instant::now() + WATCH_EVENT_HOLD,
        "11:05",
    );
    let buf = watch_draw(&view, area, 40);
    assert!(strip_text(&buf)[h as usize - 1].starts_with("watchdog ✓ 11:05 · checked 1 agent"));
    assert_eq!(buf[(0, h - 1)].fg, Color::DarkGray);
    // No running agent: no row, no height.
    let (_d3, mut queued) = watch_view(AgentState::Queued);
    queued
        .watch_mut()
        .record(&[], None, false, 1, Instant::now(), "11:05");
    assert_eq!(queued.watch_rows(), 0);
    let rows = strip_text(&watch_draw(&queued, Rect::new(0, 0, 80, 4), 40));
    assert!(!rows.iter().any(|r| r.contains("watchdog")), "{rows:#?}");
}

fn strip_text(buf: &Buffer) -> Vec<String> {
    let a = buf.area;
    (a.y..a.y + a.height)
        .map(|y| (a.x..a.x + a.width).map(|x| buf[(x, y)].symbol()).collect())
        .collect()
}

/// With room the running worker gets an identity row and animated details.
#[test]
fn detailed_strip_animates_and_keeps_the_compact_fallback() {
    let t0 = Instant::now();
    let d = tmp_dir();
    std::fs::write(d.path().join("brief.md"), "---\nid: a1\nlabel: list_calls\nname: Curie\n---\n\n# Brief\n\n## Task\n\nfix it\n\n## Role\n\n(default)\n").unwrap();
    let mut e = entry("a1", AgentState::Running, t0, d.path().to_path_buf());
    e.pid = Some(777);
    fixture_plan(d.path(), 4);
    std::fs::write(d.path().join("steps/01.md"), "done").unwrap();
    let mut view = AgentsView::new();
    view.refresh(&[e.clone()], t0);
    assert_eq!(detailed_strip_height(&view), 3);
    let draw = |now: Instant| {
        let area = Rect::new(0, 0, 100, 3);
        let mut buf = Buffer::empty(area);
        let opts = StripOpts {
            expanded: false,
            term_rows: 40,
            toggle_key_label: "Ctrl+G".into(),
            now,
        };
        draw_agents_strip(&mut buf, area, &view, &opts);
        strip_text(&buf)
    };
    let rows = draw(t0);
    assert!(rows[0].starts_with("● agents"), "{rows:#?}");
    assert!(rows[1].contains("Curie a1 · 0s  list_calls"), "{rows:#?}");
    assert!(
        rows[2].contains("▕") && rows[2].contains("1/4"),
        "{rows:#?}"
    );
    assert_ne!(
        draw(t0 + Duration::from_millis(400))[1],
        rows[1],
        "the row animates"
    );

    // The next step glides in rather than jumping.
    std::fs::write(d.path().join("steps/02.md"), "done").unwrap();
    std::fs::write(d.path().join("steps/04.md"), "done").unwrap();
    let t1 = t0 + std::time::Duration::from_secs(2);
    view.refresh(&[e.clone()], t1);
    let info = &view.agents()[0];
    assert_eq!(info.shown_fraction(t1), Some(0.25));
    let mid = info
        .shown_fraction(t1 + std::time::Duration::from_millis(200))
        .unwrap();
    assert!(0.25 < mid && mid < 0.75, "{mid}");
    assert_eq!(
        info.shown_fraction(t1 + std::time::Duration::from_secs(1)),
        Some(0.75)
    );
    // A short area keeps the compact layout.
    let area = Rect::new(0, 0, 100, 2);
    let mut buf = Buffer::empty(area);
    let opts = StripOpts {
        expanded: false,
        term_rows: 40,
        toggle_key_label: "Ctrl+G".into(),
        now: t1,
    };
    draw_agents_strip(&mut buf, area, &view, &opts);
    let rows = strip_text(&buf);
    assert!(
        rows[0].starts_with("● agents") && rows[1].contains("list_calls"),
        "{rows:#?}"
    );
}

/// A running worker whose detail row carries a long activity label
/// (`▶ $ <command>`), plus the view refreshed from it.
fn running_command_view(command: &str) -> (tempfile::TempDir, AgentsView, Instant) {
    use std::io::Write as _;
    let now = Instant::now();
    let d = tmp_dir();
    std::fs::write(d.path().join("brief.md"), "---\nid: a1\nlabel: t\n---\n").unwrap();
    let stamp = (chrono::Utc::now() - chrono::Duration::seconds(3)).to_rfc3339();
    let mut f = std::fs::File::create(d.path().join("transcript.jsonl")).unwrap();
    writeln!(
        f,
        "{}",
        serde_json::json!({"type": "tool_call", "id": "c1", "tool_name": "bash",
        "timestamp": stamp, "arguments": {"command": command}})
    )
    .unwrap();
    let mut e = entry("a1", AgentState::Running, now, d.path().to_path_buf());
    e.transcript_start = Some(0);
    let mut view = AgentsView::new();
    view.refresh(&[e], now);
    (d, view, now)
}

/// The agent panel draws the strip in the left column of its split,
/// which is narrower than the terminal. Heights measured at the old
/// (full) width under-count the activity's continuation rows.
#[test]
fn detailed_height_measures_wrap_rows_at_the_requested_width() {
    let (_d, view, _now) = running_command_view(
        "cargo test --lib agents_strip agent_detail mode::tui -- --nocapture --test-threads 1",
    );
    // Before any draw the terminal-row cap is unknown, so no
    // continuation rows are counted — same as before this change.
    assert_eq!(detailed_strip_height(&view), detailed_base_height(&view));
    view.note_draw_area(66, 40);
    let base = detailed_base_height(&view);
    assert_eq!(
        detailed_strip_height_at(&view, 140),
        base,
        "no wrap at full width"
    );
    assert!(
        detailed_strip_height_at(&view, 66) > base,
        "the split's left column needs continuation rows"
    );
    // The no-argument form measures at the last recorded width.
    assert_eq!(
        detailed_strip_height(&view),
        detailed_strip_height_at(&view, 66)
    );
}

/// Drawing records the area, so the next height measurement uses the
/// column the strip was really drawn in rather than the terminal width.
#[test]
fn draw_records_the_area_for_the_next_height_measurement() {
    let (_d, view, now) = running_command_view(
        "cargo test --lib agents_strip agent_detail mode::tui -- --nocapture --test-threads 1",
    );
    let area = Rect::new(0, 0, 66, 4);
    let mut buf = Buffer::empty(area);
    draw_agents_strip(
        &mut buf,
        area,
        &view,
        &StripOpts {
            expanded: false,
            term_rows: 40,
            toggle_key_label: "Ctrl+G".into(),
            now,
        },
    );
    assert_eq!(view.draw_width(), 66);
    assert_eq!(
        detailed_strip_height(&view),
        detailed_strip_height_at(&view, 66)
    );
    assert!(detailed_strip_height(&view) > detailed_base_height(&view));

    // A full-width draw moves the measurement back.
    let wide = Rect::new(0, 0, 140, 4);
    let mut buf = Buffer::empty(wide);
    draw_agents_strip(
        &mut buf,
        wide,
        &view,
        &StripOpts {
            expanded: false,
            term_rows: 40,
            toggle_key_label: "Ctrl+G".into(),
            now,
        },
    );
    assert_eq!(view.draw_width(), 140);
    assert_eq!(detailed_strip_height(&view), detailed_base_height(&view));
}

/// An area sized for the split's left column draws the detailed layout:
/// the identity row, then the bar/activity detail row (plus wrapped
/// continuation rows), never the single compact row.
#[test]
fn narrow_split_column_keeps_the_detailed_layout() {
    let (_d, view, now) = running_command_view(
        "cargo test --lib agents_strip agent_detail mode::tui -- --nocapture --test-threads 1",
    );
    // What the panel split does before measuring: record the column.
    view.note_draw_area(66, 40);
    let height = detailed_strip_height_at(&view, 66);
    let area = Rect::new(0, 0, 66, height);
    let mut buf = Buffer::empty(area);
    draw_agents_strip(
        &mut buf,
        area,
        &view,
        &StripOpts {
            expanded: false,
            term_rows: 40,
            toggle_key_label: "Ctrl+G".into(),
            now,
        },
    );
    let rows = strip_text(&buf);
    assert!(rows[0].starts_with("● agents"), "{rows:#?}");
    assert!(rows[1].contains("a1"), "identity row: {rows:#?}");
    assert!(
        rows[2].trim_start().starts_with('▕'),
        "detail row: {rows:#?}"
    );
    // Continuation rows are indented to the activity column and keep
    // the tail of the command; the whole strip fits the area exactly.
    assert!(
        rows.last()
            .unwrap()
            .trim_end()
            .ends_with("--test-threads 1"),
        "{rows:#?}"
    );
    assert_eq!(rows.len(), height as usize, "{rows:#?}");
}

#[test]
fn shell_summaries_strip_cd_prefixes_and_redact_secrets() {
    for (command, expected) in [
        (
            "cd /home/x/proj && cargo test --lib foo 2>&1 | tail",
            "cargo test --lib foo 2>&1 | tail",
        ),
        ("cd /tmp; ls -la", "ls -la"),
        ("export RUST_LOG=debug && cd sub && make", "make"),
        ("cd /only", "cd /only"),
        (" \tcargo\ttest --token=private", "cargo test --token=***"),
        (
            "cargo test --token private --lib",
            "cargo test --token *** --lib",
        ),
        (
            "tool --api-key=abc --password 'two words' x",
            "tool --api-key=*** --password *** x",
        ),
        (
            "GITHUB_TOKEN=private OPENAI_API_KEY=\"a b\" cargo run",
            "GITHUB_TOKEN=*** OPENAI_API_KEY=*** cargo run",
        ),
        (
            "DB_PASSWD=x MY_CREDENTIALS=y SECRET=z RUST_LOG=info cmd",
            "DB_PASSWD=*** MY_CREDENTIALS=*** SECRET=*** RUST_LOG=info cmd",
        ),
        (
            "curl -H 'Authorization: Bearer abc.def' https://h/x",
            "curl -H 'Authorization:***' https://h/x",
        ),
        (
            "curl -H \"Authorization:Basic Zm9v\" u",
            "curl -H \"Authorization:***\" u",
        ),
        (
            "curl -H Authorization: Bearer tok https://h",
            "curl -H Authorization:*** https://h",
        ),
        ("http GET u Bearer xyz", "http GET u Bearer ***"),
        (
            "git clone https://user:pw@github.com/o/r.git",
            "git clone https://***@github.com/o/r.git",
        ),
        (
            "curl http://tok@10.0.0.1:8080/path?a=b",
            "curl http://***@10.0.0.1:8080/path?a=b",
        ),
        ("echo sk-abcdefghijklmnop1234", "echo ***"),
        (
            "gh auth --with ghp_ABCDEF1234567890abcdef",
            "gh auth --with ***",
        ),
        ("check 0123456789abcdef0123456789abcdef01", "check ***"),
        (
            "cat src/mode/agents_strip_with_a_long_name_tests.rs",
            "cat src/mode/agents_strip_with_a_long_name_tests.rs",
        ),
        ("cargo test\ngit diff", "cargo test …"),
        (
            "echo \x1b[31mred\x1b[0m \x1b]0;title\x07done\x08\u{9b}2J\u{202e}x",
            "echo red donex",
        ),
        ("echo a\rrm -rf b", "echo a …"),
        ("", ""),
    ] {
        assert_eq!(command_summary(command), expected, "{command:?}");
    }
    assert_eq!(
        tool_summary("bash", Some(&serde_json::json!({ "command": 7 })), None),
        "bash"
    );
    assert_eq!(
        tool_summary(
            "bash",
            Some(&serde_json::json!({ "command": "cd x && make" })),
            None
        ),
        "$ make"
    );
}

#[test]
fn summaries_never_emit_control_chars() {
    let nasty = "a\x1b[2J\x1b]8;;http://x\x1b\\b\u{7}\u{0}\u{7f}\u{85}\u{9b}c\td\r\ne";
    for tool in ["bash", "read", "grep", "agent"] {
        let s = tool_summary(
            tool,
            Some(&serde_json::json!({
            "command": nasty, "path": nasty, "pattern": nasty, "description": nasty })),
            None,
        );
        assert!(!s.chars().any(|c| c.is_control()), "{tool}: {s:?}");
        assert!(!s.contains('['), "{tool}: {s:?}");
    }
}

#[test]
fn busy_bar_without_plan_then_counts_archived_submissions() {
    use std::io::Write;
    let now = Instant::now();
    let d = tmp_dir();
    std::fs::write(
        d.path().join("brief.md"),
        "---\nid: a1\nlabel: t\n---\n\n## Task\n\n1. one\n2. two\n",
    )
    .unwrap();
    let path = d.path().join("transcript.jsonl");
    let mut f = std::fs::File::create(&path).unwrap();
    writeln!(f, "{}", serde_json::json!({"type":"session","cwd":"/w"})).unwrap();
    for i in 0..3 {
        writeln!(f, "{}", serde_json::json!({"type":"tool_call","id":format!("c{i}"),"tool_name":"read","arguments":{"path":"/w/a.rs"}})).unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({"type":"tool_result","tool_call_id":format!("c{i}")})
        )
        .unwrap();
    }
    let mut e = entry(
        "a1",
        AgentState::Running,
        now - Duration::from_secs(252),
        d.path().to_path_buf(),
    );
    e.pid = Some(77);
    e.transcript_start = Some(0);
    let mut view = AgentsView::new();
    view.refresh(&[e.clone()], now);
    let info = &view.agents()[0];
    assert_eq!(info.tool_calls(), 3);
    assert_eq!(info.activity.last().map(String::as_str), Some("read a.rs"));
    assert!(!info.has_progress() && info.shown_fraction(now).is_none());
    let detail = running_detail(info, 80, 2, now).to_string();
    assert!(
        detail.contains("3 calls · 4m12s") && !detail.contains("0/2"),
        "{detail}"
    );
    // The indeterminate bar moves between frames.
    let later = running_detail(info, 80, 2, now + Duration::from_millis(600)).to_string();
    assert_ne!(detail, later);
    let (row, _) = worker_row(info, 10, 100, now, 0, false);
    assert!(
        row.to_string().contains("3 calls") && !row.to_string().contains("0/2"),
        "{row}"
    );

    // Appended calls are counted incrementally; a half-written line waits.
    writeln!(
        f,
        "{}",
        serde_json::json!({"type":"tool_call","id":"c9","tool_name":"ls","arguments":{}})
    )
    .unwrap();
    write!(f, "{{\"type\":\"tool_call\",\"id\":\"part").unwrap();
    f.flush().unwrap();
    std::fs::write(d.path().join("plan.json"), r#"{"v":2,"goals":[{"goal":"g","acceptance":"a"}],"steps":[{"text":"one","goal":1},{"text":"two","goal":1}]}"#).unwrap();
    // Normally loaded when the entry first appears or changes state.
    view.agents[0].reread_brief_and_report();
    assert_eq!(view.agents[0].shown_fraction(now), Some(0.0));
    let steps = d.path().join("steps");
    std::fs::create_dir(&steps).unwrap();
    std::fs::write(steps.join("02.md"), "step two first").unwrap();
    std::fs::write(steps.join("99.md"), "not a planned step").unwrap();
    let t = now + Duration::from_secs(2);
    view.refresh(&[e.clone()], t);
    let info = &view.agents()[0];
    assert_eq!(info.tool_calls(), 4);
    assert!(info.has_progress());
    let done = info.shown_fraction(t + Duration::from_secs(1)).unwrap();
    assert!((done - 0.5).abs() < 1e-9);
    let detail = running_detail(info, 80, 2, t + Duration::from_secs(1)).to_string();
    assert!(
        detail.contains("1/2") && !detail.contains("calls"),
        "{detail}"
    );
    writeln!(f, "\",\"tool_name\":\"ls\"}}").unwrap();
    view.refresh(&[e.clone()], t + Duration::from_secs(3));
    assert_eq!(view.agents()[0].tool_calls(), 5);
    assert_eq!(view.agents()[0].submitted, 0b10);
    // A continuation keeps archived deliveries, and the terminal refresh
    // records a final submission even within the activity throttle.
    e.pid = Some(78);
    view.refresh(&[e.clone()], t + Duration::from_secs(4));
    assert_eq!(view.agents()[0].steps_done(), 1);
    std::fs::write(steps.join("01.md"), "last delivery").unwrap();
    e.state = AgentState::Completed;
    view.refresh(&[e], t + Duration::from_secs(4));
    assert_eq!(view.agents()[0].steps_done(), 2);
}

#[test]
fn tool_summaries_show_a_useful_argument() {
    use serde_json::json;
    let cwd = Some("/w/proj");
    for (tool, args, expected) in [
        (
            "read",
            json!({"path": "/w/proj/src/main.rs"}),
            "read src/main.rs",
        ),
        (
            "edit",
            json!({"path": "/other/x.rs", "oldText": "SECRET_BODY"}),
            "edit /other/x.rs",
        ),
        (
            "write",
            json!({"path": "notes.md", "content": "body"}),
            "write notes.md",
        ),
        ("ls", json!({"path": "/w/proj"}), "ls ."),
        ("ls", json!({}), "ls"),
        (
            "grep",
            json!({"pattern": "fn main", "path": "/w/proj/src"}),
            "grep fn main in src",
        ),
        ("grep", json!({"pattern": "x", "path": "."}), "grep x"),
        ("find", json!({"pattern": "\\.rs$"}), "find \\.rs$"),
        (
            "agent",
            json!({"task": "long private task", "description": "fix the strip"}),
            "agent · fix the strip",
        ),
        ("agent", json!({"task": "t"}), "agent"),
        (
            "read",
            json!({"path": "/w/proj/.env?token=sk-abcdefghijklmnop1234"}),
            "read .env?token=***",
        ),
    ] {
        assert_eq!(
            tool_summary(tool, Some(&args), cwd),
            expected,
            "{tool} {args}"
        );
    }
}

#[test]
fn long_and_cjk_summaries_truncate_by_display_width() {
    let cmd = format!("echo {}", "读取配置文件".repeat(60));
    let s = tool_summary("bash", Some(&serde_json::json!({ "command": cmd })), None);
    assert!(
        display_width(&s) <= SUMMARY_MAX_WIDTH && s.ends_with('…'),
        "{s}"
    );
    let clipped = clip_ellipsis("$ echo 读取配置文件", 10);
    assert_eq!(clipped, "$ echo 读…");
    assert!(display_width(&clipped) <= 10);
    assert_eq!(clip_ellipsis("$ echo 读取配置文件", 11), "$ echo 读…");
}

#[test]
fn expanded_preview_uses_available_width_and_redacts_tool_arguments() {
    use serde_json::json;
    let now = Instant::now();
    let dir = tmp_dir();
    let label = "验证 worker preview across the width of the terminal";
    std::fs::write(
        dir.path().join("brief.md"),
        format!("---\nlabel: {label}\n---\n"),
    )
    .unwrap();
    let mut transcript = std::fs::File::create(dir.path().join("transcript.jsonl")).unwrap();
    for call in [
        json!({"type":"tool_call", "id":"g", "tool_name":"grep", "arguments":{"pattern":"PRIVATE_PATTERN"}}),
        json!({"type":"tool_result", "tool_call_id":"g", "tool_name":"grep"}),
        json!({"type":"tool_call", "tool_name":"bash", "arguments":{"command":"cargo test && echo PRIVATE_COMPOUND"}}),
        json!({"type":"tool_call", "id":"live", "tool_name":"bash", "arguments":{"command":"cargo test --token PRIVATE_TOKEN"}}),
    ] {
        writeln!(transcript, "{call}").unwrap();
    }
    let mut worker = entry("a1", AgentState::Running, now, dir.path().to_path_buf());
    worker.transcript_start = Some(0);
    let mut view = AgentsView::new();
    view.refresh(&[worker], now);

    let wide = expanded_detail_lines(&view, 72, now);
    assert!(wide.contains(&format!("  task: {label}")), "{wide:?}");
    assert!(
        wide.iter()
            .any(|line| line == "  current: $ cargo test --token ***"),
        "{wide:?}"
    );
    assert!(
        wide.iter().any(|line| line == "  ✓ grep PRIVATE_PATTERN"),
        "{wide:?}"
    );
    assert!(!wide.join("\n").contains("PRIVATE_TOKEN"), "{wide:?}");
    let narrow = expanded_detail_lines(&view, 24, now);
    assert!(
        narrow
            .iter()
            .any(|line| line.starts_with("  task: 验证") && line.ends_with('…')),
        "{narrow:?}"
    );
    assert!(
        narrow.iter().all(|line| display_width(line) <= 24),
        "{narrow:?}"
    );
}

/// A long activity label wraps onto at most two continuation rows
/// under the activity column, ending in `…`; a short one adds none.
#[test]
fn detailed_strip_wraps_long_activity_onto_two_rows() {
    let now = Instant::now();
    let d = tmp_dir();
    std::fs::write(
        d.path().join("brief.md"),
        "---\nid: a1\nname: Curie\nlabel: t\n---\n",
    )
    .unwrap();
    let e = entry("a1", AgentState::Running, now, d.path().to_path_buf());
    let mut view = AgentsView::new();
    view.refresh(&[e], now);
    let set = |view: &mut AgentsView, label: &str| {
        view.agents[0].phase = Phase::InFlight(PendingTool {
            label: label.into(),
            started: None,
        });
    };
    let draw = |view: &AgentsView, w: u16, h: u16, term_rows: u16| {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        draw_agents_strip(
            &mut buf,
            area,
            view,
            &StripOpts {
                expanded: false,
                term_rows,
                toggle_key_label: "Ctrl+G".into(),
                now,
            },
        );
        strip_text(&buf)
    };
    let base = detailed_base_height(&view);
    assert_eq!(base, 3);

    // Short: one detail row, no extra height.
    set(&mut view, "$ ls");
    draw(&view, 60, base, 40);
    assert_eq!(detailed_strip_height(&view), base);

    // Long, with a redacted token past the first row.
    let words: Vec<String> = (0..40).map(|i| format!("w{i}")).collect();
    let long = format!("$ cargo test --token *** {}", words.join(" "));
    set(&mut view, &long);
    draw(&view, 60, base, 40);
    assert_eq!(detailed_strip_height(&view), base + 2);
    let rows = draw(&view, 60, base + 2, 40);
    let chars = |r: &str| r.chars().collect::<Vec<char>>();
    let r2 = chars(&rows[2]);
    let col = (0..r2.len())
        .find(|&i| r2[i..].starts_with(&['▶', ' ', '$']))
        .unwrap();
    let tail = |r: &str| chars(r)[col..].iter().collect::<String>();
    for r in &rows[3..5] {
        let c = chars(r);
        assert!(
            c[..col].iter().all(|ch| *ch == ' ') && c[col] != ' ',
            "indented to the activity: {rows:#?}"
        );
    }
    assert!(rows[4].trim_end().ends_with('…'), "{rows:#?}");
    assert!(!rows[3].trim_end().ends_with('…'), "{rows:#?}");
    // Break at spaces: no word is split across rows.
    let tails: Vec<String> = rows[2..5].iter().map(|r| tail(r)).collect();
    let joined: Vec<&str> = tails.iter().flat_map(|r| r.split_whitespace()).collect();
    for w in joined
        .iter()
        .filter(|w| w.starts_with('w') && !w.ends_with('…'))
    {
        assert!(words.iter().any(|x| x == w), "split word {w}: {rows:#?}");
    }

    // Redaction survives wrapping: the secret sits on a continuation row.
    set(
        &mut view,
        &format!("$ {} --token *** done", "x ".repeat(16).trim_end()),
    );
    let rows = draw(&view, 60, base + 2, 40);
    let all = rows.join("\n");
    assert!(all.contains("***") && !rows[2].contains("***"), "{rows:#?}");

    // CJK: never split a wide char, every row fits.
    set(&mut view, &format!("▶ {}", "验证构建".repeat(20)));
    for w in [30u16, 41, 57, 60, 61] {
        let rows = draw(&view, w, base + 2, 40);
        let area = Rect::new(0, 0, w, base + 2);
        let mut buf = Buffer::empty(area);
        draw_agents_strip(
            &mut buf,
            area,
            &view,
            &StripOpts {
                expanded: false,
                term_rows: 40,
                toggle_key_label: "Ctrl+G".into(),
                now,
            },
        );
        for y in 3..5u16 {
            for x in 0..w {
                // A wide char's trailing cell is empty; its leading cell must not sit in the last column.
                let sym = buf[(x, y)].symbol();
                if unicode_width::UnicodeWidthStr::width(sym) == 2 {
                    assert!(x + 1 < w, "{rows:#?}");
                }
            }
        }
        assert!(
            rows[3].contains('验')
                || rows[3].contains('证')
                || rows[3].contains('构')
                || rows[3].contains('建'),
            "{w}: {rows:#?}"
        );
    }

    // Cap: a short area drops the wrapped rows from the bottom, no overflow.
    set(&mut view, &long);
    for h in base..base + 3 {
        let rows = draw(&view, 60, h, 40);
        assert_eq!(rows.len(), h as usize);
        assert!(rows[2].contains("$ cargo"));
    }
    // On a short terminal the wrapped rows are capped too.
    draw(&view, 60, base, 24);
    assert_eq!(
        detailed_strip_height(&view),
        base + 2.min(24 / WRAP_ROWS_TERM_DIVISOR)
    );
    // Width safety at every width, with and without wrapping.
    for width in 1..80 {
        let (_, col) = worker_row(&view.agents()[0], 24, width, now, 0, true);
        for line in running_detail_rows(&view.agents()[0], width, col, now, MAX_WRAP_ROWS) {
            assert!(line.width() <= width, "{width}: {line}");
        }
        assert!(
            running_detail_rows(&view.agents()[0], width, col, now, MAX_WRAP_ROWS).len()
                <= 1 + MAX_WRAP_ROWS
        );
    }
}

#[test]
fn status_text_reports_each_live_phase() {
    use serde_json::json;
    let now = Instant::now();
    let dir = tmp_dir();
    let transcript = dir.path().join("transcript.jsonl");
    std::fs::write(&transcript, "").unwrap();
    let mut e = entry("a1", AgentState::Running, now, dir.path().to_path_buf());
    e.transcript_start = Some(0);
    let mut view = AgentsView::new();
    view.refresh(&[e.clone()], now);
    assert_eq!(status_text(&view.agents()[0], now), "starting…");

    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&transcript)
        .unwrap();
    let stamp = (chrono::Utc::now() - chrono::Duration::seconds(5)).to_rfc3339();
    writeln!(
        f,
        "{}",
        json!({"type":"tool_call", "id":"c1", "tool_name":"bash",
        "timestamp":stamp, "arguments":{"command":"cargo build"}})
    )
    .unwrap();
    let t1 = now + Duration::from_secs(2);
    view.refresh(&[e.clone()], t1);
    assert_eq!(status_text(&view.agents()[0], t1), "▶ $ cargo build");

    let stamp = (chrono::Utc::now() - chrono::Duration::seconds(3)).to_rfc3339();
    writeln!(
        f,
        "{}",
        json!({"type":"tool_result", "tool_call_id":"c1", "timestamp":stamp})
    )
    .unwrap();
    let t2 = t1 + Duration::from_secs(2);
    view.refresh(&[e.clone()], t2);
    let text = status_text(&view.agents()[0], t2);
    assert!(
        text.starts_with("thinking · after $ cargo build ("),
        "{text}"
    );
    assert!(
        matches!(text.rsplit('(').next().unwrap(), "3s ago)" | "4s ago)"),
        "{text}"
    );

    writeln!(
        f,
        "{}",
        json!({"type":"tool_call", "id":"c2", "tool_name":"bash",
        "timestamp":"bad", "arguments":{"command":"ls"}})
    )
    .unwrap();
    writeln!(f, "{}", json!({"type":"tool_result", "tool_call_id":"c2"})).unwrap();
    let t3 = t2 + Duration::from_secs(2);
    view.refresh(&[e.clone()], t3);
    assert_eq!(status_text(&view.agents()[0], t3), "thinking · after $ ls");

    writeln!(
        f,
        "{}",
        json!({"type":"message", "role":"assistant", "content":"done"})
    )
    .unwrap();
    let t4 = t3 + Duration::from_secs(2);
    view.refresh(&[e.clone()], t4);
    assert_eq!(status_text(&view.agents()[0], t4), "replying");

    e.state = AgentState::Queued;
    view.refresh(&[e], t4);
    assert_eq!(status_text(&view.agents()[0], t4), "queued");
}

#[test]
fn running_detail_tracks_current_attempt_and_matching_results() {
    use serde_json::json;
    let now = Instant::now();
    let dir = tmp_dir();
    let transcript = dir.path().join("transcript.jsonl");
    std::fs::write(
        dir.path().join("brief.md"),
        "---\nname: Curie\nlabel: 验证 build\n---\n",
    )
    .unwrap();
    let call = |id, command, timestamp| {
        json!({"type":"tool_call", "id":id,
        "tool_name":"bash", "timestamp":timestamp, "arguments":{"command":command}})
    };
    let old = format!("{}\n", call("old", "stale-command", "bad"));
    std::fs::write(&transcript, &old).unwrap();
    let mut e = entry(
        "a1",
        AgentState::Running,
        now - Duration::from_secs(90),
        dir.path().to_path_buf(),
    );
    e.transcript_start = Some(old.len() as u64);
    e.route.model = Some("gpt-5.6".into());
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&transcript)
        .unwrap();
    let stamp = (chrono::Utc::now() - chrono::Duration::seconds(7)).to_rfc3339();
    writeln!(
        f,
        "{}",
        call("active", "cargo test --token private", &stamp)
    )
    .unwrap();
    writeln!(f, "{}", call("parallel", "other", "bad")).unwrap();
    writeln!(
        f,
        "{}",
        json!({"type":"tool_result", "tool_call_id":"parallel"})
    )
    .unwrap();
    let mut view = AgentsView::new();
    view.refresh(&[e.clone()], now);
    let draw = |view: &AgentsView, term_rows, w, h, now| {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        draw_agents_strip(
            &mut buf,
            area,
            view,
            &StripOpts {
                expanded: false,
                term_rows,
                toggle_key_label: "Ctrl+G".into(),
                now,
            },
        );
        strip_text(&buf)
    };
    let wide = draw(&view, 40, 80, 3, now);
    assert!(
        wide[1].contains("Curie a1 · 1m30s  gpt-5.6")
            && wide[1].contains("验")
            && wide[1].contains("证")
            && wide[1].contains("build"),
        "{wide:?}"
    );
    assert!(
        wide[2].contains("▕") && wide[2].contains("$ cargo test --token *** · "),
        "{wide:?}"
    );
    let clock = wide[2].split("--token *** · ").nth(1).unwrap().trim();
    assert!(
        matches!(clock, "7s" | "8s"),
        "not the 90s worker lifetime: {wide:?}"
    );
    assert!(!wide.join("\n").contains("private"));
    assert!(draw(&view, 23, 80, 3, now)[2].trim().is_empty());
    for width in 1..80 {
        let (identity, col) = worker_row(&view.agents()[0], 24, width, now, 0, true);
        assert!(identity.width() <= width);
        assert!(running_detail(&view.agents()[0], width, col, now).width() <= width);
    }

    writeln!(
        f,
        "{}",
        json!({"type":"tool_result", "tool_call_id":"active"})
    )
    .unwrap();
    let later = now + Duration::from_secs(2);
    view.refresh(&[e.clone()], later);
    let rows = draw(&view, 40, 80, 3, later);
    assert!(
        rows[2].contains("thinking · after $ cargo test --token ***") && !rows[2].contains("▶"),
        "{rows:?}"
    );

    writeln!(f, "{}", call("untimed", "curl private", "bad")).unwrap();
    let later = later + Duration::from_secs(2);
    view.refresh(&[e.clone()], later);
    assert!(draw(&view, 40, 80, 3, later)[2]
        .trim_end()
        .ends_with("$ curl private"));
    e.state = AgentState::Completed;
    view.refresh(&[e], later);
    assert!(view.agents()[0].pending_tool.is_none());
    assert_eq!(detailed_strip_height(&view), 2);
}

/// The bug seen in use: an agent hit its turn limit and simply
/// vanished from the strip. It now says how it ended, and how to
/// change the limit.
#[test]
fn outcomes_say_why_an_agent_ended() {
    let report = |extra: &str| {
        format!("---\nid: a1\nstate: limit_reached\nturns: 50\ntokens: 300412\n{extra}---\n\n# Report\n\n## Summary\n\nwhy line\n")
    };
    assert_eq!(
        outcome_from_report(
            AgentState::LimitReached,
            Some(&report("limit: max_turns\n"))
        ),
        "stopped: hit the turn limit · /agents continue a1 · or raise [agent] max_turns"
    );
    assert_eq!(
        outcome_from_report(AgentState::LimitReached, Some(&report("limit: token_budget\n"))),
        "stopped: token budget (300412 tokens) · /agents continue a1 · set by [agent] token_budget (or account [budget]): raise or remove it"
    );
    assert!(
        outcome_from_report(AgentState::LimitReached, Some(&report(""))).contains("[agent]"),
        "older reports without limit:"
    );
    let failed =
        "---\nid: a1\nstate: failed\n---\n\n# Report\n\n## Summary\n\ntimed out after 1800s\n";
    assert_eq!(
        outcome_from_report(AgentState::Failed, Some(failed)),
        "failed: timed out after 1800s · /agents continue a1 · or raise [agent] timeout_secs"
    );
    assert_eq!(outcome_from_report(AgentState::Completed, None), "done");
}

/// While it lingers the row shows the outcome in place of the bar, and
/// the header counts only agents still working.
#[test]
fn an_ended_agent_lingers_with_its_outcome() {
    let t0 = Instant::now();
    let d = tmp_dir();
    std::fs::write(
        d.path().join("brief.md"),
        "---\nid: a1\nlabel: full scan\nname: Fourier\n---\nbody\n",
    )
    .unwrap();
    let mut view = AgentsView::new();
    view.refresh(
        &[entry("a1", AgentState::Running, t0, d.path().to_path_buf())],
        t0,
    );
    std::fs::write(
        d.path().join("report.md"),
        "---\nid: a1\nstate: limit_reached\nturns: 50\nlimit: max_turns\n---\n\n# Report\n",
    )
    .unwrap();
    let t1 = t0 + Duration::from_secs(5);
    view.refresh(
        &[entry(
            "a1",
            AgentState::LimitReached,
            t0,
            d.path().to_path_buf(),
        )],
        t1,
    );
    let area = Rect::new(0, 0, 120, 4);
    let mut buf = Buffer::empty(area);
    let opts = StripOpts {
        expanded: false,
        term_rows: 40,
        toggle_key_label: "Ctrl+G".into(),
        now: t1,
    };
    draw_agents_strip(&mut buf, area, &view, &opts);
    let rows = strip_text(&buf);
    assert!(rows[0].contains("none working · 1 just ended"), "{rows:#?}");
    assert!(
        rows[1].contains("⏱ Fourier a1")
            && rows[1].contains("stopped: hit the turn limit · /agents continue a1"),
        "{rows:#?}"
    );
    assert!(
        !rows[1].contains('▕'),
        "no progress bar once ended: {rows:#?}"
    );
}

#[test]
fn glyph_table_covers_all_states() {
    assert_eq!(glyph_for(AgentState::Running), "●");
    assert_eq!(glyph_for(AgentState::Queued), "◐");
    assert_eq!(glyph_for(AgentState::Completed), "✓");
    assert_eq!(glyph_for(AgentState::Failed), "✗");
    assert_eq!(glyph_for(AgentState::Stopped), "■");
    assert_eq!(glyph_for(AgentState::LimitReached), "⏱");
    assert_eq!(glyph_for(AgentState::Interrupted), "?");
}

#[test]
fn empty_snapshot_is_empty_and_zero_height() {
    let mut view = AgentsView::new();
    view.refresh(&[], Instant::now());
    assert!(view.is_empty());
    assert_eq!(strip_height(&view, 40, false), 0);
    assert_eq!(strip_height(&view, 40, true), 0);
}

#[test]
fn ordering_running_then_queued_finished_agents_dropped() {
    // Finished agents (terminal states) must not appear in the view at
    // all: only `Running`/`Queued` are live. "fail3" (Failed) and
    // "done1" (Completed) are both terminal and are dropped on refresh.
    let now = Instant::now();
    let d1 = tmp_dir();
    let d2 = tmp_dir();
    let d3 = tmp_dir();
    let d4 = tmp_dir();
    let snapshot = vec![
        entry("done1", AgentState::Completed, now, d1.path().to_path_buf()),
        entry("run2", AgentState::Running, now, d2.path().to_path_buf()),
        entry("fail3", AgentState::Failed, now, d3.path().to_path_buf()),
        entry("queued4", AgentState::Queued, now, d4.path().to_path_buf()),
    ];
    let mut view = AgentsView::new();
    view.refresh(&snapshot, now);
    let ids: Vec<&str> = ordered_agents(&view)
        .iter()
        .map(|a| a.id.as_str())
        .collect();
    assert_eq!(ids, vec!["run2", "queued4"]);
}

#[test]
fn finished_agent_is_removed_from_view_and_strip_becomes_empty() {
    // An agent present while Running must be removed from the view
    // after a refresh in which its state is terminal (Completed or
    // Failed); if it was the only agent, the strip becomes empty
    // (height 0 / hidden).
    let t0 = Instant::now();
    let d1 = tmp_dir();
    let mut view = AgentsView::new();

    let snap1 = vec![entry("a", AgentState::Running, t0, d1.path().to_path_buf())];
    view.refresh(&snap1, t0);
    assert_eq!(view.len(), 1);
    assert_eq!(strip_height(&view, 40, false), 2);

    let t1 = t0 + Duration::from_millis(10);
    let snap2 = vec![entry(
        "a",
        AgentState::Completed,
        t0,
        d1.path().to_path_buf(),
    )];
    view.refresh(&snap2, t1);
    // It stays a while, showing how it ended, then leaves.
    assert_eq!(view.len(), 1, "a just-ended agent lingers");
    assert_eq!(view.live_count(), 0);
    let gone = t1 + Duration::from_secs(LINGER_SECS + 1);
    view.refresh(&snap2, gone);
    assert!(view.is_empty(), "completed agent leaves after the linger");
    assert_eq!(strip_height(&view, 40, false), 0);

    // Same for Failed.
    let d2 = tmp_dir();
    let mut view2 = AgentsView::new();
    let snap3 = vec![entry("b", AgentState::Running, t0, d2.path().to_path_buf())];
    view2.refresh(&snap3, t0);
    let snap4 = vec![entry("b", AgentState::Failed, t0, d2.path().to_path_buf())];
    view2.refresh(&snap4, t1);
    view2.refresh(&snap4, gone);
    assert!(view2.is_empty(), "failed agent leaves after the linger");
    assert_eq!(strip_height(&view2, 40, false), 0);
}

#[test]
fn height_scales_with_all_agents() {
    let now = Instant::now();
    let mut view = AgentsView::new();
    let d1 = tmp_dir();
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            now,
            d1.path().to_path_buf(),
        )],
        now,
    );
    assert_eq!(strip_height(&view, 40, false), 2);

    let dirs: Vec<_> = (0..3).map(|_| tmp_dir()).collect();
    let snap: Vec<_> = dirs
        .iter()
        .enumerate()
        .map(|(i, d)| {
            entry(
                &format!("a{i}"),
                AgentState::Running,
                now,
                d.path().to_path_buf(),
            )
        })
        .collect();
    let mut view3 = AgentsView::new();
    view3.refresh(&snap, now);
    assert_eq!(strip_height(&view3, 40, false), 4);

    // Failed agents are excluded after refresh; all remaining agents get rows.
    let dirs5: Vec<_> = (0..5).map(|_| tmp_dir()).collect();
    let states = [
        AgentState::Failed,
        AgentState::Running,
        AgentState::Running,
        AgentState::Running,
        AgentState::Queued,
    ];
    let snap5: Vec<_> = dirs5
        .iter()
        .zip(states.iter())
        .enumerate()
        .map(|(i, (d, s))| entry(&format!("b{i}"), *s, now, d.path().to_path_buf()))
        .collect();
    let mut view5 = AgentsView::new();
    view5.refresh(&snap5, now);
    // Only the 3 Running + 1 Queued are live (Failed is dropped).
    assert_eq!(view5.len(), 4);
    assert_eq!(strip_height(&view5, 40, false), 5);
    let rows = collapsed_rows(&view5);
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|row| matches!(row, StripRow::Agent(_))));
}

#[test]
fn eight_agents_render_individually_and_overflow_details_list_all() {
    let now = Instant::now();
    let dirs: Vec<_> = (0..8).map(|_| tmp_dir()).collect();
    let snap: Vec<_> = dirs
        .iter()
        .enumerate()
        .map(|(i, d)| {
            entry(
                &format!("worker{i}"),
                AgentState::Running,
                now,
                d.path().to_path_buf(),
            )
        })
        .collect();
    let mut view = AgentsView::new();
    view.refresh(&snap, now);
    let opts = StripOpts {
        expanded: false,
        term_rows: 40,
        toggle_key_label: "Ctrl+G".into(),
        now,
    };
    for width in [32, 100] {
        let area = Rect::new(0, 0, width, 9);
        let mut buf = Buffer::empty(area);
        draw_agents_strip(&mut buf, area, &view, &opts);
        let rows = strip_text(&buf);
        for i in 0..8 {
            assert!(rows[i + 1].contains(&format!("worker{i}")), "{:?}", rows);
        }
        assert!(!rows.join(" ").contains("more"));
    }
    let details = expanded_detail_lines(&view, 80, now).join("\n");
    for i in 0..8 {
        assert!(details.contains(&format!("worker{i}")));
    }
}

#[test]
fn main_row_heads_the_strip_with_agent_count() {
    let now = Instant::now();
    let d1 = tmp_dir();
    let mut view = AgentsView::new();
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            now,
            d1.path().to_path_buf(),
        )],
        now,
    );
    let opts = StripOpts {
        expanded: false,
        term_rows: 40,
        toggle_key_label: "Ctrl+G".to_string(),
        now,
    };
    let area = Rect::new(0, 0, 60, 2);
    let mut buf = Buffer::empty(area);
    draw_agents_strip(&mut buf, area, &view, &opts);
    let row = |y: u16| {
        (0..area.width)
            .map(|x| buf[(x, y)].symbol())
            .collect::<String>()
    };
    assert!(row(0).starts_with("● agents"), "{:?}", row(0));
    assert!(
        row(0).contains("1 working · Ctrl+G details"),
        "{:?}",
        row(0)
    );
    assert!(row(1).contains(" a "), "the id leads the row: {:?}", row(1));
    assert!(
        !row(1).contains("#a"),
        "no duplicate id for an unlabeled agent: {:?}",
        row(1)
    );
}

/// Detail rows align with the identity column at each width.
#[test]
fn detailed_strip_aligns_to_the_rendered_identity_column_at_each_width() {
    let now = Instant::now();
    let d = tmp_dir();
    let mut info = AgentInfo::new(
        &entry(
            "a1",
            AgentState::Running,
            now - Duration::from_secs(117),
            d.path().to_path_buf(),
        ),
        now,
    );
    info.description = "核对进度".into();
    info.model = Some("a-longer-model-name-than-fits-in-the-narrow-strip".into());
    info.steps = vec!["fixture step".into(); 4];
    info.submitted = 1;
    let opts = StripOpts {
        expanded: false,
        term_rows: 40,
        toggle_key_label: "Ctrl+G".into(),
        now,
    };
    for codename in [Some("伽利略".into()), None] {
        info.codename = codename;
        let view = AgentsView {
            agents: vec![info.clone()],
            ..Default::default()
        };
        let draw = |width| {
            let area = Rect::new(5, 2, width, 3);
            let mut buf = Buffer::empty(area);
            draw_agents_strip(&mut buf, area, &view, &opts);
            buf
        };
        let first_col = |buf: &Buffer, y, symbol: &str| {
            (buf.area.x..buf.area.x + buf.area.width).find(|&x| buf[(x, y)].symbol() == symbol)
        };
        let buf = draw(80);
        let name = if info.codename.is_some() { "伽" } else { "a" };
        assert_eq!(first_col(&buf, 3, name), Some(8));
        assert_eq!(first_col(&buf, 4, "▕"), first_col(&buf, 3, name));
        assert!(strip_text(&buf)[1].contains("a1 · 1m57s"));

        let buf = draw(24);
        let rows = strip_text(&buf);
        assert!(rows[1].contains("a1 · 1m57s"), "{rows:?}");
        assert!(rows[1].contains("a-longer"), "{rows:?}");
        assert_eq!(first_col(&buf, 4, "▕"), None);
        assert_eq!(first_col(&buf, 4, "/"), Some(9));

        // No leading space at width 5, then no glyph at width 3.
        let buf = draw(5);
        assert_eq!(first_col(&buf, 3, "a"), Some(7));
        assert_eq!(first_col(&buf, 4, "1"), Some(7));
        let buf = draw(3);
        assert_eq!(first_col(&buf, 3, "a"), Some(5));
        assert_eq!(first_col(&buf, 4, "1"), Some(5));
        assert!(strip_text(&draw(2))[2].trim().is_empty());
    }
}

#[test]
fn name_column_ignores_agents_that_are_not_drawn() {
    let now = Instant::now();
    let dirs: Vec<_> = (0..5).map(|_| tmp_dir()).collect();
    let labels = ["x", "y", "a-really-long-hidden-name", "z", "w"];
    let mut entries = Vec::new();
    for (i, d) in dirs.iter().enumerate() {
        std::fs::write(
            d.path().join("brief.md"),
            format!(
                "---\nid: a{i}\nstate: running\nstarted: x\nparent: none\nlabel: {}\n---\nbody\n",
                labels[i]
            ),
        )
        .unwrap();
        entries.push(entry(
            &format!("a{i}"),
            AgentState::Running,
            now,
            d.path().to_path_buf(),
        ));
    }
    let mut view = AgentsView::new();
    view.refresh(&entries, now);

    let area = Rect::new(0, 0, 70, 3);
    let mut buf = Buffer::empty(area);
    draw_agents_strip(
        &mut buf,
        area,
        &view,
        &StripOpts {
            expanded: false,
            term_rows: 40,
            toggle_key_label: "Ctrl+G".to_string(),
            now,
        },
    );
    let row = |y: u16| {
        (0..area.width)
            .map(|x| buf[(x, y)].symbol())
            .collect::<String>()
    };

    // The long name is NOT on screen...
    let all = (0..area.height).map(row).collect::<Vec<_>>().join("\n");
    assert!(!all.contains("a-really-long-hidden-name"), "{all}");
    // ...so it must not push the status column rightwards either.
    // ` ⠋ a0 · 0s  x` (an unnamed agent shows its id), then the 2-space
    // gap: the bar right after.
    assert!(
        row(1).starts_with(" ⠋ a0 · 0s  x  ▕"),
        "status column padded by an unseen name: {:?}",
        row(1)
    );
    assert!(row(2).contains("a1"), "{:?}", row(2));
}

#[test]
fn strip_keeps_elapsed_next_to_identity_at_all_practical_widths() {
    let now = Instant::now();
    let started = now - Duration::from_secs(117);
    let d = tmp_dir();
    let mut info = AgentInfo::new(
        &entry("a1", AgentState::Running, started, d.path().to_path_buf()),
        now,
    );
    info.codename = Some("Ritchie".into());
    info.description = "优化启动与终端底栏".into();
    info.activity = vec!["cargo test".into()];
    for state in [
        AgentState::Running,
        AgentState::Queued,
        AgentState::Completed,
    ] {
        info.state = state;
        info.finished_seen = state.is_terminal().then_some(now - Duration::from_secs(1));
        let expected = if state.is_terminal() {
            "1m56s"
        } else {
            "1m57s"
        };
        for w in [240u16, 25, 16] {
            let area = Rect::new(0, 0, w, 2);
            let mut buf = Buffer::empty(area);
            let view = AgentsView {
                agents: vec![info.clone()],
                ..Default::default()
            };
            draw_agents_strip(
                &mut buf,
                area,
                &view,
                &StripOpts {
                    expanded: false,
                    term_rows: 40,
                    toggle_key_label: "Ctrl+G".into(),
                    now,
                },
            );
            let rows = strip_text(&buf);
            assert!(rows[1].contains(&format!("a1 · {expected}")), "{}", rows[1]);
            let clock_x = rows[1].find(expected).unwrap();
            let clock_x = display_width(&rows[1][..clock_x]);
            assert_eq!(buf[(clock_x as u16, 1)].fg, Color::Gray);
            if w == 240 {
                assert!(
                    rows[1].contains(&format!("Ritchie a1 · {expected}  优")),
                    "{}",
                    rows[1]
                );
                for ch in info.description.chars() {
                    assert!(rows[1].contains(ch), "{}", rows[1]);
                }
            } else {
                assert!(!rows[1].contains('▕'), "{}", rows[1]);
            }
        }
    }
}

#[test]
fn worker_row_shows_name_then_live_status() {
    let now = Instant::now();
    let d1 = tmp_dir();
    std::fs::write(
        d1.path().join("brief.md"),
        "---\nid: a\nstate: running\nstarted: x\nparent: none\nlabel: msg-framework-dev\n---\nbody\n",
    )
    .unwrap();
    write_transcript_lines(d1.path(), &[("read", "src/msg_gateway.rs")]);
    let mut view = AgentsView::new();
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            now,
            d1.path().to_path_buf(),
        )],
        now,
    );
    let line = agent_line(
        &view.agents()[0],
        name_column_width(view.agents().iter()),
        80,
        now,
    );
    assert!(line.starts_with("○ msg-framework-dev  read"), "{line:?}");
    assert!(display_width(&line) <= 80);
}

fn cache_view(now: Instant, state: AgentState, d: &std::path::Path) -> AgentsView {
    std::fs::write(
        d.join("brief.md"),
        "---\nid: a\nstate: running\nstarted: x\nparent: none\nlabel: build job\n---\nbody\n",
    )
    .unwrap();
    let mut view = AgentsView::new();
    view.refresh(&[entry("a", state, now, d.to_path_buf())], now);
    view
}

#[test]
fn worker_row_shows_cache_hit_rate() {
    let now = Instant::now();
    let d = tmp_dir();
    let mut view = cache_view(now, AgentState::Running, d.path());
    view.agents[0].cache = Some(crate::event::CacheSample {
        hits: 95,
        input: 100,
    });
    let (row, _) = worker_row(&view.agents()[0], 10, 120, now, 0, true);
    let text = row.to_string();
    assert!(text.trim_end().ends_with("cache 95%"), "{text:?}");
    let span = row
        .spans
        .iter()
        .find(|s| s.content.contains("cache"))
        .unwrap();
    assert_eq!(span.style.fg, Some(Color::DarkGray));
    assert!(display_width(&text) <= 120);

    view.agents[0].state = AgentState::Completed;
    let (row, _) = worker_row(&view.agents()[0], 10, 120, now, 0, false);
    let text = row.to_string();
    assert!(
        text.contains("  done  cache 95%") && text.trim_end().ends_with("cache 95%"),
        "{text:?}"
    );
}

#[test]
fn worker_row_zero_cache_is_yellow() {
    let now = Instant::now();
    let d = tmp_dir();
    let mut view = cache_view(now, AgentState::Running, d.path());
    view.agents[0].cache = Some(crate::event::CacheSample {
        hits: 0,
        input: 500,
    });
    let (row, _) = worker_row(&view.agents()[0], 10, 120, now, 0, true);
    assert!(row.to_string().contains("cache 0%"), "{row}");
    let span = row
        .spans
        .iter()
        .find(|s| s.content.contains("cache"))
        .unwrap();
    assert_eq!(span.style.fg, Some(Color::Yellow));
}

#[test]
fn worker_row_without_cache_data_has_no_cache() {
    let now = Instant::now();
    let d = tmp_dir();
    let view = cache_view(now, AgentState::Running, d.path());
    assert!(view.agents()[0].cache.is_none());
    for identity in [true, false] {
        let (row, _) = worker_row(&view.agents()[0], 10, 120, now, 0, identity);
        assert!(!row.to_string().contains("cache "), "{row}");
    }
}

#[test]
fn worker_row_narrow_drops_cache_and_keeps_content() {
    let now = Instant::now();
    let d = tmp_dir();
    let mut view = cache_view(now, AgentState::Running, d.path());
    for identity in [true, false] {
        for width in [20, 30] {
            view.agents[0].cache = None;
            let (plain, _) = worker_row(&view.agents()[0], 10, width, now, 0, identity);
            view.agents[0].cache = Some(crate::event::CacheSample {
                hits: 95,
                input: 100,
            });
            let (with, _) = worker_row(&view.agents()[0], 10, width, now, 0, identity);
            assert!(!with.to_string().contains("cache"), "{with}");
            assert_eq!(plain, with);
        }
    }
}

#[test]
fn running_worker_row_reserves_room_for_cache() {
    let now = Instant::now();
    let d = tmp_dir();
    let mut view = cache_view(now, AgentState::Running, d.path());
    view.agents[0].cache = Some(crate::event::CacheSample {
        hits: 95,
        input: 100,
    });
    let (row, _) = worker_row(&view.agents()[0], 10, 120, now, 0, false);
    let text = row.to_string();
    assert!(text.contains("cache 95%"), "{text:?}");
    assert!(display_width(&text) <= 120);

    // A long status fills the row, so the cache threshold is reachable.
    view.agents[0].watch_note = Some(format!("⊙ {}", "headers_slow ".repeat(12)));

    // Just below the threshold the cache segment is dropped and the row
    // is identical to one without cache data.
    let shows = |view: &mut AgentsView, w: usize, cache: bool| {
        view.agents[0].cache = cache.then_some(crate::event::CacheSample {
            hits: 95,
            input: 100,
        });
        // A wide name column leaves the status little room at w=40.
        worker_row(&view.agents()[0], 20, w, now, 0, false).0
    };
    let first = (40..=120)
        .find(|&w| shows(&mut view, w, true).to_string().contains("cache"))
        .unwrap();
    assert!(first > 40, "cache should not fit at the minimum width");
    let narrow = first - 1;
    let plain = shows(&mut view, narrow, false);
    let with = shows(&mut view, narrow, true);
    assert!(!with.to_string().contains("cache"), "{with}");
    assert!(with.to_string().contains("⊙"), "{with}");
    assert_eq!(plain, with);
    // At the threshold the status is shortened, not dropped.
    let at = shows(&mut view, first, true).to_string();
    assert!(
        at.contains("calls  sta") && at.ends_with("cache 95%"),
        "{at:?}"
    );
    assert!(display_width(&at) <= first);
}

#[test]
fn running_worker_row_long_status_keeps_cache_at_end() {
    let now = Instant::now();
    let d = tmp_dir();
    let mut view = cache_view(now, AgentState::Running, d.path());
    view.agents[0].watch_note = Some(format!("⊙ {}", "headers_slow ".repeat(12)));
    view.agents[0].cache = Some(crate::event::CacheSample {
        hits: 95,
        input: 100,
    });
    for width in [80, 100, 120] {
        let (row, _) = worker_row(&view.agents()[0], 10, width, now, 0, false);
        let text = row.to_string();
        assert!(text.contains("⊙ headers"), "{text:?}");
        assert!(text.ends_with("cache 95%"), "{text:?}");
        assert!(display_width(&text) <= width, "{text:?}");
    }
}

#[test]
fn line_layout_width_80_contains_all_fields() {
    let now = Instant::now();
    let d1 = tmp_dir();
    std::fs::write(
        d1.path().join("brief.md"),
        "---\nid: a\nstate: running\nstarted: x\nparent: none\nlabel: do the thing\n---\nbody\n",
    )
    .unwrap();
    let mut view = AgentsView::new();
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            now,
            d1.path().to_path_buf(),
        )],
        now,
    );
    let line = agent_line(&view.agents()[0], MAX_NAME_WIDTH, 80, now);
    assert!(line.contains("○"));
    assert!(line.contains("do the thing"));
    assert!(display_width(&line) <= 80);
}

#[test]
fn narrow_width_drops_activity_then_description() {
    let now = Instant::now();
    let d1 = tmp_dir();
    std::fs::write(
        d1.path().join("brief.md"),
        "---\nid: a\nstate: running\nstarted: x\nparent: none\nlabel: 读取 src/config and more text here\n---\nbody\n",
    )
    .unwrap();
    let mut view = AgentsView::new();
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            now,
            d1.path().to_path_buf(),
        )],
        now,
    );
    let info = &view.agents()[0];

    let at_50 = agent_line(info, MAX_NAME_WIDTH, 50, now);
    assert!(display_width(&at_50) <= 50);

    let at_30 = agent_line(info, MAX_NAME_WIDTH, 30, now);
    assert!(display_width(&at_30) <= 30);
    assert!(at_30.starts_with("○ 读取"), "{at_30:?}");
}

#[test]
fn cjk_description_never_exceeds_width() {
    let now = Instant::now();
    let d1 = tmp_dir();
    std::fs::write(
        d1.path().join("brief.md"),
        "---\nid: a\nstate: running\nstarted: x\nparent: none\nlabel: 读取 src/config 这是一段很长的中文描述用来测试宽度截断\n---\nbody\n",
    )
    .unwrap();
    let mut view = AgentsView::new();
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            now,
            d1.path().to_path_buf(),
        )],
        now,
    );
    for w in [80usize, 50, 30, 20] {
        let line = agent_line(&view.agents()[0], MAX_NAME_WIDTH, w, now);
        assert!(
            display_width(&line) <= w,
            "width {w}: {line:?} ({})",
            display_width(&line)
        );
    }
}

#[test]
fn short_terminal_requests_identity_rows() {
    let now = Instant::now();
    let mut view = AgentsView::new();
    let d1 = tmp_dir();
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            now,
            d1.path().to_path_buf(),
        )],
        now,
    );
    assert_eq!(strip_height(&view, 14, false), 2);
    assert_eq!(strip_height(&view, 14, true), 2);
}

fn write_transcript_lines(dir: &std::path::Path, calls: &[(&str, &str)]) {
    let mut f = std::fs::File::create(dir.join("transcript.jsonl")).unwrap();
    for (name, arg) in calls {
        let line = serde_json::json!({
            "type": "tool_call",
            "tool_name": name,
            "arguments": {"path": arg},
        });
        writeln!(f, "{line}").unwrap();
    }
}

/// Write raw JSON lines to the transcript.
fn write_raw_transcript(dir: &std::path::Path, lines: &[serde_json::Value]) {
    let mut f = std::fs::File::create(dir.join("transcript.jsonl")).unwrap();
    for line in lines {
        writeln!(f, "{line}").unwrap();
    }
}

fn call(id: &str, path: &str) -> serde_json::Value {
    serde_json::json!({"type": "tool_call", "id": id, "tool_name": "read", "arguments": {"path": path}})
}

fn result(id: &str, err: Option<bool>) -> serde_json::Value {
    let mut v = serde_json::json!({"type": "tool_result", "tool_call_id": id, "tool_name": "read"});
    if let Some(e) = err {
        v["is_error"] = serde_json::json!(e);
    }
    v
}

fn trail(lines: &[serde_json::Value], width: usize) -> (Vec<(String, bool)>, Vec<String>) {
    let now = Instant::now();
    let d = tmp_dir();
    write_raw_transcript(d.path(), lines);
    let mut view = AgentsView::new();
    view.refresh(
        &[entry("a", AgentState::Running, now, d.path().to_path_buf())],
        now,
    );
    let recent = view.agents()[0].recent.clone();
    let marks = expanded_detail_lines(&view, width, now)
        .into_iter()
        .filter(|l| l.starts_with("  ✓ ") || l.starts_with("  ✗ "))
        .collect();
    (recent, marks)
}

#[test]
fn expanded_detail_lists_recent_completed_calls() {
    // ok / error marks; the in-flight call (no result) is not listed.
    let (recent, marks) = trail(
        &[
            call("1", "a.rs"),
            result("1", None),
            call("2", "b.rs"),
            result("2", Some(true)),
            call("3", "c.rs"),
            result("3", Some(false)),
            call("4", "d.rs"),
        ],
        80,
    );
    assert_eq!(
        recent,
        vec![
            ("read a.rs".into(), true),
            ("read b.rs".into(), false),
            ("read c.rs".into(), true)
        ]
    );
    assert_eq!(
        marks,
        vec!["  ✓ read a.rs", "  ✗ read b.rs", "  ✓ read c.rs"]
    );

    // At most 3, oldest first.
    let mut lines = Vec::new();
    for i in 0..6 {
        lines.push(call(&i.to_string(), &format!("f{i}.rs")));
        lines.push(result(&i.to_string(), None));
    }
    let (_, marks) = trail(&lines, 80);
    assert_eq!(
        marks,
        vec!["  ✓ read f3.rs", "  ✓ read f4.rs", "  ✓ read f5.rs"]
    );

    // Nothing completed: nothing listed.
    let (recent, marks) = trail(&[call("1", "a.rs")], 80);
    assert!(recent.is_empty() && marks.is_empty(), "{marks:?}");
    let (recent, marks) = trail(&[], 80);
    assert!(recent.is_empty() && marks.is_empty());

    // Clipped to the width, never splitting a wide character.
    let long = [
        call("1", "很长的文件名很长的文件名很长的文件名.rs"),
        result("1", None),
    ];
    for w in 6..40 {
        let (_, marks) = trail(&long, w);
        assert_eq!(marks.len(), 1, "w={w}");
        assert!(display_width(&marks[0]) <= w, "w={w}: {:?}", marks[0]);
    }
    let (_, marks) = trail(&long, 12);
    assert!(marks[0].ends_with('…'), "{:?}", marks[0]);
}

#[test]
fn activity_keeps_last_three_formatted_entries() {
    let now = Instant::now();
    let d1 = tmp_dir();
    write_transcript_lines(
        d1.path(),
        &[
            ("read", "a.rs"),
            ("read", "b.rs"),
            ("grep", "c.rs"),
            ("read", "d.rs"),
            ("write", "e.rs"),
        ],
    );
    let mut view = AgentsView::new();
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            now,
            d1.path().to_path_buf(),
        )],
        now,
    );
    let info = &view.agents()[0];
    assert_eq!(info.activity.len(), 3);
    assert_eq!(info.activity[0], "grep in c.rs");
    assert_eq!(info.activity[1], "read d.rs");
    assert_eq!(info.activity[2], "write e.rs");
}

#[test]
fn activity_sanitizes_and_bounds_tool_name_from_untrusted_transcript() {
    // CR-01 regression: `tool_name` is attacker/model-influenced text
    // read straight from transcript.jsonl and must be stripped of
    // control characters (T-05-01) and bounded in width.
    let now = Instant::now();
    let d1 = tmp_dir();
    let malicious_name = format!("evil\x1b[31m{}", "x".repeat(100));
    write_transcript_lines(d1.path(), &[(&malicious_name, "a.rs")]);
    let mut view = AgentsView::new();
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            now,
            d1.path().to_path_buf(),
        )],
        now,
    );
    let info = &view.agents()[0];
    assert_eq!(info.activity.len(), 1);
    let line = &info.activity[0];
    assert!(
        !line.contains('\x1b'),
        "escape byte leaked into activity: {line:?}"
    );
    assert!(
        !line.chars().any(|c| c.is_control()),
        "control char leaked: {line:?}"
    );
    assert!(display_width(line) <= 40);
}

#[test]
fn activity_sanitizes_tool_name_with_no_arg() {
    // The label is also safe when no arguments are present.
    let now = Instant::now();
    let d1 = tmp_dir();
    let mut f = std::fs::File::create(d1.path().join("transcript.jsonl")).unwrap();
    let line = serde_json::json!({
        "type": "tool_call",
        "tool_name": format!("bad\x07name{}", "z".repeat(100)),
        "arguments": {},
    });
    writeln!(f, "{line}").unwrap();
    drop(f);
    let mut view = AgentsView::new();
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            now,
            d1.path().to_path_buf(),
        )],
        now,
    );
    let info = &view.agents()[0];
    assert_eq!(info.activity.len(), 1);
    assert!(!info.activity[0].contains('\x07'));
    assert!(display_width(&info.activity[0]) <= 40);
}

#[test]
fn activity_ignores_partial_trailing_line_and_missing_file() {
    let now = Instant::now();
    let d1 = tmp_dir();
    let path = d1.path().join("transcript.jsonl");
    let mut f = std::fs::File::create(&path).unwrap();
    writeln!(
        f,
        r#"{{"type":"tool_call","tool_name":"read","arguments":{{"path":"a.rs"}}}}"#
    )
    .unwrap();
    write!(
        f,
        r#"{{"type":"tool_call","tool_name":"read","arguments":{{"path":"b.rs""#
    )
    .unwrap(); // partial
    drop(f);
    let mut view = AgentsView::new();
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            now,
            d1.path().to_path_buf(),
        )],
        now,
    );
    assert_eq!(view.agents()[0].activity, vec!["read a.rs".to_string()]);

    let d2 = tmp_dir();
    let mut view2 = AgentsView::new();
    view2.refresh(
        &[entry(
            "b",
            AgentState::Running,
            now,
            d2.path().to_path_buf(),
        )],
        now,
    );
    assert!(view2.agents()[0].activity.is_empty());
}

#[test]
fn throttle_skips_reread_without_state_change() {
    let now = Instant::now();
    let d1 = tmp_dir();
    std::fs::write(
        d1.path().join("brief.md"),
        "---\nid: a\nstate: running\nstarted: x\nparent: none\nlabel: original\n---\nbody\n",
    )
    .unwrap();
    let mut view = AgentsView::new();
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            now,
            d1.path().to_path_buf(),
        )],
        now,
    );
    assert_eq!(view.agents()[0].description, "original");

    std::fs::remove_file(d1.path().join("brief.md")).unwrap();
    let later = now + Duration::from_millis(200);
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            now,
            d1.path().to_path_buf(),
        )],
        later,
    );
    assert_eq!(view.agents()[0].description, "original");
}

#[test]
fn draw_is_pure_and_deterministic() {
    let now = Instant::now();
    let mut view = AgentsView::new();
    let d1 = tmp_dir();
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            now,
            d1.path().to_path_buf(),
        )],
        now,
    );
    let opts = StripOpts {
        expanded: false,
        term_rows: 40,
        toggle_key_label: "Ctrl+G".to_string(),
        now,
    };
    let area = Rect::new(0, 0, 40, 4);
    let mut buf1 = Buffer::empty(area);
    let mut buf2 = Buffer::empty(area);
    draw_agents_strip(&mut buf1, area, &view, &opts);
    draw_agents_strip(&mut buf2, area, &view, &opts);
    assert_eq!(buf1, buf2);
}

#[test]
fn agent_line_elapsed_is_pinned_to_opts_now_not_wall_clock() {
    // WR-01 regression: `agent_line`/`draw_agents_strip` must derive the
    // elapsed-seconds column from the caller-supplied `now`, not from a
    // fresh `Instant::now()` call, so output is a pure function of
    // (view, opts) as the module doc promises (UI-04).
    let started = Instant::now();
    let d1 = tmp_dir();
    let mut view = AgentsView::new();
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            started,
            d1.path().to_path_buf(),
        )],
        started,
    );
    let info = &view.agents()[0];

    let now_a = started + Duration::from_secs(5);
    let line_a = agent_line(info, MAX_NAME_WIDTH, 80, now_a);
    let line_a_again = agent_line(info, MAX_NAME_WIDTH, 80, now_a);
    assert_eq!(
        line_a, line_a_again,
        "same `now` must yield identical output"
    );

    let now_b = started + Duration::from_secs(65);
    let line_b = agent_line(info, MAX_NAME_WIDTH, 80, now_b);
    assert_ne!(
        line_a, line_b,
        "different `now` must change the elapsed column"
    );
    assert!(line_a.contains("5s"), "{line_a:?}");
    assert!(line_b.contains("1m05s"), "{line_b:?}");

    // Sleeping real wall-clock time between two calls with the SAME
    // `now` must not change the output (catches direct
    // `Instant::now()` calls inside `agent_line`).
    let before_sleep = agent_line(info, MAX_NAME_WIDTH, 80, now_a);
    std::thread::sleep(Duration::from_millis(20));
    let after_sleep = agent_line(info, MAX_NAME_WIDTH, 80, now_a);
    assert_eq!(before_sleep, after_sleep);
}

#[test]
fn expanded_detail_lines_elapsed_uses_passed_now() {
    let started = Instant::now();
    let d1 = tmp_dir();
    let mut view = AgentsView::new();
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            started,
            d1.path().to_path_buf(),
        )],
        started,
    );

    let now_a = started + Duration::from_secs(10);
    let lines_a = expanded_detail_lines(&view, 80, now_a);
    let now_b = started + Duration::from_secs(70);
    let lines_b = expanded_detail_lines(&view, 80, now_b);
    assert!(lines_a[0].contains("10s"), "{:?}", lines_a[0]);
    assert!(lines_b[0].contains("1m10s"), "{:?}", lines_b[0]);
}

#[test]
fn draw_works_with_nonexistent_dir() {
    let now = Instant::now();
    let mut view = AgentsView::new();
    let missing = PathBuf::from("/nonexistent/path/for/test/agents_strip");
    view.refresh(&[entry("a", AgentState::Running, now, missing)], now);
    let opts = StripOpts {
        expanded: false,
        term_rows: 40,
        toggle_key_label: "Ctrl+G".to_string(),
        now,
    };
    let area = Rect::new(0, 0, 40, 4);
    let mut buf = Buffer::empty(area);
    draw_agents_strip(&mut buf, area, &view, &opts);
}

#[test]
fn expanded_detail_lines_include_report_and_worktree() {
    let now = Instant::now();
    let d1 = tmp_dir();
    std::fs::write(
        d1.path().join("brief.md"),
        "---\nid: a\nstate: done\nstarted: x\nparent: none\nlabel: task\n---\nbody\n",
    )
    .unwrap();
    std::fs::write(
        d1.path().join("report.md"),
        "---\nturns: 3\ntokens: 1200\nworktree: /tmp/wt\nbranch: feature/x\n---\nsummary\n",
    )
    .unwrap();
    let mut view = AgentsView::new();
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            now,
            d1.path().to_path_buf(),
        )],
        now,
    );
    let lines = expanded_detail_lines(&view, 80, now);
    assert!(lines
        .iter()
        .any(|l| l.contains("turns 3") && l.contains("tokens 1200")));
    assert!(lines
        .iter()
        .any(|l| l.contains("worktree /tmp/wt (feature/x)")));
    assert!(lines
        .iter()
        .any(|l| l.contains("report") && l.contains("report.md")));
    assert!(
        !lines.iter().any(|l| l.contains("cache")),
        "no sample, no cache label: {lines:?}"
    );
}

#[test]
fn expanded_detail_lines_show_worker_cache_hit_rate() {
    use crate::agent::brief::{CACHE_LIVE_FILE, CACHE_SAMPLE_FILE};
    let now = Instant::now();
    // Running, no report yet: the live sample gets its own line.
    let d1 = tmp_dir();
    std::fs::write(
        d1.path().join("brief.md"),
        "---\nid: a\nlabel: task\n---\nbody\n",
    )
    .unwrap();
    std::fs::write(
        d1.path().join(CACHE_LIVE_FILE),
        r#"{"hits":0,"input":5086186}"#,
    )
    .unwrap();
    let mut view = AgentsView::new();
    view.refresh(
        &[entry(
            "a",
            AgentState::Running,
            now,
            d1.path().to_path_buf(),
        )],
        now,
    );
    let lines = expanded_detail_lines(&view, 80, now);
    assert!(lines.iter().any(|l| l == "  cache 0%"), "{lines:?}");
    // Finished: the final sample wins and joins the turns/tokens line.
    std::fs::write(
        d1.path().join("report.md"),
        "---\nturns: 3\ntokens: 1200\n---\nsummary\n",
    )
    .unwrap();
    std::fs::write(
        d1.path().join(CACHE_SAMPLE_FILE),
        r#"{"hits":1118848,"input":1175650}"#,
    )
    .unwrap();
    view.refresh(
        &[entry(
            "a",
            AgentState::Completed,
            now,
            d1.path().to_path_buf(),
        )],
        now,
    );
    let lines = expanded_detail_lines(&view, 80, now);
    assert!(
        lines
            .iter()
            .any(|l| l == "  turns 3 · tokens 1200 · cache 95%"),
        "{lines:?}"
    );
}
