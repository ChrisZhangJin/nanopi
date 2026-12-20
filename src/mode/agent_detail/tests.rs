fn texts(lines: &[String]) -> Vec<(LineKind, String)> {
    panel_lines(lines, false)
        .into_iter()
        .map(|l| (l.kind, l.text))
        .collect()
}

fn msg_line(role: &str, content: &str) -> String {
    serde_json::json!({"type":"message","id":"m","timestamp":"t","role":role,"content":content})
        .to_string()
}

fn call_line(id: &str, ts: &str) -> String {
    serde_json::json!({"type":"tool_call","id":id,"timestamp":ts,"tool_name":"bash","arguments":{"command":"cargo test"}}).to_string()
}

fn result_line(id: &str, ts: &str, content: &str, is_error: bool) -> String {
    serde_json::json!({"type":"tool_result","tool_call_id":id,"timestamp":ts,"content":content,"is_error":is_error}).to_string()
}

#[test]
fn live_panel_shows_full_replies_tool_calls_and_result_heads() {
    let lines: Vec<String> = vec![
        r#"{"type":"session","id":"x"}"#.to_string(),
        msg_line("user", "---\nid: a1\n---\nrun the tests"),
        call_line("c1", "t"),
        result_line(
            "c1",
            "t",
            "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7",
            false,
        ),
        result_line("c2", "t", "boom", true),
        msg_line("assistant", "First paragraph.\nSecond \u{1b}[31mline."),
        "not json".to_string(),
    ];
    let got = texts(&lines);
    let text: Vec<&str> = got.iter().map(|(_, t)| t.as_str()).collect();
    assert!(text.contains(&"▸ prompt · brief · 1 lines"), "{text:?}");
    assert!(
        !text.iter().any(|t| t.contains("id: a1")),
        "front matter stays off screen: {text:?}"
    );
    assert!(text.contains(&"  run the tests"), "{text:?}");
    assert!(text.contains(&"⚙ bash(cargo test)"), "{text:?}");
    // Unparseable stamps: the card says done, and the output is not shown.
    assert!(text.contains(&"  done"), "{text:?}");
    assert!(
        !text.iter().any(|t| t.contains("line 1")),
        "success output is not shown: {text:?}"
    );
    // A result whose call fell out of the window still says it failed.
    assert!(
        got.iter()
            .any(|(k, t)| *k == LineKind::Error && t == "✗ boom"),
        "{got:?}"
    );
    // A full reply, every line, under its heading, control characters removed.
    let at = text
        .iter()
        .position(|t| *t == "◂ response")
        .expect("response heading");
    assert_eq!(
        &text[at + 1..at + 3],
        &["First paragraph.", "Second [31mline."]
    );
    assert!(!text.iter().any(|t| t.contains('\u{1b}')));
    // A cut window says so.
    assert_eq!(
        panel_lines(&lines, true)[0].text,
        "… earlier activity not shown"
    );
}

/// The brief shows its head and points at the brief tab; other prompts
/// (steers, harness notes) are shown whole up to 40 lines.
#[test]
fn dialog_shows_prompt_blocks() {
    let brief = format!(
        "---\nid: a1\n---\n{}",
        (0..20)
            .map(|i| format!("b{i}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let steer = (0..45)
        .map(|i| format!("s{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let got = texts(&[
        msg_line("user", &brief),
        msg_line("user", "please \u{7}stop\nand report"),
        msg_line("user", &steer),
    ]);
    let text: Vec<&str> = got.iter().map(|(_, t)| t.as_str()).collect();
    assert_eq!(
        got[0],
        (LineKind::Section, "▸ prompt · brief · 20 lines".into())
    );
    assert_eq!(text[1], "  b0");
    assert_eq!(text[12], "  b11");
    assert_eq!(
        got[13],
        (
            LineKind::Dim,
            "  … 8 more lines (full text: brief tab)".into()
        )
    );
    assert_eq!(got[14], (LineKind::Section, "▸ prompt · 2 lines".into()));
    assert_eq!(&text[15..17], &["  please stop", "  and report"]);
    assert_eq!(text[17], "▸ prompt · 45 lines");
    assert_eq!(text[18], "  s0");
    assert_eq!(text[57], "  s39");
    assert_eq!(text[58], "  … 5 more lines");
    assert_eq!(text.len(), 59);
    assert!(got[1..13].iter().all(|(k, _)| *k == LineKind::Dim));
    // An empty reply adds no heading.
    assert!(texts(&[msg_line("assistant", "  ")]).is_empty());
}

/// Each call is a two-line card: the call, then how long it took,
/// `running…`, or the failure with the tail of its output.
#[test]
fn dialog_tool_cards_show_duration_running_and_failure_tail() {
    let got = texts(&[
        call_line("ok", "2026-12-11T10:00:00Z"),
        result_line("ok", "2026-12-11T10:00:01.234Z", "lots\nof\noutput", false),
        call_line("fast", "2026-12-11T10:00:00.000Z"),
        result_line("fast", "2026-12-11T10:00:00.032Z", "x", false),
        call_line("bad", "2026-12-11T10:00:00Z"),
        result_line(
            "bad",
            "2026-12-11T10:00:02Z",
            "e1\ne2\n\x1b[1me3\ne4\n",
            true,
        ),
        call_line("live", "2026-12-11T10:00:03Z"),
    ]);
    let want: Vec<(LineKind, String)> = [
        (LineKind::Header, "⚙ bash(cargo test)"),
        (LineKind::Dim, "  Took 1.2s"),
        (LineKind::Header, "⚙ bash(cargo test)"),
        (LineKind::Dim, "  Took 32ms"),
        (LineKind::Header, "⚙ bash(cargo test)"),
        (LineKind::Error, "  ✗ Took 2.0s"),
        (LineKind::Error, "    e2"),
        (LineKind::Error, "    [1me3"),
        (LineKind::Error, "    e4"),
        (LineKind::Header, "⚙ bash(cargo test)"),
        (LineKind::Dim, "  running…"),
    ]
    .into_iter()
    .map(|(k, t)| (k, t.to_string()))
    .collect();
    assert_eq!(got, want);
    assert_eq!(
        took("2026-12-11T10:00:00Z", "2026-12-11T10:02:05Z").as_deref(),
        Some("2m05s")
    );
    assert_eq!(took("t", "2026-12-11T10:02:05Z"), None);
}

use super::*;
use std::time::Duration;

fn row(
    id: &str,
    state: AgentState,
    elapsed: u64,
    ago: Option<u64>,
    label: Option<&str>,
) -> AgentRow {
    AgentRow {
        id: id.into(),
        state,
        elapsed_secs: elapsed,
        finished_ago_secs: ago,
        role: None,
        label: label.map(String::from),
        codename: None,
        task_line: None,
        model: None,
    }
}

// ── rows ─────────────────────────────────────────────────────────

#[test]
fn rows_order_live_first_then_finished_most_recent_first() {
    let mut rows = vec![
        row("a1", AgentState::Completed, 10, Some(300), None),
        row("a10", AgentState::Running, 5, None, None),
        row("a2", AgentState::Failed, 10, Some(5), None),
        row("a9", AgentState::Queued, 0, None, None),
        row("a3", AgentState::Stopped, 10, Some(5), None),
    ];
    order_rows(&mut rows);
    let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    // Live by id (numeric, so a9 before a10), then finished: a3 and a2
    // tie on recency (higher id first), a1 is oldest.
    assert_eq!(ids, ["a9", "a10", "a3", "a2", "a1"]);
}

#[test]
fn build_row_names_from_label_role_or_task() {
    let brief = "---\nid: a1\nrole: reviewer\nlabel: review auth\nstate: done\n---\n\n# Brief\n\n## Task\n\nlook at login\n\n## Role\n\nreviewer\n";
    let r = build_row("a1", AgentState::Completed, 3, Some(1), brief);
    assert_eq!(r.name(), "review auth");
    assert_eq!(r.role.as_deref(), Some("reviewer"));
    assert_eq!(r.task_line.as_deref(), Some("look at login"));

    let no_label = "---\nid: a1\nrole: (default)\nlabel: (none)\n---\n\n# Brief\n\n## Task\n\nlook at login\n\n## Role\n\n(default)\n";
    let r = build_row("a1", AgentState::Running, 3, None, no_label);
    assert_eq!(r.name(), "look at login");
    assert_eq!(
        build_row("a7", AgentState::Running, 0, None, "").name(),
        "#a7"
    );
}

#[test]
fn build_row_strips_control_characters() {
    let brief = "---\nlabel: hi\u{1b}[31mred\u{7}\n---\n";
    let r = build_row("a1", AgentState::Running, 0, None, brief);
    assert_eq!(r.label.as_deref(), Some("hi[31mred"));
}

/// The agent's name shows next to its id, and queries can find it.
#[test]
fn agents_are_known_by_their_name_too() {
    let brief =
        "---\nid: a2\nlabel: install the skill\nname: Curie\n---\n\n# Brief\n\n## Task\n\ndo it\n";
    let r = build_row("a2", AgentState::Running, 5, None, brief);
    assert_eq!(r.codename.as_deref(), Some("Curie"));
    assert_eq!(
        picker_items(&[r.clone()])[0].0,
        "● a2  Curie · install the skill"
    );
    assert_eq!(resolve_agent("curie", &[r]), Ok("a2".to_string()));
}

#[test]
fn picker_items_carry_glyph_id_name_and_clock() {
    let items = picker_items(&[
        row("a2", AgentState::Running, 65, None, Some("busy")),
        row("a1", AgentState::Completed, 9, Some(4), Some("done one")),
    ]);
    assert_eq!(
        items[0],
        (
            "● a2  busy".to_string(),
            "running 1m05s".to_string(),
            "a2".to_string()
        )
    );
    assert_eq!(items[1].0, "✓ a1  done one");
    assert_eq!(items[1].1, "done 9s");
    assert_eq!(items[1].2, "a1");
}

#[test]
fn picker_names_are_clipped_by_display_width() {
    let long = "日本語".repeat(30);
    let items = picker_items(&[row("a1", AgentState::Running, 0, None, Some(&long))]);
    assert!(
        display_width(&items[0].0) <= 3 + 4 + PICKER_NAME_COLS,
        "{}",
        items[0].0
    );
    assert!(items[0].0.ends_with('…'));
}

// ── resolution ───────────────────────────────────────────────────

fn named(id: &str, state: AgentState, label: &str) -> AgentRow {
    row(id, state, 1, state.is_terminal().then_some(1), Some(label))
}

#[test]
fn resolve_finds_finished_agents_by_id_and_name() {
    let rows = vec![
        named("a1", AgentState::Completed, "Alpha"),
        named("a2", AgentState::Running, "bravo"),
    ];
    assert_eq!(resolve_agent("a1", &rows), Ok("a1".into()));
    assert_eq!(resolve_agent(" A2 ", &rows), Ok("a2".into()));
    assert_eq!(resolve_agent("alp", &rows), Ok("a1".into()));
    assert_eq!(resolve_agent("BRA", &rows), Ok("a2".into()));
}

#[test]
fn resolve_ambiguous_name_lists_candidates_and_picks_nothing() {
    let rows = vec![
        named("a1", AgentState::Completed, "build api"),
        named("a2", AgentState::Failed, "build ui"),
        named("a3", AgentState::Running, "test"),
    ];
    let err = resolve_agent("build", &rows).unwrap_err();
    assert!(
        err.contains("a1") && err.contains("a2") && !err.contains("a3"),
        "{err}"
    );
    assert!(err.contains("2 agents"), "{err}");
}

#[test]
fn resolve_unknown_is_one_line() {
    let rows = vec![named("a1", AgentState::Completed, "alpha")];
    for q in ["a9", "nope"] {
        let err = resolve_agent(q, &rows).unwrap_err();
        assert!(!err.contains('\n'), "{err}");
        assert!(err.contains("no agent"), "{err}");
    }
    assert_eq!(
        resolve_agent("a1", &[]),
        Err("no agents in this session".into())
    );
}

#[test]
fn agent_id_shape() {
    assert!(is_agent_id("a1") && is_agent_id("a42"));
    assert!(!is_agent_id("a") && !is_agent_id("alpha") && !is_agent_id("1") && !is_agent_id("a1b"));
}

#[test]
fn agent_list_groups_all_rows_once_and_leaves_details_out() {
    assert_eq!(list_lines(&[], 80)[0].to_string(), "no agents in this run");
    let mut live = row(
        "a1",
        AgentState::Running,
        117,
        None,
        Some("优化启动与终端底栏"),
    );
    live.codename = Some("Ritchie 2".into());
    let mut queued = row("a2", AgentState::Queued, 5, None, Some("Turing"));
    queued.codename = Some("Unknown codename".into());
    let mut done = row("a3", AgentState::Completed, 70, Some(1), Some("修复测试"));
    done.codename = Some("Curie".into());
    let old = row("a4", AgentState::Failed, 8, Some(3), Some("Turing"));
    let rows = [live, queued, done, old];
    let wide = list_lines(&rows, 120)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        wide.contains("a1 Ritchie 2 · running 1m57s · 优化启动与终端底栏"),
        "{wide}"
    );
    assert!(
        wide.contains("a2 Unknown codename · queued 5s") && wide.contains("a3 Curie · done 1m10s"),
        "{wide}"
    );
    assert!(wide.find("active").unwrap() < wide.find("a2").unwrap());
    assert!(wide.find("a2").unwrap() < wide.find("finished").unwrap());
    assert!(wide.find("finished").unwrap() < wide.find("a3").unwrap());
    for id in ["a1", "a2", "a3", "a4"] {
        assert_eq!(wide.matches(id).count(), 1, "{wide}");
    }
    assert!(
        !wide.contains("report.md") && !wide.contains("艾伦·图灵"),
        "{wide}"
    );
    let narrow = list_lines(&rows, 30)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    assert!(narrow
        .iter()
        .any(|line| line.contains("a1") && line.ends_with("running 1m57s")));
    let bios = narrow
        .iter()
        .filter_map(|line| line.strip_prefix("    "))
        .collect::<Vec<_>>();
    assert!(bios.len() > 2);
    assert!(bios.iter().all(|line| display_width(line) <= 26));
    let normalized = |s: &str| s.replace(' ', "");
    let complete = ["Ritchie", "Curie"]
        .map(|name| crate::agent::names::biography(name).unwrap())
        .concat();
    assert_eq!(normalized(&bios.concat()), normalized(&complete));
}

// ── parsing ──────────────────────────────────────────────────────

#[test]
fn task_text_stops_at_the_role_section() {
    let b = "---\nid: a1\n---\n\n# Brief\n\n## Task\n\nline one\nline two\n\n## Role\n\nr\n\n## Tools\n\n(all)\n\n## Model\n\n(inherit)\n\n<!-- nanopi:amendments -->\n";
    assert_eq!(task_text(b).as_deref(), Some("line one\nline two"));
    assert_eq!(task_text("just text").as_deref(), Some("just text"));
    assert_eq!(task_text("---\nid: a1\n---\n"), None);
}

/// Design §5.3 / T10: the timeline files hold only the tool enum and the
/// `call` ordinal. The readable `$ command` is produced at display time
/// from the local transcript, so a secret that only exists in a command
/// argument reaches the screen and never the journal.
#[test]
fn timeline_tab_labels_come_from_the_transcript_and_never_reach_the_files() {
    use crate::agent::worker_timeline as tl;
    const SECRET: &str = "sk-TIMELINE-SECRET-9f3a";
    let dir = crate::ScratchPath::dir("nanopi-timeline-tab-");

    // The transcript is the only place the command (and its secret) lives.
    let session = dir.join("transcript.jsonl");
    std::fs::write(
        &session,
        [
            serde_json::json!({"type":"session","version":2}).to_string(),
            serde_json::json!({
                "type":"tool_call","id":"c1","timestamp":"t","tool_name":"bash",
                "arguments":{"command":format!("export TOKEN={SECRET} && cargo build --release")}
            })
            .to_string(),
            serde_json::json!({"type":"tool_result","tool_call_id":"c1","timestamp":"t","content":format!("built with {SECRET}"),"is_error":false})
                .to_string(),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();

    // One dispatch written the way the hooks write it: a bash tool span
    // with `call` 1, and no free text anywhere.
    let writer = tl::TimelineWriter::for_dir(&*dir);
    let dispatch = writer.begin_run();
    let ids = tl::Ids::new()
        .with_dispatch(dispatch)
        .with_tool_call(1, 1)
        .with_turn(1);
    let tool = writer.span(tl::Phase::Tool, ids, Some(tl::ToolKind::Bash));
    std::thread::sleep(std::time::Duration::from_millis(5));
    tool.end(
        tl::Outcome::Ok,
        tl::Fields {
            out_bytes: Some(4096),
            ..tl::Fields::default()
        },
    );
    writer.end_run(dispatch, tl::Outcome::Ok);
    assert!(writer.flush(), "journal drained");

    // Display: the label is read from the transcript now.
    let lines = timeline_lines(&*dir, true, 200);
    let text: Vec<String> = lines.iter().map(|l| l.text.clone()).collect();
    let joined = text.join("\n");
    assert!(
        joined.contains(&format!("$ export TOKEN={SECRET}")),
        "the command label is rendered from the transcript: {joined}"
    );
    assert!(joined.contains("longest spans"), "{joined}");

    // Privacy: nothing the timeline module writes contains it.
    for name in [tl::FILE, tl::SUMMARY_FILE, tl::LIVE_FILE] {
        let path = dir.join(name);
        if let Ok(body) = std::fs::read_to_string(&path) {
            assert!(!body.contains(SECRET), "{name} leaked the secret");
            assert!(!body.contains("cargo"), "{name} carries no command text");
        }
    }
    assert!(dir.join(tl::FILE).exists(), "the journal was written");
}

/// A missing transcript falls back to `bash #14` rather than inventing a
/// label, and the summary cache is used when it matches the journal.
#[test]
fn timeline_tab_without_a_transcript_falls_back_to_the_call_ordinal() {
    use crate::agent::worker_timeline as tl;
    let dir = crate::ScratchPath::dir("nanopi-timeline-notranscript-");
    let writer = tl::TimelineWriter::for_dir(&*dir);
    let dispatch = writer.begin_run();
    let ids = tl::Ids::new()
        .with_dispatch(dispatch)
        .with_tool_call(14, 2)
        .with_turn(3);
    let tool = writer.span(tl::Phase::Tool, ids, Some(tl::ToolKind::Bash));
    std::thread::sleep(std::time::Duration::from_millis(5));
    tool.end(tl::Outcome::Ok, tl::Fields::default());
    writer.end_run(dispatch, tl::Outcome::Ok);
    assert!(writer.flush());

    let joined: String = timeline_lines(&*dir, true, 200)
        .iter()
        .map(|l| l.text.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("bash #14"), "{joined}");
    assert!(joined.contains("call 14"), "{joined}");
    assert!(
        joined.contains("reconciled"),
        "a closed run reports reconciliation: {joined}"
    );

    // Plain mode keeps the drill-down ids out of the span rows
    // (todo-0.19.1 #2); the tool name stays.
    let plain: String = timeline_lines(&*dir, false, 200)
        .iter()
        .map(|l| l.text.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(plain.contains("bash #14"), "{plain}");
    assert!(
        !plain.contains("call 14") && !plain.contains("batch 2"),
        "detail ids stay behind detail=true: {plain}"
    );
}

// ── loaders (real files) ─────────────────────────────────────────

fn entry_for(
    dir: &Path,
    state: AgentState,
    started: Instant,
    finished: Option<Instant>,
) -> AgentEntry {
    AgentEntry {
        route: Default::default(),
        id: "a1".into(),
        pid: None,
        transcript_start: None,
        state,
        started,
        finished,
        dir: dir.to_path_buf(),
    }
}

#[test]
fn collect_rows_orders_live_before_finished() {
    let root = tempfile::tempdir().unwrap();
    let mk = |id: &str, label: &str| {
        let dir = root.path().join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("brief.md"),
            format!("---\nid: {id}\nlabel: {label}\n---\n"),
        )
        .unwrap();
        dir
    };
    let t0 = Instant::now();
    let mut snapshot = Vec::new();
    for (id, label, state, fin) in [
        ("a1", "first", AgentState::Completed, Some(10)),
        ("a2", "second", AgentState::Running, None),
        ("a3", "third", AgentState::Failed, Some(20)),
    ] {
        let mut e = entry_for(
            &mk(id, label),
            state,
            t0,
            fin.map(|s| t0 + Duration::from_secs(s)),
        );
        e.id = id.into();
        snapshot.push(e);
    }
    let rows = collect_rows(&snapshot, t0 + Duration::from_secs(100));
    let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["a2", "a3", "a1"]);
    assert_eq!(rows[0].elapsed_secs, 100);
    assert_eq!(rows[1].elapsed_secs, 20);
    assert_eq!(rows[1].finished_ago_secs, Some(80));
}

// ── timeline top summary (todo-0.19.1 #2) ────────────────────────

use crate::agent::worker_timeline as tl;

/// One journal line hand-written the way the hooks write it, so a fixture
/// needs no writer and stays on one clock axis.
fn tl_line(kind: tl::Kind, proc: tl::Id, seq: u64, mono: u64) -> tl::TimelineLine {
    let mut line = tl::TimelineLine::new(kind, proc, seq, mono);
    line.v = tl::VERSION;
    line
}

/// A plan.json plus two submitted steps, the shape dispatch writes.
fn write_plan_with_steps(dir: &std::path::Path, total: usize, submitted: &[usize]) {
    let goals = r#"[{"goal":"g","acceptance":"a"}]"#;
    let steps: Vec<String> = (1..=total)
        .map(|n| format!(r#"{{"text":"step {n}","goal":1}}"#))
        .collect();
    std::fs::write(
        dir.join("plan.json"),
        format!(r#"{{"v":2,"goals":{goals},"steps":[{}]}}"#, steps.join(",")),
    )
    .unwrap();
    for n in submitted {
        std::fs::create_dir_all(dir.join("steps")).unwrap();
        std::fs::write(dir.join("steps").join(format!("{n:02}.md")), "done").unwrap();
    }
}

#[test]
fn timeline_top_summary_shows_step_progress_and_live_activity() {
    let dir = crate::ScratchPath::dir("nanopi-timeline-summary-");
    write_plan_with_steps(&*dir, 3, &[1, 3]);

    // A worker mid-request: headers open, no end recorded.
    let sup = tl::Id::random();
    let child = tl::Id::random();
    let dispatch = tl::Id::random();
    let mut lines = Vec::new();
    let mut run = tl_line(tl::Kind::RunStart, sup, 1, 0);
    run.dispatch = Some(dispatch);
    lines.push(run);
    let mut start = tl_line(tl::Kind::ProcStart, sup, 2, 10);
    start.target_proc = Some(child);
    start.dispatch = Some(dispatch);
    lines.push(start);
    lines.push(tl_line(tl::Kind::Boot, child, 3, 100));
    let mut span = tl_line(tl::Kind::Begin, child, 4, 200);
    span.id = Some(1);
    span.ph = Some(tl::Phase::Headers);
    span.req = Some(2);
    lines.push(span);

    std::fs::write(
        dir.join(tl::FILE),
        lines
            .iter()
            .map(|l| serde_json::to_string(l).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    let text: String = timeline_lines(&*dir, false, 200)
        .iter()
        .map(|l| l.text.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("steps: 2/3 done"), "{text}");
    assert!(
        text.contains("waiting for response headers"),
        "the open headers span is the wait: {text}"
    );
    // A wait without a recorded failed try names no invented reason.
    assert!(
        !text.contains("network error") && !text.contains("HTTP "),
        "{text}"
    );
    assert!(text.contains("end not recorded"), "{text}");
    // Narrow panel: the summary wraps instead of clipping away.
    let narrow: String = timeline_lines(&*dir, false, 40)
        .iter()
        .map(|l| l.text.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(narrow.contains("steps:"), "{narrow}");
    assert!(narrow.contains("activity:"), "{narrow}");
}

#[test]
fn timeline_top_summary_shows_a_terminal_run_and_full_steps() {
    let dir = crate::ScratchPath::dir("nanopi-timeline-done-");
    write_plan_with_steps(&*dir, 2, &[1, 2]);
    let sup = tl::Id::random();
    let child = tl::Id::random();
    let dispatch = tl::Id::random();
    let mut lines = Vec::new();
    let mut run = tl_line(tl::Kind::RunStart, sup, 1, 0);
    run.dispatch = Some(dispatch);
    lines.push(run);
    let mut start = tl_line(tl::Kind::ProcStart, sup, 2, 10);
    start.target_proc = Some(child);
    start.dispatch = Some(dispatch);
    lines.push(start);
    lines.push(tl_line(tl::Kind::Boot, child, 3, 100));
    let mut begin = tl_line(tl::Kind::Begin, child, 4, 200);
    begin.id = Some(1);
    begin.ph = Some(tl::Phase::Tool);
    begin.tool = Some(tl::ToolKind::Bash);
    lines.push(begin);
    let mut end = tl_line(tl::Kind::End, child, 5, 1_200);
    end.id = Some(1);
    end.ph = Some(tl::Phase::Tool);
    end.outcome = Some(tl::Outcome::Ok);
    lines.push(end);
    let mut exit = tl_line(tl::Kind::ProcExit, sup, 6, 2_000);
    exit.target_proc = Some(child);
    exit.dispatch = Some(dispatch);
    exit.outcome = Some(tl::Outcome::Ok);
    lines.push(exit);
    let mut run_end = tl_line(tl::Kind::RunEnd, sup, 7, 2_000);
    run_end.dispatch = Some(dispatch);
    run_end.outcome = Some(tl::Outcome::Ok);
    lines.push(run_end);
    std::fs::write(
        dir.join(tl::FILE),
        lines
            .iter()
            .map(|l| serde_json::to_string(l).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    let text: String = timeline_lines(&*dir, false, 200)
        .iter()
        .map(|l| l.text.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("steps: 2/2 done"), "{text}");
    assert!(text.contains("activity: finished (ok)"), "{text}");
    assert!(
        !text.contains("end not recorded"),
        "a terminal record needs no caveat: {text}"
    );
}

#[test]
fn timeline_top_summary_says_unknown_without_data_and_never_invents_steps() {
    // Nothing recorded at all.
    let dir = crate::ScratchPath::dir("nanopi-timeline-unknown-");
    let text: String = timeline_lines(&*dir, false, 200)
        .iter()
        .map(|l| l.text.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("steps: no plan recorded"), "{text}");
    assert!(
        text.contains("activity: unknown (nothing recorded)"),
        "{text}"
    );
    assert!(!text.contains("steps: 0/"), "no invented total: {text}");

    // A journal exists but holds no readable record: unknown, not guessed.
    let dir2 = crate::ScratchPath::dir("nanopi-timeline-empty-");
    std::fs::write(dir2.join(tl::FILE), "").unwrap();
    let text2: String = timeline_lines(&*dir2, false, 200)
        .iter()
        .map(|l| l.text.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text2.contains("unknown (nothing recorded)"), "{text2}");
}

#[test]
fn timeline_summary_requests_and_batches_only_in_detail() {
    let dir = crate::ScratchPath::dir("nanopi-timeline-detail-");
    let sup = tl::Id::random();
    let child = tl::Id::random();
    let dispatch = tl::Id::random();
    let mut lines = Vec::new();
    let mut run = tl_line(tl::Kind::RunStart, sup, 1, 0);
    run.dispatch = Some(dispatch);
    lines.push(run);
    let mut start = tl_line(tl::Kind::ProcStart, sup, 2, 10);
    start.target_proc = Some(child);
    start.dispatch = Some(dispatch);
    lines.push(start);
    lines.push(tl_line(tl::Kind::Boot, child, 3, 100));
    let mut begin = tl_line(tl::Kind::Begin, child, 4, 200);
    begin.id = Some(1);
    begin.ph = Some(tl::Phase::Tool);
    begin.tool = Some(tl::ToolKind::Bash);
    begin.req = Some(7);
    begin.batch = Some(2);
    lines.push(begin);
    let mut end = tl_line(tl::Kind::End, child, 5, 1_200);
    end.id = Some(1);
    end.ph = Some(tl::Phase::Tool);
    end.batch = Some(2);
    end.outcome = Some(tl::Outcome::Ok);
    lines.push(end);
    let mut exit = tl_line(tl::Kind::ProcExit, sup, 6, 2_000);
    exit.target_proc = Some(child);
    exit.dispatch = Some(dispatch);
    lines.push(exit);
    let mut run_end = tl_line(tl::Kind::RunEnd, sup, 7, 2_000);
    run_end.dispatch = Some(dispatch);
    run_end.outcome = Some(tl::Outcome::Ok);
    lines.push(run_end);
    std::fs::write(
        dir.join(tl::FILE),
        lines
            .iter()
            .map(|l| serde_json::to_string(l).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    // The top summary is identical in both modes and carries neither the
    // request number nor a batch: those stay in the detail drill-down.
    let plain: String = timeline_lines(&*dir, false, 200)
        .iter()
        .take(2)
        .map(|l| l.text.clone())
        .collect::<Vec<_>>()
        .join("\n");
    let detailed: String = timeline_lines(&*dir, true, 200)
        .iter()
        .take(2)
        .map(|l| l.text.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(plain, detailed, "{plain} vs {detailed}");
    assert!(
        !plain.contains("req 7") && !plain.contains("batch 2"),
        "{plain}"
    );
    let full: String = timeline_lines(&*dir, true, 200)
        .iter()
        .map(|l| l.text.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(full.contains("req 7"), "{full}");
    assert!(full.contains("batch 2"), "{full}");
}
