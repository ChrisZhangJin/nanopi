use super::*;
use crate::agent::worker_timeline as tl;

/// A three-step `plan.json`, in the shape dispatch writes.
fn write_plan(dir: &Path) {
    std::fs::write(
        dir.join("plan.json"),
        r#"{"v":2,"goals":[{"goal":"fixture goal","acceptance":"fixture accepted"}],"steps":[{"text":"write the fixture","goal":1},{"text":"check the view","goal":1},{"text":"report back","goal":1}]}"#,
    )
    .unwrap();
}

/// A submitted step file, with the header `step_preview` reads.
fn submit_step(dir: &Path, num: usize) {
    let steps = dir.join("steps");
    std::fs::create_dir_all(&steps).unwrap();
    std::fs::write(
        steps.join(format!("{num:02}.md")),
        format!(
            "# Step {num}\n\nCompleted: 2026-12-22T01:00:00Z\n\n## Summary\n\nstep {num} done\n"
        ),
    )
    .unwrap();
}

fn texts(lines: &[CardLine]) -> Vec<&str> {
    lines.iter().map(|l| l.text.as_str()).collect()
}

fn find<'a>(lines: &'a [CardLine], needle: &str) -> &'a CardLine {
    lines
        .iter()
        .find(|l| l.text.contains(needle))
        .unwrap_or_else(|| panic!("no line with {needle:?} in {:#?}", texts(lines)))
}

#[test]
fn empty_dir_says_no_plan_and_no_activity() {
    let dir = tempfile::tempdir().unwrap();
    let out = lines(dir.path(), false, None);
    assert_eq!(out[0].text, "  workflow · no open request");
    assert!(matches!(out[0].kind, LineKind::Header));
    assert!(!out[0].text.contains("steps"), "no plan, no step count");
    let none = find(&out, "plan: none supplied with this dispatch");
    assert!(matches!(none.kind, LineKind::Dim));
    find(&out, "no activity recorded yet (no timeline journal)");
    assert!(!texts(&out)
        .iter()
        .any(|l| l.contains('✓') || l.contains('▶') || l.contains('○')));
}

#[test]
fn header_counts_submitted_steps_and_names_the_agent() {
    let dir = tempfile::tempdir().unwrap();
    write_plan(dir.path());
    submit_step(dir.path(), 1);
    let out = lines(dir.path(), false, Some("Newton a3"));
    assert_eq!(
        out[0].text,
        "  Newton a3 · steps 1/3 submitted · no open request"
    );

    submit_step(dir.path(), 2);
    let out = lines(dir.path(), false, Some("Newton a3"));
    assert!(
        out[0].text.contains("steps 2/3 submitted"),
        "{}",
        out[0].text
    );
}

#[test]
fn steps_show_submitted_current_and_planned_markers() {
    let dir = tempfile::tempdir().unwrap();
    write_plan(dir.path());
    submit_step(dir.path(), 1);
    let out = lines(dir.path(), false, None);
    find(&out, "  steps");

    let done = find(&out, "✓ 1. write the fixture · ");
    assert!(matches!(done.kind, LineKind::Body));
    assert!(
        !done.text.ends_with(" · ?"),
        "the submission time parses: {}",
        done.text
    );
    let current = find(&out, "▶ 2. check the view");
    assert!(matches!(current.kind, LineKind::Header));
    let planned = find(&out, "○ 3. report back");
    assert!(matches!(planned.kind, LineKind::Dim));
    assert_eq!(
        texts(&out).iter().filter(|l| l.contains('▶')).count(),
        1,
        "only the first open step is current"
    );
}

#[test]
fn an_ended_worker_has_no_current_step() {
    let dir = tempfile::tempdir().unwrap();
    write_plan(dir.path());
    submit_step(dir.path(), 1);
    let out = lines(dir.path(), true, None);
    assert!(out[0].text.ends_with(" · run ended"), "{}", out[0].text);
    assert!(!texts(&out).iter().any(|l| l.contains('▶')));
    find(&out, "○ 2. check the view");
    find(&out, "○ 3. report back");
}

#[test]
fn current_activity_names_the_open_tool_and_the_log_lists_finished_ones() {
    let dir = tempfile::tempdir().unwrap();
    let writer = tl::TimelineWriter::for_dir(dir.path());
    let dispatch = writer.begin_run();
    let done = writer.span(
        tl::Phase::Tool,
        tl::Ids::new().with_dispatch(dispatch).with_tool_call(1, 1),
        Some(tl::ToolKind::Bash),
    );
    done.end(tl::Outcome::Ok, tl::Fields::default());
    std::thread::sleep(std::time::Duration::from_millis(3));
    let open = writer.span(
        tl::Phase::Tool,
        tl::Ids::new().with_dispatch(dispatch).with_tool_call(2, 2),
        Some(tl::ToolKind::Bash),
    );
    // Left open: dropping the guard would journal a cancelled end.
    std::mem::forget(open);
    assert!(writer.flush());

    let out = lines(dir.path(), false, None);
    assert!(
        out[0].text.contains(" · running bash #2 \u{2}live="),
        "the header carries a live duration for the open tool: {}",
        out[0].text
    );
    find(&out, "  activity");
    let finished = find(&out, "→ bash #1 · ");
    assert!(finished.text.ends_with(" · ok"), "{}", finished.text);
    assert!(matches!(finished.kind, LineKind::Body));
    let running = find(&out, "→ bash #2 · ");
    assert!(
        running.text.ends_with(" · running"),
        "the open tool is listed as running: {}",
        running.text
    );
    assert!(!texts(&out)
        .iter()
        .any(|l| l.contains("no activity recorded")));
}

#[test]
fn an_open_request_reads_as_waiting_on_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let writer = tl::TimelineWriter::for_dir(dir.path());
    let dispatch = writer.begin_run();
    let open = writer.span(
        tl::Phase::Request,
        tl::Ids::new().with_dispatch(dispatch).with_request(1, 0),
        None,
    );
    std::mem::forget(open);
    assert!(writer.flush());

    let out = lines(dir.path(), false, None);
    assert!(
        out[0]
            .text
            .contains(" · waiting on model response \u{2}live="),
        "{}",
        out[0].text
    );
    find(&out, "request #1 · in progress · \u{2}live=");
}

/// Submissions 1,1,2,1 (plus a refused one) are two steps and two
/// revisions; a duplicated result line is not counted twice.
#[test]
fn revisions_and_refused_attempts_do_not_advance_progress() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("plan.json"),
        r#"{"v":2,"goals":[{"goal":"g","acceptance":"a"}],"steps":[{"text":"one","goal":1},{"text":"two","goal":1}]}"#,
    )
    .unwrap();
    let writer = tl::TimelineWriter::for_dir(dir.path());
    let dispatch = writer.begin_run();
    let mut transcript = String::new();
    for (i, (step, failed)) in [(2, true), (1, false), (1, false), (2, false), (1, false)]
        .into_iter()
        .enumerate()
    {
        let n = i as u32 + 1;
        let call = serde_json::json!({"type": "tool_call", "id": format!("c{n}"),
            "tool_name": "step_done", "arguments": {"step": step, "summary": "s"}});
        let result = serde_json::json!({"type": "tool_result",
            "tool_call_id": format!("c{n}"), "content": "r", "is_error": failed});
        transcript.push_str(&format!("{call}\n{result}\n{result}\n"));
        writer
            .span(
                tl::Phase::Tool,
                tl::Ids::new().with_dispatch(dispatch).with_tool_call(n, n),
                Some(tl::ToolKind::StepDone),
            )
            .end(
                if failed {
                    tl::Outcome::Error
                } else {
                    tl::Outcome::Ok
                },
                tl::Fields::default(),
            );
    }
    assert!(writer.flush());
    std::fs::write(dir.path().join("transcript.jsonl"), &transcript).unwrap();
    submit_step(dir.path(), 1);
    submit_step(dir.path(), 2);

    let out = lines(dir.path(), true, None);
    assert!(
        out[0].text.contains("steps 2/2 submitted · 2 revisions · "),
        "{}",
        out[0].text
    );
    assert!(find(&out, "✓ 1. one").text.ends_with(" · 2 revisions"));
    assert!(!find(&out, "✓ 2. two").text.contains("revision"));
    let count = |needle: &str| texts(&out).iter().filter(|l| l.contains(needle)).count();
    assert_eq!(count("submitted step #1"), 1, "{:#?}", texts(&out));
    assert_eq!(count("revised step #1"), 2);
    assert_eq!(count("submitted step #2"), 1);
    assert_eq!(count("step #2 not accepted"), 1);
    assert_eq!(count("history incomplete"), 0);

    // A legacy partial log keeps the file-based progress and says so.
    let partial: String = transcript
        .lines()
        .take(9)
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(dir.path().join("transcript.jsonl"), partial).unwrap();
    let out = lines(dir.path(), true, None);
    assert!(
        out[0]
            .text
            .contains("steps 2/2 submitted · at least 1 revision · "),
        "{}",
        out[0].text
    );
    find(&out, "revision history incomplete");
}
