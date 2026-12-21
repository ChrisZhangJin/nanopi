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
//! This is the panel's Model Requests tab, and it is strictly this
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

/// Completed requests in the baseline median ("recent completed").
pub const BASELINE_N: usize = 5;
/// Fewest completed requests before a baseline is shown at all; below
/// this the line says so instead of quoting a median of 1–2 samples.
pub const BASELINE_MIN: usize = 3;
/// Non-blank lines kept per transcript-derived excerpt.
const EXCERPT_LINES: usize = 3;
/// Characters kept per excerpt line before it is cut with an ellipsis.
const EXCERPT_CHARS: usize = 160;
/// Bytes of `transcript.jsonl` read for excerpts (bounded; a larger file
/// loses its oldest entries, which only affects old requests).
const EXCERPT_CAP: u64 = 1024 * 1024;
/// Newest transcript replies carried into the workflow log.
pub const MAX_REPLIES: usize = 8;

/// Live-count marker: `\u{2}live=<unix ms>` renders as the elapsed time
/// as of the draw (the only place "now" is known). Never leaves the
/// panel unrendered: [`render_live`] substitutes it before wrapping.
const LIVE_MARK: &str = "\u{2}live=";

/// A live-count marker for a row whose clock started at `start_at`, or
/// `None` when the start is not recorded (then nothing can be counted).
pub(crate) fn live_marker(start_at: Option<u64>) -> Option<String> {
    start_at.map(|ms| format!("{LIVE_MARK}{ms}"))
}

/// Replace every live marker in `text` with the duration elapsed as of
/// `now_ms`; text without markers passes through unchanged.
pub fn render_live(text: &str, now_ms: u64) -> String {
    let mut out = text.to_string();
    while let Some(at) = out.find(LIVE_MARK) {
        let body = at + LIVE_MARK.len();
        let digits: usize = out[body..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .count();
        let repl = if digits == 0 {
            // A marker without a clock: an honest dash, and progress.
            "—".to_string()
        } else {
            let start: u64 = out[body..body + digits].parse().unwrap_or(0);
            dur(Some(now_ms.saturating_sub(start)))
        };
        out.replace_range(at..body + digits, &repl);
    }
    out
}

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
    /// Body first-byte offset, when the writer recorded one.
    ttfb: Option<u64>,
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
    /// Wall clock the attempt started at, for live rows and the
    /// workflow's current activity (display only).
    pub start_at: Option<u64>,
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
    /// Body first-byte offset, when the journal recorded one: the first
    /// usable model output of this try. Never faked from the headers.
    pub ttfb_ms: Option<u64>,
    /// Which phase span of this try is still open, if any.
    pub open_phase: Option<Phase>,
    /// A span of this try never closed.
    pub open: bool,
}

/// A tool call linked to a request by its recorded `req`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedTool {
    pub call: Option<u32>,
    pub tool: Option<ToolKind>,
    /// Wall clock the tool started at (display only).
    pub start_at: Option<u64>,
    pub ms: Option<u64>,
    /// `None` while the tool span is still open.
    pub outcome: Option<Outcome>,
}

/// A tool span that could not be attributed to a request: no `req`
/// recorded (an older writer), or a `req` naming a request missing from
/// the journal. Listed separately, never guessed onto a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnlinkedTool {
    pub at: Option<u64>,
    pub call: Option<u32>,
    pub tool: Option<ToolKind>,
    pub ms: Option<u64>,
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
    /// First usable model output across the tries, when the journal
    /// recorded a first-byte timing; `None` is shown as "Not recorded".
    pub ttfb_ms: Option<u64>,
    input: Option<InputSource>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputSource {
    InitialTask,
    ToolResults(usize),
    /// A compaction/resume gap sits between the previous context and
    /// this request: the exact input is no longer recoverable.
    Compacted,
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
    /// Every tool that could not be attributed to a request — no `req`
    /// recorded, or a `req` naming a request missing from the journal
    /// (each event counted once, across the two counts above) — kept for
    /// separate listing, never guessed onto a request.
    pub unlinked: Vec<UnlinkedTool>,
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
                rec.ttfb = rec.ttfb.or(l.ttfb_ms);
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
                    t.open_phase = Some(ph);
                }
                t.start_at = t.start_at.or(rec.start_at);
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
                        t.ttfb_ms = rec.ttfb;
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
            r.ttfb_ms = r.ttfb_ms.into_iter().chain(t.ttfb_ms).min();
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
    let mut unlinked: Vec<UnlinkedTool> = Vec::new();
    tools.sort_by_key(|(_, t)| (t.call, t.start));
    for (proc, t) in tools {
        let linked = t.req.is_some();
        *proc_unlinked.entry(proc).or_insert(false) |= !linked;
        let keep = UnlinkedTool {
            at: t.start_at,
            call: t.call,
            tool: t.tool,
            ms: t.ms(),
            outcome: t.outcome,
        };
        let Some(req) = t.req else {
            unlinked_tools += 1;
            unlinked.push(keep);
            continue;
        };
        match requests.get_mut(&(proc, req)) {
            Some(r) => r.tools.push(LinkedTool {
                call: t.call,
                tool: t.tool,
                start_at: t.start_at,
                ms: t.ms(),
                outcome: t.outcome,
            }),
            None => {
                orphan_tools += 1;
                unlinked.push(keep);
            }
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
        unlinked,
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
        ttfb_ms: None,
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
    // A compaction, pause/resume or lost-record gap broke the chain: the
    // exact input of later requests is no longer recoverable.
    let mut gap = false;
    for l in journal {
        if proc != Some(l.proc) {
            proc = Some(l.proc);
            next_seq = 0;
            initial_turn = None;
            pristine = true;
            previous = None;
            completed = false;
            tools.clear();
            gap = false;
        }
        if l.seq != next_seq || matches!(l.ph, Some(Phase::Compact | Phase::Pause)) {
            pristine = false;
            previous = None;
            completed = false;
            tools.clear();
            gap = true;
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
                    } else if gap {
                        Some(InputSource::Compacted)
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

pub(crate) fn dur(ms: Option<u64>) -> String {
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

/// The panel's own status word for a request: `Done` / `Failed` /
/// `Cancelled` / `In progress` / `end not recorded`. Only recorded span
/// outcomes are named; the absence of one is said as much.
pub(crate) fn status_label(r: &Request, calls: &ModelCalls) -> &'static str {
    match r.outcome {
        Some(Outcome::Ok) => "Done",
        Some(Outcome::Error | Outcome::Timeout) => "Failed",
        Some(Outcome::Cancelled | Outcome::Interrupted) => "Cancelled",
        None if calls.ended_any() => "end not recorded",
        None => "In progress",
    }
}

/// Unix ms of a request's end, from its recorded start and duration.
pub(crate) fn end_at(r: &Request) -> Option<u64> {
    r.start_at.zip(r.ms).map(|(start, ms)| start + ms)
}

/// The wall-clock window in which a request's reply lands: from its
/// start to the next request's start, or one minute past its own end
/// when it is the last one (the message is written right after the
/// response completes). `None` without a recorded start.
pub(crate) fn window(r: &Request, next_start: Option<u64>) -> Option<(u64, u64)> {
    let start = r.start_at?;
    let end = match next_start {
        Some(next) if next > start => next,
        _ => end_at(r).map(|e| e + 60_000).unwrap_or(start + 60_000),
    };
    Some((start, end))
}

/// `17:56:22` — the local wall clock of a unix-ms stamp, or "—" when the
/// stamp is missing or outside the representable range.
pub(crate) fn clock(ms: u64) -> String {
    chrono::DateTime::from_timestamp_millis(ms as i64)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "—".into())
}

/// Median of the last [`BASELINE_N`] completed requests of this run, or
/// how few completed requests there are. "Completed" = the request ended
/// `ok` with a recorded duration; every value comes from this run's own
/// journal — no global average feeds it.
pub fn baseline(calls: &ModelCalls) -> Baseline {
    let mut done: Vec<u64> = calls
        .requests
        .iter()
        .filter(|r| r.outcome == Some(Outcome::Ok))
        .filter_map(|r| r.ms)
        .collect();
    let completed = done.len();
    if completed < BASELINE_MIN {
        return Baseline::FewerThan { completed };
    }
    let from = done.len().saturating_sub(BASELINE_N);
    let recent = &mut done[from..];
    recent.sort_unstable();
    Baseline::Median {
        ms: recent[recent.len() / 2],
        n: recent.len(),
    }
}

/// The recent-completed baseline's two honest shapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Baseline {
    /// Median duration of the `n` most recent completed requests.
    Median { ms: u64, n: usize },
    /// Fewer than [`BASELINE_MIN`] completed requests: no baseline.
    FewerThan { completed: usize },
}

/// At most [`EXCERPT_LINES`] non-blank lines of `raw`, each capped at
/// [`EXCERPT_CHARS`] characters with an ellipsis, control-stripped and
/// secret-redacted; one trailing line counts the lines left out.
pub fn excerpt(raw: &str) -> Vec<String> {
    let all: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let mut out = Vec::new();
    for line in all.iter().take(EXCERPT_LINES) {
        let mut text = super::agents_strip::redact(&super::agents_strip::sanitize(line));
        if text.chars().count() > EXCERPT_CHARS {
            text = text.chars().take(EXCERPT_CHARS).collect::<String>() + "…";
        }
        out.push(text);
    }
    if all.len() > EXCERPT_LINES {
        out.push(format!(
            "… {} more line(s) not shown",
            all.len() - EXCERPT_LINES
        ));
    }
    out
}

/// Transcript-derived excerpts for the request drill-down and the
/// workflow log: assistant replies, tool-call ids by ordinal and tool
/// results by call id. One bounded read; nothing is written back and
/// every string passes through [`excerpt`]'s redaction at render.
#[derive(Debug, Default, Clone)]
pub struct SessionLog {
    /// `(unix ms, text)` of every assistant message, transcript order.
    replies: Vec<(Option<u64>, String)>,
    /// `(unix ms, id)` of every `tool_call` entry, transcript order.
    calls: Vec<(Option<u64>, String)>,
    /// `tool_call` id → result content.
    results: HashMap<String, String>,
}

/// RFC3339 transcript stamp → unix ms; `None` when it does not parse
/// (then nothing may be correlated by time).
fn ts_ms(s: &str) -> Option<u64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()?
        .timestamp_millis()
        .try_into()
        .ok()
}

impl SessionLog {
    /// Read this agent's own transcript, bounded by [`EXCERPT_CAP`].
    /// A missing or partial file yields whatever lines were readable.
    pub fn load(dir: &Path) -> Self {
        let Some((body, _)) =
            super::agent_detail::read_head(&dir.join("transcript.jsonl"), EXCERPT_CAP)
        else {
            return Self::default();
        };
        let mut log = Self::default();
        for raw in body.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
                continue;
            };
            let typ = v.get("type").and_then(serde_json::Value::as_str);
            let at = v
                .get("timestamp")
                .and_then(serde_json::Value::as_str)
                .and_then(ts_ms);
            match typ {
                Some("message")
                    if v.get("role").and_then(serde_json::Value::as_str) == Some("assistant") =>
                {
                    let text = v
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    log.replies.push((at, text));
                }
                Some("tool_call") => {
                    let id = v
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    log.calls.push((at, id));
                }
                Some("tool_result") => {
                    if let (Some(id), Some(content)) = (
                        v.get("tool_call_id").and_then(serde_json::Value::as_str),
                        v.get("content").and_then(serde_json::Value::as_str),
                    ) {
                        log.results.insert(id.to_string(), content.to_string());
                    }
                }
                _ => {}
            }
        }
        log
    }

    /// Every assistant message as `(unix ms, text)`, transcript order.
    pub fn replies(&self) -> &[(Option<u64>, String)] {
        &self.replies
    }

    /// The first assistant message written inside `[start, end)` — the
    /// reply of the request whose window that is. Correlation by wall
    /// clock only; a message whose stamp does not parse matches nothing.
    pub fn reply_in(&self, start: u64, end: u64) -> Option<&str> {
        self.replies
            .iter()
            .find(|(at, text)| {
                at.is_some_and(|at| at >= start && at < end) && !text.trim().is_empty()
            })
            .map(|(_, text)| text.as_str())
    }

    /// Whether a tool call was recorded inside `[start, end)` — the
    /// evidence that the reply of that window was tool calls only.
    pub fn tool_call_between(&self, start: u64, end: u64) -> bool {
        self.calls
            .iter()
            .any(|(at, _)| at.is_some_and(|at| at >= start && at < end))
    }

    /// Result content of the `call`-th `tool_call` entry (1-based, the
    /// same ordinal the timeline's `call` carries).
    pub fn result_of(&self, call: u32) -> Option<&str> {
        let id = &self.calls.get(call as usize - 1)?.1;
        (!id.is_empty())
            .then(|| self.results.get(id))
            .flatten()
            .map(String::as_str)
    }
}

/// A transcript-derived label for a tool span, redacted, or `<tool> #n`.
fn label_for(labels: &CommandLabels, tool: Option<ToolKind>, call: Option<u32>) -> String {
    let raw = labels
        .label(tool, call)
        .unwrap_or_else(|| tool.map_or("tool".to_string(), |t| t.label().to_string()));
    super::agents_strip::redact(&raw)
}

/// Excerpts of the tool results the request received: the results of the
/// prior request's linked tools, looked up by their recorded call
/// ordinal. Empty when the transcript cannot answer.
fn tool_result_excerpt(prev: Option<&Request>, session: &SessionLog) -> Vec<String> {
    let Some(prev) = prev else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for call in prev.tools.iter().filter_map(|t| t.call).take(2) {
        let Some(content) = session.result_of(call) else {
            continue;
        };
        out.extend(excerpt(content));
        if out.len() >= EXCERPT_LINES {
            break;
        }
    }
    if out.len() > EXCERPT_LINES {
        out.truncate(EXCERPT_LINES);
        out.push("… more tool result line(s) not shown".into());
    }
    out
}

/// The request's visible reply: the transcript message written inside
/// the request's window (its first visible line), a tool-only note when
/// the window holds tool calls but no text, or "not recorded". Every
/// transcript-derived value says it is reconstructed.
fn reply_text(r: &Request, next_start: Option<u64>, session: &SessionLog) -> String {
    if r.outcome != Some(Outcome::Ok) {
        return "not recorded".into();
    }
    let Some((start, end)) = window(r, next_start) else {
        return "not recorded".into();
    };
    if let Some(text) = session.reply_in(start, end) {
        let mut parts = excerpt(text);
        if parts.is_empty() {
            return "recorded reply has no visible text · Reconstructed from session".into();
        }
        let first = parts.remove(0);
        return format!("{first} · Reconstructed from session");
    }
    if session.tool_call_between(start, end) {
        return "tool-only response (no text) · Reconstructed from session".into();
    }
    "not recorded".into()
}

/// The tab as plain lines. `labels` maps `call` ordinals to transcript
/// labels; `plan` is the dispatch plan; `session` holds the
/// transcript-derived excerpts; `task` is the archived dispatch task,
/// shown as the InitialTask input excerpt only while it is readable.
/// `selected` drives the drill-down: `None` hides it, `Some(0)` picks
/// the newest request, `Some(k)` picks `#k` (clamped to the list).
fn render(
    calls: &ModelCalls,
    labels: &CommandLabels,
    plan: Option<&crate::agent::brief::DispatchPlan>,
    session: &SessionLog,
    selected: Option<u32>,
    task: Option<&str>,
) -> Vec<CardLine> {
    use LineKind::*;
    let mut out = Vec::new();
    let l = |kind, text: String| CardLine { kind, text };

    // ── header, baseline, plan ──────────────────────────────────────
    let n = calls.requests.len();
    let retries: usize = calls
        .requests
        .iter()
        .map(|r| r.tries.len().saturating_sub(1))
        .sum();
    let so_far = if calls.ended_any() { "" } else { " so far" };
    out.push(l(Section, "model requests".into()));
    out.push(l(Body, format!("  {n} request(s){so_far} · {retries} retried tr(y/ies) · no model is asked to build this view")));
    out.push(l(Dim, "  one row per logical request (#) · `d` opens the selected row · `n`/`p` move the selection".into()));
    out.push(l(Dim, "  total = whole request incl. retries · headers = the last try's wait · — / ? = not recorded (or not yet closed)".into()));
    match baseline(calls) {
        Baseline::Median { ms, n } => out.push(l(
            Body,
            format!("  recent completed: {} (n={n})", dur(Some(ms))),
        )),
        Baseline::FewerThan { completed } => out.push(l(
            Dim,
            format!(
                "  recent completed: fewer than {BASELINE_MIN} completed requests (n={completed}) — no baseline"
            ),
        )),
    }
    let estimate = plan.and_then(|p| p.estimated_calls).and_then(|e| e.range());
    match plan {
        Some(p) => out.push(l(
            Body,
            format!(
                "  plan: {} step(s) · estimated {} request(s) (orchestrator's estimate, not a measurement) · actual {n}{so_far}",
                p.steps.len(),
                crate::agent::brief::estimated_calls_label(p.estimated_calls)
            ),
        )),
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

    // ── one row per request ─────────────────────────────────────────
    let t0 = calls.requests.iter().filter_map(|r| r.start_at).min();
    let skip = n.saturating_sub(MAX_LISTED);
    if skip > 0 {
        out.push(l(Dim, format!("  … {skip} earlier request(s) not listed")));
    }
    let sel = match selected {
        None => 0,
        Some(0) => n as u32,
        Some(k) => k.min(n as u32),
    };
    out.push(l(
        Dim,
        "  columns: # · start · end · total · headers (last try) · first usable model output · tries · status".into(),
    ));
    for (i, r) in calls.requests.iter().enumerate().skip(skip) {
        let num = (i + 1) as u32;
        let is_sel = num == sel;
        let kind = match r.outcome {
            Some(Outcome::Error | Outcome::Timeout) => Error,
            _ if is_sel => Header,
            _ => Body,
        };
        let start = r.start_at.map_or_else(|| "—".into(), clock);
        let end = match r.outcome {
            Some(_) => end_at(r).map_or_else(|| "—".into(), clock),
            None => "—".into(),
        };
        let total = if r.outcome.is_none() && !calls.ended_any() {
            live_marker(r.start_at).unwrap_or_else(|| "—".into())
        } else {
            r.ms.map_or_else(|| "—".into(), |ms| dur(Some(ms)))
        };
        let headers = match r.tries.last() {
            None => "—".into(),
            Some(t) if t.headers_ms.is_some() => dur(t.headers_ms),
            Some(t) if t.open && !calls.ended_any() => {
                live_marker(t.start_at).unwrap_or_else(|| "—".into())
            }
            Some(_) => "—".into(),
        };
        let first = r
            .ttfb_ms
            .map_or_else(|| "Not recorded".to_string(), |ms| dur(Some(ms)));
        let tries = if r.tries.is_empty() {
            "—".to_string()
        } else {
            format!(
                "{} tr{}",
                r.tries.len(),
                if r.tries.len() == 1 { "y" } else { "ies" }
            )
        };
        let mark = if is_sel { "▸" } else { " " };
        out.push(l(
            kind,
            format!(
                "  {mark} #{num}  {start} · {end} · {total} · headers {headers} · first output {first} · {tries} · {}",
                status_label(r, calls)
            ),
        ));
    }

    // ── the selected row's drill-down ───────────────────────────────
    if sel > 0 {
        let idx = sel as usize - 1;
        let r = &calls.requests[idx];
        let prev = idx.checked_sub(1).and_then(|i| calls.requests.get(i));
        out.push(l(
            Section,
            format!("  request #{sel} · selected · `d` hides this detail"),
        ));
        if r.tries.is_empty() {
            out.push(l(Dim, "    attempts: not recorded in this journal".into()));
        } else {
            out.push(l(Dim, "    attempts".into()));
            for t in &r.tries {
                let (parts, red) = try_parts(t, r.outcome == Some(Outcome::Ok));
                let tag = if r.tries.len() > 1 || t.try_ > 0 {
                    format!("try {}", t.try_ + 1)
                } else {
                    "try".into()
                };
                let text = match (t.open, calls.ended_any()) {
                    (true, false) => format!("    {tag}: {} · open", parts.join(" · ")),
                    (true, true) => format!("    {tag}: {} · never closed", parts.join(" · ")),
                    _ => format!("    {tag}: {}", parts.join(" · ")),
                };
                out.push(l(if red { Error } else { Dim }, text));
            }
        }
        out.push(l(Section, "    This request".into()));
        // Input context: only what the journal recorded or the session
        // holds; a gap says so instead of guessing the payload.
        let (input, reconstructed) = match r.input {
            Some(InputSource::InitialTask) if task.is_some() => {
                ("initial dispatch task (brief.md)".to_string(), false)
            }
            Some(InputSource::InitialTask) => ("not recorded".to_string(), false),
            Some(InputSource::ToolResults(count)) => (
                format!("{count} tool result(s) from the prior request (context delta)"),
                true,
            ),
            Some(InputSource::Compacted) => (
                "context compacted — full input not recorded".to_string(),
                false,
            ),
            None => ("not recorded".to_string(), false),
        };
        let input = if reconstructed {
            format!("{input} · Reconstructed from session")
        } else {
            input
        };
        out.push(l(Body, format!("    Input: {input}")));
        let input_excerpt = match r.input {
            Some(InputSource::InitialTask) => task.map(excerpt).unwrap_or_default(),
            Some(InputSource::ToolResults(_)) => tool_result_excerpt(prev, session),
            _ => Vec::new(),
        };
        for line in &input_excerpt {
            out.push(l(Dim, format!("      {line}")));
        }
        // The visible assistant reply of this request.
        let next_start = calls.requests.get(idx + 1).and_then(|r| r.start_at);
        out.push(l(
            Body,
            format!("    Reply: {}", reply_text(r, next_start, session)),
        ));
        // Linked tools with their outcomes.
        if r.tools.is_empty() {
            match linkage_unknown(calls, r) {
                Some(why) => out.push(l(Dim, format!("    Tools: tool linkage unknown ({why})"))),
                None => {
                    let what = if r.outcome == Some(Outcome::Ok) {
                        "no tool calls (text-only reply)"
                    } else {
                        "no tool calls recorded"
                    };
                    out.push(l(Dim, format!("    Tools: {what}")));
                }
            }
        } else {
            out.push(l(
                Body,
                format!("    Tools: {} linked tool call(s)", r.tools.len()),
            ));
            for t in r.tools.iter().take(MAX_TOOLS_PER_REQ) {
                let res = match t.outcome {
                    Some(Outcome::Ok) => "returned ok".to_string(),
                    None if calls.ended_any() => "no result recorded".into(),
                    None => "running".into(),
                    o => outcome_label(o).to_string(),
                };
                let kind = if matches!(t.outcome, Some(Outcome::Error | Outcome::Timeout)) {
                    Error
                } else {
                    Body
                };
                let label = label_for(labels, t.tool, t.call);
                let kind_label = t.tool.map_or("tool", ToolKind::label);
                let head = if label.starts_with(kind_label) {
                    format!("tool {label}")
                } else {
                    format!("tool {kind_label}: {label}")
                };
                let ms = match (t.outcome, t.ms) {
                    (None, None) if !calls.ended_any() => {
                        live_marker(t.start_at).unwrap_or_else(|| "…".into())
                    }
                    _ => t.ms.map_or_else(|| "—".into(), |ms| dur(Some(ms))),
                };
                out.push(l(kind, format!("      → {head} · {ms} · {res}")));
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
        let at = match (t0, r.start_at) {
            (Some(t0), Some(start)) => format!("+{}", dur(Some(start.saturating_sub(t0)))),
            _ => "+?".into(),
        };
        let kind = if matches!(r.outcome, Some(Outcome::Error | Outcome::Timeout)) {
            Error
        } else {
            Body
        };
        out.push(l(
            kind,
            format!(
                "    Timing: {at} · total {} · {}",
                dur(r.ms),
                status_label(r, calls)
            ),
        ));
    }

    // ── tools that carry no request link, listed separately ─────────
    if !calls.unlinked.is_empty() {
        out.push(l(
            Dim,
            format!(
                "  tool activity without a recorded request ({}):",
                calls.unlinked.len()
            ),
        ));
        for t in calls.unlinked.iter().take(2 * MAX_TOOLS_PER_REQ) {
            let res = match t.outcome {
                Some(Outcome::Ok) => "ok",
                Some(_) => "failed",
                None if calls.ended_any() => "no result recorded",
                None => "running",
            };
            let ms = match (t.outcome, t.ms) {
                (None, None) if !calls.ended_any() => {
                    live_marker(t.at).unwrap_or_else(|| "…".into())
                }
                _ => t.ms.map_or_else(|| "—".into(), |ms| dur(Some(ms))),
            };
            let kind = if matches!(t.outcome, Some(Outcome::Error | Outcome::Timeout)) {
                Error
            } else {
                Dim
            };
            out.push(l(
                kind,
                format!(
                    "    → tool {} · {ms} · {res}",
                    label_for(labels, t.tool, t.call)
                ),
            ));
        }
        if calls.unlinked.len() > 2 * MAX_TOOLS_PER_REQ {
            out.push(l(
                Dim,
                format!(
                    "    … {} more",
                    calls.unlinked.len() - 2 * MAX_TOOLS_PER_REQ
                ),
            ));
        }
    }
    out.push(l(
        Dim,
        "  `returned ok` = the tool reported no error; it does not verify the change.".into(),
    ));
    out
}

/// The tab for one agent directory: just the lines (tests and callers
/// without a selection). See [`load`].
pub fn lines(dir: &Path, worker_ended: bool, selected: Option<u32>) -> Vec<CardLine> {
    load(dir, worker_ended, selected).0
}

/// The tab for one agent directory: the journal, the transcript (labels
/// and excerpts), the archived brief task and `plan.json`. Returns the
/// lines and the request count — the panel's `n`/`p` selection clamps
/// against the count without another read. `worker_ended` is the panel's
/// own knowledge that the worker already reached a terminal state (its
/// registry entry), used when the journal has no `run_end`. File I/O —
/// call off the UI tick.
pub fn load(dir: &Path, worker_ended: bool, selected: Option<u32>) -> (Vec<CardLine>, usize) {
    let journal = tl::read_lines(dir);
    let calls = collect_with(&journal, worker_ended);
    let total = calls.requests.len();
    let labels = CommandLabels::load(dir);
    let plan = crate::agent::brief::load_plan(dir);
    let task =
        super::agent_detail::read_head(&dir.join("brief.md"), super::agent_detail::BRIEF_CAP)
            .and_then(|(brief, _)| super::agent_detail::task_text(&brief));
    let session = SessionLog::load(dir);
    (
        render(
            &calls,
            &labels,
            plan.as_ref(),
            &session,
            selected,
            task.as_deref(),
        ),
        total,
    )
}

#[cfg(test)]
mod tests;
