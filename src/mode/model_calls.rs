//! The agent panel's "model calls" tab: one entry per provider request of a
//! worker, built deterministically from the worker's own files — no model
//! is asked anything.
//!
//! Sources, and what each one may claim:
//! - `timeline.jsonl` (ids, phases, durations, outcomes; no free text):
//!   per request `(proc, req)`, every physical try `(req, try)` with its
//!   header wait, body receive time, status/cause and retry wait.
//! - Tool spans name the request whose response asked for them (`req` on a
//!   `tool` span, written by the worker loop since request linkage
//!   existed). A tool span without `req` is never attached to a request by
//!   time or order: it is counted as unlinked. Journals written before the
//!   linkage say so instead of guessing.
//! - The transcript, read locally at display time, turns a tool span's
//!   `call` ordinal into a short label (`$ cargo test …`), control-stripped,
//!   secret-redacted and capped. Nothing from it is written anywhere.
//! - `plan.json` (the orchestrator's plan): the estimate, shown next to the
//!   measured request count and always labelled an estimate.
//!
//! This is the panel's first `Tab` destination, and it is strictly this
//! agent's own `req`/`try` records: no global or cross-agent average feeds
//! any number here.
//!
//! A tool's `ok` means the tool returned without an error, nothing more: it
//! says nothing about whether an edit was right or a goal was met.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use crate::agent::worker_timeline::{self as tl, Id, Kind, Outcome, Phase, TimelineLine, ToolKind};

use super::agent_detail::{CardLine, CommandLabels, LineKind};

/// ETA needs at least this many completed request cycles of this run.
pub const ETA_MIN_SAMPLES: usize = 5;

/// Requests listed, newest last; older ones are summarized in one line.
const MAX_LISTED: usize = 60;
/// Tool labels listed per request.
const MAX_TOOLS_PER_REQ: usize = 6;

/// One span, folded from its `begin`/`end` lines.
#[derive(Debug, Clone, Default)]
struct SpanRec {
    ph: Option<Phase>,
    /// Start on the writer's monotone clock.
    start: Option<u64>,
    /// Start in unix ms (display only).
    start_at: Option<u64>,
    end: Option<u64>,
    outcome: Option<Outcome>,
    req: Option<u32>,
    try_: Option<u32>,
    call: Option<u32>,
    tool: Option<ToolKind>,
    status: Option<u16>,
    cause: Option<crate::provider::Cause>,
    bytes: Option<u64>,
    wait_ms: Option<u64>,
}

impl SpanRec {
    fn ms(&self) -> Option<u64> {
        Some(self.end?.saturating_sub(self.start?))
    }
}

/// One physical attempt of a request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Try {
    pub try_: u32,
    /// Waiting for response headers; `None` while unknown or open.
    pub headers_ms: Option<u64>,
    pub headers_outcome: Option<Outcome>,
    /// Receiving the response body.
    pub body_ms: Option<u64>,
    pub body_outcome: Option<Outcome>,
    pub bytes: Option<u64>,
    pub status: Option<u16>,
    pub cause: Option<crate::provider::Cause>,
    /// Backoff after this try failed.
    pub retry_wait_ms: Option<u64>,
    /// A span of this try never closed.
    pub open: bool,
}

/// A tool call linked to a request by its recorded `req`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedTool {
    pub call: Option<u32>,
    pub tool: Option<ToolKind>,
    pub ms: Option<u64>,
    /// `None` while the tool span is still open.
    pub outcome: Option<Outcome>,
}

/// One logical provider request `(proc, req)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub proc: Id,
    pub req: u32,
    pub start_at: Option<u64>,
    pub start_mono: Option<u64>,
    /// Whole request (all tries and waits).
    pub ms: Option<u64>,
    pub outcome: Option<Outcome>,
    pub tries: Vec<Try>,
    pub tools: Vec<LinkedTool>,
}

/// How tool calls could be attached to requests in this journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Linkage {
    /// Tool spans carry `req`: links are recorded, not inferred.
    Recorded,
    /// No tool span carries `req` (journal written before linkage, or no
    /// tools at all with no way to tell): tools are not attached.
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCalls {
    pub requests: Vec<Request>,
    pub linkage: Linkage,
    /// Tool spans that carry no `req` (plugin calls, older writers).
    pub unlinked_tools: usize,
    /// Tool spans whose `req` names no request in the journal (cap, loss).
    pub orphan_tools: usize,
    /// Whether the run has ended (`run_end` seen).
    pub ended: bool,
    /// Whether the journal hit its size cap (later detail missing).
    pub capped: bool,
}

/// Fold journal lines into requests. Pure.
pub fn collect(lines: &[TimelineLine]) -> ModelCalls {
    let mut spans: HashMap<(Id, u32), SpanRec> = HashMap::new();
    let mut ended = false;
    let mut capped = false;
    for l in lines {
        match l.k {
            Kind::RunEnd => ended = true,
            Kind::CapReached => capped = true,
            Kind::Begin | Kind::End => {
                let Some(id) = l.id else { continue };
                let rec = spans.entry((l.proc, id)).or_default();
                rec.ph = rec.ph.or(l.ph);
                rec.req = rec.req.or(l.req);
                rec.try_ = rec.try_.or(l.try_);
                rec.call = rec.call.or(l.call);
                rec.tool = rec.tool.or(l.tool);
                rec.status = rec.status.or(l.status);
                rec.cause = rec.cause.or(l.cause);
                rec.wait_ms = rec.wait_ms.or(l.wait_ms);
                if l.k == Kind::Begin {
                    rec.start = rec.start.or(Some(l.mono));
                    rec.start_at = rec.start_at.or(Some(l.at));
                } else {
                    rec.end = Some(l.mono);
                    rec.outcome = l.outcome;
                    rec.bytes = l.bytes.or(rec.bytes);
                    if rec.start.is_none() {
                        rec.start = l.from_mono;
                        rec.start_at = l.from_mono.map(|f| l.at.saturating_sub(l.mono.saturating_sub(f)));
                    }
                }
            }
            _ => {}
        }
    }

    let mut requests: BTreeMap<(Id, u32), Request> = BTreeMap::new();
    let mut tries: BTreeMap<(Id, u32, u32), Try> = BTreeMap::new();
    let mut tools: Vec<(Id, SpanRec)> = Vec::new();
    for (&(proc, _), rec) in &spans {
        match rec.ph {
            Some(Phase::Request) => {
                let Some(req) = rec.req else { continue };
                let r = requests.entry((proc, req)).or_insert_with(|| empty_request(proc, req));
                r.start_at = rec.start_at;
                r.start_mono = rec.start;
                r.ms = rec.ms();
                r.outcome = rec.outcome;
            }
            Some(ph @ (Phase::Headers | Phase::Body | Phase::RetryWait)) => {
                let (Some(req), Some(try_)) = (rec.req, rec.try_) else { continue };
                requests.entry((proc, req)).or_insert_with(|| empty_request(proc, req));
                let t = tries.entry((proc, req, try_)).or_insert_with(|| Try { try_, ..Try::default() });
                if rec.end.is_none() {
                    t.open = true;
                }
                t.status = t.status.or(rec.status);
                t.cause = t.cause.or(rec.cause);
                match ph {
                    Phase::Headers => {
                        t.headers_ms = rec.ms();
                        t.headers_outcome = rec.outcome;
                    }
                    Phase::Body => {
                        t.body_ms = rec.ms();
                        t.body_outcome = rec.outcome;
                        t.bytes = rec.bytes;
                    }
                    _ => t.retry_wait_ms = rec.ms().or(rec.wait_ms),
                }
            }
            Some(Phase::Tool) => tools.push((proc, rec.clone())),
            _ => {}
        }
    }
    for ((proc, req, _), t) in tries {
        if let Some(r) = requests.get_mut(&(proc, req)) {
            r.tries.push(t);
        }
    }

    let linkage = if tools.iter().any(|(_, t)| t.req.is_some()) { Linkage::Recorded } else { Linkage::Unavailable };
    let mut unlinked_tools = 0;
    let mut orphan_tools = 0;
    tools.sort_by_key(|(_, t)| (t.call, t.start));
    for (proc, t) in tools {
        let Some(req) = t.req else {
            unlinked_tools += 1;
            continue;
        };
        match requests.get_mut(&(proc, req)) {
            Some(r) => r.tools.push(LinkedTool { call: t.call, tool: t.tool, ms: t.ms(), outcome: t.outcome }),
            None => orphan_tools += 1,
        }
    }
    let mut requests: Vec<Request> = requests.into_values().collect();
    requests.sort_by_key(|r| (r.start_at.unwrap_or(u64::MAX), r.req));
    ModelCalls { requests, linkage, unlinked_tools, orphan_tools, ended, capped }
}

fn empty_request(proc: Id, req: u32) -> Request {
    Request { proc, req, start_at: None, start_mono: None, ms: None, outcome: None, tries: Vec::new(), tools: Vec::new() }
}

/// ETA for the remaining estimated requests, or why there is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Eta {
    /// Rough remaining milliseconds from `samples` completed request cycles.
    Rough { remaining_ms: u64, samples: usize, remaining_requests: u64 },
    Unknown(&'static str),
}

/// ETA from this run's own completed request cycles (request start to the
/// next request's start in the same process: response, tools, retries).
/// Needs an estimated maximum, at least [`ETA_MIN_SAMPLES`] cycles, and a
/// run that is still going and still under the estimate. Pure.
pub fn eta(calls: &ModelCalls, estimate: Option<(u64, u64)>) -> Eta {
    if calls.ended {
        return Eta::Unknown("run ended");
    }
    let Some((_, max)) = estimate else {
        return Eta::Unknown("no estimate in the dispatch plan");
    };
    let done = calls.requests.len() as u64;
    if done >= max {
        return Eta::Unknown("already at or past the estimate");
    }
    let mut cycles: Vec<u64> = Vec::new();
    let mut by_proc: BTreeMap<Id, Vec<u64>> = BTreeMap::new();
    for r in &calls.requests {
        if let Some(m) = r.start_mono {
            by_proc.entry(r.proc).or_default().push(m);
        }
    }
    for starts in by_proc.values_mut() {
        starts.sort_unstable();
        cycles.extend(starts.windows(2).map(|w| w[1] - w[0]));
    }
    if cycles.len() < ETA_MIN_SAMPLES {
        return Eta::Unknown("too few completed request cycles");
    }
    cycles.sort_unstable();
    let median = cycles[cycles.len() / 2];
    let remaining_requests = max - done;
    Eta::Rough { remaining_ms: median.saturating_mul(remaining_requests), samples: cycles.len(), remaining_requests }
}

fn dur(ms: Option<u64>) -> String {
    match ms {
        None => "?".into(),
        Some(ms) if ms < 1000 => format!("{ms}ms"),
        Some(ms) if ms < 60_000 => format!("{}.{}s", ms / 1000, (ms % 1000) / 100),
        Some(ms) => format!("{}:{:02}", ms / 60_000, (ms / 1000) % 60),
    }
}

fn outcome_label(o: Option<Outcome>) -> &'static str {
    match o {
        Some(Outcome::Ok) => "ok",
        Some(Outcome::Error) => "error",
        Some(Outcome::Cancelled) => "cancelled",
        Some(Outcome::Timeout) => "timeout",
        Some(Outcome::Interrupted) => "interrupted",
        None => "not finished",
    }
}

/// A transcript-derived label, redacted and capped, or `<tool> #n`.
fn tool_label(labels: &CommandLabels, t: &LinkedTool) -> String {
    let raw = labels.label(t.tool, t.call).unwrap_or_else(|| t.tool.map_or("tool", ToolKind::label).to_string());
    super::agents_strip::redact(&raw)
}

/// The tab as plain lines. `labels` maps `call` ordinals to transcript
/// labels; `plan` is the dispatch plan, if any.
pub fn render(
    calls: &ModelCalls,
    labels: &CommandLabels,
    plan: Option<&crate::agent::brief::DispatchPlan>,
) -> Vec<CardLine> {
    use LineKind::*;
    let mut out = Vec::new();
    let l = |kind, text: String| CardLine { kind, text };

    // ── plan and totals ─────────────────────────────────────────────
    let n = calls.requests.len();
    let retries: usize = calls.requests.iter().map(|r| r.tries.len().saturating_sub(1)).sum();
    let so_far = if calls.ended { "" } else { " so far" };
    out.push(l(Section, "model calls".into()));
    out.push(l(Body, format!("  {n} request(s){so_far} · {retries} retried tr(y/ies) · no model is asked to build this view")));
    out.push(l(
        Dim,
        "  total = whole request incl. retries · headers / body / retry wait are per try · ? = not recorded (measured or not yet closed)".into(),
    ));
    let estimate = plan.and_then(|p| p.estimated_calls).and_then(|e| e.range());
    match plan {
        Some(p) => {
            out.push(l(
                Body,
                format!(
                    "  plan: {} step(s) · estimated {} request(s) (orchestrator's estimate, not a measurement) · actual {n}{so_far}",
                    p.steps.len(),
                    crate::agent::brief::estimated_calls_label(p.estimated_calls)
                ),
            ));
        }
        None => out.push(l(Dim, "  plan: none supplied with this dispatch".into())),
    }
    match eta(calls, estimate) {
        Eta::Rough { remaining_ms, samples, remaining_requests } => out.push(l(
            Dim,
            format!(
                "  ETA ≈ {} for {remaining_requests} more request(s) up to the estimate · median of {samples} cycle(s) · low confidence; background jobs not included",
                dur(Some(remaining_ms))
            ),
        )),
        Eta::Unknown(why) => out.push(l(Dim, format!("  ETA: unknown ({why})"))),
    }
    match calls.linkage {
        Linkage::Recorded => {}
        Linkage::Unavailable => out.push(l(
            Dim,
            "  tools per request: unknown (no recorded request link in this journal; not inferred from timing)".into(),
        )),
    }
    if calls.unlinked_tools > 0 && calls.linkage == Linkage::Recorded {
        out.push(l(Dim, format!("  {} tool call(s) without a recorded request (not attributed)", calls.unlinked_tools)));
    }
    if calls.orphan_tools > 0 {
        out.push(l(Dim, format!("  {} tool call(s) name a request missing from the journal", calls.orphan_tools)));
    }
    if calls.capped {
        out.push(l(Dim, "  journal reached its size cap: later detail is missing".into()));
    }
    if n == 0 {
        out.push(l(Dim, "  no provider requests recorded".into()));
        return out;
    }

    // ── per request ─────────────────────────────────────────────────
    let t0 = calls.requests.iter().filter_map(|r| r.start_at).min();
    let skip = n.saturating_sub(MAX_LISTED);
    if skip > 0 {
        out.push(l(Dim, format!("  … {skip} earlier request(s) not listed")));
    }
    for (i, r) in calls.requests.iter().enumerate().skip(skip) {
        let at = match (t0, r.start_at) {
            (Some(t0), Some(at)) => format!("+{}", dur(Some(at.saturating_sub(t0)))),
            _ => "+?".into(),
        };
        let state = match (r.outcome, r.ms) {
            (Some(o), _) => outcome_label(Some(o)).to_string(),
            (None, _) if calls.ended => "incomplete".into(),
            (None, _) => "in flight / not closed".into(),
        };
        let kind = if matches!(r.outcome, Some(Outcome::Error | Outcome::Timeout)) { Error } else { Body };
        out.push(l(kind, format!("#{} {at} · total {} · {state}", i + 1, dur(r.ms))));
        for t in &r.tries {
            let mut parts = vec![format!("headers {}", dur(t.headers_ms))];
            if t.body_ms.is_some() || t.body_outcome.is_some() {
                parts.push(format!("body {}", dur(t.body_ms)));
            }
            if let Some(b) = t.bytes {
                parts.push(format!("{b} B"));
            }
            let failed = matches!(t.headers_outcome, Some(o) if o != Outcome::Ok)
                || matches!(t.body_outcome, Some(o) if o != Outcome::Ok);
            if failed {
                let mut why = String::from("failed");
                if let Some(s) = t.status {
                    why.push_str(&format!(" HTTP {s}"));
                }
                if let Some(c) = t.cause {
                    why.push_str(&format!(" ({})", c.label()));
                }
                parts.push(why);
            }
            if let Some(w) = t.retry_wait_ms {
                parts.push(format!("retry wait {}", dur(Some(w))));
            }
            if t.open {
                parts.push(if calls.ended { "never closed".into() } else { "open".into() });
            }
            let tag = if r.tries.len() > 1 || t.try_ > 0 { format!("try {}", t.try_ + 1) } else { "try".into() };
            out.push(l(if failed { Error } else { Dim }, format!("    {tag}: {}", parts.join(" · "))));
        }
        match calls.linkage {
            Linkage::Unavailable => {}
            Linkage::Recorded if r.tools.is_empty() => {
                let what = if r.outcome == Some(Outcome::Ok) { "no tool calls (text-only reply)" } else { "no tool calls recorded" };
                out.push(l(Dim, format!("    → {what}")));
            }
            Linkage::Recorded => {
                for t in r.tools.iter().take(MAX_TOOLS_PER_REQ) {
                    let res = match t.outcome {
                        Some(Outcome::Ok) => "returned ok".to_string(),
                        None if calls.ended => "no result recorded".into(),
                        None => "running".into(),
                        o => outcome_label(o).to_string(),
                    };
                    let kind = if matches!(t.outcome, Some(Outcome::Error | Outcome::Timeout)) { Error } else { Body };
                    out.push(l(kind, format!("    → {} · {} · {res}", tool_label(labels, t), dur(t.ms))));
                }
                if r.tools.len() > MAX_TOOLS_PER_REQ {
                    out.push(l(Dim, format!("    → … {} more tool call(s)", r.tools.len() - MAX_TOOLS_PER_REQ)));
                }
            }
        }
    }
    out.push(l(Dim, "  `returned ok` = the tool reported no error; it does not verify the change.".into()));
    out
}

/// The tab for one agent directory: reads the journal, the transcript
/// labels and `plan.json`. File I/O — call off the UI tick.
pub fn lines(dir: &Path) -> Vec<CardLine> {
    let journal = tl::read_lines(dir);
    let calls = collect(&journal);
    let labels = CommandLabels::load(dir);
    let plan = crate::agent::brief::load_plan(dir);
    render(&calls, &labels, plan.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::brief::{DispatchPlan, EstimatedCalls};
    use crate::agent::worker_timeline::{Fields, Ids};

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
            Self { proc, seq: 0, lines: vec![] }
        }
        fn push(&mut self, l: TimelineLine) {
            self.lines.push(l);
            self.seq += 1;
        }
        fn span(&mut self, id: u32, ph: Phase, ids: Ids, from: u64, to: Option<u64>, outcome: Outcome, f: Fields, tool: Option<ToolKind>) {
            let mut b = TimelineLine::new(Kind::Begin, self.proc, self.seq, from).at(1_000_000 + from).span(id, ph).ids(ids);
            if let Some(t) = tool {
                b = b.tool(t);
            }
            self.push(b);
            if let Some(to) = to {
                let mut e = TimelineLine::new(Kind::End, self.proc, self.seq, to)
                    .at(1_000_000 + to)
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
        Ids { req: Some(req), try_: Some(try_), ..Ids::default() }
    }

    fn tool_ids(call: u32, req: Option<u32>) -> Ids {
        Ids { call: Some(call), batch: Some(1), req, ..Ids::default() }
    }

    fn text(lines: &[CardLine]) -> String {
        lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n")
    }

    /// A request that is retried once, then succeeds and asks for two
    /// tools (one fails); the tools are linked by their recorded `req`.
    fn retried_with_two_tools() -> Vec<TimelineLine> {
        let mut j = J::new(pid(1));
        let ok = Fields::default();
        j.span(1, Phase::Request, Ids { req: Some(1), ..Ids::default() }, 0, Some(9_000), Outcome::Ok, ok, None);
        j.span(2, Phase::Headers, rq(1, 0), 0, Some(2_000), Outcome::Error, Fields::failure(Some(529), None), None);
        j.span(3, Phase::RetryWait, rq(1, 0), 2_000, Some(4_000), Outcome::Ok, Fields::wait(2_000), None);
        j.span(4, Phase::Headers, rq(1, 1), 4_000, Some(5_000), Outcome::Ok, ok, None);
        j.span(5, Phase::Body, rq(1, 1), 5_000, Some(9_000), Outcome::Ok, Fields { bytes: Some(4096), ..ok }, None);
        j.span(6, Phase::Tool, tool_ids(1, Some(1)), 9_100, Some(9_400), Outcome::Ok, ok, Some(ToolKind::Bash));
        j.span(7, Phase::Tool, tool_ids(2, Some(1)), 9_100, Some(9_200), Outcome::Error, ok, Some(ToolKind::Read));
        // Second request: text only, run ends.
        j.span(8, Phase::Request, Ids { req: Some(2), ..Ids::default() }, 10_000, Some(11_000), Outcome::Ok, ok, None);
        j.span(9, Phase::Headers, rq(2, 0), 10_000, Some(10_500), Outcome::Ok, ok, None);
        j.span(10, Phase::Body, rq(2, 0), 10_500, Some(11_000), Outcome::Ok, ok, None);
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
        assert_eq!((r.tries[1].headers_ms, r.tries[1].body_ms), (Some(1_000), Some(4_000)));
        assert_eq!(r.tools.len(), 2);
        assert!(calls.requests[1].tools.is_empty());

        let dir = tempfile::tempdir().unwrap();
        let labels = labels_for(dir.path(), &[
            ("bash", serde_json::json!({"command": "cargo test --lib x"})),
            ("read", serde_json::json!({"path": "src/a.rs"})),
        ]);
        let t = text(&render(&calls, &labels, None));
        assert!(t.contains("2 request(s) · 1 retried"), "{t}");
        assert!(t.contains("try 1: headers 2.0s · failed HTTP 529 · retry wait 2.0s"), "{t}");
        assert!(t.contains("try 2: headers 1.0s · body 4.0s · 4096 B"), "{t}");
        assert!(t.contains("→ $ cargo test --lib x · 300ms · returned ok"), "{t}");
        assert!(t.contains("→ read(src/a.rs) · 100ms · error"), "{t}");
        assert!(t.contains("→ no tool calls (text-only reply)"), "{t}");
        assert!(t.contains("ETA: unknown (run ended)"), "{t}");
        assert!(t.contains("plan: none supplied"), "{t}");
    }

    /// Old journals (tool spans without `req`) never get tools attached by
    /// time or order; the view says the link is unknown.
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
        assert!(!t.contains("→"), "{t}");
    }

    /// A tool span naming a request missing from the journal is counted,
    /// not attached elsewhere; a tool with no req beside linked ones is
    /// reported unattributed.
    #[test]
    fn orphan_and_unlinked_tools_are_counted_not_attached() {
        let mut lines = retried_with_two_tools();
        let mut j = J::new(pid(1));
        j.seq = 100;
        j.span(50, Phase::Tool, tool_ids(3, Some(77)), 11_100, Some(11_200), Outcome::Ok, Fields::default(), Some(ToolKind::Ls));
        j.span(51, Phase::Tool, tool_ids(4, None), 11_100, Some(11_200), Outcome::Ok, Fields::default(), Some(ToolKind::Ls));
        lines.extend(j.lines);
        let calls = collect(&lines);
        assert_eq!((calls.orphan_tools, calls.unlinked_tools), (1, 1));
        assert_eq!(calls.requests.iter().map(|r| r.tools.len()).sum::<usize>(), 2);
        let t = text(&render(&calls, &CommandLabels::default(), None));
        assert!(t.contains("1 tool call(s) without a recorded request"), "{t}");
        assert!(t.contains("1 tool call(s) name a request missing"), "{t}");
    }

    /// An unclosed request/tool: "in flight" while running, "incomplete" /
    /// "no result recorded" after the run ended.
    #[test]
    fn incomplete_requests_and_tools_without_result() {
        let mut j = J::new(pid(2));
        j.span(1, Phase::Request, Ids { req: Some(1), ..Ids::default() }, 0, Some(1_000), Outcome::Ok, Fields::default(), None);
        j.span(2, Phase::Headers, rq(1, 0), 0, Some(500), Outcome::Ok, Fields::default(), None);
        j.span(3, Phase::Tool, tool_ids(1, Some(1)), 1_100, None, Outcome::Ok, Fields::default(), Some(ToolKind::Bash));
        j.span(4, Phase::Request, Ids { req: Some(2), ..Ids::default() }, 2_000, None, Outcome::Ok, Fields::default(), None);
        j.span(5, Phase::Headers, rq(2, 0), 2_000, None, Outcome::Ok, Fields::default(), None);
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
        j.span(1, Phase::Request, Ids { req: Some(1), ..Ids::default() }, 0, None, Outcome::Ok, Fields::default(), None);
        j.span(2, Phase::Headers, rq(1, 0), 0, None, Outcome::Ok, Fields::default(), None);
        let calls = collect(&j.lines);
        let t = text(&render(&calls, &CommandLabels::default(), None));
        assert!(t.contains("total ?"), "{t}");
        assert!(t.contains("headers ?"), "{t}");
        assert!(t.contains("in flight / not closed"), "{t}");
        assert!(t.contains("total = whole request"), "the categories are named: {t}");
        assert!(!t.contains("total 0"), "{t}");
        assert!(!t.contains("headers 0ms") && !t.contains("body 0ms"), "{t}");
        assert!(!t.contains("0 B"), "{t}");

        // No journal at all: the samples are missing, said so, not zeroed.
        let dir = tempfile::tempdir().unwrap();
        let t = text(&lines(dir.path()));
        assert!(t.contains("no provider requests recorded"), "{t}");
        assert!(t.contains("ETA: unknown"), "{t}");
    }

    /// Secrets in tool arguments are redacted and control characters
    /// stripped before reaching the panel.
    #[test]
    fn tool_labels_are_redacted() {
        let calls = collect(&retried_with_two_tools());
        let dir = tempfile::tempdir().unwrap();
        let labels = labels_for(dir.path(), &[
            ("bash", serde_json::json!({"command": "curl -H 'Authorization: Bearer sk-live-abcdefghijklmnopqrstuvwxyz0123' https://x\u{1b}[31m"})),
        ]);
        let t = text(&render(&calls, &labels, None));
        assert!(!t.contains("sk-live-abcdefghijklmnopqrstuvwxyz0123"), "{t}");
        assert!(!t.contains('\u{1b}'), "{t}");
    }

    fn plan(min: Option<u64>, max: Option<u64>) -> DispatchPlan {
        DispatchPlan { v: 1, steps: vec!["a".into(), "b".into()], estimated_calls: Some(EstimatedCalls { min, max }) }
    }

    /// ETA: unknown without an estimate or with too few samples; a rough,
    /// labelled number once enough cycles exist.
    #[test]
    fn eta_requires_estimate_and_samples() {
        let mut j = J::new(pid(3));
        for i in 0..3u32 {
            let s = u64::from(i) * 10_000;
            j.span(i * 2 + 1, Phase::Request, Ids { req: Some(i + 1), ..Ids::default() }, s, Some(s + 5_000), Outcome::Ok, Fields::default(), None);
        }
        let few = collect(&j.lines);
        assert_eq!(eta(&few, None), Eta::Unknown("no estimate in the dispatch plan"));
        assert_eq!(eta(&few, Some((2, 20))), Eta::Unknown("too few completed request cycles"));
        assert_eq!(eta(&few, Some((1, 3))), Eta::Unknown("already at or past the estimate"));
        for i in 3..8u32 {
            let s = u64::from(i) * 10_000;
            j.span(i * 2 + 1, Phase::Request, Ids { req: Some(i + 1), ..Ids::default() }, s, Some(s + 5_000), Outcome::Ok, Fields::default(), None);
        }
        let many = collect(&j.lines);
        assert_eq!(eta(&many, Some((5, 10))), Eta::Rough { remaining_ms: 20_000, samples: 7, remaining_requests: 2 });
        let t = text(&render(&many, &CommandLabels::default(), Some(&plan(Some(5), Some(10)))));
        assert!(t.contains("estimated 5–10 request(s) (orchestrator's estimate, not a measurement) · actual 8 so far"), "{t}");
        assert!(t.contains("ETA ≈ 20.0s for 2 more request(s)"), "{t}");
        assert!(t.contains("median of 7 cycle(s) · low confidence"), "{t}");
    }

    /// Request ids restart per process: two processes' `req 1` stay apart
    /// and tools link only within their own process.
    #[test]
    fn requests_are_keyed_per_process() {
        let mut a = J::new(pid(4));
        a.span(1, Phase::Request, Ids { req: Some(1), ..Ids::default() }, 0, Some(100), Outcome::Ok, Fields::default(), None);
        a.span(2, Phase::Tool, tool_ids(1, Some(1)), 200, Some(300), Outcome::Ok, Fields::default(), Some(ToolKind::Ls));
        let mut b = J::new(pid(5));
        b.span(1, Phase::Request, Ids { req: Some(1), ..Ids::default() }, 0, Some(100), Outcome::Ok, Fields::default(), None);
        let mut lines = a.lines;
        lines.extend(b.lines);
        let calls = collect(&lines);
        assert_eq!(calls.requests.len(), 2);
        assert_eq!(calls.requests.iter().map(|r| r.tools.len()).sum::<usize>(), 1);
    }

    #[test]
    fn empty_dir_says_nothing_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let t = text(&lines(dir.path()));
        assert!(t.contains("no provider requests recorded"), "{t}");
        assert!(t.contains("ETA: unknown"), "{t}");
    }
}
