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
    input: Option<InputSource>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputSource {
    InitialTask,
    ToolResults(usize),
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
    /// Per process, from that process's own tool spans: no entry means
    /// it wrote no tool span at all, `Some(false)` that every tool it
    /// wrote carries a request link, `Some(true)` that at least one does
    /// not. A journal can be mixed (one process linked, another not), so
    /// a request judges its own process instead of the whole file.
    pub proc_linkage: BTreeMap<Id, Linkage>,
    /// Tool spans that carry no `req` (plugin calls, older writers).
    pub unlinked_tools: usize,
    /// Tool spans whose `req` names no request in the journal (cap, loss).
    pub orphan_tools: usize,
    /// Whether the run has ended (`run_end` seen).
    pub ended: bool,
    /// Whether the panel already knows the worker reached a terminal
    /// state although this journal never recorded a `run_end` (killed
    /// writer, lost tail). Nothing in it may then be called "in flight".
    pub worker_ended: bool,
    /// Whether the journal hit its size cap (later detail missing).
    pub capped: bool,
}

impl ModelCalls {
    /// The run is over: either the journal says so, or the panel knows
    /// the worker's own state ended.
    pub fn ended_any(&self) -> bool {
        self.ended || self.worker_ended
    }
}

/// Fold journal lines into requests. Pure.
pub fn collect(lines: &[TimelineLine]) -> ModelCalls {
    collect_with(lines, false)
}

/// [`collect`], with the panel's own knowledge that the worker already
/// reached a terminal state (`worker_ended`) folded in: an ended worker
/// with no `run_end` in the journal shows "end not recorded", never
/// "in flight".
pub fn collect_with(lines: &[TimelineLine], worker_ended: bool) -> ModelCalls {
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
                        rec.start_at = l
                            .from_mono
                            .map(|f| l.at.saturating_sub(l.mono.saturating_sub(f)));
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
                let r = requests
                    .entry((proc, req))
                    .or_insert_with(|| empty_request(proc, req));
                r.start_at = rec.start_at;
                r.start_mono = rec.start;
                r.ms = rec.ms();
                r.outcome = rec.outcome;
            }
            Some(ph @ (Phase::Headers | Phase::Body | Phase::RetryWait)) => {
                let (Some(req), Some(try_)) = (rec.req, rec.try_) else {
                    continue;
                };
                requests
                    .entry((proc, req))
                    .or_insert_with(|| empty_request(proc, req));
                let t = tries.entry((proc, req, try_)).or_insert_with(|| Try {
                    try_,
                    ..Try::default()
                });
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

    let linkage = if tools.iter().any(|(_, t)| t.req.is_some()) {
        Linkage::Recorded
    } else {
        Linkage::Unavailable
    };
    let mut proc_unlinked: BTreeMap<Id, bool> = BTreeMap::new();
    let mut unlinked_tools = 0;
    let mut orphan_tools = 0;
    tools.sort_by_key(|(_, t)| (t.call, t.start));
    for (proc, t) in tools {
        let linked = t.req.is_some();
        *proc_unlinked.entry(proc).or_insert(false) |= !linked;
        let Some(req) = t.req else {
            unlinked_tools += 1;
            continue;
        };
        match requests.get_mut(&(proc, req)) {
            Some(r) => r.tools.push(LinkedTool {
                call: t.call,
                tool: t.tool,
                ms: t.ms(),
                outcome: t.outcome,
            }),
            None => orphan_tools += 1,
        }
    }
    // `Unavailable` per process: at least one of its tool spans carries
    // no request link, so this process's links are not all recorded.
    let proc_linkage = proc_unlinked
        .into_iter()
        .map(|(proc, has_unlinked)| {
            (
                proc,
                if has_unlinked {
                    Linkage::Unavailable
                } else {
                    Linkage::Recorded
                },
            )
        })
        .collect();
    record_inputs(lines, &mut requests);
    let mut requests: Vec<Request> = requests.into_values().collect();
    requests.sort_by_key(|r| (r.start_at.unwrap_or(u64::MAX), r.req));
    ModelCalls {
        requests,
        linkage,
        proc_linkage,
        unlinked_tools,
        orphan_tools,
        ended,
        worker_ended,
        capped,
    }
}

fn empty_request(proc: Id, req: u32) -> Request {
    Request {
        proc,
        req,
        start_at: None,
        start_mono: None,
        ms: None,
        outcome: None,
        tries: Vec::new(),
        tools: Vec::new(),
        input: None,
    }
}

/// The loop runs requests serially within a turn and pushes each batch's
/// results into context before its next round. The journal links tools to
/// the producing request, not directly to the consumer. Only carry the
/// batch forward across an intact, same-process and same-turn chain with
/// no compaction, resume, or intervening request.
fn record_inputs(lines: &[TimelineLine], requests: &mut BTreeMap<(Id, u32), Request>) {
    let mut starts = lines
        .iter()
        .filter(|l| l.k == Kind::ProcStart && l.attempt == Some(1) && l.cont == Some(0));
    let initial = starts.next().filter(|_| starts.next().is_none());
    let mut journal: Vec<_> = lines.iter().collect();
    journal.sort_unstable_by_key(|l| (l.proc, l.seq));

    let mut proc = None;
    let mut next_seq = 0;
    let mut initial_turn = None;
    let mut pristine = true;
    // (request, turn, span), and whether the provider finished successfully.
    let mut previous = None;
    let mut completed = false;
    let mut tools = BTreeMap::new();
    for l in journal {
        if proc != Some(l.proc) {
            proc = Some(l.proc);
            next_seq = 0;
            initial_turn = None;
            pristine = true;
            previous = None;
            completed = false;
            tools.clear();
        }
        if l.seq != next_seq || matches!(l.ph, Some(Phase::Compact | Phase::Pause)) {
            pristine = false;
            previous = None;
            completed = false;
            tools.clear();
        }
        next_seq = l.seq.saturating_add(1);
        match (l.k, l.ph) {
            (Kind::Begin | Kind::End, Some(Phase::Turn)) => {
                initial_turn = (pristine && l.k == Kind::Begin && l.turn == Some(1)).then_some(1);
                previous = None;
                completed = false;
                tools.clear();
            }
            (Kind::Begin, Some(Phase::Request)) => {
                let current = l
                    .req
                    .zip(l.turn)
                    .zip(l.id)
                    .map(|((req, turn), span)| (req, turn, span));
                if let Some((req, turn, _)) = current {
                    let source = if pristine
                        && initial_turn == Some(turn)
                        && req == 1
                        && initial.is_some_and(|start| {
                            start.target_proc == Some(l.proc)
                                && start.dispatch.is_some()
                                && start.dispatch == l.dispatch
                        }) {
                        Some(InputSource::InitialTask)
                    } else if completed
                        && !tools.is_empty()
                        && tools.values().all(|done| *done)
                        && previous.is_some_and(|(prior, prior_turn, _): (u32, u32, u32)| {
                            prior.checked_add(1) == Some(req) && prior_turn == turn
                        })
                    {
                        Some(InputSource::ToolResults(tools.len()))
                    } else {
                        None
                    };
                    if let Some(r) = requests.get_mut(&(l.proc, req)) {
                        r.input = source;
                    }
                }
                pristine = false;
                previous = current;
                completed = false;
                tools.clear();
            }
            (Kind::End, Some(Phase::Request)) => {
                completed = previous.is_some_and(|(req, turn, span)| {
                    (l.req, l.turn, l.id) == (Some(req), Some(turn), Some(span))
                        && l.outcome == Some(Outcome::Ok)
                });
            }
            (Kind::Begin | Kind::End, Some(Phase::Tool)) => {
                if let Some(id) = l.id.filter(|_| {
                    completed
                        && previous.is_some_and(|(req, turn, _)| {
                            (l.req, l.turn) == (Some(req), Some(turn))
                        })
                }) {
                    match l.k {
                        Kind::Begin => {
                            tools.insert(id, false);
                        }
                        Kind::End => {
                            let done = matches!(l.outcome, Some(Outcome::Ok | Outcome::Error));
                            tools.entry(id).and_modify(|v| *v = done).or_insert(false);
                        }
                        _ => {}
                    }
                } else {
                    // Missing or conflicting request linkage, or an unfinished request.
                    previous = None;
                    completed = false;
                    tools.clear();
                }
            }
            _ => {}
        }
    }
}

/// ETA for the remaining estimated requests, or why there is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Eta {
    /// Rough remaining milliseconds from `samples` completed request cycles.
    Rough {
        remaining_ms: u64,
        samples: usize,
        remaining_requests: u64,
    },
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
    if calls.worker_ended {
        return Eta::Unknown("worker already ended; the end is not recorded in this journal");
    }
    if calls.capped {
        return Eta::Unknown("journal capped: later detail is missing");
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
    Eta::Rough {
        remaining_ms: median.saturating_mul(remaining_requests),
        samples: cycles.len(),
        remaining_requests,
    }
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
    let raw = labels
        .label(t.tool, t.call)
        .unwrap_or_else(|| t.tool.map_or("tool", ToolKind::label).to_string());
    super::agents_strip::redact(&raw)
}

/// `stream cancelled` / `stream error` / … — what the response body did,
/// kept apart from the HTTP status that only says how the request went.
fn stream_result(o: Option<Outcome>) -> &'static str {
    match o {
        Some(Outcome::Cancelled) => "stream cancelled",
        Some(Outcome::Error) => "stream error",
        Some(Outcome::Timeout) => "stream timeout",
        Some(Outcome::Interrupted) => "stream interrupted",
        _ => "stream not finished",
    }
}

/// One try's parts: `headers … · HTTP … · body … · B · …`, with the HTTP
/// status and the stream result as separate facts (never `failed HTTP
/// 200`). An old archive whose request ended `ok` but whose body span
/// was recorded `cancelled` (a writer bug of those days) gets the neutral
/// `ended, not recorded (old journal)` instead of a red stream error.
fn try_parts(t: &Try, request_ok: bool) -> (Vec<String>, bool) {
    let mut parts = vec![format!("headers {}", dur(t.headers_ms))];
    if let Some(s) = t.status {
        parts.push(format!("HTTP {s}"));
    }
    if t.body_ms.is_some() || t.body_outcome.is_some() {
        parts.push(format!("body {}", dur(t.body_ms)));
    }
    if let Some(b) = t.bytes {
        parts.push(format!("{b} B"));
    }
    let stale_cancel = request_ok && matches!(t.body_outcome, Some(Outcome::Cancelled));
    let headers_failed = matches!(t.headers_outcome, Some(o) if o != Outcome::Ok);
    if headers_failed {
        let mut why = format!("request {}", outcome_label(t.headers_outcome));
        if let Some(c) = t.cause {
            why.push_str(&format!(" ({})", c.label()));
        }
        parts.push(why);
    }
    if matches!(t.body_outcome, Some(o) if o != Outcome::Ok) {
        if stale_cancel {
            parts.push("ended, not recorded (old journal)".into());
        } else {
            parts.push(stream_result(t.body_outcome).into());
        }
    }
    // Red for a real failure only: a stale cancelled body on a request
    // that ended ok is a neutral, not a problem to shout about.
    let red =
        headers_failed || (matches!(t.body_outcome, Some(o) if o != Outcome::Ok) && !stale_cancel);
    if let Some(w) = t.retry_wait_ms {
        parts.push(format!("retry wait {}", dur(Some(w))));
    }
    (parts, red)
}

/// Why a request with no linked tools may not be called `text-only`:
/// something about its own process makes the association unknown. `None`
/// means the recorded links are complete enough to say "no tool calls".
fn linkage_unknown(calls: &ModelCalls, r: &Request) -> Option<&'static str> {
    if calls.capped {
        return Some("journal capped");
    }
    match calls.proc_linkage.get(&r.proc) {
        // This process wrote tool spans without a request link: one of
        // them may be the tool this request is missing.
        Some(Linkage::Unavailable) => Some("unlinked tool call(s) in this journal"),
        // Every tool this process wrote carries its request, so its
        // silence here means it recorded none.
        Some(Linkage::Recorded) => None,
        // No tool span from this process at all: only a journal that
        // recorded a link for every tool it holds can vouch for that.
        None if calls.unlinked_tools > 0 => Some("unlinked tool call(s) in this journal"),
        None if calls.linkage == Linkage::Recorded => None,
        None => Some("no recorded request link"),
    }
}

/// The tab as plain lines. `labels` maps `call` ordinals to transcript
/// labels; `plan` is the dispatch plan, if any. The initial task source is
/// only shown when its brief is still available.
fn render(
    calls: &ModelCalls,
    labels: &CommandLabels,
    plan: Option<&crate::agent::brief::DispatchPlan>,
    has_task: bool,
) -> Vec<CardLine> {
    use LineKind::*;
    let mut out = Vec::new();
    let l = |kind, text: String| CardLine { kind, text };

    // ── plan and totals ─────────────────────────────────────────────
    let n = calls.requests.len();
    let retries: usize = calls
        .requests
        .iter()
        .map(|r| r.tries.len().saturating_sub(1))
        .sum();
    let so_far = if calls.ended_any() { "" } else { " so far" };
    out.push(l(Section, "model calls".into()));
    out.push(l(Body, format!("  {n} request(s){so_far} · {retries} retried tr(y/ies) · no model is asked to build this view")));
    out.push(l(
        Dim,
        "  total = whole request incl. retries · headers / body / retry wait are per try · ? = not recorded (measured or not yet closed)".into(),
    ));
    out.push(l(Dim, "  HTTP <code> = the status line · stream … = what the response body did · they are separate facts".into()));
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
        out.push(l(
            Dim,
            format!(
                "  {} tool call(s) without a recorded request (not attributed)",
                calls.unlinked_tools
            ),
        ));
    }
    if calls.orphan_tools > 0 {
        out.push(l(
            Dim,
            format!(
                "  {} tool call(s) name a request missing from the journal",
                calls.orphan_tools
            ),
        ));
    }
    if calls.capped {
        out.push(l(Dim, "  journal reached its size cap: later detail is missing; the tool link below counts as unknown".into()));
    }
    if calls.worker_ended && !calls.ended {
        out.push(l(Dim, "  the worker has ended; this journal never recorded a run_end, so open spans read: end not recorded".into()));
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
            // The worker is over but this journal never recorded the
            // run's end: the span did not close and never will.
            (None, _) if calls.worker_ended => "end not recorded".into(),
            (None, _) => "in flight / not closed".into(),
        };
        let kind = if matches!(r.outcome, Some(Outcome::Error | Outcome::Timeout)) {
            Error
        } else {
            Body
        };
        out.push(l(kind, format!("#{}", i + 1)));
        let input = match r.input {
            Some(InputSource::InitialTask) if has_task => {
                "initial dispatch task (brief.md; source only)".into()
            }
            Some(InputSource::ToolResults(count)) => {
                format!("{count} tool result(s) from the prior request (context delta)")
            }
            _ => "not recorded".into(),
        };
        out.push(l(Body, format!("  Input: {input}")));
        if !r.tools.is_empty() {
            out.push(l(
                Body,
                format!("  Action: {} linked tool call(s)", r.tools.len()),
            ));
        }
        if r.tools.is_empty() {
            // Only a request without linked tools can be called
            // `text-only`, and only when its own process's links are
            // all recorded and the journal is not capped.
            match linkage_unknown(calls, r) {
                Some(why) => out.push(l(Dim, format!("  Result: tool linkage unknown ({why})"))),
                None => {
                    let what = if r.outcome == Some(Outcome::Ok) {
                        "no tool calls (text-only reply)"
                    } else {
                        "no tool calls recorded"
                    };
                    out.push(l(Dim, format!("  Result: {what}")));
                }
            }
        } else {
            for t in r.tools.iter().take(MAX_TOOLS_PER_REQ) {
                let res = match t.outcome {
                    Some(Outcome::Ok) => "returned ok".to_string(),
                    None if calls.ended => "no result recorded".into(),
                    None if calls.worker_ended => "end not recorded".into(),
                    None => "running".into(),
                    o => outcome_label(o).to_string(),
                };
                let kind = if matches!(t.outcome, Some(Outcome::Error | Outcome::Timeout)) {
                    Error
                } else {
                    Body
                };
                let label = tool_label(labels, t);
                let kind_label = t.tool.map_or("tool", ToolKind::label);
                let head = if label.starts_with(kind_label) {
                    format!("tool {label}")
                } else {
                    format!("tool {kind_label}: {label}")
                };
                out.push(l(kind, format!("      → {head} · {} · {res}", dur(t.ms))));
            }
            if r.tools.len() > MAX_TOOLS_PER_REQ {
                out.push(l(
                    Dim,
                    format!(
                        "      → … {} more tool call(s)",
                        r.tools.len() - MAX_TOOLS_PER_REQ
                    ),
                ));
            }
        }
        out.push(l(
            kind,
            format!("  Timing: {at} · total {} · {state}", dur(r.ms)),
        ));
        for t in &r.tries {
            let (parts, red) = try_parts(t, r.outcome == Some(Outcome::Ok));
            let tag = if r.tries.len() > 1 || t.try_ > 0 {
                format!("try {}", t.try_ + 1)
            } else {
                "try".into()
            };
            let open = if t.open {
                Some(if calls.ended_any() {
                    "never closed"
                } else {
                    "open"
                })
            } else {
                None
            };
            let text = open.map_or_else(
                || format!("    {tag}: {}", parts.join(" · ")),
                |o| format!("    {tag}: {} · {o}", parts.join(" · ")),
            );
            out.push(l(if red { Error } else { Dim }, text));
        }
    }
    out.push(l(
        Dim,
        "  `returned ok` = the tool reported no error; it does not verify the change.".into(),
    ));
    out
}

/// The tab for one agent directory: reads the journal, the transcript
/// labels and `plan.json`. `worker_ended` is the panel's own knowledge
/// that the worker already reached a terminal state (its registry
/// entry), used when the journal has no `run_end`. File I/O — call off
/// the UI tick.
pub fn lines(dir: &Path, worker_ended: bool) -> Vec<CardLine> {
    let journal = tl::read_lines(dir);
    let calls = collect_with(&journal, worker_ended);
    let labels = CommandLabels::load(dir);
    let plan = crate::agent::brief::load_plan(dir);
    let has_task = calls
        .requests
        .iter()
        .any(|r| r.input == Some(InputSource::InitialTask))
        && super::agent_detail::read_head(&dir.join("brief.md"), super::agent_detail::BRIEF_CAP)
            .and_then(|(brief, _)| super::agent_detail::task_text(&brief))
            .is_some();
    render(&calls, &labels, plan.as_ref(), has_task)
}

#[cfg(test)]
mod tests;
