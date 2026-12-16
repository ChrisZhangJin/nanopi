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

/// Finding 8: the non-activity tabs do no file I/O on the 120 ms UI tick.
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
    assert_eq!(v.tab(), Tab::Brief, "the panel opens on the brief");
    assert_eq!(
        loads.load(Relaxed),
        1,
        "the brief is built once when opened"
    );
    v.switch_tab(); // → model calls
    assert_eq!(loads.load(Relaxed), 2, "the per-request page is built once");
    v.switch_tab(); // → activity
    assert_eq!(v.tab(), Tab::Activity);
    assert_eq!(
        loads.load(Relaxed),
        2,
        "the transcript is read directly, not built"
    );
    v.switch_tab(); // → timeline
    assert_eq!(v.tab(), Tab::Timeline);
    assert_eq!(
        loads.load(Relaxed),
        3,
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
    assert_eq!(loads.load(Relaxed), 3, "no rebuild");

    // A check after the interval with the journal unchanged: stamp only.
    v.refresh_timeline(t0 + TIMELINE_CHECK);
    assert_eq!(checks.load(Relaxed), checked + 1);
    assert_eq!(loads.load(Relaxed), 3, "unchanged stamp: nothing is read");

    // The journal grows: the next check rebuilds once.
    writer.end_run(dispatch, tl::Outcome::Ok);
    assert!(writer.flush());
    v.refresh_timeline(t0 + TIMELINE_CHECK * 2);
    assert_eq!(loads.load(Relaxed), 4, "a changed journal rebuilds");
    v.refresh_timeline(t0 + TIMELINE_CHECK * 3);
    assert_eq!(loads.load(Relaxed), 4);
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
/// It opens on the dispatch brief; the first `Tab` is this agent's
/// per-request page, then the original activity and timeline views, and
/// the cycle returns to the brief. Each tab reads the agent directory,
/// so it works for a finished agent whose archive was reopened.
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

    // The default view: this agent's dispatch task and plan steps.
    assert_eq!(v.tab(), Tab::Brief);
    let brief = draw_text(&v, area);
    assert!(
        brief.contains("reconcile the timeline fixture") && brief.contains("1. write the fixture"),
        "{brief}"
    );
    assert!(brief.contains("Tab: brief"), "{brief}");

    // First Tab: this agent's own per-request response page.
    assert_eq!(v.switch_tab(), Tab::ModelCalls);
    let calls = draw_text(&v, area);
    assert!(
        calls.contains("model calls") && calls.contains("no provider requests recorded"),
        "{calls}"
    );
    assert!(calls.contains("Tab: model calls"), "{calls}");
    assert!(
        !calls.contains("reconcile the timeline fixture"),
        "the brief is not shown here: {calls}"
    );

    // ... then the original views, in their old order.
    assert_eq!(v.switch_tab(), Tab::Activity);
    let activity = draw_text(&v, area);
    assert!(
        activity.contains("step 2") && activity.contains("Tab: dialog"),
        "{activity}"
    );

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
    // The drill-down detail (tool groups, longest spans, counts) is part
    // of this one page: there is no second timeline view any more (T3-2).
    assert!(
        timeline.contains("longest spans") && timeline.contains("bash #1"),
        "{timeline}"
    );
    assert!(timeline.contains("counts"), "{timeline}");

    // ... and the cycle returns to the brief.
    assert_eq!(v.switch_tab(), Tab::Brief);
    assert!(draw_text(&v, area).contains("reconcile the timeline fixture"));
}

#[test]
fn panel_follows_the_transcript_and_says_it_is_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("transcript.jsonl");
    std::fs::write(&t, "").unwrap();
    let mut v = PanelView::new(
        &entry(dir.path(), AgentState::Running),
        Some("migrate".into()),
    );
    let area = Rect::new(0, 0, 50, 8);
    // The default view is the brief; this archive holds none, so it says
    // so instead of inventing a task.
    let s = draw_text(&v, area);
    assert!(
        s.contains("a1 migrate") && s.contains("running") && s.contains("read-only"),
        "{s}"
    );
    assert!(s.contains("no archived brief.md"), "{s}");
    assert!(s.contains("Tab: brief"), "{s}");

    to_tab(&mut v, Tab::Activity);
    let s = draw_text(&v, area);
    assert!(s.contains("no activity yet"), "{s}");

    // The agent writes more; the next refresh shows the newest lines.
    let mut body = String::new();
    for i in 0..30 {
        body.push_str(&serde_json::json!({"type":"message","id":"m","timestamp":"t","role":"assistant","content":format!("step {i}")}).to_string());
        body.push('\n');
    }
    std::fs::write(&t, body).unwrap();
    assert!(v.refresh(None));
    assert!(!v.refresh(None), "unchanged file is not re-read");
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

/// PgUp stops at the top of the transcript, and the counter does not
/// keep growing past it.
#[test]
fn scrolling_up_is_capped_at_the_top() {
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("transcript.jsonl");
    // Each reply is two rows (`◂ response` + text): 15 replies, 30 rows.
    write_steps(&t, 15);
    let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    to_tab(&mut v, Tab::Activity);
    // 8 rows minus 2 borders and the tab bar = 5 visible: 15 replies,
    // 30 rows give 25 rows above the tail.
    let area = Rect::new(0, 0, 50, 8);
    draw_panel(&mut Buffer::empty(area), area, &v, Instant::now(), &ctx());
    v.scroll(50);
    assert_eq!(v.rows_up(), 25, "capped at the top");
    let mut buf = Buffer::empty(area);
    draw_panel(&mut buf, area, &v, Instant::now(), &ctx());
    assert!(text(&buf, area).contains("step 0"), "the top is reachable");
    v.scroll(-1);
    assert_eq!(v.rows_up(), 20, "one PgDn moves one page (5 rows)");
}

/// While scrolled up, new output from the agent does not move the view.
#[test]
fn scrolled_view_stays_put_while_the_agent_writes() {
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("transcript.jsonl");
    write_steps(&t, 30);
    let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
    to_tab(&mut v, Tab::Activity);
    let area = Rect::new(0, 0, 50, 8);
    draw_panel(&mut Buffer::empty(area), area, &v, Instant::now(), &ctx());
    v.scroll(1);
    let mut before = Buffer::empty(area);
    draw_panel(&mut before, area, &v, Instant::now(), &ctx());
    write_steps(&t, 45);
    assert!(v.refresh(None));
    let mut after = Buffer::empty(area);
    draw_panel(&mut after, area, &v, Instant::now(), &ctx());
    let inner = Rect::new(1, 1, 48, 6);
    assert_eq!(text(&before, inner), text(&after, inner));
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
    assert_eq!(v.tab(), Tab::Brief, "the panel opens on the dispatch brief");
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
        "account: office",
        "model: office/claude-opus-5-5",
        "policy: Auto",
        "eligible: 7",
        "reason: Auto: random pick among eligible workers",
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
    assert!(partial.contains("Routing\n  source: fallback"), "{partial}");
    assert!(
        !partial.contains("policy:") && !partial.contains("not recorded"),
        "{partial}"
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
    let area = Rect::new(0, 0, 90, 30);
    assert!(draw_text(&panel, area).contains("0/2 steps submitted"));
    std::fs::create_dir(path.join("steps")).unwrap();
    std::fs::write(path.join("steps/02.md"), "submitted second first").unwrap();
    panel.timeline.checked = None;
    assert!(panel.refresh(Some(&worker)));
    let rendered = draw_text(&panel, area);
    assert!(
        rendered.contains("1/2 steps submitted")
            && rendered.contains("✓ 2. second")
            && rendered.contains("▶ 1. first"),
        "{rendered}"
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
/// files, so no task or plan step of one appears in the other.
#[test]
fn two_agent_archives_never_mix_in_the_brief_tab() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    write_brief(a.path(), "alpha: migrate the CRM export");
    write_brief(b.path(), "beta: rewrite the billing report");
    std::fs::write(a.path().join("plan.json"), r#"{"v":2,"goals":[{"goal":"fixture goal","acceptance":"fixture accepted"}],"steps":[{"text":"alpha step one","goal":1}]}"#).unwrap();
    std::fs::write(b.path().join("plan.json"), r#"{"v":2,"goals":[{"goal":"fixture goal","acceptance":"fixture accepted"}],"steps":[{"text":"beta step one","goal":1}]}"#).unwrap();

    let mut va = PanelView::new(&entry(a.path(), AgentState::Running), None);
    let vb = PanelView::new(&entry(b.path(), AgentState::Completed), None);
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
        lines.len() <= BRIEF_MAX_LINES + 8,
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
    to_tab(&mut v, Tab::Activity);
    let area = Rect::new(0, 0, 200, 12);
    let s = draw_text(&v, area);
    assert!(s.contains("PgUp/PgDn (Fn+↑/↓)"), "{s}");
    assert!(s.contains("Shift+↑/↓"), "{s}");
    assert!(s.contains("Home/End"), "{s}");

    v.scroll(1);
    let s = draw_text(&v, area);
    assert!(s.contains("row(s)"), "{s}");
    assert!(s.contains("Shift+↓"), "{s}");
    assert!(s.contains("Home top"), "{s}");
    assert!(s.contains("Tab: dialog"), "{s}");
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
    let area = Rect::new(0, 0, 70, 10);
    assert!(!draw_text(&v, area).contains("⊙"));
    v.watch_note = Some("⊙ a1: waiting 50s for response headers (try 0)".into());
    let shown = draw_text(&v, area);
    assert!(
        shown.contains("⊙ a1: waiting 50s for response headers"),
        "{shown}"
    );
    assert!(
        shown.contains("dispatch brief"),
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
        shown.contains("dispatch brief"),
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
        for name in ["brief", "model calls", "dialog", "timeline"] {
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
    assert_eq!(v.tab(), Tab::Brief, "the panel opens on the brief");
    let forward: Vec<Tab> = (0..4).map(|_| v.switch_tab()).collect();
    assert_eq!(
        forward,
        [Tab::ModelCalls, Tab::Activity, Tab::Timeline, Tab::Brief],
        "one cycle: four views, timeline once"
    );
    let backward: Vec<Tab> = (0..4).map(|_| v.cycle_tab(-1)).collect();
    assert_eq!(
        backward,
        [Tab::Timeline, Tab::Activity, Tab::ModelCalls, Tab::Brief],
        "← walks the same cycle backwards, wrapping"
    );
    assert_eq!(
        v.cycle_tab(1),
        Tab::ModelCalls,
        "→ is forward from brief after the backward cycle"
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
