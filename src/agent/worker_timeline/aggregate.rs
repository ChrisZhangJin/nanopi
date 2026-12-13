//! Reducer: journal lines to `TimelineSummary` (design §5.1).

use super::*;

// Reducer: aggregate (design §5.1)
// ---------------------------------------------------------------------------

/// Reconcile one dispatch from journal lines (pure, order-insensitive).
///
/// Returns the newest dispatch in `lines`; use [`aggregate_of`] for a
/// specific one.
pub fn aggregate(lines: &[TimelineLine]) -> TimelineSummary {
    let axes = axes(lines);
    let (primary, table) = dispatch_table(lines, &axes);
    aggregate_of(lines, primary, &table, &axes)
}

pub(super) fn aggregate_of(
    lines: &[TimelineLine],
    dispatch: Option<Id>,
    table: &HashMap<Id, Option<Id>>,
    axes: &Axes,
) -> TimelineSummary {
    let mut all = recs(lines, axes);
    all.retain(|rec| in_dispatch(rec, dispatch, table));
    let mut summary = TimelineSummary {
        v: VERSION,
        dispatch,
        ..TimelineSummary::default()
    };
    summary.counts.lines = u64::try_from(all.len()).unwrap_or(u64::MAX);
    if all.is_empty() {
        summary.data_quality = DataQuality::Partial;
        summary.unknown.push(UnknownMs {
            reason: UnknownReason::NoData,
            ms: 0,
        });
        return summary;
    }
    let dropped = all.iter().filter_map(|r| r.line.dropped).max().unwrap_or(0);
    summary.counts.dropped = dropped;

    // 1. Bounds: the supervisor's run window, else the recorded extent.
    let run_start = all
        .iter()
        .find(|r| r.line.k == Kind::RunStart)
        .map(|r| r.mono);
    let run_end = all
        .iter()
        .rev()
        .find(|r| r.line.k == Kind::RunEnd)
        .map(|r| r.mono);
    let first = all.first().map_or(0, |r| r.mono);
    let last = all.last().map_or(first, |r| r.mono);
    let t0 = run_start.unwrap_or(first);
    let t1 = run_end.unwrap_or(last).max(t0);
    summary.elapsed_ms = u64::try_from(t1 - t0).unwrap_or(0);
    // Trustworthy cut (design §1.3 "only an observed lower bound"): with a
    // `run_end` the whole window; without one, up to the last line of a
    // process whose clock can be trusted (finding 15).
    summary.coverage_ms = if run_end.is_some() {
        summary.elapsed_ms
    } else {
        let trusted = all
            .iter()
            .filter(|r| !axes.conflicted.contains(&r.line.proc))
            .map(|r| r.mono)
            .max()
            .unwrap_or(t0);
        u64::try_from(trusted.clamp(t0, t1) - t0).unwrap_or(0)
    };

    // 2. Span rebuild and closure of unclosed spans.
    let mut spans = rebuild(&all);
    let cut = cuts(&all, t1);
    let mut unclosed = 0u32;
    for span in &mut spans {
        if span.end.is_some() {
            continue;
        }
        unclosed += 1;
        let (at, _) = cut.get(&span.proc).copied().unwrap_or((t1, false));
        span.end = Some(at.max(span.start));
        span.outcome.get_or_insert(Outcome::Interrupted);
    }

    // 3. Sweep line over leaf spans, one category per elementary interval.
    let leaves: Vec<&Span> = spans
        .iter()
        .filter(|s| s.ph.is_leaf() && s.end.unwrap_or(s.start) > s.start)
        .collect();
    let mut endpoints: Vec<i64> = Vec::with_capacity(leaves.len() * 2 + 2);
    endpoints.push(t0);
    endpoints.push(t1);
    for leaf in &leaves {
        endpoints.push(leaf.start.clamp(t0, t1));
        endpoints.push(leaf.end.unwrap_or(t1).clamp(t0, t1));
    }
    endpoints.retain(|x| *x >= t0 && *x <= t1);
    endpoints.sort_unstable();
    endpoints.dedup();

    // Liveness per process and the windows that cannot be attributed. The
    // supervisor is the accounting reference, not a worker: its own time is
    // never "local".
    let supervisor = all
        .iter()
        .find(|r| r.line.k == Kind::RunStart)
        .map(|r| r.line.proc);
    let mut alive: Vec<(Id, i64, i64)> = Vec::new();
    for (proc, (at, _exited)) in &cut {
        if Some(*proc) == supervisor {
            continue;
        }
        let start = all
            .iter()
            .find(|r| r.line.proc == *proc)
            .map_or(t0, |r| r.mono);
        alive.push((*proc, start, (*at).max(start)));
    }
    alive.sort_by_key(|(_, start, _)| *start);
    let mut crashes: Vec<(i64, i64)> = Vec::new();
    for rec in &all {
        if rec.line.k != Kind::ProcExit {
            continue;
        }
        let abnormal = !matches!(
            rec.line.outcome,
            Some(Outcome::Ok | Outcome::Cancelled) | None
        );
        if !abnormal {
            continue;
        }
        // An errored child the supervisor restarts in this dispatch is an
        // auto-continue, not a crash: the hole is `between_procs` (design
        // §5.4, finding 27).
        let restarted = all.iter().any(|r| {
            r.line.k == Kind::ProcStart
                && r.mono >= rec.mono
                && r.line.target_proc != rec.line.target_proc
        });
        if restarted {
            continue;
        }
        let next = alive
            .iter()
            .filter(|(_, start, _)| *start > rec.mono)
            .map(|(_, start, _)| *start)
            .min()
            .unwrap_or(t1);
        if next > rec.mono {
            crashes.push((rec.mono, next));
        }
    }
    let mut jumps: Vec<(i64, i64)> = alive
        .iter()
        .filter(|(proc, _, _)| axes.conflicted.contains(proc))
        .map(|(_, start, end)| (*start, *end))
        .collect();
    // Conflicted processes also make their own windows unusable below.
    jumps.sort_unstable();

    // Liveness/window boundaries must split segments too, otherwise a
    // half-covered interval cannot be classified honestly.
    for (_, start, end) in &alive {
        endpoints.push((*start).clamp(t0, t1));
        endpoints.push((*end).clamp(t0, t1));
    }
    for (start, end) in crashes.iter().chain(jumps.iter()) {
        endpoints.push((*start).clamp(t0, t1));
        endpoints.push((*end).clamp(t0, t1));
    }
    endpoints.sort_unstable();
    endpoints.dedup();

    let mut wall = WallMs::default();
    let mut unknown: BTreeMap<UnknownReason, u64> = BTreeMap::new();
    for pair in endpoints.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if b <= a {
            continue;
        }
        let len = u64::try_from(b - a).unwrap_or(0);
        let best = leaves
            .iter()
            .filter(|s| s.start <= a && s.end.unwrap_or(t1) >= b)
            .min_by_key(|s| s.ph.priority());
        if let Some(span) = best {
            wall.add(span.ph, len);
            continue;
        }
        let mut reason = None;
        let mut local = false;
        if let Some((proc, _, _)) = alive
            .iter()
            .find(|(_, start, end)| *start <= a && *end >= b)
        {
            if axes.conflicted.contains(proc) {
                reason = Some(UnknownReason::ClockJump);
            } else {
                local = true;
            }
        }
        if !local && reason.is_none() {
            let inside = |windows: &[(i64, i64)]| windows.iter().any(|(s, e)| *s <= a && *e >= b);
            if inside(&crashes) {
                reason = Some(UnknownReason::CrashGap);
            } else if inside(&jumps) {
                reason = Some(UnknownReason::ClockJump);
            } else if dropped > 0 {
                reason = Some(UnknownReason::Dropped);
            }
        }
        if local {
            wall.local_ms = wall.local_ms.saturating_add(len);
        } else {
            let slot = unknown
                .entry(reason.unwrap_or(UnknownReason::BetweenProcs))
                .or_insert(0);
            *slot = slot.saturating_add(len);
        }
    }
    summary.wall = wall;
    summary.unknown_ms = unknown.values().copied().sum();
    let mut unknown_list: Vec<UnknownMs> = unknown
        .into_iter()
        .map(|(reason, ms)| UnknownMs { reason, ms })
        .collect();
    unknown_list.sort_by(|a, b| b.ms.cmp(&a.ms).then(a.reason.cmp(&b.reason)));
    summary.unknown = unknown_list;

    // 4. Counts, requests, tools, jobs and the longest spans.
    collect_counts(&mut summary, &all, &spans, axes);
    collect_requests(&mut summary, &spans);
    collect_tools(&mut summary, &spans, t0);
    collect_jobs(&mut summary, &spans, t0);
    collect_top(&mut summary, &spans, t0, t1);

    let complete =
        run_end.is_some() && unclosed == 0 && dropped == 0 && summary.counts.clock_jumps == 0;
    summary.data_quality = if complete {
        DataQuality::Complete
    } else {
        DataQuality::Partial
    };
    if !summary.reconciled() {
        // Rounding must never fake a reconciliation.
        summary.data_quality = DataQuality::Partial;
    }
    summary
}

pub(super) fn collect_counts(
    summary: &mut TimelineSummary,
    all: &[Rec<'_>],
    spans: &[Span],
    axes: &Axes,
) {
    let mut procs: HashSet<Id> = HashSet::new();
    let mut attempts: HashSet<u32> = HashSet::new();
    let mut turns: HashSet<u32> = HashSet::new();
    let mut continuations: HashSet<Id> = HashSet::new();
    let mut conflicts: HashSet<Id> = HashSet::new();
    let supervisor = all
        .iter()
        .find(|r| r.line.k == Kind::RunStart)
        .map(|r| r.line.proc);
    for rec in all {
        let line = rec.line;
        let supervisor_line = Some(line.proc) == supervisor;
        if !supervisor_line {
            procs.insert(line.proc);
            if axes.conflicted.contains(&line.proc) {
                conflicts.insert(line.proc);
            }
        }
        if let Some(attempt) = line.attempt {
            attempts.insert(attempt);
        }
        if let Some(turn) = line.turn {
            turns.insert(turn);
        }
        if line.cont.is_some_and(|cont| cont > 0) {
            // A supervisor `proc_start` names the child it continues.
            match line.target_proc {
                Some(target) => {
                    continuations.insert(target);
                }
                None if !supervisor_line => {
                    continuations.insert(line.proc);
                }
                None => {}
            }
        }
    }
    let mut requests: HashSet<(Id, u32)> = HashSet::new();
    for span in spans {
        if let Some(req) = span.req {
            requests.insert((span.proc, req));
        }
    }
    summary.counts.procs = u32::try_from(procs.len()).unwrap_or(u32::MAX);
    summary.counts.attempts = u32::try_from(attempts.len()).unwrap_or(u32::MAX);
    summary.counts.turns = u32::try_from(turns.len()).unwrap_or(u32::MAX);
    summary.counts.continuations = u32::try_from(continuations.len()).unwrap_or(u32::MAX);
    summary.counts.requests = u32::try_from(requests.len()).unwrap_or(u32::MAX);
    summary.counts.retries =
        u32::try_from(spans.iter().filter(|s| s.ph == Phase::RetryWait).count())
            .unwrap_or(u32::MAX);
    summary.counts.tools =
        u32::try_from(spans.iter().filter(|s| s.ph == Phase::Tool).count()).unwrap_or(u32::MAX);
    summary.counts.jobs =
        u32::try_from(spans.iter().filter(|s| s.ph == Phase::Job).count()).unwrap_or(u32::MAX);
    summary.counts.clock_jumps = u32::try_from(conflicts.len()).unwrap_or(u32::MAX);
}

pub(super) fn collect_requests(summary: &mut TimelineSummary, spans: &[Span]) {
    let mut totals = RequestTotals::default();
    let mut failed: BTreeMap<(u32, u32), FailedTry> = BTreeMap::new();
    for span in spans {
        let duration = u64::try_from(span.duration(span.end.unwrap_or(span.start))).unwrap_or(0);
        match span.ph {
            Phase::Headers => {
                let ok = span.outcome == Some(Outcome::Ok);
                if ok {
                    totals.headers_ok_ms = totals.headers_ok_ms.saturating_add(duration);
                } else {
                    totals.headers_failed_ms = totals.headers_failed_ms.saturating_add(duration);
                    if let (Some(req), Some(try_)) = (span.req, span.try_) {
                        let entry = failed.entry((req, try_)).or_insert(FailedTry {
                            req,
                            try_,
                            headers_ms: 0,
                            body_ms: 0,
                            wait_ms: 0,
                            status: span.status,
                            cause: span.cause,
                        });
                        entry.headers_ms = entry.headers_ms.saturating_add(duration);
                        entry.status = entry.status.or(span.status);
                        entry.cause = entry.cause.or(span.cause);
                    }
                }
            }
            Phase::Body => {
                totals.body_ms = totals.body_ms.saturating_add(duration);
                if span.outcome != Some(Outcome::Ok) {
                    if let (Some(req), Some(try_)) = (span.req, span.try_) {
                        let entry = failed.entry((req, try_)).or_insert(FailedTry {
                            req,
                            try_,
                            headers_ms: 0,
                            body_ms: 0,
                            wait_ms: 0,
                            status: span.status,
                            cause: span.cause,
                        });
                        entry.body_ms = entry.body_ms.saturating_add(duration);
                    }
                }
            }
            Phase::RetryWait => {
                totals.wait_ms = totals.wait_ms.saturating_add(duration);
                // A retry wait is tagged with the failing try it follows.
                if let (Some(req), Some(try_)) = (span.req, span.try_) {
                    let entry = failed.entry((req, try_)).or_insert(FailedTry {
                        req,
                        try_,
                        headers_ms: 0,
                        body_ms: 0,
                        wait_ms: 0,
                        status: span.status,
                        cause: span.cause,
                    });
                    entry.wait_ms = entry.wait_ms.saturating_add(duration);
                    entry.status = entry.status.or(span.status);
                    entry.cause = entry.cause.or(span.cause);
                }
            }
            _ => {}
        }
    }
    summary.counts.failed_tries = u32::try_from(failed.len()).unwrap_or(u32::MAX);
    summary.requests = totals;
    summary.failed_tries = failed.into_values().collect();
}

pub(super) fn collect_tools(summary: &mut TimelineSummary, spans: &[Span], t0: i64) {
    let tools: Vec<&Span> = spans.iter().filter(|s| s.ph == Phase::Tool).collect();
    if tools.is_empty() {
        return;
    }
    let mut cumulative: u64 = 0;
    let mut groups: BTreeMap<&'static str, (ToolKind, u32, u64, Vec<(i64, i64)>)> = BTreeMap::new();
    let mut batches: BTreeMap<u32, (u32, u64, Vec<(i64, i64)>, Option<u32>, i64, i64)> =
        BTreeMap::new();
    for span in &tools {
        let start = span.start.clamp(t0, i64::MAX);
        let end = span.end.unwrap_or(start).max(start);
        let ms = u64::try_from(end - start).unwrap_or(0);
        cumulative = cumulative.saturating_add(ms);
        let tool = span.tool.unwrap_or(ToolKind::External);
        let entry = groups
            .entry(tool.label())
            .or_insert((tool, 0, 0, Vec::new()));
        entry.1 += 1;
        entry.2 = entry.2.saturating_add(ms);
        entry.3.push((start, end));
        if let Some(batch) = span.batch {
            let slot = batches
                .entry(batch)
                .or_insert((0, 0, Vec::new(), None, i64::MIN, 0));
            slot.0 += 1;
            slot.1 = slot.1.saturating_add(ms);
            slot.2.push((start, end));
            if end >= slot.4 {
                slot.3 = Some(span.id);
                slot.4 = end;
                slot.5 = i64::try_from(ms).unwrap_or(i64::MAX);
            }
        }
    }
    let mut list: Vec<ToolGroup> = groups
        .into_values()
        .map(|(tool, spans, cumulative_ms, intervals)| ToolGroup {
            tool,
            spans,
            cumulative_ms,
            union_ms: union_ms(&intervals),
        })
        .collect();
    list.sort_by(|a, b| {
        b.union_ms
            .cmp(&a.union_ms)
            .then(b.cumulative_ms.cmp(&a.cumulative_ms))
    });
    let mut batch_list: Vec<BatchSummary> = batches
        .into_iter()
        .map(
            |(batch, (spans, cumulative_ms, intervals, critical, _, critical_ms))| BatchSummary {
                batch,
                spans,
                wall_ms: union_ms(&intervals),
                cumulative_ms,
                critical_id: critical,
                critical_ms: u64::try_from(critical_ms).unwrap_or(0),
            },
        )
        .collect();
    batch_list.sort_by_key(|b| b.batch);
    let wall = summary.wall.tool_ms;
    summary.tools = ToolTotals {
        wall_ms: wall,
        cumulative_ms: cumulative,
        overlap_ms: cumulative.saturating_sub(wall),
        groups: list,
        batches: batch_list,
    };
}

pub(super) fn collect_jobs(summary: &mut TimelineSummary, spans: &[Span], t0: i64) {
    let mut lanes: BTreeMap<Option<Id>, JobLane> = BTreeMap::new();
    for span in spans.iter().filter(|s| s.ph == Phase::Job) {
        let end = span.end.unwrap_or(span.start);
        let lane = lanes.entry(span.job).or_insert(JobLane {
            job: span.job,
            corr: span.corr,
            spans: 0,
            from_ms: u64::try_from((span.start - t0).max(0)).unwrap_or(0),
            to_ms: 0,
            ms: 0,
            outcome: None,
            exit_code: None,
            out_bytes: None,
            closed: true,
        });
        lane.spans += 1;
        lane.corr = lane.corr.or(span.corr);
        lane.ms = lane
            .ms
            .saturating_add(u64::try_from((end - span.start).max(0)).unwrap_or(0));
        lane.to_ms = u64::try_from((end - t0).max(0)).unwrap_or(0);
        lane.outcome = span.outcome.or(lane.outcome);
        lane.exit_code = span.exit_code.or(lane.exit_code);
        lane.out_bytes = span.out_bytes.or(lane.out_bytes);
        lane.closed &= span.closed;
    }
    let mut list: Vec<JobLane> = lanes.into_values().collect();
    list.sort_by(|a, b| b.ms.cmp(&a.ms));
    summary.jobs = list;
}

pub(super) fn collect_top(summary: &mut TimelineSummary, spans: &[Span], t0: i64, t1: i64) {
    let mut candidates: Vec<&Span> = spans
        .iter()
        .filter(|s| s.ph.is_leaf() && s.ph != Phase::Exec)
        .filter(|s| s.end.unwrap_or(t1) > s.start)
        .collect();
    candidates.sort_by_key(|s| std::cmp::Reverse(s.duration(s.end.unwrap_or(t1))));
    summary.top = candidates
        .into_iter()
        .take(10)
        .map(|span| {
            let end = span.end.unwrap_or(t1);
            TopSpan {
                id: span.id,
                ph: span.ph,
                proc: span.proc,
                ms: u64::try_from((end - span.start).max(0)).unwrap_or(0),
                from_ms: u64::try_from((span.start - t0).max(0)).unwrap_or(0),
                to_ms: u64::try_from((end - t0).max(0)).unwrap_or(0),
                tool: span.tool,
                turn: span.turn,
                req: span.req,
                try_: span.try_,
                call: span.call,
                batch: span.batch,
                job: span.job,
                outcome: span.outcome,
                out_bytes: span.out_bytes,
                closed: span.closed,
            }
        })
        .collect();
}

/// Length of the union of `[start, end)` intervals.
pub(super) fn union_ms(intervals: &[(i64, i64)]) -> u64 {
    let mut sorted: Vec<(i64, i64)> = intervals.iter().copied().filter(|(s, e)| e > s).collect();
    sorted.sort_unstable();
    let mut total = 0i64;
    let mut current: Option<(i64, i64)> = None;
    for (start, end) in sorted {
        match current {
            None => current = Some((start, end)),
            Some((cs, ce)) if start <= ce => current = Some((cs, ce.max(end))),
            Some((cs, ce)) => {
                total += ce - cs;
                current = Some((start, end));
            }
        }
    }
    if let Some((cs, ce)) = current {
        total += ce - cs;
    }
    u64::try_from(total.max(0)).unwrap_or(0)
}
