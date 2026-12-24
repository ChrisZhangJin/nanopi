use super::*;
use crate::agent::brief::{DispatchPlan, EstimatedCalls};
use crate::agent::worker_timeline::{Fields, Ids};
use crate::util::time::now_millis;

fn render(
    calls: &ModelCalls,
    labels: &CommandLabels,
    plan: Option<&DispatchPlan>,
) -> Vec<CardLine> {
    super::render(calls, labels, plan, &SessionLog::default(), None, None)
}

/// The same view with the drill-down open for `#sel` (0 = the newest
/// request), the way `d` on the Model Requests tab shows it.
fn detail(
    calls: &ModelCalls,
    labels: &CommandLabels,
    plan: Option<&DispatchPlan>,
    sel: u32,
) -> Vec<CardLine> {
    super::render(calls, labels, plan, &SessionLog::default(), Some(sel), None)
}

fn pid(n: u8) -> Id {
    Id::from_hex(&format!("{n:02x}").repeat(16)).unwrap()
}

struct J {
    proc: Id,
    seq: u64,
    lines: Vec<TimelineLine>,
}

impl J {
    fn new(proc: Id) -> Self {
        Self {
            proc,
            seq: 0,
            lines: vec![],
        }
    }
    fn push(&mut self, l: TimelineLine) {
        self.lines.push(l);
        self.seq += 1;
    }
    fn span(
        &mut self,
        id: u32,
        ph: Phase,
        ids: Ids,
        from: u64,
        to: Option<u64>,
        outcome: Outcome,
        f: Fields,
        tool: Option<ToolKind>,
    ) {
        let mut b = TimelineLine::new(Kind::Begin, self.proc, self.seq, from)
            .span(id, ph)
            .ids(ids);
        if let Some(t) = tool {
            b = b.tool(t);
        }
        self.push(b);
        if let Some(to) = to {
            let mut e = TimelineLine::new(Kind::End, self.proc, self.seq, to)
                .span(id, ph)
                .ids(ids)
                .outcome(outcome)
                .fields(f)
                .from_mono(from);
            if let Some(t) = tool {
                e = e.tool(t);
            }
            self.push(e);
        }
    }
}

fn rq(req: u32, try_: u32) -> Ids {
    Ids {
        req: Some(req),
        try_: Some(try_),
        ..Ids::default()
    }
}

fn tool_ids(call: u32, req: Option<u32>) -> Ids {
    Ids {
        call: Some(call),
        batch: Some(1),
        req,
        ..Ids::default()
    }
}

fn text(lines: &[CardLine]) -> String {
    // Render live markers the way the panel draw does: "now" is at least
    // 60 s past the newest fixture stamp (fixture `at` values are unix
    // ms, e.g. 1_700_000_000_000), so an open span reads as a small
    // elapsed time, never a huge one.
    let now = lines
        .iter()
        .filter_map(|l| {
            let at = l.text.find(LIVE_MARK)? + LIVE_MARK.len();
            let digits = l.text[at..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .count();
            l.text[at..at + digits].parse::<u64>().ok()
        })
        .max()
        .map_or_else(now_millis, |start| start + 60_000);
    lines
        .iter()
        .map(|l| super::render_live(&l.text, now))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A request that is retried once, then succeeds and asks for two
/// tools (one fails); the tools are linked by their recorded `req`.
fn retried_with_two_tools() -> Vec<TimelineLine> {
    let mut j = J::new(pid(1));
    let ok = Fields::default();
    j.span(
        1,
        Phase::Request,
        Ids {
            req: Some(1),
            ..Ids::default()
        },
        0,
        Some(9_000),
        Outcome::Ok,
        ok,
        None,
    );
    j.span(
        2,
        Phase::Headers,
        rq(1, 0),
        0,
        Some(2_000),
        Outcome::Error,
        Fields::failure(Some(529), None),
        None,
    );
    j.span(
        3,
        Phase::RetryWait,
        rq(1, 0),
        2_000,
        Some(4_000),
        Outcome::Ok,
        Fields::wait(2_000),
        None,
    );
    j.span(
        4,
        Phase::Headers,
        rq(1, 1),
        4_000,
        Some(5_000),
        Outcome::Ok,
        ok,
        None,
    );
    j.span(
        5,
        Phase::Body,
        rq(1, 1),
        5_000,
        Some(9_000),
        Outcome::Ok,
        Fields {
            bytes: Some(4096),
            ..ok
        },
        None,
    );
    j.span(
        6,
        Phase::Tool,
        tool_ids(1, Some(1)),
        9_100,
        Some(9_400),
        Outcome::Ok,
        ok,
        Some(ToolKind::Bash),
    );
    j.span(
        7,
        Phase::Tool,
        tool_ids(2, Some(1)),
        9_100,
        Some(9_200),
        Outcome::Error,
        ok,
        Some(ToolKind::Read),
    );
    // Second request: text only, run ends.
    j.span(
        8,
        Phase::Request,
        Ids {
            req: Some(2),
            ..Ids::default()
        },
        10_000,
        Some(11_000),
        Outcome::Ok,
        ok,
        None,
    );
    j.span(
        9,
        Phase::Headers,
        rq(2, 0),
        10_000,
        Some(10_500),
        Outcome::Ok,
        ok,
        None,
    );
    j.span(
        10,
        Phase::Body,
        rq(2, 0),
        10_500,
        Some(11_000),
        Outcome::Ok,
        ok,
        None,
    );
    j.push(TimelineLine::new(Kind::RunEnd, pid(1), j.seq, 12_000));
    j.lines
}

fn labels_for(dir: &Path, calls: &[(&str, serde_json::Value)]) -> CommandLabels {
    let body: String = calls
        .iter()
        .map(|(n, a)| serde_json::json!({"type":"tool_call","id":"x","timestamp":"t","tool_name":n,"arguments":a}).to_string() + "\n")
        .collect();
    std::fs::write(dir.join("transcript.jsonl"), body).unwrap();
    CommandLabels::load(dir)
}

/// Fixture (c): the drill-down says where a request's input came from,
/// never guessing a payload. A tool-result delta is named and marked
/// "Reconstructed from session"; a compaction gap says the full input
/// was not recorded instead of inventing one.
#[test]
fn fixture_input_sources_are_named_and_gaps_admitted() {
    let dir = tempfile::tempdir().unwrap();
    let journal: String = journal_with_input_sources()
        .iter()
        .map(|line| format!("{}\n", serde_json::to_string(line).unwrap()))
        .collect();
    std::fs::write(dir.path().join(tl::FILE), journal).unwrap();

    // Request #2 follows a completed tool exchange: a real delta, whose
    // excerpt comes from the transcript (hence "Reconstructed from session").
    let tool_call = serde_json::json!({"type":"tool_call","id":"t1","timestamp":"2026-12-21T12:00:01+08:00","tool_name":"read","arguments":{"path":"src/a.rs"}}).to_string();
    let tool_result = serde_json::json!({"type":"tool_result","tool_call_id":"t1","timestamp":"2026-12-21T12:00:02+08:00","content":"a real tool result line"}).to_string();
    let reply = serde_json::json!({"type":"message","id":"m","timestamp":"2026-12-21T12:00:03+08:00","role":"assistant","content":"the second reply"}).to_string();
    std::fs::write(
        dir.path().join("transcript.jsonl"),
        format!("{tool_call}\n{tool_result}\n{reply}\n"),
    )
    .unwrap();
    let t = text(&super::load(dir.path(), false, Some(2)).0);
    assert!(
        t.contains("Input: 1 tool result(s) from the prior request (context delta) · Reconstructed from session"),
        "{t}"
    );
    assert!(t.contains("a real tool result line"), "{t}");

    // A compaction span between requests breaks the chain: the next
    // request must not be attributed a delta it cannot prove. Rewrite
    // the last request (seq 4) as a gap by shifting its sequence, so
    // `record_inputs` sees the discontinuity and reports Compacted.
    let mut lines = journal_with_input_sources();
    for l in &mut lines {
        if l.ph == Some(Phase::Request) && l.k == Kind::Begin && l.req == Some(2) {
            l.seq += 5;
        }
    }
    let t = text(&super::render(
        &collect(&lines),
        &CommandLabels::default(),
        None,
        &SessionLog::default(),
        Some(2),
        None,
    ));
    assert!(
        t.contains("Input: context compacted — full input not recorded"),
        "{t}"
    );
    assert!(!t.contains("Input: 1 tool result(s)"), "{t}");
}

/// Fixture (d): an old journal records tool spans with no request link.
/// The view admits the link is unknown and lists those tools separately
/// without a `#` — it never guesses a request by time or order.
#[test]
fn fixture_old_journal_lists_unlinked_tools_without_guessing() {
    let mut lines = retried_with_two_tools();
    // An old journal recorded tool spans without a request link.
    for l in &mut lines {
        if l.ph == Some(Phase::Tool) {
            l.req = None;
        }
    }
    let calls = collect(&lines);
    let labels = CommandLabels::default();
    let t = text(&render(&calls, &labels, None));
    assert!(
        t.contains("tools per request: unknown (no recorded request link in this journal; not inferred from timing)"),
        "{t}"
    );
    assert!(
        t.contains("tool activity without a recorded request (2):"),
        "{t}"
    );
    // The unlinked tool rows carry no ` · #n` linkage marker.
    for line in t.lines().filter(|l| l.contains("→ tool")) {
        assert!(!line.contains(" · #"), "guessed a link: {line}");
    }
    assert!(
        !t.contains("text-only reply"),
        "no request may claim a text-only reply: {t}"
    );
}

/// Fixture (e): transcript-derived tool results are protective. Secret
/// keys become `***`, control characters never reach the panel and an
/// over-long line is capped with an ellipsis.
#[test]
fn fixture_tool_results_are_redacted_clean_and_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = J::new(pid(1));
    // Request 1 with a linked tool (producer); request 2 consumes its
    // result as a context delta. Two requests in one intact turn.
    let ids = Ids::new().with_turn(1);
    journal.span(
        1,
        Phase::Request,
        ids.with_request(1, 0),
        0,
        Some(1_000),
        Outcome::Ok,
        Fields::default(),
        None,
    );
    journal.span(
        2,
        Phase::Tool,
        ids.with_tool_call(1, 1).with_request(1, 0),
        1_100,
        Some(1_200),
        Outcome::Ok,
        Fields::default(),
        Some(ToolKind::Read),
    );
    journal.span(
        3,
        Phase::Request,
        ids.with_request(2, 0),
        2_000,
        Some(3_000),
        Outcome::Ok,
        Fields::default(),
        None,
    );
    let dispatch = pid(3);
    for l in &mut journal.lines {
        l.dispatch = Some(dispatch);
    }
    let mut start = TimelineLine::new(Kind::ProcStart, pid(2), 0, 0)
        .dispatch(dispatch)
        .target(pid(1));
    start.attempt = Some(1);
    start.cont = Some(0);
    journal.lines.insert(0, start);

    let long = "x".repeat(300);
    let result =
        format!("key sk-live-abcdefghijklmnopqrstuvwxyz0123 ok\n\u{1b}[31mred\u{1b}[0m\n{long}\n");
    let transcript = [
        serde_json::json!({"type":"tool_call","id":"t1","timestamp":"2026-12-21T12:00:00+08:00","tool_name":"read","arguments":{"path":"src/a.rs"}}).to_string(),
        serde_json::json!({"type":"tool_result","tool_call_id":"t1","timestamp":"2026-12-21T12:00:01+08:00","content":result}).to_string(),
        serde_json::json!({"type":"message","id":"m","timestamp":"2026-12-21T12:00:02+08:00","role":"assistant","content":"done"}).to_string(),
    ].join("\n") + "\n";
    let body = journal
        .lines
        .iter()
        .map(|l| serde_json::to_string(l).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(dir.path().join(tl::FILE), body).unwrap();
    std::fs::write(dir.path().join("transcript.jsonl"), transcript).unwrap();

    let t = text(&super::load(dir.path(), false, Some(2)).0);
    assert!(t.contains("***"), "the secret is redacted: {t}");
    assert!(
        !t.contains("sk-live-abcdefghijklmnopqrstuvwxyz0123"),
        "the key must never appear: {t}"
    );
    assert!(
        !t.contains('\u{1b}'),
        "control characters never render: {t}"
    );
    assert!(
        t.contains(&format!("{}…", "x".repeat(160))),
        "the over-long line is capped with an ellipsis: {t}"
    );
}

#[test]
fn retries_tries_and_linked_tools_render() {
    let calls = collect(&retried_with_two_tools());
    assert_eq!(calls.linkage, Linkage::Recorded);
    assert_eq!(calls.requests.len(), 2);
    let r = &calls.requests[0];
    assert_eq!(r.tries.len(), 2);
    assert_eq!(r.tries[0].status, Some(529));
    assert_eq!(r.tries[0].retry_wait_ms, Some(2_000));
    assert_eq!(
        (r.tries[1].headers_ms, r.tries[1].body_ms),
        (Some(1_000), Some(4_000))
    );
    assert_eq!(r.tools.len(), 2);
    assert!(calls.requests[1].tools.is_empty());

    let dir = tempfile::tempdir().unwrap();
    let labels = labels_for(
        dir.path(),
        &[
            ("bash", serde_json::json!({"command": "cargo test --lib x"})),
            ("read", serde_json::json!({"path": "src/a.rs"})),
        ],
    );
    let t = text(&render(&calls, &labels, None));
    assert!(t.contains("2 request(s) · 1 retried"), "{t}");
    // The HTTP status and the stream result are separate facts:
    // a status is never printed as `failed HTTP …`.
    assert!(!t.contains("failed HTTP"), "{t}");
    let t = text(&detail(&calls, &labels, None, 1));
    assert!(t.contains("request #1 · selected"), "{t}");
    assert!(
        t.contains("try 1: headers 2.0s · HTTP 529 · request error · retry wait 2.0s"),
        "{t}"
    );
    assert!(
        t.contains("try 2: headers 1.0s · body 4.0s · 4096 B"),
        "{t}"
    );
    let input = t.find("Input: not recorded").unwrap();
    let action = t.find("Tools: 2 linked tool call(s)").unwrap();
    let timing = t.find("Timing: +0ms · total 9.0s · Done").unwrap();
    assert!(input < action && action < timing, "{t}");
    // Tool rows are marked `tool` and indented deeper than the tries.
    assert!(
        t.contains("→ tool bash: $ cargo test --lib x · 300ms · returned ok"),
        "{t}"
    );
    assert!(t.contains("→ tool read(src/a.rs) · 100ms · error"), "{t}");
    let t = text(&detail(&calls, &labels, None, 2));
    assert!(
        t.contains("Tools: no tool calls (text-only reply)"),
        "the text-only request says so: {t}"
    );
    let t = text(&render(&calls, &labels, None));
    assert!(t.contains("ETA: unknown (run ended)"), "{t}");
    assert!(t.contains("plan: none supplied"), "{t}");
}

/// Old journals (tool spans without `req`) never get tools attached by
/// time or order; the view says the link is unknown and never claims
/// a `text-only reply`.
#[test]
fn old_journal_without_request_links_is_not_guessed() {
    let mut lines = retried_with_two_tools();
    for l in &mut lines {
        if l.ph == Some(Phase::Tool) {
            l.req = None;
        }
    }
    let calls = collect(&lines);
    assert_eq!(calls.linkage, Linkage::Unavailable);
    assert!(calls.requests.iter().all(|r| r.tools.is_empty()));
    let t = text(&detail(&calls, &CommandLabels::default(), None, 1));
    assert!(t.contains("tools per request: unknown"), "{t}");
    assert!(t.contains("Input: not recorded"), "{t}");
    assert!(
        t.contains("Tools: tool linkage unknown (unlinked tool call(s) in this journal)"),
        "{t}"
    );
    let t = text(&render(&calls, &CommandLabels::default(), None));
    // The unlinked tools are listed on their own, never attached to a
    // request row, and the view never guesses a `text-only reply`.
    assert!(
        t.contains("tool activity without a recorded request"),
        "{t}"
    );
    assert!(!t.contains("text-only reply"), "{t}");
}

/// Minimal closed request and tool exchange followed by a second request.
fn journal_with_input_sources() -> Vec<TimelineLine> {
    let mut j = J::new(pid(1));
    j.span(
        1,
        Phase::Turn,
        Ids::new().with_turn(1),
        0,
        None,
        Outcome::Ok,
        Fields::default(),
        None,
    );
    j.span(
        2,
        Phase::Request,
        rq(1, 0).with_turn(1),
        1,
        Some(3),
        Outcome::Ok,
        Fields::default(),
        None,
    );
    j.span(
        3,
        Phase::Tool,
        tool_ids(1, Some(1)).with_turn(1),
        4,
        Some(6),
        Outcome::Error,
        Fields::default(),
        Some(ToolKind::Read),
    );
    j.span(
        4,
        Phase::Request,
        rq(2, 0).with_turn(1),
        7,
        None,
        Outcome::Ok,
        Fields::default(),
        None,
    );
    let dispatch = pid(3);
    for l in &mut j.lines {
        l.dispatch = Some(dispatch);
    }
    let mut start = TimelineLine::new(Kind::ProcStart, pid(2), 0, 0)
        .dispatch(dispatch)
        .target(pid(1));
    start.attempt = Some(1);
    start.cont = Some(0);
    j.lines.insert(0, start);
    j.lines
}

#[test]
fn recorded_initial_task_and_tool_delta_are_summaries_only() {
    let dir = tempfile::tempdir().unwrap();
    let journal: String = journal_with_input_sources()
        .iter()
        .map(|line| format!("{}\n", serde_json::to_string(line).unwrap()))
        .collect();
    std::fs::write(dir.path().join(tl::FILE), journal).unwrap();
    let (old, total) = super::load(dir.path(), false, None);
    assert_eq!(total, 2);
    assert!(
        !text(&old).contains("Input:"),
        "the overview has no drill-down: {old}",
        old = text(&old)
    );
    std::fs::write(
        dir.path().join("brief.md"),
        "## Task\n\nprivate task content",
    )
    .unwrap();
    // With the brief archived, request #1's input is named and its task
    // text excerpted (redacted, "…" caps); request #2 records the tool
    // delta. The summaries say what the input was — never "source only".
    let t = text(&super::load(dir.path(), false, Some(1)).0);
    assert!(t.contains("Input: initial dispatch task (brief.md)"), "{t}");
    assert!(t.contains("private task content"), "{t}");
    assert!(!t.contains("## Task"), "{t}");
    let t = text(&super::load(dir.path(), false, Some(2)).0);
    assert!(
        t.contains(
            "Input: 1 tool result(s) from the prior request (context delta) · Reconstructed from session"
        ),
        "{t}"
    );
    assert!(
        !t.contains("private task content"),
        "the task text belongs to request #1 only: {t}"
    );
}

#[test]
fn ambiguous_tool_delta_is_not_attributed() {
    let journal = journal_with_input_sources();
    for (field, edit) in [
        (
            "process",
            (|l: &mut TimelineLine| l.proc = pid(9)) as fn(&mut TimelineLine),
        ),
        ("turn", |l: &mut TimelineLine| l.turn = Some(2)),
        ("sequence gap", |l: &mut TimelineLine| l.seq += 1),
        ("unknown outcome", |l: &mut TimelineLine| l.outcome = None),
    ] {
        let mut copy = journal.clone();
        let ph = if matches!(field, "sequence gap" | "unknown outcome") {
            Phase::Tool
        } else {
            Phase::Request
        };
        let kind = if ph == Phase::Tool {
            Kind::End
        } else {
            Kind::Begin
        };
        edit(
            copy.iter_mut()
                .rev()
                .find(|l| l.ph == Some(ph) && l.k == kind)
                .unwrap(),
        );
        let t = text(&render(&collect(&copy), &CommandLabels::default(), None));
        assert!(
            !t.contains("Input: 1 tool result(s)"),
            "a ambiguous delta must not be attributed ({field}): {t}"
        );
    }
}

/// A tool span naming a request missing from the journal is counted,
/// not attached elsewhere; a tool with no req beside linked ones is
/// reported unattributed.
#[test]
fn orphan_and_unlinked_tools_are_counted_not_attached() {
    let mut lines = retried_with_two_tools();
    let mut j = J::new(pid(1));
    j.seq = 100;
    j.span(
        50,
        Phase::Tool,
        tool_ids(3, Some(77)),
        11_100,
        Some(11_200),
        Outcome::Ok,
        Fields::default(),
        Some(ToolKind::Ls),
    );
    j.span(
        51,
        Phase::Tool,
        tool_ids(4, None),
        11_100,
        Some(11_200),
        Outcome::Ok,
        Fields::default(),
        Some(ToolKind::Ls),
    );
    lines.extend(j.lines);
    let calls = collect(&lines);
    assert_eq!((calls.orphan_tools, calls.unlinked_tools), (1, 1));
    assert_eq!(
        calls.requests.iter().map(|r| r.tools.len()).sum::<usize>(),
        2
    );
    let t = text(&render(&calls, &CommandLabels::default(), None));
    assert!(
        t.contains("1 tool call(s) without a recorded request"),
        "{t}"
    );
    assert!(t.contains("1 tool call(s) name a request missing"), "{t}");
}

/// A request that ended `ok` while its body span was recorded
/// `cancelled` (the old writer bug) reads as a neutral "ended, not
/// recorded (old journal)" — never `failed HTTP 200`, never red.
#[test]
fn old_ok_request_with_cancelled_body_is_neutral_not_red() {
    let mut j = J::new(pid(9));
    j.span(
        1,
        Phase::Request,
        Ids {
            req: Some(1),
            ..Ids::default()
        },
        0,
        Some(3_000),
        Outcome::Ok,
        Fields::default(),
        None,
    );
    j.span(
        2,
        Phase::Headers,
        rq(1, 0),
        0,
        Some(500),
        Outcome::Ok,
        Fields::default(),
        None,
    );
    j.span(
        3,
        Phase::Body,
        rq(1, 0),
        500,
        Some(2_500),
        Outcome::Cancelled,
        Fields {
            status: Some(200),
            bytes: Some(2048),
            ..Fields::default()
        },
        None,
    );
    j.push(TimelineLine::new(Kind::RunEnd, pid(9), j.seq, 4_000));
    let calls = collect(&j.lines);
    let lines = detail(&calls, &CommandLabels::default(), None, 1);
    let t = text(&lines);
    assert!(t.contains("HTTP 200"), "{t}");
    assert!(t.contains("body 2.0s"), "{t}");
    assert!(t.contains("ended, not recorded (old journal)"), "{t}");
    assert!(!t.contains("failed HTTP"), "{t}");
    assert!(!t.contains("stream cancelled"), "{t}");
    let req = lines
        .iter()
        .find(|l| l.text.contains("#1") && l.text.contains("· Done"))
        .expect("a request row");
    assert_ne!(req.kind, LineKind::Error, "the ok request is not red: {t}");
    let try_line = lines
        .iter()
        .find(|l| l.text.contains("try:"))
        .expect("a try row");
    assert_ne!(
        try_line.kind,
        LineKind::Error,
        "the stale cancelled body is not red: {t}"
    );
}

/// A real failure still shouts: the status, `request error` /
/// `stream error` and the error colour all stay (with the cause).
#[test]
fn real_errors_stay_prominent() {
    let mut j = J::new(pid(10));
    // Request 1: refused at the status line, with a cause.
    j.span(
        1,
        Phase::Request,
        Ids {
            req: Some(1),
            ..Ids::default()
        },
        0,
        Some(1_000),
        Outcome::Error,
        Fields::default(),
        None,
    );
    j.span(
        2,
        Phase::Headers,
        rq(1, 0),
        0,
        Some(500),
        Outcome::Error,
        Fields::failure(Some(429), Some(crate::provider::Cause::ConnectionRefused)),
        None,
    );
    // Request 2: HTTP 200 but the stream itself failed.
    j.span(
        3,
        Phase::Request,
        Ids {
            req: Some(2),
            ..Ids::default()
        },
        2_000,
        Some(4_000),
        Outcome::Error,
        Fields::default(),
        None,
    );
    j.span(
        4,
        Phase::Headers,
        rq(2, 0),
        2_000,
        Some(2_500),
        Outcome::Ok,
        Fields::default(),
        None,
    );
    j.span(
        5,
        Phase::Body,
        rq(2, 0),
        2_500,
        Some(4_000),
        Outcome::Error,
        Fields {
            status: Some(200),
            ..Fields::default()
        },
        None,
    );
    j.push(TimelineLine::new(Kind::RunEnd, pid(10), j.seq, 5_000));
    let calls = collect(&j.lines);
    // The drill-down shows one request's own tries: #1 carries the 429
    // header failure, #2 the stream error after HTTP 200. Neither is
    // ever printed as `failed HTTP …`.
    let lines = detail(&calls, &CommandLabels::default(), None, 1);
    let t = text(&lines);
    assert!(
        t.contains("HTTP 429 · request error (connection refused)"),
        "{t}"
    );
    assert!(!t.contains("failed HTTP"), "{t}");
    let lines2 = detail(&calls, &CommandLabels::default(), None, 2);
    let t2 = text(&lines2);
    assert!(t2.contains("HTTP 200 · body 1.5s · stream error"), "{t2}");
    assert!(!t2.contains("failed HTTP"), "{t2}");
    let red: Vec<&str> = lines
        .iter()
        .filter(|l| l.kind == LineKind::Error)
        .map(|l| l.text.as_str())
        .collect();
    // Both failed request rows and the failing try stay red; with the
    // drill-down open the newest row is spelled `▸ #2`.
    assert!(
        red.iter().any(|s| s.contains("#1") && s.contains("Failed")),
        "{t}"
    );
    assert!(red.iter().any(|s| s.contains("#2")), "{t}");
    assert!(red.iter().any(|s| s.contains("try")), "{t}");
    // The stream-error try stays red in its own drill-down too.
    assert!(
        lines2
            .iter()
            .filter(|l| l.kind == LineKind::Error)
            .any(|l| l.text.contains("stream error")),
        "{t2}"
    );
}

/// One journal, two processes: one recorded its tool→request links,
/// the other did not. Only the linked one may say `text-only reply`;
/// the other says the tool link is unknown.
#[test]
fn linkage_is_judged_per_process() {
    let mut a = J::new(pid(13));
    a.span(
        1,
        Phase::Request,
        Ids {
            req: Some(1),
            ..Ids::default()
        },
        0,
        Some(100),
        Outcome::Ok,
        Fields::default(),
        None,
    );
    a.span(
        2,
        Phase::Tool,
        tool_ids(1, Some(1)),
        200,
        Some(300),
        Outcome::Ok,
        Fields::default(),
        Some(ToolKind::Bash),
    );
    a.span(
        3,
        Phase::Request,
        Ids {
            req: Some(2),
            ..Ids::default()
        },
        400,
        Some(500),
        Outcome::Ok,
        Fields::default(),
        None,
    );
    let mut b = J::new(pid(14));
    b.span(
        1,
        Phase::Request,
        Ids {
            req: Some(1),
            ..Ids::default()
        },
        0,
        Some(100),
        Outcome::Ok,
        Fields::default(),
        None,
    );
    b.span(
        2,
        Phase::Tool,
        tool_ids(1, None),
        200,
        Some(300),
        Outcome::Ok,
        Fields::default(),
        Some(ToolKind::Bash),
    );
    let mut lines = a.lines;
    lines.extend(b.lines);
    let calls = collect(&lines);
    assert_eq!(
        calls.linkage,
        Linkage::Recorded,
        "one process recorded its links"
    );
    // All three requests stamp the same fixture clock zero, so the
    // sort falls to the request numbers: the linked process's
    // tool-bearing request is #1, the unlinked process's request #2,
    // and the linked process's text-only request #3. All three facts
    // live in the drill-down.
    let t = text(&detail(&calls, &CommandLabels::default(), None, 2));
    assert!(
        t.contains("Tools: tool linkage unknown (unlinked tool call(s) in this journal)"),
        "{t}"
    );
    let t = text(&detail(&calls, &CommandLabels::default(), None, 1));
    assert!(t.contains("Tools: 1 linked tool call(s)"), "{t}");
    let t = text(&detail(&calls, &CommandLabels::default(), None, 3));
    assert!(t.contains("Tools: no tool calls (text-only reply)"), "{t}");
    assert_eq!(
        t.matches("text-only reply").count(),
        1,
        "only the linked process: {t}"
    );
    let overview = text(&render(&calls, &CommandLabels::default(), None));
    assert!(
        overview.contains("1 tool call(s) without a recorded request (not attributed)"),
        "{overview}"
    );
    assert!(
        !text(&detail(&calls, &CommandLabels::default(), None, 2)).contains("text-only reply"),
        "the unlinked process is never called text-only"
    );
}

/// A capped journal lost later detail: the ETA says unknown instead
/// of extrapolating from incomplete cycles, and no request under a
/// cap claims `text-only reply`.
#[test]
fn capped_journal_has_unknown_eta() {
    let mut j = J::new(pid(11));
    for i in 0..8u32 {
        let s = u64::from(i) * 10_000;
        j.span(
            i * 2 + 1,
            Phase::Request,
            Ids {
                req: Some(i + 1),
                ..Ids::default()
            },
            s,
            Some(s + 5_000),
            Outcome::Ok,
            Fields::default(),
            None,
        );
    }
    j.push(TimelineLine::new(Kind::CapReached, pid(11), j.seq, 90_000));
    let calls = collect(&j.lines);
    assert!(calls.capped);
    assert_eq!(
        eta(&calls, Some((5, 10))),
        Eta::Unknown("journal capped: later detail is missing")
    );
    let t = text(&detail(
        &calls,
        &CommandLabels::default(),
        Some(&plan(Some(5), Some(10))),
        1,
    ));
    assert!(
        t.contains("ETA: unknown (journal capped: later detail is missing)"),
        "{t}"
    );
    assert!(t.contains("journal reached its size cap"), "{t}");
    assert!(!t.contains("text-only reply"), "{t}");
    assert!(
        t.contains("Tools: tool linkage unknown (journal capped)"),
        "{t}"
    );
}

/// The panel knows the worker ended although this journal never
/// recorded a `run_end`: nothing reads "in flight" or "running", the
/// open spans say `end not recorded`, and the ETA is unknown.
#[test]
fn worker_ended_without_run_end_never_shows_in_flight() {
    let mut j = J::new(pid(12));
    j.span(
        1,
        Phase::Request,
        Ids {
            req: Some(1),
            ..Ids::default()
        },
        0,
        Some(1_000),
        Outcome::Ok,
        Fields::default(),
        None,
    );
    j.span(
        2,
        Phase::Headers,
        rq(1, 0),
        0,
        None,
        Outcome::Ok,
        Fields::default(),
        None,
    );
    j.span(
        3,
        Phase::Tool,
        tool_ids(1, Some(1)),
        1_100,
        None,
        Outcome::Ok,
        Fields::default(),
        Some(ToolKind::Bash),
    );
    j.span(
        4,
        Phase::Request,
        Ids {
            req: Some(2),
            ..Ids::default()
        },
        2_000,
        None,
        Outcome::Ok,
        Fields::default(),
        None,
    );
    let calls = collect_with(&j.lines, true);
    assert!(!calls.ended && calls.worker_ended);
    let t = text(&detail(&calls, &CommandLabels::default(), None, 0));
    assert!(!t.contains("in flight"), "{t}");
    assert!(!t.contains("· running"), "{t}");
    assert!(!t.contains("so far"), "{t}");
    assert!(t.contains("end not recorded"), "{t}");
    assert!(t.contains("ETA: unknown (worker already ended"), "{t}");
    assert!(
        t.contains("the worker has ended; this journal never recorded a run_end"),
        "{t}"
    );
    // The open try reads as unrecorded even in the drill-down.
    let t = text(&detail(&calls, &CommandLabels::default(), None, 1));
    assert!(t.contains("never closed"), "{t}");
    assert!(!t.contains("· open"), "{t}");
}

/// An unclosed request/tool: "in flight" while running, "incomplete" /
/// "no result recorded" after the run ended.
#[test]
fn incomplete_requests_and_tools_without_result() {
    let mut j = J::new(pid(2));
    j.span(
        1,
        Phase::Request,
        Ids {
            req: Some(1),
            ..Ids::default()
        },
        0,
        Some(1_000),
        Outcome::Ok,
        Fields::default(),
        None,
    );
    j.span(
        2,
        Phase::Headers,
        rq(1, 0),
        0,
        Some(500),
        Outcome::Ok,
        Fields::default(),
        None,
    );
    j.span(
        3,
        Phase::Tool,
        tool_ids(1, Some(1)),
        1_100,
        None,
        Outcome::Ok,
        Fields::default(),
        Some(ToolKind::Bash),
    );
    j.span(
        4,
        Phase::Request,
        Ids {
            req: Some(2),
            ..Ids::default()
        },
        2_000,
        None,
        Outcome::Ok,
        Fields::default(),
        None,
    );
    j.span(
        5,
        Phase::Headers,
        rq(2, 0),
        2_000,
        None,
        Outcome::Ok,
        Fields::default(),
        None,
    );
    let running = collect(&j.lines);
    // The open request #2 reads "In progress" and its open try carries
    // `· open`; the open tool belongs to request #1 and reads
    // "running" — never a fabricated duration.
    let t = text(&detail(&running, &CommandLabels::default(), None, 2));
    assert!(t.contains("In progress"), "{t}");
    assert!(t.contains("· open"), "{t}");
    let t = text(&detail(&running, &CommandLabels::default(), None, 1));
    assert!(t.contains("· running"), "{t}");
    j.push(TimelineLine::new(Kind::RunEnd, pid(2), j.seq, 9_000));
    let ended = collect(&j.lines);
    // After the run end the open request says `end not recorded` and
    // the open tool `no result recorded` — nothing reads as live.
    let t = text(&detail(&ended, &CommandLabels::default(), None, 2));
    assert!(t.contains("end not recorded"), "{t}");
    let t = text(&detail(&ended, &CommandLabels::default(), None, 1));
    assert!(t.contains("no result recorded"), "{t}");
    assert!(!t.contains("· open"), "{t}");
    assert!(!t.contains("running"), "{t}");
}

/// Nothing measured stays unknown and is rendered as `?`, never as a
/// zero: an open request, an open try, and a run whose journal has no
/// samples at all.
#[test]
fn missing_durations_render_as_unknown_not_zero() {
    let mut j = J::new(pid(6));
    j.span(
        1,
        Phase::Request,
        Ids {
            req: Some(1),
            ..Ids::default()
        },
        0,
        None,
        Outcome::Ok,
        Fields::default(),
        None,
    );
    j.span(
        2,
        Phase::Headers,
        rq(1, 0),
        0,
        None,
        Outcome::Ok,
        Fields::default(),
        None,
    );
    let calls = collect(&j.lines);
    let t = text(&render(&calls, &CommandLabels::default(), None));
    // An open request shows a live marker (substituted at draw time)
    // or, without a draw, the "—" of a duration not yet recorded —
    // never a fabricated zero.
    assert!(t.contains("live=") || t.contains("· — ·"), "{t}");
    assert!(t.contains("In progress"), "{t}");
    assert!(
        t.contains("total = whole request"),
        "the categories are named: {t}"
    );
    assert!(!t.contains("total 0"), "{t}");
    assert!(!t.contains("headers 0ms") && !t.contains("body 0ms"), "{t}");
    assert!(!t.contains("0 B"), "{t}");

    // No journal at all: the samples are missing, said so, not zeroed.
    let dir = tempfile::tempdir().unwrap();
    let t = text(&lines(dir.path(), false, None));
    assert!(t.contains("no provider requests recorded"), "{t}");
    assert!(t.contains("ETA: unknown"), "{t}");
}

/// Secrets in tool arguments are redacted and control characters
/// stripped before reaching the panel.
#[test]
fn tool_labels_are_redacted() {
    let calls = collect(&retried_with_two_tools());
    let dir = tempfile::tempdir().unwrap();
    let labels = labels_for(
        dir.path(),
        &[(
            "bash",
            serde_json::json!({"command": "curl -H 'Authorization: Bearer sk-live-abcdefghijklmnopqrstuvwxyz0123' https://x\u{1b}[31m"}),
        )],
    );
    let t = text(&render(&calls, &labels, None));
    assert!(!t.contains("sk-live-abcdefghijklmnopqrstuvwxyz0123"), "{t}");
    assert!(!t.contains('\u{1b}'), "{t}");
}

fn plan(min: Option<u64>, max: Option<u64>) -> DispatchPlan {
    DispatchPlan {
        declared_difficulty: None,
        v: 2,
        goals: vec![crate::agent::brief::DispatchGoal {
            goal: "g".into(),
            acceptance: "ok".into(),
            tag: None,
        }],
        steps: ["a", "b"]
            .map(|t| crate::agent::brief::PlanStep {
                action: t.into(),
                goal: 1,

                ..Default::default()
            })
            .to_vec(),
        estimated_calls: Some(EstimatedCalls { min, max }),
        ..Default::default()
    }
}

/// ETA: unknown without an estimate or with too few samples; a rough,
/// labelled number once enough cycles exist.
#[test]
fn eta_requires_estimate_and_samples() {
    let mut j = J::new(pid(3));
    for i in 0..3u32 {
        let s = u64::from(i) * 10_000;
        j.span(
            i * 2 + 1,
            Phase::Request,
            Ids {
                req: Some(i + 1),
                ..Ids::default()
            },
            s,
            Some(s + 5_000),
            Outcome::Ok,
            Fields::default(),
            None,
        );
    }
    let few = collect(&j.lines);
    assert_eq!(
        eta(&few, None),
        Eta::Unknown("no estimate in the dispatch plan")
    );
    assert_eq!(
        eta(&few, Some((2, 20))),
        Eta::Unknown("too few completed request cycles")
    );
    assert_eq!(
        eta(&few, Some((1, 3))),
        Eta::Unknown("already at or past the estimate")
    );
    for i in 3..8u32 {
        let s = u64::from(i) * 10_000;
        j.span(
            i * 2 + 1,
            Phase::Request,
            Ids {
                req: Some(i + 1),
                ..Ids::default()
            },
            s,
            Some(s + 5_000),
            Outcome::Ok,
            Fields::default(),
            None,
        );
    }
    let many = collect(&j.lines);
    assert_eq!(
        eta(&many, Some((5, 10))),
        Eta::Rough {
            remaining_ms: 20_000,
            samples: 7,
            remaining_requests: 2
        }
    );
    let t = text(&render(
        &many,
        &CommandLabels::default(),
        Some(&plan(Some(5), Some(10))),
    ));
    assert!(t.contains("estimated 5–10 request(s) (orchestrator's estimate, not a measurement) · actual 8 so far"), "{t}");
    assert!(t.contains("ETA ≈ 20.0s for 2 more request(s)"), "{t}");
    assert!(t.contains("median of 7 cycle(s) · low confidence"), "{t}");
}

/// Request ids restart per process: two processes' `req 1` stay apart
/// and tools link only within their own process.
#[test]
fn requests_are_keyed_per_process() {
    let mut a = J::new(pid(4));
    a.span(
        1,
        Phase::Request,
        Ids {
            req: Some(1),
            ..Ids::default()
        },
        0,
        Some(100),
        Outcome::Ok,
        Fields::default(),
        None,
    );
    a.span(
        2,
        Phase::Tool,
        tool_ids(1, Some(1)),
        200,
        Some(300),
        Outcome::Ok,
        Fields::default(),
        Some(ToolKind::Ls),
    );
    let mut b = J::new(pid(5));
    b.span(
        1,
        Phase::Request,
        Ids {
            req: Some(1),
            ..Ids::default()
        },
        0,
        Some(100),
        Outcome::Ok,
        Fields::default(),
        None,
    );
    let mut lines = a.lines;
    lines.extend(b.lines);
    let calls = collect(&lines);
    assert_eq!(calls.requests.len(), 2);
    assert_eq!(
        calls.requests.iter().map(|r| r.tools.len()).sum::<usize>(),
        1
    );
}

#[test]
fn empty_dir_says_nothing_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let t = text(&lines(dir.path(), false, None));
    assert!(t.contains("no provider requests recorded"), "{t}");
    assert!(t.contains("ETA: unknown"), "{t}");
}

#[test]
fn dur_shows_hours_instead_of_minutes_past_sixty() {
    assert_eq!(dur(None), "?");
    assert_eq!(dur(Some(250)), "250ms");
    assert_eq!(dur(Some(3_599_000)), "59:59");
    assert_eq!(dur(Some(4_500_000)), "1:15:00");
}
