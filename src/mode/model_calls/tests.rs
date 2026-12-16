use super::*;
use crate::agent::brief::{DispatchPlan, EstimatedCalls};
use crate::agent::worker_timeline::{Fields, Ids};

fn render(
    calls: &ModelCalls,
    labels: &CommandLabels,
    plan: Option<&DispatchPlan>,
) -> Vec<CardLine> {
    super::render(calls, labels, plan, false)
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
    lines
        .iter()
        .map(|l| l.text.as_str())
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
    assert!(
        t.contains("try 1: headers 2.0s · HTTP 529 · request error · retry wait 2.0s"),
        "{t}"
    );
    assert!(
        t.contains("try 2: headers 1.0s · body 4.0s · 4096 B"),
        "{t}"
    );
    let input = t.find("#1\n  Input: not recorded").unwrap();
    let action = t.find("Action: 2 linked tool call(s)").unwrap();
    let timing = t.find("Timing: +0ms · total 9.0s · ok").unwrap();
    assert!(input < action && action < timing, "{t}");
    // Tool rows are marked `tool` and indented deeper than the tries.
    assert!(
        t.contains("→ tool bash: $ cargo test --lib x · 300ms · returned ok"),
        "{t}"
    );
    assert!(t.contains("→ tool read(src/a.rs) · 100ms · error"), "{t}");
    assert!(t.contains("Result: no tool calls (text-only reply)"), "{t}");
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
    let t = text(&render(&calls, &CommandLabels::default(), None));
    assert!(t.contains("tools per request: unknown"), "{t}");
    assert!(t.contains("Input: not recorded"), "{t}");
    assert!(
        t.contains("Result: tool linkage unknown (unlinked tool call(s) in this journal)"),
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
    let old = text(&lines(dir.path(), false));
    assert!(old.contains("#1\n  Input: not recorded"), "{old}");
    std::fs::write(
        dir.path().join("brief.md"),
        "## Task\n\nprivate task content",
    )
    .unwrap();
    let t = text(&lines(dir.path(), false));
    assert!(
        t.contains("#1\n  Input: initial dispatch task (brief.md; source only)"),
        "{t}"
    );
    assert!(
        t.contains("#2\n  Input: 1 tool result(s) from the prior request (context delta)"),
        "{t}"
    );
    assert!(!t.contains("private task content"), "{t}");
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
        assert!(t.contains("#2\n  Input: not recorded"), "{field}: {t}");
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
    let lines = render(&calls, &CommandLabels::default(), None);
    let t = text(&lines);
    assert!(t.contains("HTTP 200"), "{t}");
    assert!(t.contains("body 2.0s"), "{t}");
    assert!(t.contains("ended, not recorded (old journal)"), "{t}");
    assert!(!t.contains("failed HTTP"), "{t}");
    assert!(!t.contains("stream cancelled"), "{t}");
    let req = lines
        .iter()
        .find(|l| l.text.starts_with('#'))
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
    let lines = render(&calls, &CommandLabels::default(), None);
    let t = text(&lines);
    assert!(
        t.contains("HTTP 429 · request error (connection refused)"),
        "{t}"
    );
    assert!(t.contains("HTTP 200 · body 1.5s · stream error"), "{t}");
    assert!(!t.contains("failed HTTP"), "{t}");
    let red: Vec<&str> = lines
        .iter()
        .filter(|l| l.kind == LineKind::Error)
        .map(|l| l.text.as_str())
        .collect();
    assert!(red.iter().any(|s| s.starts_with("#1")), "{t}");
    assert!(red.iter().any(|s| s.starts_with("#2")), "{t}");
    assert!(red.iter().any(|s| s.contains("try")), "{t}");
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
    let t = text(&render(&calls, &CommandLabels::default(), None));
    assert!(t.contains("Result: no tool calls (text-only reply)"), "{t}");
    assert!(
        t.contains("Result: tool linkage unknown (unlinked tool call(s) in this journal)"),
        "{t}"
    );
    assert_eq!(
        t.matches("text-only reply").count(),
        1,
        "only the linked process: {t}"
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
    let t = text(&render(
        &calls,
        &CommandLabels::default(),
        Some(&plan(Some(5), Some(10))),
    ));
    assert!(
        t.contains("ETA: unknown (journal capped: later detail is missing)"),
        "{t}"
    );
    assert!(t.contains("journal reached its size cap"), "{t}");
    assert!(!t.contains("text-only reply"), "{t}");
    assert!(
        t.contains("Result: tool linkage unknown (journal capped)"),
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
    let t = text(&render(&calls, &CommandLabels::default(), None));
    assert!(!t.contains("in flight"), "{t}");
    assert!(!t.contains("running"), "{t}");
    assert!(!t.contains("so far"), "{t}");
    assert!(t.contains("end not recorded"), "{t}");
    assert!(t.contains("never closed"), "{t}");
    assert!(t.contains("ETA: unknown (worker already ended"), "{t}");
    assert!(
        t.contains("the worker has ended; this journal never recorded a run_end"),
        "{t}"
    );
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
    let t = text(&render(&running, &CommandLabels::default(), None));
    assert!(t.contains("in flight / not closed"), "{t}");
    assert!(t.contains("· running"), "{t}");
    assert!(t.contains("headers ? · open"), "{t}");
    j.push(TimelineLine::new(Kind::RunEnd, pid(2), j.seq, 9_000));
    let ended = collect(&j.lines);
    let t = text(&render(&ended, &CommandLabels::default(), None));
    assert!(t.contains("incomplete"), "{t}");
    assert!(t.contains("no result recorded"), "{t}");
    assert!(t.contains("never closed"), "{t}");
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
    assert!(t.contains("total ?"), "{t}");
    assert!(t.contains("headers ?"), "{t}");
    assert!(t.contains("in flight / not closed"), "{t}");
    assert!(
        t.contains("total = whole request"),
        "the categories are named: {t}"
    );
    assert!(!t.contains("total 0"), "{t}");
    assert!(!t.contains("headers 0ms") && !t.contains("body 0ms"), "{t}");
    assert!(!t.contains("0 B"), "{t}");

    // No journal at all: the samples are missing, said so, not zeroed.
    let dir = tempfile::tempdir().unwrap();
    let t = text(&lines(dir.path(), false));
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
        v: 2,
        goals: vec![crate::agent::brief::DispatchGoal {
            goal: "g".into(),
            acceptance: "ok".into(),
            tag: None,
        }],
        steps: ["a", "b"]
            .map(|t| crate::agent::brief::PlanStep {
                text: t.into(),
                goal: 1,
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
    let t = text(&lines(dir.path(), false));
    assert!(t.contains("no provider requests recorded"), "{t}");
    assert!(t.contains("ETA: unknown"), "{t}");
}
