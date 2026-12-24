//! The agent panel's default "workflow" tab: one chronological work log
//! of what this agent is doing, built only from its own files — the
//! `plan.json` steps with their submissions, the timeline journal (open
//! request or tool, replies' request numbers) and transcript-derived
//! reply excerpts. No model is asked to build this view, no progress
//! percentage is derived from call counts, and nothing private (hidden
//! reasoning, request headers, payloads) can appear in it.
//!
//! Every transcript-derived line is marked `Reconstructed from session`;
//! everything else is read from the journal or the step files as
//! written. Live durations are markers that [`super::model_calls::render_live`]
//! fills at draw time — the only place "now" is known.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use crate::agent::worker_timeline::{self as tl, Id, Kind, Outcome, Phase, TimelineLine, ToolKind};

use super::agent_detail::{CardLine, CommandLabels, LineKind};
use super::model_calls::{self, ModelCalls, SessionLog};

/// Newest journal events listed; older ones are counted on one line.
const MAX_ACTIVITY: usize = 100;
/// Characters kept per reply excerpt in the log.
const REPLY_CHARS: usize = 160;
/// Bytes of `transcript.jsonl` read for the step submission records.
const SUBMISSION_CAP: u64 = 8 * 1024 * 1024;

/// The `step_done` records of this agent's transcript. A call counts as
/// accepted only with its own successful result, and only once. Progress
/// still comes from the step files: this log may be missing or partial.
#[derive(Debug, Default)]
struct Submissions {
    /// 1-based tool call ordinal → (step, what became of it).
    calls: HashMap<u32, (usize, Disposition)>,
    /// Step → accepted submissions on record.
    accepted: BTreeMap<usize, usize>,
    /// The transcript was longer than the read cap.
    cut: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Disposition {
    Submitted,
    Revised,
    Refused,
}

impl Submissions {
    fn load(dir: &Path) -> Self {
        let mut log = Self::default();
        let Some((body, cut)) =
            super::agent_detail::read_head(&dir.join("transcript.jsonl"), SUBMISSION_CAP)
        else {
            return log;
        };
        log.cut = cut;
        let mut ordinal = 0u32;
        // Call id → (ordinal, step) still waiting for its result.
        let mut open: HashMap<String, (u32, usize)> = HashMap::new();
        for raw in body.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
                continue;
            };
            match v["type"].as_str() {
                Some("tool_call") => {
                    ordinal += 1;
                    let step = v["arguments"]["step"]
                        .as_u64()
                        .filter(|n| (1..=crate::agent::brief::PLAN_MAX_STEPS as u64).contains(n));
                    let is_step = v["tool_name"].as_str().is_some_and(|n| {
                        n.to_ascii_lowercase()
                            .starts_with(crate::tool::step_done::NAME)
                    });
                    if let (true, Some(id), Some(step)) = (is_step, v["id"].as_str(), step) {
                        open.insert(id.to_string(), (ordinal, step as usize));
                    }
                }
                Some("tool_result") => {
                    let Some((call, step)) =
                        v["tool_call_id"].as_str().and_then(|id| open.remove(id))
                    else {
                        continue;
                    };
                    let what = match v["is_error"].as_bool() {
                        Some(false) => {
                            let count = log.accepted.entry(step).or_default();
                            *count += 1;
                            if *count == 1 {
                                Disposition::Submitted
                            } else {
                                Disposition::Revised
                            }
                        }
                        Some(true) => Disposition::Refused,
                        None => continue,
                    };
                    log.calls.insert(call, (step, what));
                }
                _ => {}
            }
        }
        log
    }

    fn revisions(&self, step: usize) -> usize {
        self.accepted.get(&step).map_or(0, |n| n.saturating_sub(1))
    }

    /// The activity wording of a finished `step_done` call, when recorded.
    fn head(&self, tool: Option<ToolKind>, call: Option<u32>) -> Option<String> {
        if tool != Some(ToolKind::StepDone) {
            return None;
        }
        let (step, what) = self.calls.get(&call?)?;
        Some(match what {
            Disposition::Submitted => format!("submitted step #{step}"),
            Disposition::Revised => format!("revised step #{step}"),
            Disposition::Refused => format!("step #{step} not accepted"),
        })
    }
}

fn revision_count(n: usize) -> String {
    format!("{n} revision{}", if n == 1 { "" } else { "s" })
}

/// The Workflow tab for one agent directory: journal, transcript reply
/// excerpts, `plan.json` and the submitted step headers. `who` is the
/// panel's own identity header ("Newton a3"), never read from disk.
/// File I/O — call off the UI tick.
pub fn lines(dir: &Path, worker_ended: bool, who: Option<&str>) -> Vec<CardLine> {
    let journal = tl::read_lines(dir);
    let calls = model_calls::collect_with(&journal, worker_ended);
    let labels = CommandLabels::load(dir);
    let session = SessionLog::load(dir);
    let plan = crate::agent::brief::load_plan(dir);
    render(
        &calls,
        &labels,
        &session,
        plan.as_ref(),
        &journal,
        dir,
        worker_ended,
        who,
    )
}

/// One line of the activity log, stamped in unix ms when the stamp is
/// known (then it sorts chronologically; unknown stamps sort last and
/// read "—").
struct Ev {
    at: Option<u64>,
    /// Insertion order: the tie-break for equal or absent clocks.
    seq: usize,
    kind: LineKind,
    text: String,
}

/// The current-activity phrase for the header: the phase the agent is
/// in right now, with a live duration. Facts only — an open span, or
/// the honest absence of one.
fn current_activity(calls: &ModelCalls, labels: &CommandLabels) -> String {
    let mut best: Option<(u64, String)> = None;
    let mut offer = |start: Option<u64>, text: String| {
        if let Some(s) = start {
            if best.as_ref().is_none_or(|(b, _)| s >= *b) {
                best = Some((s, text));
            }
        }
    };
    if !calls.ended_any() {
        for r in &calls.requests {
            for t in r.tries.iter().filter(|t| t.open) {
                let Some(start) = t.start_at else { continue };
                let live = model_calls::live_marker(Some(start)).unwrap_or_default();
                let phrase = match t.open_phase {
                    Some(Phase::Body) => format!("receiving model output {live}"),
                    Some(Phase::RetryWait) => format!("waiting out a retry backoff {live}"),
                    _ => format!("waiting on model response {live}"),
                };
                offer(Some(start), phrase);
            }
            if r.outcome.is_none() && r.tries.iter().all(|t| !t.open) {
                if let Some(start) = r.start_at {
                    let live = model_calls::live_marker(Some(start)).unwrap_or_default();
                    offer(Some(start), format!("waiting on model response {live}"));
                }
            }
            for t in r.tools.iter().filter(|t| t.outcome.is_none()) {
                let Some(start) = t.start_at else { continue };
                let label = tool_head(labels, t.tool, t.call);
                let live = model_calls::live_marker(Some(start)).unwrap_or_default();
                offer(Some(start), format!("running {label} {live}"));
            }
        }
        for t in calls.unlinked.iter().filter(|t| t.outcome.is_none()) {
            let Some(start) = t.at else { continue };
            let label = tool_head(labels, t.tool, t.call);
            let live = model_calls::live_marker(Some(start)).unwrap_or_default();
            offer(Some(start), format!("running {label} {live}"));
        }
    }
    if let Some((_, text)) = best {
        return text;
    }
    if calls.ended_any() {
        "run ended".into()
    } else {
        "no open request".into()
    }
}

/// Redacted transcript-derived label for a tool span (`$ cargo test …`),
/// falling back to its stable kind name.
fn tool_head(labels: &CommandLabels, tool: Option<ToolKind>, call: Option<u32>) -> String {
    let raw = labels
        .label(tool, call)
        .unwrap_or_else(|| tool.map_or("tool".to_string(), |t| t.label().to_string()));
    super::agents_strip::redact(&raw)
}

/// The activity text and kind of one tool event: duration (or a live
/// marker while it runs), outcome, and the request number when the
/// journal recorded one.
fn tool_event(
    labels: &CommandLabels,
    tool: Option<ToolKind>,
    call: Option<u32>,
    ms: Option<u64>,
    outcome: Option<Outcome>,
    ended: bool,
    num: Option<u32>,
    start_at: Option<u64>,
    submissions: &Submissions,
) -> (String, LineKind) {
    let head = submissions
        .head(tool, call)
        .unwrap_or_else(|| tool_head(labels, tool, call));
    let ms = match (outcome, ms) {
        (None, None) if !ended => model_calls::live_marker(start_at).unwrap_or_else(|| "…".into()),
        _ => ms.map_or_else(|| "—".into(), |ms| model_calls::dur(Some(ms))),
    };
    let res = match outcome {
        Some(Outcome::Ok) => "ok",
        Some(_) => "failed",
        None if ended => "no result recorded",
        None => "running",
    };
    let suffix = num.map_or(String::new(), |n| format!(" · #{n}"));
    let kind = if matches!(outcome, Some(Outcome::Error | Outcome::Timeout)) {
        LineKind::Error
    } else {
        LineKind::Body
    };
    (format!("→ {head} · {ms} · {res}{suffix}"), kind)
}

/// The chronological events of the log: requests (with their stable
/// numbers), tool activity, compaction/pause markers and the visible
/// replies, each stamped when its clock is known.
fn activity_events(
    calls: &ModelCalls,
    labels: &CommandLabels,
    session: &SessionLog,
    journal: &[TimelineLine],
    submissions: &Submissions,
) -> Vec<Ev> {
    let mut evs: Vec<Ev> = Vec::new();
    let mut seq = 0usize;
    let push =
        |at: Option<u64>, kind: LineKind, text: String, evs: &mut Vec<Ev>, seq: &mut usize| {
            evs.push(Ev {
                at,
                seq: *seq,
                kind,
                text,
            });
            *seq += 1;
        };
    // The stable request number of each `(proc, req)` — the same number
    // the Model Requests tab shows.
    let mut nums: HashMap<(Id, u32), u32> = HashMap::new();
    for (i, r) in calls.requests.iter().enumerate() {
        nums.insert((r.proc, r.req), i as u32 + 1);
    }
    for (i, r) in calls.requests.iter().enumerate() {
        let n = i as u32 + 1;
        let (at, kind, text) = match r.outcome {
            Some(o) => (
                model_calls::end_at(r).or(r.start_at),
                if matches!(o, Outcome::Error | Outcome::Timeout) {
                    LineKind::Error
                } else {
                    LineKind::Body
                },
                format!(
                    "request #{n} · {} · {}",
                    model_calls::dur(r.ms),
                    model_calls::status_label(r, calls)
                ),
            ),
            None if calls.ended_any() => (
                r.start_at,
                LineKind::Dim,
                format!("request #{n} · end not recorded"),
            ),
            None => (
                r.start_at,
                LineKind::Body,
                format!(
                    "request #{n} · in progress · {}",
                    model_calls::live_marker(r.start_at).unwrap_or_else(|| "…".into())
                ),
            ),
        };
        push(at, kind, text, &mut evs, &mut seq);
        for t in &r.tools {
            let (text, kind) = tool_event(
                labels,
                t.tool,
                t.call,
                t.ms,
                t.outcome,
                calls.ended_any(),
                Some(n),
                t.start_at,
                submissions,
            );
            push(t.start_at, kind, text, &mut evs, &mut seq);
        }
    }
    for t in &calls.unlinked {
        let (text, kind) = tool_event(
            labels,
            t.tool,
            t.call,
            t.ms,
            t.outcome,
            calls.ended_any(),
            None,
            t.at,
            submissions,
        );
        push(t.at, kind, text, &mut evs, &mut seq);
    }
    for l in journal {
        match (l.k, l.ph) {
            (Kind::End, Some(Phase::Compact)) => push(
                Some(l.at),
                LineKind::Dim,
                "context compacted".into(),
                &mut evs,
                &mut seq,
            ),
            (Kind::Begin, Some(Phase::Pause)) => push(
                Some(l.at),
                LineKind::Dim,
                "paused".into(),
                &mut evs,
                &mut seq,
            ),
            (Kind::End, Some(Phase::Pause)) => push(
                Some(l.at),
                LineKind::Dim,
                "resumed".into(),
                &mut evs,
                &mut seq,
            ),
            _ => {}
        }
    }
    // Visible replies: the newest [`model_calls::MAX_REPLIES`], each
    // correlated to its request by wall clock when the stamps parse.
    let replies = session.replies();
    let from = replies.len().saturating_sub(model_calls::MAX_REPLIES);
    for (at, text) in replies.iter().skip(from) {
        let mut parts = model_calls::excerpt(text);
        if parts.is_empty() {
            continue;
        }
        let line: String = parts.remove(0).chars().take(REPLY_CHARS).collect();
        let line = if parts.is_empty() {
            line
        } else {
            format!("{line}…")
        };
        let req = at.and_then(|ts| correlate(calls, ts));
        let text = match req {
            Some(n) => format!("reply · request #{n} · {line} · Reconstructed from session"),
            None => format!("reply · {line} · Reconstructed from session"),
        };
        push(*at, LineKind::Body, text, &mut evs, &mut seq);
    }
    // A tool-only reply leaves no message: say so from the transcript's
    // own evidence (tool calls inside the request's window, no text).
    for (i, r) in calls.requests.iter().enumerate() {
        if r.outcome != Some(Outcome::Ok) {
            continue;
        }
        let next = calls.requests.get(i + 1).and_then(|x| x.start_at);
        let Some((start, end)) = model_calls::window(r, next) else {
            continue;
        };
        if session.reply_in(start, end).is_some() {
            continue;
        }
        if session.tool_call_between(start, end) {
            push(
                model_calls::end_at(r).or(r.start_at),
                LineKind::Dim,
                format!("request #{} · tool-only response (no text)", i + 1),
                &mut evs,
                &mut seq,
            );
        }
    }
    evs.sort_by_key(|e| (e.at.unwrap_or(u64::MAX), e.seq));
    evs
}

/// The request whose window `[start, end)` contains `ts`, as its
/// 1-based number — the correlation behind every `#` on a reply line.
fn correlate(calls: &ModelCalls, ts: u64) -> Option<u32> {
    for (i, r) in calls.requests.iter().enumerate() {
        let next = calls.requests.get(i + 1).and_then(|x| x.start_at);
        if model_calls::window(r, next).is_some_and(|(s, e)| ts >= s && ts < e) {
            return Some(i as u32 + 1);
        }
    }
    None
}

/// The tab as plain lines: header facts, the plan's steps with their
/// submissions, then the chronological activity log.
fn render(
    calls: &ModelCalls,
    labels: &CommandLabels,
    session: &SessionLog,
    plan: Option<&crate::agent::brief::DispatchPlan>,
    journal: &[TimelineLine],
    dir: &Path,
    worker_ended: bool,
    who: Option<&str>,
) -> Vec<CardLine> {
    use LineKind::*;
    let mut out: Vec<CardLine> = Vec::new();
    let l = |kind, text: String| CardLine { kind, text };

    // ── header: identity, submitted steps, current phase ────────────
    let mut header = who.map(str::to_string).unwrap_or_else(|| "workflow".into());
    let submitted = plan.map(|p| crate::agent::brief::submitted_steps(dir, p.steps.len()));
    if let (Some(p), Some(s)) = (plan, submitted) {
        header.push_str(&format!(
            " · steps {}/{} submitted",
            s.count_ones(),
            p.steps.len()
        ));
    }
    let submissions = Submissions::load(dir);
    // A submitted step with no record behind it (old or partial log)
    // makes every count a lower bound.
    let partial = submitted.is_some_and(|mask| {
        mask != 0
            && (submissions.cut
                || (0..16)
                    .any(|i| mask & (1 << i) != 0 && !submissions.accepted.contains_key(&(i + 1))))
    });
    let revised: usize = plan.map_or(0, |p| {
        (1..=p.steps.len()).map(|n| submissions.revisions(n)).sum()
    });
    if revised > 0 {
        let bound = if partial { "at least " } else { "" };
        header.push_str(&format!(" · {bound}{}", revision_count(revised)));
    }
    header.push_str(" · ");
    header.push_str(&current_activity(calls, labels));
    out.push(l(Header, format!("  {header}")));

    // ── plan steps: submitted with their time, current, planned ─────
    match plan {
        Some(p) => {
            let submitted = submitted.unwrap_or(0);
            out.push(l(Section, "  steps".into()));
            let mut current_shown = false;
            for (i, step) in p.steps.iter().enumerate() {
                let text = super::agent_panel::brief_line(&step.action);
                if submitted & (1 << i) != 0 {
                    let (at, _) = crate::agent::brief::step_preview(dir, i + 1).unwrap_or_default();
                    let at = chrono::DateTime::parse_from_rfc3339(&at)
                        .map(|t| {
                            t.with_timezone(&chrono::Local)
                                .format("%m-%d %H:%M:%S")
                                .to_string()
                        })
                        .unwrap_or_else(|_| "?".into());
                    let revisions = match submissions.revisions(i + 1) {
                        0 => String::new(),
                        n => format!(" · {}", revision_count(n)),
                    };
                    out.push(l(
                        Body,
                        format!("    ✓ {}. {text} · {at}{revisions}", i + 1),
                    ));
                } else if !worker_ended && !current_shown {
                    current_shown = true;
                    out.push(l(Header, format!("    ▶ {}. {text}", i + 1)));
                } else {
                    out.push(l(Dim, format!("    ○ {}. {text}", i + 1)));
                }
            }
            if partial {
                out.push(l(
                    Dim,
                    "  revision history incomplete: only recorded submissions are counted".into(),
                ));
            }
        }
        None => out.push(l(Dim, "  plan: none supplied with this dispatch".into())),
    }

    // ── the chronological activity log ──────────────────────────────
    let events = activity_events(calls, labels, session, journal, &submissions);
    out.push(l(Section, "  activity".into()));
    if events.is_empty() {
        out.push(l(
            Dim,
            "  no activity recorded yet (no timeline journal)".into(),
        ));
    } else {
        let skip = events.len().saturating_sub(MAX_ACTIVITY);
        if skip > 0 {
            out.push(l(Dim, format!("    … {skip} earlier event(s) not shown")));
        }
        for ev in events.into_iter().skip(skip) {
            let clock = ev.at.map_or("—".to_string(), model_calls::clock);
            out.push(l(ev.kind, format!("    {clock}  {}", ev.text)));
        }
    }
    if matches!(calls.linkage, model_calls::Linkage::Unavailable) {
        out.push(l(
            Dim,
            "  this journal records no request link on its tool calls: tools are listed without a #".into(),
        ));
    }
    if calls.worker_ended && !calls.ended {
        out.push(l(
            Dim,
            "  the worker has ended; this journal never recorded a run_end".into(),
        ));
    }
    out
}

#[cfg(test)]
mod tests;
