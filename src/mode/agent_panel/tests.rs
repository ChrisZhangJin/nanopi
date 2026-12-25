use super::*;

fn entry(dir: &std::path::Path, state: AgentState) -> AgentEntry {
    AgentEntry {
        route: Default::default(),
        id: "a1".into(),
        pid: None,
        transcript_start: None,
        state,
        started: Instant::now(),
        finished: None,
        dir: dir.to_path_buf(),
    }
}

/// An archived brief written the way dispatch writes it: front matter
/// carrying routing, account and model, then the task body.
fn write_brief(dir: &std::path::Path, task: &str) {
    let body = format!(
        "---\nid: a1\nrole: reviewer\nmodel: office/claude-opus-5-5\ntools: read, bash\nstate: running\nstarted: 2026-12-09T17:44:28+08:00\nparent: 20261209-162324-9749ffd6\naccount: office\nroute_source: auto\nroute_reason: Auto: random pick among eligible workers\nroute_policy: Auto\nroute_eligible: 7\n---\n\n# Brief\n\n## Task\n\n{task}\n\n## Role\n\nreviewer\n\n## Tools\n\n- read\n- bash\n\n## Model\n\n(office/claude-opus-5-5)\n\n<!-- nanopi:amendments -->\n"
    );
    std::fs::write(dir.join("brief.md"), body).unwrap();
}

#[test]
fn title_shows_worker_cache_hit_rate() {
    use crate::agent::brief::{CACHE_LIVE_FILE, CACHE_SAMPLE_FILE};
    let dir = tempfile::tempdir().unwrap();
    let mut worker = entry(dir.path(), AgentState::Running);
    let mut v = PanelView::new(&worker, None);
    let now = Instant::now();
    assert!(!title(&v, now).contains("cache"), "{}", title(&v, now));
    std::fs::write(
        dir.path().join(CACHE_LIVE_FILE),
        r#"{"hits":0,"input":5086186}"#,
    )
    .unwrap();
    assert!(v.refresh(Some(&worker)), "a new sample is a visible change");
    assert!(
        title(&v, now).contains(" · cache 0% · running · "),
        "{}",
        title(&v, now)
    );
    std::fs::write(
        dir.path().join(CACHE_SAMPLE_FILE),
        r#"{"hits":1118848,"input":1175650}"#,
    )
    .unwrap();
    worker.state = AgentState::Completed;
    v.refresh(Some(&worker));
    assert!(
        title(&v, now).contains(" · cache 95% · "),
        "{}",
        title(&v, now)
    );
}

/// Cycle tabs until `target` is shown (the panel now opens on `Brief`).
fn to_tab(v: &mut PanelView, target: Tab) {
    for _ in 0..=5 {
        if v.tab() == target {
            return;
        }
        v.switch_tab();
    }
    panic!("tab {target:?} is not in the cycle");
}

fn draw_text(v: &PanelView, area: Rect) -> String {
    let mut buf = Buffer::empty(area);
    draw_panel(&mut buf, area, v, Instant::now(), &ctx());
    text(&buf, area)
}

/// A `brief_lines` / `model_calls::lines` result as plain text.
fn card_text(lines: &[CardLine]) -> String {
    lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn text(buf: &Buffer, area: Rect) -> String {
    let mut s = String::new();
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            s.push_str(buf[(x, y)].symbol());
        }
        s.push('\n');
    }
    s
}

/// Finding 8: the tabs do no file I/O on the 120 ms UI tick.
/// Ticks inside the check interval touch nothing; a check with an
/// unchanged stamp does not rebuild (no journal/transcript read); only a
/// changed journal starts a rebuild.
#[test]
fn timeline_tab_ticks_do_no_reads_until_the_stamp_changes() {
    use crate::agent::worker_timeline as tl;
    use std::sync::atomic::Ordering::Relaxed;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("transcript.jsonl"), "").unwrap();
    let writer = tl::TimelineWriter::for_dir(dir.path());
    let dispatch = writer.begin_run();
    assert!(writer.flush());

    let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    let loads = v.timeline.loads.clone();
    let checks = v.timeline.stats.clone();
    assert_eq!(
        v.tab(),
        Tab::Workflow,
        "the panel opens on the workflow log"
    );
    assert_eq!(
        loads.load(Relaxed),
        1,
        "the work log is built once when opened"
    );
    v.switch_tab(); // → requests
    assert_eq!(loads.load(Relaxed), 2, "the per-request page is built once");
    v.switch_tab(); // → brief
    assert_eq!(v.tab(), Tab::Brief);
    assert_eq!(
        loads.load(Relaxed),
        3,
        "the brief is built once when opened"
    );
    v.switch_tab(); // → timeline
    assert_eq!(v.tab(), Tab::Timeline);
    assert_eq!(
        loads.load(Relaxed),
        4,
        "the timeline is built once when opened"
    );
    let checked = checks.load(Relaxed);

    // Many UI ticks inside one check interval: no metadata, no read.
    let t0 = v.timeline.checked.unwrap();
    for i in 1..8 {
        v.refresh_timeline(t0 + std::time::Duration::from_millis(120 * i));
    }
    assert_eq!(
        checks.load(Relaxed),
        checked,
        "no stamp check inside the interval"
    );
    assert_eq!(loads.load(Relaxed), 4, "no rebuild");

    // A check after the interval with the journal unchanged: stamp only.
    v.refresh_timeline(t0 + TIMELINE_CHECK);
    assert_eq!(checks.load(Relaxed), checked + 1);
    assert_eq!(loads.load(Relaxed), 4, "unchanged stamp: nothing is read");

    // The journal grows: the next check rebuilds once.
    writer.end_run(dispatch, tl::Outcome::Ok);
    assert!(writer.flush());
    v.refresh_timeline(t0 + TIMELINE_CHECK * 2);
    assert_eq!(loads.load(Relaxed), 5, "a changed journal rebuilds");
    v.refresh_timeline(t0 + TIMELINE_CHECK * 3);
    assert_eq!(loads.load(Relaxed), 5);
}

/// Finding 8 inside a runtime: the rebuild runs on the blocking pool and
/// its lines are picked up by a later tick.
#[tokio::test(flavor = "multi_thread")]
async fn timeline_tab_builds_off_the_ui_thread() {
    use crate::agent::worker_timeline as tl;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("transcript.jsonl"), "").unwrap();
    let writer = tl::TimelineWriter::for_dir(dir.path());
    let d = writer.begin_run();
    writer.end_run(d, tl::Outcome::Ok);
    assert!(writer.flush());
    let mut v = PanelView::new(&entry(dir.path(), AgentState::Completed), None);
    to_tab(&mut v, Tab::Timeline);
    assert_eq!(v.tab(), Tab::Timeline);
    assert!(
        v.timeline.pending.is_some(),
        "the build was handed to the blocking pool"
    );
    // Ticks keep coming while the build runs; one of them collects it.
    // Generous budget: the blocking pool is shared with a loaded suite.
    let mut collected = false;
    for _ in 0..1000 {
        if v.refresh(None) {
            collected = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(collected, "the finished build is collected on a tick");
    assert!(
        v.lines
            .iter()
            .any(|l| l.text.contains("where the time went")),
        "{:?}",
        v.lines.iter().map(|l| &l.text).collect::<Vec<_>>()
    );
}

/// Decision 11: every view is a tab of this panel, not a second view.
/// It opens on the work log; one `Tab` reaches this agent's per-request
/// page, then the brief, the timeline, and back round to the work log.
/// Each tab reads the agent directory, so it works for a finished agent
/// whose archive was reopened.
#[test]
fn panel_switches_between_the_activity_and_timeline_tabs() {
    use crate::agent::worker_timeline as tl;
    let dir = tempfile::tempdir().unwrap();
    let body: String = (0..3)
        .map(|i| {
            serde_json::json!({"type":"message","id":"m","timestamp":"t","role":"assistant","content":format!("step {i}")})
                .to_string()
                + "\n"
        })
        .collect();
    std::fs::write(dir.path().join("transcript.jsonl"), body).unwrap();
    write_brief(dir.path(), "reconcile the timeline fixture");
    std::fs::write(
        dir.path().join("plan.json"),
        r#"{"v":2,"goals":[{"goal":"fixture goal","acceptance":"fixture accepted"}],"steps":[{"text":"write the fixture","goal":1},{"text":"check the tabs","goal":1}]}"#,
    )
    .unwrap();

    // A finished dispatch, written the way the hooks write it.
    let writer = tl::TimelineWriter::for_dir(dir.path());
    let dispatch = writer.begin_run();
    let ids = tl::Ids::new().with_dispatch(dispatch).with_tool_call(1, 1);
    let tool = writer.span(tl::Phase::Tool, ids, Some(tl::ToolKind::Bash));
    std::thread::sleep(std::time::Duration::from_millis(3));
    tool.end(
        tl::Outcome::Ok,
        tl::Fields {
            out_bytes: Some(2048),
            ..tl::Fields::default()
        },
    );
    writer.end_run(dispatch, tl::Outcome::Ok);
    assert!(writer.flush());

    let mut v = PanelView::new(&entry(dir.path(), AgentState::Completed), None);
    let area = Rect::new(0, 0, 100, 20);

    // The default view: this agent's work log.
    assert_eq!(v.tab(), Tab::Workflow, "the panel opens on the work log");

    // First Tab from the work log: this agent's own per-request page.
    assert_eq!(v.switch_tab(), Tab::ModelCalls);
    let calls = draw_text(&v, area);
    assert!(
        calls.contains("model requests") && calls.contains("no provider requests recorded"),
        "{calls}"
    );
    assert!(calls.contains("Tab: requests"), "{calls}");
    assert!(
        !calls.contains("reconcile the timeline fixture"),
        "the brief is not shown here: {calls}"
    );

    // ... then the dispatch brief.
    assert_eq!(v.switch_tab(), Tab::Brief);
    let brief = draw_text(&v, area);
    assert!(
        brief.contains("reconcile the timeline fixture") && brief.contains("1. write the fixture"),
        "{brief}"
    );
    assert!(brief.contains("Tab: brief"), "{brief}");

    assert_eq!(v.switch_tab(), Tab::Timeline);
    let tall = Rect::new(0, 0, 100, 30);
    let timeline = draw_text(&v, tall);
    assert!(timeline.contains("where the time went"), "{timeline}");
    assert!(timeline.contains("reconciled"), "{timeline}");
    assert!(timeline.contains("tools"), "{timeline}");
    assert!(timeline.contains("Tab: timeline"), "{timeline}");
    assert!(
        !timeline.contains("step 2"),
        "the transcript is not shown here: {timeline}"
    );
    // One timeline page (T3-2): longest spans are always there, the
    // drill-down (counts, call/batch numbers) only on demand (`d`).
    assert!(
        timeline.contains("longest spans") && timeline.contains("bash #1"),
        "{timeline}"
    );
    assert!(!timeline.contains("counts"), "{timeline}");
    assert!(v.toggle_timeline_detail());
    let timeline = draw_text(&v, tall);
    assert!(timeline.contains("counts"), "{timeline}");
    assert!(!v.toggle_timeline_detail());

    // ... the old dialog view is now this agent's workflow log: the
    // transcript's replies, newest last.
    assert_eq!(v.switch_tab(), Tab::Workflow);
    let workflow = draw_text(&v, area);
    assert!(
        workflow.contains("step 2") && workflow.contains("Tab: workflow"),
        "{workflow}"
    );

    // ... and the cycle wraps: the brief is one page past the work log.
    assert_eq!(v.switch_tab(), Tab::ModelCalls);
    assert_eq!(v.switch_tab(), Tab::Brief);
    assert!(draw_text(&v, area).contains("reconcile the timeline fixture"));
}

#[test]
fn panel_follows_the_transcript_and_says_it_is_read_only() {
    use std::sync::atomic::Ordering::Relaxed;
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("transcript.jsonl");
    std::fs::write(&t, "").unwrap();
    let mut v = PanelView::new(
        &entry(dir.path(), AgentState::Running),
        Some("migrate".into()),
    );
    let area = Rect::new(0, 0, 50, 8);
    // The default view is the workflow log; with no journal it says so
    // instead of inventing activity. The title still names the agent.
    let s = draw_text(&v, area);
    assert!(
        s.contains("a1 migrate") && s.contains("running") && s.contains("read-only"),
        "{s}"
    );
    assert!(s.contains("Tab: workflow"), "{s}");
    assert!(s.contains("no activity recorded yet"), "{s}");

    // The brief tab is where a missing archive says so.
    to_tab(&mut v, Tab::Brief);
    let s = draw_text(&v, area);
    assert!(s.contains("no archived brief.md"), "{s}");
    assert!(s.contains("Tab: brief"), "{s}");
    to_tab(&mut v, Tab::Workflow);

    // The agent writes more; the next stamp check shows the newest lines.
    let mut body = String::new();
    for i in 0..30 {
        body.push_str(&serde_json::json!({"type":"message","id":"m","timestamp":"t","role":"assistant","content":format!("step {i}")}).to_string());
        body.push('\n');
    }
    std::fs::write(&t, body).unwrap();
    let loads = v.timeline.loads.load(Relaxed);
    assert!(
        v.refresh_timeline(Instant::now() + std::time::Duration::from_secs(2)),
        "the grown transcript rebuilds"
    );
    assert_eq!(v.timeline.loads.load(Relaxed), loads + 1);
    assert!(
        !v.refresh_timeline(Instant::now() + std::time::Duration::from_secs(4)),
        "unchanged file is not re-read"
    );
    assert_eq!(v.timeline.loads.load(Relaxed), loads + 1);

    // The workflow log opens at its heading: go to the live tail first.
    v.scroll_to_bottom();
    let mut buf = Buffer::empty(area);
    draw_panel(&mut buf, area, &v, Instant::now(), &ctx());
    let s = text(&buf, area);
    assert!(s.contains("step 29") && !s.contains("step 0 "), "{s}");
    // PgUp shows older lines; PgDn returns to the live tail.
    v.scroll(1);
    let mut buf = Buffer::empty(area);
    draw_panel(&mut buf, area, &v, Instant::now(), &ctx());
    assert!(!text(&buf, area).contains("step 29"));
    v.scroll(-5);
    assert_eq!(v.rows_up(), 0);
}

#[test]
fn held_lines_are_released_once_and_recorded_for_the_left_pane() {
    let _g = crate::test_lock();
    let _ = release();
    assert!(
        !record(&Line::from("before"), None),
        "not held: written now"
    );
    hold();
    assert!(
        record(&Line::from("while open"), None),
        "held while the panel is open"
    );
    let out = release();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].spans[0].0, "while open");
    assert!(release().is_empty());
    let recent: Vec<String> = recent(2)
        .into_iter()
        .map(|r| r.spans[0].0.clone())
        .collect();
    assert_eq!(recent, ["before", "while open"]);
}

fn write_steps(t: &std::path::Path, n: usize) {
    let mut body = String::new();
    for i in 0..n {
        body.push_str(&serde_json::json!({"type":"message","id":"m","timestamp":"t","role":"assistant","content":format!("step {i}")}).to_string());
        body.push('\n');
    }
    std::fs::write(t, body).unwrap();
}

// ── regression fixtures for the redesigned default tab ─────────────

/// Fixture (a): the default workflow view. A plan with one submitted
/// step, a real RFC3339 clock and an open provider request: the header
/// names the agent, counts submitted steps and the current phase; the
/// step list ticks the finished step, highlights the current one and
/// leaves the rest planned; the activity log correlates the transcript
/// reply to `request #1` by wall clock (never by a guessed order).
#[test]
fn workflow_default_shows_plan_steps_and_a_correlated_request() {
    use crate::agent::worker_timeline as tl;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    std::fs::write(
        path.join("plan.json"),
        r#"{"v":2,"goals":[{"goal":"write the fixture","acceptance":"fixture accepted"}],"steps":[{"text":"prepare files","goal":1},{"text":"render the panel","goal":1},{"text":"verify the result","goal":1}]}"#,
    )
    .unwrap();
    std::fs::create_dir(path.join("steps")).unwrap();
    std::fs::write(
        path.join("steps/01.md"),
        "# Step 1\n\nCompleted: 2026-12-21T12:00:00+08:00\n\n## Summary\n\nprepared the files\n",
    )
    .unwrap();

    // Realistic wall clock (unix ms) so the reply inside the request's
    // window correlates to #1. Both the journal and the transcript use
    // the same clock — never the string "t". Write the journal by hand
    // so its `at` matches the transcript stamp exactly.
    let start = 1_800_000_000_000u64;
    let proc = tl::Id::random();
    let ids = tl::Ids::new().with_request(1, 0);
    let begin = tl::TimelineLine::new(tl::Kind::Begin, proc, 0, 0)
        .span(1, tl::Phase::Request)
        .ids(ids)
        .at(start);
    let journal = format!("{}\n", serde_json::to_string(&begin).unwrap());
    std::fs::write(path.join(tl::FILE), journal).unwrap();
    let reply_at = chrono::DateTime::from_timestamp_millis((start + 1_000) as i64)
        .unwrap()
        .to_rfc3339();
    std::fs::write(
        path.join("transcript.jsonl"),
        serde_json::json!({"type":"message","id":"m","timestamp":reply_at,"role":"assistant","content":"the reply for request one"}).to_string() + "\n",
    )
    .unwrap();

    let v = PanelView::new(&entry(path, AgentState::Running), Some("Newton".into()));
    assert_eq!(
        v.tab(),
        Tab::Workflow,
        "the panel opens on the workflow log"
    );
    let s = card_text(&v.lines);
    assert!(s.contains("a1 · steps 1/3 submitted"), "{s}");
    assert!(s.contains("waiting on model response"), "{s}");
    assert!(s.contains("✓ 1. prepare files"), "{s}");
    assert!(s.contains("▶ 2. render the panel"), "{s}");
    assert!(s.contains("○ 3. verify the result"), "{s}");
    assert!(s.contains("request #1 · in progress"), "{s}");
    assert!(
        s.contains("reply · request #1 · the reply for request one · Reconstructed from session"),
        "{s}"
    );
    // The clock of the submitted step comes from the RFC3339 header,
    // shown in the viewer's zone (CI runs in UTC, not the header's +08:00).
    let done_at = chrono::DateTime::parse_from_rfc3339("2026-12-21T12:00:00+08:00")
        .unwrap()
        .with_timezone(&chrono::Local)
        .format("%m-%d %H:%M:%S");
    assert!(
        s.contains(&format!("✓ 1. prepare files · {done_at}")),
        "{s}"
    );
}

/// Fixture (b): the request overview must not manufacture a duration or
/// a baseline. An open row on a still-running worker reads "In progress"
/// with an unrecorded end ("—") and a live marker; the median line only
/// appears once at least three completed requests exist.
#[test]
fn request_overview_protects_unknown_durations_and_baseline() {
    use crate::agent::worker_timeline as tl;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    std::fs::write(path.join("transcript.jsonl"), "").unwrap();
    let writer = tl::TimelineWriter::for_dir(path);
    let dispatch = writer.begin_run();

    // Two completed requests: no baseline yet.
    for req in 1..=2u32 {
        let span = writer.span(
            tl::Phase::Request,
            tl::Ids::new().with_dispatch(dispatch).with_request(req, 0),
            None,
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
        span.end(tl::Outcome::Ok, tl::Fields::default());
    }
    let mut v = PanelView::new(&entry(path, AgentState::Running), None);
    assert_eq!(v.switch_tab(), Tab::ModelCalls);
    let s = card_text(&v.lines);
    assert!(
        s.contains("recent completed: fewer than 3 completed requests (n=2) — no baseline"),
        "{s}"
    );

    // A third completed request with a 1..5 s duration spread makes the
    // baseline a real median of the last five (3.0s here).
    for (i, ms) in [1_000u64, 2_000, 3_000, 4_000, 5_000]
        .into_iter()
        .enumerate()
    {
        let req = 3 + i as u32 + 1;
        let mut j = Vec::new();
        let ids = tl::Ids::new().with_dispatch(dispatch).with_request(req, 0);
        let start_at = 1_800_000_100_000 + (req as u64) * 10_000;
        let proc = tl::Id::random();
        let begin = tl::TimelineLine::new(tl::Kind::Begin, proc, 0, 0)
            .span(1, tl::Phase::Request)
            .ids(ids)
            .at(start_at);
        j.push(begin);
        let mut end = tl::TimelineLine::new(tl::Kind::End, proc, 1, ms)
            .span(1, tl::Phase::Request)
            .ids(ids)
            .outcome(tl::Outcome::Ok)
            .from_mono(0);
        end.at = start_at + ms;
        j.push(end);
        let body = j
            .iter()
            .map(|l| serde_json::to_string(l).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let mut existing = std::fs::read_to_string(path.join(tl::FILE)).unwrap_or_default();
        existing.push_str(&body);
        std::fs::write(path.join(tl::FILE), existing).unwrap();
    }

    // An open request: no end, no duration, live marker on a running
    // worker. Never "in flight" as a fabricated fact.
    let open = writer.span(
        tl::Phase::Request,
        tl::Ids::new().with_dispatch(dispatch).with_request(99, 0),
        None,
    );
    std::mem::forget(open);
    assert!(writer.flush());

    let mut v = PanelView::new(&entry(path, AgentState::Running), None);
    assert_eq!(v.switch_tab(), Tab::ModelCalls);
    let s = card_text(&v.lines);
    assert!(s.contains("recent completed: 3.0s (n=5)"), "{s}");
    assert!(
        s.contains("In progress"),
        "the open row names its real status: {s}"
    );
    assert!(
        s.contains('\u{2}'),
        "a live marker is built for the open row: {s}"
    );
    // The open row's end column is "—" (never a clock or a zero).
    let open_row = s.lines().find(|l| l.contains("In progress")).unwrap();
    assert!(
        open_row.contains(" · — ·") && open_row.contains("live="),
        "open row: {open_row}"
    );
    for line in s.lines() {
        if line.contains("In progress") {
            assert!(!line.contains("total 0"), "no fabricated zero: {line}");
        }
    }
}

/// PgUp stops at the top of the workflow log, and the counter does not
/// keep growing past it.
#[test]
fn scrolling_up_is_capped_at_the_top() {
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("transcript.jsonl");
    // The log lists the newest replies (15 written, the newest 8 shown);
    // each reply wraps to two rows at this width.
    write_steps(&t, 15);
    let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    to_tab(&mut v, Tab::Workflow);
    // 8 rows minus 2 borders and the tab bar = 5 visible.
    let area = Rect::new(0, 0, 50, 8);
    // The workflow tab opens at its heading, so the first draw already
    // sits at the capped top.
    draw_panel(&mut Buffer::empty(area), area, &v, Instant::now(), &ctx());
    let capped = v.rows_up();
    assert!(capped > 0, "the first draw is capped at the top");
    let mut buf = Buffer::empty(area);
    draw_panel(&mut buf, area, &v, Instant::now(), &ctx());
    let top = text(&buf, area);
    assert!(
        top.contains("step 7"),
        "the top of the reply window is reachable: {top}"
    );
    assert!(
        top.contains("workflow"),
        "the tab bar names the view: {top}"
    );
    v.scroll(-1);
    assert_eq!(v.rows_up(), capped - 5, "one PgDn moves one page (5 rows)");
}

/// While scrolled up, new output from the agent does not move the view.
#[test]
fn scrolled_view_stays_put_while_the_agent_writes() {
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("transcript.jsonl");
    write_steps(&t, 30);
    let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    to_tab(&mut v, Tab::Workflow);
    let area = Rect::new(0, 0, 50, 8);
    // The log opens at its heading; go to the live tail first, then up
    // one page so the growth lands below the anchored window.
    v.scroll_to_bottom();
    draw_panel(&mut Buffer::empty(area), area, &v, Instant::now(), &ctx());
    v.scroll(1);
    let mut before = Buffer::empty(area);
    draw_panel(&mut before, area, &v, Instant::now(), &ctx());
    let before = text(&before, area);
    write_steps(&t, 45);
    assert!(
        v.refresh_timeline(Instant::now() + std::time::Duration::from_secs(2)),
        "the grown transcript rebuilds"
    );
    let mut after = Buffer::empty(area);
    draw_panel(&mut after, area, &v, Instant::now(), &ctx());
    let inner = Rect::new(1, 1, 48, 6);
    let after = text(&after, inner);
    // While scrolled up, growth below the anchored window must not move
    // the view. The window's first row is stable; its last row can be a
    // wrapped fragment whose continuation shifts when the workflow
    // header grows, so the anchor is asserted on complete reply lines.
    let reply_lines = |s: &str| -> Vec<String> {
        s.lines()
            .filter(|l| l.contains("Reconstructed from session"))
            .map(str::to_string)
            .collect()
    };
    assert_eq!(reply_lines(&before), reply_lines(&after));
    // Back at the bottom it follows the tail again.
    v.scroll(-1);
    let mut live = Buffer::empty(area);
    draw_panel(&mut live, area, &v, Instant::now(), &ctx());
    assert!(text(&live, inner).contains("step 44"));
}

#[test]
fn split_does_not_overflow_on_very_wide_terminals() {
    let (l, r) = split(Rect::new(0, 0, 2000, 10));
    assert_eq!(l.width + r.width, 2000);
    assert_eq!(r.width, 900);
}

// ── the dispatch brief tab ─────────────────────────────────────────

/// The default view shows the routing decision but not unrelated front matter.
#[test]
fn default_tab_shows_routing_before_the_task_and_plan() {
    let dir = tempfile::tempdir().unwrap();
    write_brief(dir.path(), "Fix the parser\nand add a regression test");
    std::fs::write(
        dir.path().join("plan.json"),
        r#"{"v":2,"goals":[{"goal":"fixture goal","acceptance":"fixture accepted"}],"steps":[{"text":"read the parser","goal":1},{"text":"fix it","goal":1},{"text":"run the tests","goal":1}],"estimated_calls":{"min":5,"max":10}}"#,
    )
    .unwrap();

    let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    // Workflow is the default tab; this test is about the dispatch
    // brief, so it shows the brief first.
    v.show_tab(Tab::Brief);
    assert_eq!(v.tab(), Tab::Brief, "the dispatch brief is one Tab away");
    let small = Rect::new(0, 0, 50, 8);
    assert!(draw_text(&v, small).contains("Routing"));
    v.scroll_to_bottom();
    assert!(!draw_text(&v, small).contains("Routing"));
    v.scroll_to_top();
    let s = draw_text(&v, Rect::new(0, 0, 90, 30));
    assert!(
        s.find("Routing").unwrap() < s.find("task as dispatched").unwrap(),
        "{s}"
    );
    for field in [
        "Selected model: office/claude-opus-5-5 · account: office",
        "Policy: Auto",
        "Eligible candidates: 7 (qualified models incl. the selected one; not requests)",
        "Router's note (as recorded): Auto: random pick among eligible workers",
        "Candidate comparison: not recorded in this archive",
    ] {
        assert!(s.contains(field), "{field} missing: {s}");
    }
    assert!(
        s.contains("dispatch brief") && s.contains("task as dispatched"),
        "{s}"
    );
    assert!(
        s.contains("Fix the parser") && s.contains("and add a regression test"),
        "{s}"
    );
    assert!(
        s.contains("1. read the parser") && s.contains("3. run the tests"),
        "{s}"
    );
    assert!(s.contains("estimated 5–10 request(s)"), "{s}");
    for internal in [
        "route_reason",
        "route_policy",
        "source: auto",
        "20261209-162324-9749ffd6",
        "reviewer",
        "read, bash",
    ] {
        assert!(
            !s.contains(internal),
            "{internal} leaked into the panel: {s}"
        );
    }
}

#[test]
fn brief_tab_lists_model_transfers() {
    let dir = tempfile::tempdir().unwrap();
    write_brief(dir.path(), "task");
    let record = serde_json::json!({"from_account": "alpha", "from_model": "small", "from_base_url": "",
        "to_account": "beta", "to_model": "large", "to_base_url": "", "reason": "capability", "at": "now"});
    std::fs::write(
        dir.path().join("tools.json"),
        serde_json::json!({"transfers": [record]}).to_string(),
    )
    .unwrap();
    let mut view = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    view.show_tab(Tab::Brief);
    let shown = draw_text(&view, Rect::new(0, 0, 120, 30));
    assert!(
        shown.contains("Transferred: alpha/small → beta/large (capability)"),
        "{shown}"
    );
}

#[test]
fn brief_routing_evidence_fits_wide_and_narrow_without_claiming_overtake() {
    let dir = tempfile::tempdir().unwrap();
    write_brief(dir.path(), "dispatch fixture");
    // New-shape evidence: the scored columns route_candidates_json writes.
    let meta = serde_json::json!({
        "chosen": "team/winner", "task_tag": "coding", "scored_count": 5,
        "candidates": [
            {"id":"team/winner", "selected":true, "preferred":true,
             "mean":0.8, "n":8, "layer":"account/model/difficulty",
             "utility":-0.42, "est_cost":0.0125, "latency_1h":2300, "latency_7d":1500,
             "cost_penalty":1.5, "time_penalty":0.0, "net_penalty":0.5, "pressure":0.25},
            {"id":"acct/match", "preferred":true, "mean":0.55, "n":5},
            {"id":"acct/challenge", "preferred":false, "mean":0.65, "n":0,
             "utility":-1.25, "time_penalty":1.0},
            // No fields at all: every measured column reads "—".
            {"id":"acct/unknown"}
        ]
    });
    let path = dir.path().join(crate::agent::brief::ROUTE_META_FILE);
    std::fs::write(&path, meta.to_string()).unwrap();
    let view = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    // The routing evidence lives on the brief tab; the default view is
    // the workflow log.
    let mut view = view;
    view.show_tab(Tab::Brief);
    let wide = draw_text(&view, Rect::new(0, 0, 220, 45));
    for (first, columns) in [
        ("Candidate", ROUTE_COLUMNS.as_slice()),
        ("Model", COST_COLUMNS.as_slice()),
    ] {
        for column in columns {
            assert!(
                wide.lines()
                    .any(|l| l.contains(first) && l.contains("│") && l.contains(column)),
                "{column} missing: {wide}"
            );
        }
    }
    assert!(wide.contains("team/winner [Selected]"), "{wide}");
    // Measured cells: cost, latency, penalty breakdown, tag, score; the
    // bare candidate shows "—" in every measured column, never a guess.
    for cell in [
        "0.800 n=8 a/m/d",
        "$0.0125",
        "2300ms/1500ms",
        "cost 1.50+net 0.50+load 0.25",
        "-0.420",
    ] {
        assert!(wide.contains(cell), "missing {cell}: {wide}");
    }
    let narrow = draw_text(&view, Rect::new(0, 0, 46, 60));
    // 46 columns wrap long values, so assert wrap-safe fragments.
    for shown in [
        "Selected: team/winner",
        "Candidates (4/5 scored shown)",
        "Success: 0.800 n=8 a/m/d",
        "Est. cost: $0.0125",
        "Latency 1h/7d: 2300ms/1500ms",
        "Penalty: cost 1.50+net",
        "0.50+load 0.25",
        "Utility: -0.420",
        "Success: prior 0.650",
        "Penalty: time 1.00",
        "Tag match: yes",
        "Tag match: no",
        "Success: 0.550 n=5 —",
        "Success: —",
        "Est. cost: —",
        "Latency 1h/7d: —",
        "Penalty: —",
        "Utility: —",
        "Selected model: office/claude-opus-5-5",
        "Eligible candidates: 7",
    ] {
        assert!(narrow.contains(shown), "missing {shown}: {narrow}");
    }
    assert!(
        !narrow.contains("Candidate comparison: not recorded"),
        "{narrow}"
    );
    for note in [
        "not a measured ratio",
        "(not retries or tokens)",
        "\"prior\" = the default guess used while n is 0",
    ] {
        assert!(wide.contains(note), "missing {note}: {wide}");
    }
    assert!(!narrow.contains("acct/challenge [Selected]"));
    // The Tag column only repeats the row's identity, so the narrow
    // fallback hides it while it is empty (HIDE_EMPTY) — unlike the
    // measured columns, which always show, even as "—".
    assert!(narrow.contains("acct/unknown"), "{narrow}");
    assert!(!narrow.contains("Tag match: —"), "{narrow}");

    let brief_path = dir.path().join("brief.md");
    let brief = std::fs::read_to_string(&brief_path).unwrap();
    let brief =
        crate::agent::brief::upsert_front_matter_field(&brief, "route_attempt", "2").unwrap();
    std::fs::write(&brief_path, brief).unwrap();
    assert!(card_text(&brief_lines(dir.path(), true)).contains("Initially selected: team/winner"));
    std::fs::write(&path, "{").unwrap();
    let unreadable = card_text(&brief_lines(dir.path(), true));
    assert!(unreadable.contains("archived routing evidence unreadable"));
    assert!(unreadable.contains("dispatch fixture"));
    assert!(!unreadable.contains("Qualified comparisons"));
}

#[test]
fn routing_panel_shows_all_seven_scored_candidates() {
    let dir = tempfile::tempdir().unwrap();
    write_brief(dir.path(), "dispatch fixture");
    let candidates: Vec<_> = (0..7)
        .map(|i| serde_json::json!({"id": format!("worker-{i}"), "preferred": i % 2 == 0}))
        .collect();
    let meta = serde_json::json!({
        "chosen": "worker-6", "task_tag": "coding", "scored_count": 7,
        "candidates": candidates,
    });
    std::fs::write(
        dir.path().join(crate::agent::brief::ROUTE_META_FILE),
        meta.to_string(),
    )
    .unwrap();
    for width in [46, 150] {
        let mut view = PanelView::new(&entry(dir.path(), AgentState::Running), None);
        view.show_tab(Tab::Brief);
        let rendered = draw_text(&view, Rect::new(0, 0, width, 120));
        let mut previous = 0;
        for i in 0..7 {
            let id = format!("worker-{i}");
            let position = rendered
                .find(&id)
                .unwrap_or_else(|| panic!("missing {id}: {rendered}"));
            if i < 6 {
                assert!(position >= previous, "{rendered}");
                previous = position;
            }
        }
        assert!(rendered.contains("worker-6 [Selected]"), "{rendered}");
        assert!(!rendered.contains("scored shown"), "{rendered}");
        assert!(rendered.contains("Tag match"), "{rendered}");
    }
    assert!(split_tag_line("    Tag match: yes").is_none());
}

/// An old archive that predates the scored table: it carries only the
/// success estimate (and possibly stale tag/comparison keys). It must
/// render "—" for the new columns instead of panicking or inventing data.
#[test]
fn legacy_routing_evidence_shows_dashes_for_new_columns() {
    let dir = tempfile::tempdir().unwrap();
    write_brief(dir.path(), "dispatch fixture");
    let meta = serde_json::json!({
        "chosen": "team/winner", "task_tag": "coding", "scored_count": 3,
        "candidates": [
            {"id":"team/winner", "selected":true, "preferred":true, "mean":0.8, "n":8,
             "layer":"account/model/difficulty", "tag_evidence":{"mean":0.9,"n":4},
             "comparisons":[{"tag":"coding", "challenger":"team/winner", "matched":"acct/match",
                "difference":0.2, "margin":0.15, "min_samples":3}]},
            {"id":"acct/match", "preferred":false, "mean":0.55, "n":5}
        ]
    });
    let path = dir.path().join(crate::agent::brief::ROUTE_META_FILE);
    std::fs::write(&path, meta.to_string()).unwrap();
    // card_text shows the raw 7-column rows (Candidate | Success | Est.
    // cost | Latency | Penalty | Tag | Score); the "Label: value" form
    // only appears in the narrow draw. Assert the raw cells here.
    let text = card_text(&brief_lines(dir.path(), true));
    for shown in [
        "1\tteam/winner [Selected]\t0.800 n=8 a/m/d\t—\t—\t—\tyes",
        "2\tacct/match\t0.550 n=5 —\t—\t—\t—\tno",
        "1\twinner\t—\t—\t—\t—",
    ] {
        assert!(text.contains(shown), "missing {shown}: {text}");
    }
    // Residue of the removed views: never rendered again.
    assert!(
        !text.contains("Qualified comparisons")
            && !text.contains("Tag mean")
            && !text.contains("Threshold")
            && !text.contains("Challenger")
            && !text.contains("Draw"),
        "{text}"
    );
    // The stale keys stay buried: no value from tag_evidence or
    // comparisons can leak into any column (redaction would show 0.9).
    assert!(!text.contains("0.900"), "{text}");
}

/// `cost_known: false` (a candidate with no price and no cost score)
/// renders "unknown" in the Est. cost cell; a null est_cost without the
/// marker — an old archive — keeps reading "—", never a guess.
#[test]
fn unknown_cost_renders_unknown_only_behind_the_marker() {
    let dir = tempfile::tempdir().unwrap();
    write_brief(dir.path(), "dispatch fixture");
    let meta = serde_json::json!({
        "chosen": "team/winner", "scored_count": 2,
        "candidates": [
            {"id":"team/winner", "selected":true, "mean":0.8, "n":8,
             "est_cost":null, "cost_known":false},
            {"id":"acct/legacy", "mean":0.6, "n":3}
        ]
    });
    let path = dir.path().join(crate::agent::brief::ROUTE_META_FILE);
    std::fs::write(&path, meta.to_string()).unwrap();
    let text = card_text(&brief_lines(dir.path(), true));
    assert!(text.contains("1\twinner\tunknown\t"), "{text}");
    assert!(
        text.contains("2\tlegacy\t—\t"),
        "a null without the marker stays a dash: {text}"
    );
    // The narrow draw shows the same values per column (on the brief
    // tab; the panel's default view is the workflow log).
    let mut view = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    view.show_tab(Tab::Brief);
    let narrow = draw_text(&view, Rect::new(0, 0, 46, 60));
    assert!(narrow.contains("Est. cost: unknown"), "{narrow}");
    assert!(narrow.contains("Est. cost: —"), "{narrow}");
}

/// Nanopi-generated routing fields (chosen id, task tag, candidate id,
/// layer) are sanitized for terminal safety but never secret-redacted:
/// a 32+ character model id is not a free-text secret and must render
/// in full. Task text still goes through redact (brief_line).
#[test]
fn routing_ids_render_in_full_and_task_secrets_stay_redacted() {
    let long_id = "tencent/deepseek-v4.1-flash-1214";
    let dir = tempfile::tempdir().unwrap();
    write_brief(
        dir.path(),
        "task carrying token sk-live-abcdefghijklmnopqrstuvwxyz0123 inside",
    );
    let meta = serde_json::json!({
        "chosen": long_id, "task_tag": "coding", "scored_count": 2,
        "candidates": [
            {"id": long_id, "selected": true, "preferred": true,
             "mean": 0.7, "n": 7, "layer": "account/model/difficulty"},
            {"id": "acct/other", "preferred": false, "mean": 0.65, "n": 0}
        ]
    });
    let path = dir.path().join(crate::agent::brief::ROUTE_META_FILE);
    std::fs::write(&path, meta.to_string()).unwrap();
    let text = card_text(&brief_lines(dir.path(), true));
    // The nanopi-generated id renders whole, in the header and the row.
    assert!(text.contains(&format!("Selected: {long_id}")), "{text}");
    assert!(text.contains(long_id), "{text}");
    // No routing line hides a generated field behind ***.
    for l in brief_lines(dir.path(), true) {
        if l.text.contains("Selected:")
            || l.text.contains("Task tag")
            || l.text.contains(long_id)
            || l.text.contains("account/model/difficulty")
        {
            assert!(
                !l.text.contains("***"),
                "redacted a generated field: {}",
                l.text
            );
        }
    }
    // Free task text keeps its redaction.
    assert!(
        !text.contains("sk-live-abcdefghijklmnopqrstuvwxyz0123"),
        "{text}"
    );
    assert!(text.contains("***"), "task secret not redacted: {text}");
}

#[test]
fn legacy_brief_shows_only_the_routing_fields_it_has() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("brief.md");
    std::fs::write(&path, "---\nrole: hidden\n---\n\n## Task\n\nold task\n").unwrap();
    let old = card_text(&brief_lines(dir.path(), true));
    assert!(old.contains("Routing\n  not recorded"), "{old}");
    assert!(old.contains("old task") && !old.contains("hidden"), "{old}");

    std::fs::write(
        &path,
        "---\nroute_source: fallback\n---\n\n## Task\n\nold task\n",
    )
    .unwrap();
    let partial = card_text(&brief_lines(dir.path(), true));
    for shown in [
        "Selected model: not recorded",
        "Source: fallback (policy not recorded)",
        "Reason: not recorded in this archive",
        "Candidate comparison: not recorded in this archive (nothing is inferred)",
    ] {
        assert!(partial.contains(shown), "missing {shown}: {partial}");
    }
    for guessed in ["Eligible", "estimate", "How to read", "Policy: "] {
        assert!(!partial.contains(guessed), "{guessed} guessed: {partial}");
    }

    std::fs::write(&path, "---\nmodel: xing\nroute_success: 0.65\nroute_samples: 0\nroute_reason: tag favored candidate yielded\n---\n\n## Task\n\nold task\n").unwrap();
    let prior = card_text(&brief_lines(dir.path(), true));
    assert!(
        prior.contains("Selected model's success estimate: prior 0.65 (n=0)"),
        "{prior}"
    );
    assert!(
        prior.contains("Router's note (as recorded): tag favored candidate yielded"),
        "{prior}"
    );
    assert!(
        prior.contains("not a measured ratio") && prior.contains("Policy: not recorded"),
        "{prior}"
    );
    assert!(
        !prior.contains("Eligible") && !prior.contains("sole deciding"),
        "{prior}"
    );
    std::fs::write(&path, "---\nmodel: xing\nroute_success: 0.65\nroute_samples: 0\nroute_stats: unavailable\nroute_reason: stats unavailable (outcomes); priors used\n---\n\n## Task\n\nold task\n").unwrap();
    let unavailable = card_text(&brief_lines(dir.path(), true));
    assert!(
        unavailable
            .contains("Selected model's success estimate: stats unavailable; prior 0.65 used"),
        "{unavailable}"
    );
    assert!(!unavailable.contains("(n=0)"), "{unavailable}");
    std::fs::write(
        dir.path().join(crate::agent::brief::ROUTE_META_FILE),
        serde_json::json!({
            "chosen": "a/x", "task_tag": "coding", "stats_unavailable": ["outcomes", "tag"],
            "candidates": [{"id":"a/x", "mean":0.65, "n":0, "preferred":true}]
        })
        .to_string(),
    )
    .unwrap();
    let evidence = card_text(&brief_lines(dir.path(), true));
    assert!(
        evidence.contains("stats unavailable (prior 0.650)") && evidence.contains("\t—\t—\t—\tyes"),
        "{evidence}"
    );
    assert!(!evidence.contains("prior 0.650 (n=0)"), "{evidence}");
    std::fs::remove_file(dir.path().join(crate::agent::brief::ROUTE_META_FILE)).unwrap();

    // A recorded comparison label is shown verbatim but never as the sole cause.
    std::fs::write(&path, "---\nmodel: a/x\nroute_policy: Economy\nroute_eligible: 3\nroute_reason: Economy: a/x — success 0.94 (n=77) · beats b/y 0.80 (n=12) (slower)\n---\n\n## Task\n\nold task\n").unwrap();
    let labelled = card_text(&brief_lines(dir.path(), true));
    assert!(
        labelled.contains("(slower)") && labelled.contains("none is the sole deciding factor"),
        "{labelled}"
    );
    assert!(
        labelled.contains("n = past outcomes it rests on"),
        "{labelled}"
    );
    assert!(
        labelled.contains(
            "Eligible candidates: 3 (qualified models incl. the selected one; not requests)"
        ),
        "{labelled}"
    );
    assert!(
        !prior.contains("Qualified comparisons") && !prior.contains("Threshold"),
        "{prior}"
    );
}

#[test]
fn brief_panel_updates_when_a_step_is_submitted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    write_brief(path, "complete the plan");
    std::fs::write(path.join("plan.json"), r#"{"v":2,"goals":[{"goal":"g","acceptance":"a"}],"steps":[{"text":"first","goal":1},{"text":"second","goal":1}]}"#).unwrap();
    let worker = entry(path, AgentState::Running);
    let mut panel = PanelView::new(&worker, None);
    // The brief tab carries the plan progress; the default view is the
    // workflow log.
    panel.show_tab(Tab::Brief);
    let area = Rect::new(0, 0, 90, 30);
    assert!(draw_text(&panel, area).contains("progress counts plan steps 1–2"));
    std::fs::create_dir(path.join("steps")).unwrap();
    std::fs::write(path.join("steps/02.md"), "submitted second first").unwrap();
    panel.timeline.checked = None;
    assert!(panel.refresh(Some(&worker)));
    let rendered = draw_text(&panel, area);
    assert!(
        rendered.contains("plan: 1/2 steps submitted")
            && rendered.contains("✓ 2. second")
            && rendered.contains("▶ 1. first"),
        "{rendered}"
    );
}

/// The Brief page explains the difficulty; the reason is cleaned like other
/// brief text and wraps in a narrow panel. Older plans show nothing new.
#[test]
fn brief_tab_shows_the_assessment() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    write_brief(path, "assessed");
    let mut assessment =
        crate::agent::difficulty::test_assessment(&["new_tests", "no_single_check"]);
    assessment["files_changed"] = 4.into();
    assessment["reason"] =
        "red \u{1b}[31mtext, the rollout needs a manual look at the dashboard END".into();
    let item = serde_json::json!({"goals": [{"goal": "g", "acceptance": "a"}],
        "plan": {"difficulty": "hard", "assessment": assessment,
            "steps": [{"do": "s", "how": "h", "verify": "v"}]}});
    let plan = crate::agent::brief::plan_from_value(&item, "").unwrap();
    crate::agent::brief::write_plan(path, &plan).unwrap();
    let t = card_text(&brief_lines(path, false));
    for want in [
        "Task difficulty: hard (raised from medium) · points 5 (rubric v1)",
        "yes: no_single_check +3, new_tests +1",
        "files changed: 4 (+1) · plan steps: 1 (+0)",
        "reason: red ",
    ] {
        assert!(t.contains(want), "{want}: {t}");
    }
    assert!(!t.contains('\u{1b}'), "{t}");
    let mut panel = PanelView::new(&entry(path, AgentState::Running), None);
    panel.show_tab(Tab::Brief);
    let narrow = draw_text(&panel, Rect::new(0, 0, 40, 60));
    // Wrapped, not cut: joining the rows gives the whole reason back.
    let joined: String = narrow
        .lines()
        .map(|row| row.trim_matches('║').trim_end())
        .collect::<String>()
        .replace(' ', "");
    assert!(joined.contains("manuallookatthedashboardEND"), "{narrow}");

    std::fs::write(
        path.join("plan.json"),
        r#"{"v":2,"goals":[{"goal":"g","acceptance":"a"}],"steps":[{"text":"s"}]}"#,
    )
    .unwrap();
    let old = card_text(&brief_lines(path, false));
    assert!(
        !old.contains("difficulty: hard") && !old.contains("reason:"),
        "{old}"
    );
}

/// Steps grouped under their goal with `k/n`, submitted ones ticked
/// with time and summary line, the first unsubmitted one highlighted.
#[test]
fn brief_tab_groups_steps_by_goal_and_highlights_the_current_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    write_brief(path, "two goals");
    std::fs::write(path.join("plan.json"), r#"{"v":2,"goals":[{"goal":"build","acceptance":"compiles"},{"goal":"ship","acceptance":"docs"}],"steps":[{"text":"write code","goal":1},{"text":"write docs","goal":2},{"text":"run tests","goal":1}]}"#).unwrap();
    std::fs::create_dir(path.join("steps")).unwrap();
    std::fs::write(path.join("steps/01.md"), "# Step 1: write code\n\nCompleted: 2026-12-10T06:07:00.000Z\n\n## Summary\n\nparser fixed\nmore detail\n").unwrap();
    let lines = brief_lines(path, false);
    let t = card_text(&lines);
    assert!(t.contains("progress counts plan steps 1–3"), "{t}");
    let g1 = t.find("goal 1: build · 1/2").unwrap();
    let g2 = t.find("goal 2: ship · 0/1").unwrap();
    let s1 = t.find("✓ 1. write code · ").unwrap();
    let s3 = t.find("○ 3. run tests").unwrap();
    let s2 = t.find("▶ 2. write docs").unwrap();
    assert!(g1 < s1 && s1 < s3 && s3 < g2 && g2 < s2, "{t}");
    assert!(
        t.contains("parser fixed") && !t.contains("more detail"),
        "{t}"
    );
    let current = lines.iter().find(|l| l.text.contains("▶ 2.")).unwrap();
    assert_eq!(
        current.kind,
        LineKind::Header,
        "the current step is highlighted"
    );
    let header = lines
        .iter()
        .find(|l| l.text.contains("goal 2: ship"))
        .unwrap();
    assert_eq!(header.kind, LineKind::Section);
    assert!(!card_text(&brief_lines(path, true)).contains('▶'));
    let mut panel = PanelView::new(&entry(path, AgentState::Running), None);
    panel.show_tab(Tab::Brief);
    std::fs::write(
        path.join("steps/01.md"),
        "Completed: 2026-12-10T06:08:00.000Z\n\n## Summary\n\nreplacement summary\n",
    )
    .unwrap();
    panel.timeline.checked = None;
    assert!(panel.refresh(None));
    assert!(card_text(&panel.lines).contains("replacement summary"));
}

/// Two archives side by side: each panel reads only its own agent's
/// files, so no task or plan step of one appears in the other. The
/// assertions run against the brief tab; the panel's default view is
/// the workflow log.
#[test]
fn two_agent_archives_never_mix_in_the_brief_tab() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    write_brief(a.path(), "alpha: migrate the CRM export");
    write_brief(b.path(), "beta: rewrite the billing report");
    std::fs::write(a.path().join("plan.json"), r#"{"v":2,"goals":[{"goal":"fixture goal","acceptance":"fixture accepted"}],"steps":[{"text":"alpha step one","goal":1}]}"#).unwrap();
    std::fs::write(b.path().join("plan.json"), r#"{"v":2,"goals":[{"goal":"fixture goal","acceptance":"fixture accepted"}],"steps":[{"text":"beta step one","goal":1}]}"#).unwrap();

    let mut va = PanelView::new(&entry(a.path(), AgentState::Running), None);
    let mut vb = PanelView::new(&entry(b.path(), AgentState::Completed), None);
    va.show_tab(Tab::Brief);
    vb.show_tab(Tab::Brief);
    let area = Rect::new(0, 0, 90, 30);
    let sa = draw_text(&va, area);
    let sb = draw_text(&vb, area);
    assert!(
        sa.contains("alpha: migrate the CRM export") && sa.contains("alpha step one"),
        "{sa}"
    );
    assert!(!sa.contains("beta"), "b's archive leaked into a: {sa}");
    assert!(
        sb.contains("beta: rewrite the billing report") && sb.contains("beta step one"),
        "{sb}"
    );
    assert!(!sb.contains("alpha"), "a's archive leaked into b: {sb}");

    // Rebuilding one view after the other changed still shows only its
    // own archive's new content.
    write_brief(a.path(), "alpha: migrate the CRM export, take two");
    va.timeline.checked = None;
    assert!(va.refresh(None));
    let sa = draw_text(&va, area);
    assert!(sa.contains("take two") && !sa.contains("beta"), "{sa}");
}

/// Old, missing or malformed inputs: the task is still shown, and what
/// is absent is said out loud rather than invented.
#[test]
fn a_missing_or_old_archive_still_reports_the_task() {
    // No brief.md at all: a hint, and no plan either.
    let d1 = tempfile::tempdir().unwrap();
    let t1 = card_text(&brief_lines(d1.path(), false));
    assert!(t1.contains("no archived brief.md"), "{t1}");
    assert!(t1.contains("plan: none supplied"), "{t1}");

    // An old or hand-written brief without front matter and without a
    // `## Task` heading: its whole body is the task.
    let d2 = tempfile::tempdir().unwrap();
    std::fs::write(
        d2.path().join("brief.md"),
        "just do the thing\nsecond line\n",
    )
    .unwrap();
    let t2 = card_text(&brief_lines(d2.path(), false));
    assert!(
        t2.contains("just do the thing") && t2.contains("second line"),
        "{t2}"
    );

    // A malformed or foreign-shape plan.json is ignored; the task stays.
    let d3 = tempfile::tempdir().unwrap();
    write_brief(d3.path(), "keep showing this task");
    std::fs::write(d3.path().join("plan.json"), "{not json").unwrap();
    let t3 = card_text(&brief_lines(d3.path(), false));
    assert!(
        t3.contains("keep showing this task") && t3.contains("plan: none supplied"),
        "{t3}"
    );

    // A valid plan beside a missing brief: steps still shown, task
    // announced as unavailable.
    let d4 = tempfile::tempdir().unwrap();
    std::fs::write(d4.path().join("plan.json"), r#"{"v":2,"goals":[{"goal":"fixture goal","acceptance":"fixture accepted"}],"steps":[{"text":"only a step","goal":1}]}"#).unwrap();
    let t4 = card_text(&brief_lines(d4.path(), false));
    assert!(
        t4.contains("no archived brief.md") && t4.contains("1. only a step"),
        "{t4}"
    );

    // A front matter block that never closes has no usable body.
    let d5 = tempfile::tempdir().unwrap();
    std::fs::write(d5.path().join("brief.md"), "---\nid: a1\n").unwrap();
    let t5 = card_text(&brief_lines(d5.path(), false));
    assert!(t5.contains("holds no task text"), "{t5}");
}

/// Bounded read and render, control characters stripped, secrets
/// redacted — whatever the archive happens to contain.
#[test]
fn the_brief_tab_is_bounded_cleaned_and_redacted() {
    let dir = tempfile::tempdir().unwrap();
    let mut task = String::from(
        "first line \u{1b}[31mred\u{1b}[0m token sk-live-abcdefghijklmnopqrstuvwxyz0123\n",
    );
    for i in 0..500 {
        task.push_str(&format!("filler line {i} with a longish body of text\n"));
    }
    write_brief(dir.path(), &task);

    let lines = brief_lines(dir.path(), false);
    assert!(
        // Fixed overhead: headers plus a fixed-size routing summary.
        lines.len() <= BRIEF_MAX_LINES + 12,
        "{} rendered lines",
        lines.len()
    );
    let t = card_text(&lines);
    assert!(t.contains("filler line 0"), "{t}");
    assert!(t.contains("…"), "the tail of a long task is cut: {t}");
    assert!(
        !t.contains('\u{1b}'),
        "escape sequences never reach the panel"
    );
    assert!(
        !t.contains("sk-live-abcdefghijklmnopqrstuvwxyz0123"),
        "secrets are redacted: {t}"
    );
    for l in &lines {
        assert!(
            !l.text.chars().any(|c| c.is_control()),
            "control char in {:?}",
            l.text
        );
    }
}

/// No journal at all: the per-request page says the samples are missing
/// and never fills a duration with `0`.
#[test]
fn the_per_request_page_reports_missing_samples_without_zeros() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("transcript.jsonl"), "").unwrap();
    let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    assert_eq!(
        v.switch_tab(),
        Tab::ModelCalls,
        "the first Tab is the per-request page"
    );
    let s = draw_text(&v, Rect::new(0, 0, 100, 24));
    assert!(s.contains("no provider requests recorded"), "{s}");
    assert!(s.contains("ETA: unknown"), "{s}");
    assert!(s.contains("total = whole request"), "{s}");
    assert!(!s.contains("total 0"), "{s}");
    assert!(!s.contains("headers 0ms") && !s.contains("body 0ms"), "{s}");
}

/// The bottom hint names every paging key, including the Mac
/// `Fn+↑/↓` spelling of PageUp/PageDown, and the way back to the live
/// tail once scrolled up.
#[test]
fn the_bottom_hint_names_the_paging_keys() {
    let dir = tempfile::tempdir().unwrap();
    let mut body = String::new();
    for i in 0..30 {
        body.push_str(&serde_json::json!({"type":"message","id":"m","timestamp":"t","role":"assistant","content":format!("step {i}")}).to_string());
        body.push('\n');
    }
    std::fs::write(dir.path().join("transcript.jsonl"), body).unwrap();
    let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    // The hint is asserted on the default workflow tab, at the live
    // tail (the workflow opens at the top, so the scrolled-up hint
    // variant would otherwise win the first draw).
    assert_eq!(v.tab(), Tab::Workflow, "the default view is the work log");
    v.scroll_to_bottom();
    let area = Rect::new(0, 0, 200, 12);
    let s = draw_text(&v, area);
    assert!(s.contains("PgUp/PgDn (Fn+↑/↓)"), "{s}");
    assert!(s.contains("Shift+↑/↓"), "{s}");
    assert!(s.contains("Home/End"), "{s}");
    assert!(
        s.contains("Cmd+↑/↓"),
        "the kitty-protocol Command paging is named: {s}"
    );
    assert!(
        s.contains("needs a terminal that reports it"),
        "the hint says the key only arrives when the terminal sends it: {s}"
    );

    v.scroll(1);
    let s = draw_text(&v, area);
    assert!(s.contains("row(s)"), "{s}");
    assert!(s.contains("Shift+↓"), "{s}");
    assert!(s.contains("Home top"), "{s}");
    assert!(s.contains("Tab: workflow"), "{s}");
}

/// The panel knows the worker reached a terminal state even when its
/// journal never recorded a `run_end`: the per-request page says
/// "end not recorded" and never reads as still in flight.
#[test]
fn a_finished_worker_without_run_end_does_not_read_as_in_flight() {
    use crate::agent::worker_timeline as tl;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("transcript.jsonl"), "").unwrap();
    let writer = tl::TimelineWriter::for_dir(dir.path());
    let dispatch = writer.begin_run();
    let open = writer.span(
        tl::Phase::Request,
        tl::Ids::new().with_dispatch(dispatch).with_request(1, 0),
        None,
    );
    // The span and the run never close on disk (the writer died before
    // it could record the end); only the registry knows it is over.
    std::mem::forget(open);
    assert!(writer.flush());

    let mut v = PanelView::new(&entry(dir.path(), AgentState::Completed), None);
    assert_eq!(v.switch_tab(), Tab::ModelCalls);
    let s = draw_text(&v, Rect::new(0, 0, 200, 30));
    assert!(!s.contains("in flight"), "{s}");
    assert!(s.contains("end not recorded"), "{s}");
    assert!(s.contains("ETA: unknown (worker already ended"), "{s}");
    assert!(s.contains("never recorded a run_end"), "{s}");
}

#[test]
fn split_and_wrap() {
    let (l, r) = split(Rect::new(0, 0, 120, 40));
    assert_eq!(l.width + r.width, 120);
    assert!(r.width >= 40 && l.width >= 40);
    assert_eq!(wrap("abcdef", 4), ["abcd", "ef"]);
    assert_eq!(wrap("你好世界", 4), ["你好", "世界"]);
    assert_eq!(wrap("a👩\u{200d}💻你", 3), ["a👩\u{200d}💻", "你"]);
}

/// A current watchdog info finding is pinned on the panel's first row
/// and goes away with the condition.
#[test]
fn watchdog_info_line_is_pinned_and_disappears() {
    let dir = tempfile::tempdir().unwrap();
    write_brief(dir.path(), "do the thing");
    let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    // The pinned-row behaviour is tab-independent; the default view is
    // the work log and its content names the tab.
    let area = Rect::new(0, 0, 70, 10);
    assert!(!draw_text(&v, area).contains("⊙"));
    v.watch_note = Some("⊙ a1: waiting 50s for response headers (try 0)".into());
    let shown = draw_text(&v, area);
    assert!(
        shown.contains("⊙ a1: waiting 50s for response headers"),
        "{shown}"
    );
    assert!(
        shown.contains("Tab: workflow"),
        "the tab content is still shown: {shown}"
    );
    v.watch_note = None;
    assert!(!draw_text(&v, area).contains("⊙"));
}

/// The running tool's expected duration is pinned above the content
/// (and above an info line), and disappears without a baseline.
#[test]
fn tool_expect_line_is_pinned_above_the_content() {
    let dir = tempfile::tempdir().unwrap();
    write_brief(dir.path(), "do the thing");
    let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    let area = Rect::new(0, 0, 70, 10);
    assert!(!draw_text(&v, area).contains("expected"));
    v.tool_expect = Some("cargo test · 1m12s / expected ~45s".into());
    v.watch_note = Some("⊙ a1: waiting 50s for response headers (try 0)".into());
    let shown = draw_text(&v, area);
    let expect_at = shown
        .find("cargo test · 1m12s / expected ~45s")
        .expect(&shown);
    let note_at = shown.find("⊙ a1: waiting 50s").expect(&shown);
    assert!(expect_at < note_at, "the tool line is first: {shown}");
    assert!(
        shown.contains("Tab: workflow"),
        "the tab content is still shown: {shown}"
    );
    v.tool_expect = None;
    assert!(!draw_text(&v, area).contains("expected"));
}

fn ctx() -> PanelCtx {
    PanelCtx::new(Focus::Panel, "f2", None)
}

fn draw_with(v: &PanelView, area: Rect, ctx: &PanelCtx) -> (Buffer, String) {
    let mut buf = Buffer::empty(area);
    draw_panel(&mut buf, area, v, Instant::now(), ctx);
    let t = text(&buf, area);
    (buf, t)
}

/// Focus is visible without colour: double border + `● focus` when the
/// panel has the keyboard, plain border and no mark otherwise; the hint
/// names the live binding.
#[test]
fn the_focused_panel_has_a_double_border_a_focus_mark_and_the_bound_key() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("transcript.jsonl"), "").unwrap();
    let v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    let area = Rect::new(0, 0, 160, 10);
    let (_, s) = draw_with(&v, area, &PanelCtx::new(Focus::Panel, "f6", None));
    assert!(s.contains("● focus"), "{s}");
    assert!(s.contains('╔') && s.contains('═'), "{s}");
    assert!(
        s.contains("f6 console") && s.contains("Esc close") && s.contains("[ ] agent"),
        "{s}"
    );
    let (_, s) = draw_with(&v, area, &PanelCtx::new(Focus::Console, "f6", None));
    assert!(!s.contains("● focus") && !s.contains('╔'), "{s}");
    assert!(s.contains('┌') && s.contains("f6 focus panel"), "{s}");
    assert!(!s.contains("f2"), "no hard-coded key name: {s}");
}

/// The title pages through agents as `◀ … · 2/4 ▶`, only with 2 or more.
#[test]
fn the_title_shows_the_position_among_agents() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("transcript.jsonl"), "").unwrap();
    let v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    let now = Instant::now();
    let t = panel_title(&v, now, Some((2, 4)));
    assert!(
        t.contains('◀') && t.contains("2/4") && t.contains('▶'),
        "{t}"
    );
    assert!(t.contains("a1"), "{t}");
    assert_eq!(panel_title(&v, now, Some((1, 1))), title(&v, now));
    assert_eq!(panel_title(&v, now, None), title(&v, now));
}

// ── todo-0.19.1 item 2: tab bar, one timeline, arrow navigation ────

/// T3-1a: the tab bar is resident on every view — all four views named on
/// one row above the content, the current one bracketed and bold (text as
/// well as colour), the others plain.
#[test]
fn t3_1a_the_tab_bar_names_every_view_and_highlights_the_current_one() {
    let dir = tempfile::tempdir().unwrap();
    write_brief(dir.path(), "do the thing");
    std::fs::write(dir.path().join("transcript.jsonl"), "").unwrap();
    let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    let area = Rect::new(0, 0, 140, 20);
    let bar_y = area.y + 1; // the topmost row inside the border
    for tab in Tab::ALL {
        v.show_tab(tab);
        let mut buf = Buffer::empty(area);
        draw_panel(&mut buf, area, &v, Instant::now(), &ctx());
        let row: String = (area.x..area.x + area.width)
            .map(|x| buf[(x, bar_y)].symbol().to_string())
            .collect();
        for name in ["workflow", "requests", "brief", "timeline"] {
            assert!(row.contains(name), "{tab:?}: {row:?}");
        }
        let cur = format!("[{}]", tab.label());
        let byte = row
            .find(&cur)
            .unwrap_or_else(|| panic!("{tab:?}: current tab not bracketed: {row:?}"));
        // The row string is UTF-8: the border glyph is one column but
        // three bytes, so byte offsets are not column offsets.
        let at = row[..byte].chars().count();
        for i in 0..cur.len() {
            let x = area.x + (at + i) as u16;
            let cell = &buf[(x, bar_y)];
            assert!(
                cell.modifier.contains(Modifier::BOLD),
                "{tab:?} i={i} x={x} mod={:?} fg={:?}: {row:?}",
                cell.modifier,
                cell.fg
            );
        }
        // A view that is not current is never bold.
        let other = Tab::ALL.iter().find(|t| **t != tab).unwrap().label();
        let byte = row
            .find(other)
            .unwrap_or_else(|| panic!("{tab:?}: {row:?}"));
        let at = row[..byte].chars().count();
        for i in 0..other.len() {
            let x = area.x + (at + i) as u16;
            assert!(
                !buf[(x, bar_y)].modifier.contains(Modifier::BOLD),
                "{tab:?}: {row:?}"
            );
        }
    }
}

/// T3-2: the timeline is a single page. The forward cycle (Tab, →) and
/// the backward cycle (←) each visit the four views once, with exactly
/// one tab named "timeline" — no separate detail page exists.
#[test]
fn t3_2_the_timeline_appears_once_in_the_cycle_both_ways() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("transcript.jsonl"), "").unwrap();
    let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    assert_eq!(v.tab(), Tab::Workflow, "the panel opens on the work log");
    let forward: Vec<Tab> = (0..4).map(|_| v.switch_tab()).collect();
    assert_eq!(
        forward,
        [Tab::ModelCalls, Tab::Brief, Tab::Timeline, Tab::Workflow],
        "one cycle: four views, timeline once"
    );
    let backward: Vec<Tab> = (0..4).map(|_| v.cycle_tab(-1)).collect();
    assert_eq!(
        backward,
        [Tab::Timeline, Tab::Brief, Tab::ModelCalls, Tab::Workflow],
        "← walks the same cycle backwards, wrapping"
    );
    assert_eq!(
        v.cycle_tab(1),
        Tab::ModelCalls,
        "→ is forward from the work log after the backward cycle"
    );
    let labels: Vec<&str> = Tab::ALL.iter().map(|t| t.label()).collect();
    assert_eq!(
        labels.iter().filter(|l| **l == "timeline").count(),
        1,
        "the tab bar names the timeline exactly once: {labels:?}"
    );
    assert!(
        labels.iter().all(|l| *l != "timeline · detail"),
        "{labels:?}"
    );
    assert_eq!(Tab::ALL.len(), 4, "TimelineDetail is gone as a page");
}

/// A 3-row panel (one content row) keeps the tab bar — the current tab's
/// name stays visible — and never panics, whatever is pinned, at full and
/// at abbreviated labels (narrow width, no wrapping).
#[test]
fn t3_narrow_panel_keeps_the_tab_bar_and_does_not_panic() {
    let dir = tempfile::tempdir().unwrap();
    write_brief(dir.path(), "do the thing");
    std::fs::write(dir.path().join("transcript.jsonl"), "").unwrap();
    let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    for width in [100u16, 40] {
        let area = Rect::new(0, 0, width, 3);
        for tab in Tab::ALL {
            v.show_tab(tab);
            for pinned in [false, true] {
                v.tool_expect = pinned.then(|| "cargo test · 1m12s / expected ~45s".into());
                v.watch_note = pinned.then(|| "⊙ a1: waiting 50s for response headers".into());
                let s = draw_text(&v, area);
                let full = format!("[{}]", tab.label());
                let short = format!("[{}]", tab.short_label());
                assert!(
                    s.contains(&full) || s.contains(&short),
                    "width={width} {tab:?} pinned={pinned}: {s:?}"
                );
                // Every view is named on the one bar row; nothing wraps.
                let bar: String = s.lines().nth(1).unwrap_or_default().to_string();
                for t in Tab::ALL {
                    assert!(
                        bar.contains(t.label()) || bar.contains(t.short_label()),
                        "width={width} {tab:?}: {bar:?}"
                    );
                }
            }
        }
    }
}

/// todo-0.19.1 #2: request numbers, batches and other drill-down detail
/// are hidden on the Panel Timeline by default; `d` shows them and hides
/// them again. Other tabs ignore the toggle, and the hint names the key.
#[test]
fn timeline_detail_is_hidden_by_default_and_toggles_on_demand() {
    use crate::agent::worker_timeline as tl;
    let dir = tempfile::tempdir().unwrap();
    write_brief(dir.path(), "detail toggle fixture");
    let writer = tl::TimelineWriter::for_dir(dir.path());
    let dispatch = writer.begin_run();
    let req = writer.span(
        tl::Phase::Headers,
        tl::Ids::new().with_dispatch(dispatch).with_request(7, 0),
        None,
    );
    std::thread::sleep(std::time::Duration::from_millis(3));
    req.end(tl::Outcome::Ok, tl::Fields::default());
    let ids = tl::Ids::new().with_dispatch(dispatch).with_tool_call(1, 3);
    let tool = writer.span(tl::Phase::Tool, ids, Some(tl::ToolKind::Bash));
    std::thread::sleep(std::time::Duration::from_millis(3));
    tool.end(
        tl::Outcome::Ok,
        tl::Fields {
            out_bytes: Some(2048),
            ..tl::Fields::default()
        },
    );
    writer.end_run(dispatch, tl::Outcome::Ok);
    assert!(writer.flush());

    let mut v = PanelView::new(&entry(dir.path(), AgentState::Completed), None);
    let ctx = ctx();
    let area = Rect::new(0, 0, 250, 40);

    // Off-timeline the toggle is a no-op and the Brief is untouched.
    let brief = draw_with(&v, area, &ctx).1;
    assert!(!v.toggle_timeline_detail());
    assert_eq!(draw_with(&v, area, &ctx).1, brief);
    assert!(!brief.contains("d details"), "{brief}");

    to_tab(&mut v, Tab::Timeline);
    assert!(!v.timeline_detail());
    let plain = draw_with(&v, area, &ctx).1;
    assert!(plain.contains("longest spans"), "{plain}");
    assert!(!plain.contains("req "), "{plain}");
    assert!(!plain.contains("batch "), "{plain}");
    assert!(!plain.contains("out 2048 B"), "{plain}");
    assert!(plain.contains("d details"), "{plain}");

    assert!(v.toggle_timeline_detail());
    let detail = draw_with(&v, area, &ctx).1;
    assert!(detail.contains("req 7"), "{detail}");
    assert!(detail.contains("batch 3"), "{detail}");
    assert!(detail.contains("out 2048 B"), "{detail}");
    assert!(detail.contains("d hide details"), "{detail}");

    assert!(!v.toggle_timeline_detail());
    let again = draw_with(&v, area, &ctx).1;
    assert!(
        !again.contains("req ") && !again.contains("batch "),
        "{again}"
    );
}

/// Design §6.1 chip: a task tag renders as ` coding ` — black on cyan,
/// bold, one padding space each side — in both places a tag line is
/// built: the brief's per-goal `Tag:` and routing's `Task tag:`.
#[test]
fn task_tag_lines_render_the_value_as_a_chip_span() {
    use ratatui::style::{Color, Modifier, Style};

    let chip = Style::default()
        .fg(Color::Black)
        .bg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    for row in [
        "  Task tag: coding",
        "   Tag: coding",
        // The bare (already wrapped, indent lost) form is still recognised.
        "Tag: routing",
    ] {
        let line = super::tag_chip_line(row.to_string(), LineKind::Dim, AgentState::Running, 80);
        assert_eq!(line.spans.len(), 2, "{row}: {line:?}");
        assert!(
            line.spans[0].content.ends_with(": "),
            "prefix keeps its original styling: {line:?}"
        );
        assert_eq!(
            line.spans[1].content.as_ref(),
            if row.contains("routing") {
                " routing "
            } else {
                " coding "
            },
            "{row}"
        );
        assert_eq!(line.spans[1].style, chip, "{row}");
        // Other lines are untouched: one span, plain style.
        let plain = super::tag_chip_line(
            "  no tag here".to_string(),
            LineKind::Dim,
            AgentState::Running,
            80,
        );
        assert_eq!(plain.spans.len(), 1);
        assert_eq!(plain.spans[0].style, Style::default().fg(Color::DarkGray));
    }
}

/// The chip line keeps the row's leading indent in its prefix span, so
/// the brief's `   Tag: coding` stays aligned under `Acceptance:`.
#[test]
fn tag_chip_line_keeps_the_leading_indent() {
    let line = super::tag_chip_line(
        "   Tag: coding".into(),
        LineKind::Body,
        AgentState::Running,
        80,
    );
    assert_eq!(line.spans.len(), 2, "{line:?}");
    assert_eq!(line.spans[0].content.as_ref(), "   Tag: ");
    assert_eq!(line.spans[1].content.as_ref(), " coding ");

    let line = super::tag_chip_line(
        "  Task tag: docs".into(),
        LineKind::Body,
        AgentState::Running,
        80,
    );
    assert_eq!(line.spans.len(), 2, "{line:?}");
    assert_eq!(line.spans[0].content.as_ref(), "  Task tag: ");
    assert_eq!(line.spans[1].content.as_ref(), " docs ");
}

/// The chip survives the 120-column wrap: the value starts on the piece
/// where the tag text begins, and rows too narrow for the chip fall
/// back to the original single-span rendering.
#[test]
fn tag_chip_survives_wrap_and_falls_back_when_the_row_is_too_narrow() {
    use ratatui::style::{Color, Modifier, Style};

    let chip = Style::default()
        .fg(Color::Black)
        .bg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    // Wrap a routing line; the piece carrying the value gets the chip.
    let pieces = super::wrap("  Task tag: a-very-long-tag-value-that-wraps", 20);
    assert!(pieces.len() > 1, "{pieces:?}");
    let first = super::tag_chip_line(pieces[0].clone(), LineKind::Body, AgentState::Running, 20);
    assert_eq!(first.spans.len(), 2, "{first:?}");
    assert_eq!(first.spans[1].content.as_ref(), " a-very-l ", "{first:?}");
    assert_eq!(first.spans[1].style, chip);
    // The continuation is a plain body row.
    let cont = super::tag_chip_line(pieces[1].clone(), LineKind::Body, AgentState::Running, 20);
    assert_eq!(cont.spans.len(), 1, "{cont:?}");

    // A 6-column panel cannot fit ` coding ` plus a separator: plain row.
    let narrow = super::tag_chip_line(
        "Tag: coding".to_string(),
        LineKind::Dim,
        AgentState::Running,
        6,
    );
    assert_eq!(narrow.spans.len(), 1, "{narrow:?}");
    assert_eq!(
        narrow.spans[0].style,
        Style::default().fg(Color::DarkGray),
        "{narrow:?}"
    );
}

/// The real shape that read as a contradiction: the worker with the much
/// lower utility wins because the other sample is below Auto's gate.
#[test]
fn auto_gate_explains_a_lower_utility_winner_at_pane_width() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("brief.md"),
        "---\nmodel: anthropic/claude-opus-5-5\nroute_policy: Auto\n---\n\n## Task\n\nt\n",
    )
    .unwrap();
    let row = |id: &str, p: f64, utility: f64, close: bool| {
        serde_json::json!({"id": id, "p": p, "mean": 0.86, "n": 20,
            "layer": "account/model/difficulty", "utility": utility, "close": close,
            "sample_kind": "Thompson", "preferred": true, "est_cost": 0.9,
            "latency_1h": 2300, "latency_7d": 1500, "cost_penalty": 3.0,
            "time_penalty": 1.5, "net_penalty": 0.5, "idle_bonus": 0.1, "idle_ms": 60000})
    };
    let meta = serde_json::json!({
        "chosen": "office/anthropic/claude-opus-5-5", "task_tag": "coding",
        "candidates": [
            row("office/anthropic/claude-opus-5-5", 0.974, -2.259, true),
            row("office/anthropic/claude-haiku-5-5", 0.848, -0.185, false),
        ],
    });
    std::fs::write(
        dir.path().join(crate::agent::brief::ROUTE_META_FILE),
        meta.to_string(),
    )
    .unwrap();
    let mut view = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    view.show_tab(Tab::Brief);
    let area = Rect::new(0, 0, 115, 45);
    let s = draw_text(&view, area);
    for shown in [
        "best sample 0.974, threshold 0.924 (best − 0.05)",
        "0.974  │ in",
        "0.848  │ out",
        "-2.259",
        "-0.185",
        "claude-opus-5-5 [Selected]",
        "cost 3.00+time 1.50+net 0.50",
        "1 │ claude-opus-5-5",
    ] {
        assert!(s.contains(shown), "missing {shown}: {s}");
    }
    // Both tables fit, so no labelled fallback.
    assert!(!s.contains("Utility:"), "{s}");
    assert!(
        s.find("opus-5-5 [Selected]") < s.find("claude-haiku"),
        "{s}"
    );

    // Other policies never claim a sample or Auto's gate.
    let brief = dir.path().join("brief.md");
    std::fs::write(&brief, "---\nroute_policy: Economy\n---\n\n## Task\n\nt\n").unwrap();
    let text = card_text(&brief_lines(dir.path(), true));
    assert!(
        text.contains("Economy: success ≥ 0.60") && !text.contains("threshold"),
        "{text}"
    );
    assert!(!text.contains("0.974"), "{text}");
}
