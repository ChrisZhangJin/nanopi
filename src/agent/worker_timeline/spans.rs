//! Axis projection and span rebuild (design §1.3).

use super::*;

// Projection: one monotone axis for all processes of a dispatch (design §1.3)
// ---------------------------------------------------------------------------

/// Per-process clock correction onto the supervisor's monotone axis.
#[derive(Default)]
pub(super) struct Axes {
    pub(super) shift: HashMap<Id, i64>,
    /// Processes whose shift comes from a real reference (an `anchor_mono`
    /// or the supervisor's `proc_start`); the others keep their own axis.
    pub(super) placed: HashSet<Id>,
    /// Processes whose wall clock and monotone clock disagree by ≥1 s.
    pub(super) conflicted: HashSet<Id>,
}

/// How far an `anchor_mono` placement may disagree with the wall-clock
/// estimate before it is distrusted (another boot, a reset clock).
pub(super) const ANCHOR_TOLERANCE_MS: i64 = 60 * 60_000;

pub(super) fn as_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

pub(super) fn project(axes: &Axes, proc: Id, mono: u64) -> i64 {
    as_i64(mono) + axes.shift.get(&proc).copied().unwrap_or(0)
}

pub(super) fn axes(lines: &[TimelineLine]) -> Axes {
    let mut references: HashMap<Id, (u64, u64)> = HashMap::new();
    for line in lines {
        if line.k == Kind::ProcStart {
            if let Some(target) = line.target_proc {
                references.entry(target).or_insert((line.mono, line.at));
            }
        }
    }
    let mut groups: HashMap<Id, Vec<&TimelineLine>> = HashMap::new();
    for line in lines {
        groups.entry(line.proc).or_default().push(line);
    }
    // The axis is the supervisor's own `mono` (callers compare with its
    // `mono_now()`), so a shared `anchor_mono` is used *relative* to the
    // supervisor's: `(anchor_p - mono_p) - (anchor_sup - mono_sup)`. The
    // supervisor itself keeps shift 0. Without an anchored supervisor (or
    // off Linux) the wall-clock fallback below applies.
    let anchor_offset = |group: &[&TimelineLine]| {
        group.iter().find_map(|l| {
            l.anchor_mono
                .map(|a| (as_i64(a) - as_i64(l.mono), as_i64(l.at) - as_i64(l.mono)))
        })
    };
    let sup_offset = lines
        .iter()
        .filter(|l| l.k == Kind::RunStart && l.anchor_mono.is_some())
        .last()
        .and_then(|l| groups.get(&l.proc).map(|g| (l.proc, g)))
        .and_then(|(proc, g)| {
            let mut g = g.clone();
            g.sort_by_key(|l| l.seq);
            anchor_offset(&g).map(|o| (proc, o))
        });
    let mut out = Axes::default();
    for (proc, mut group) in groups {
        group.sort_by_key(|l| l.seq);
        // Sanity check against the wall clock: a process from another boot
        // (the shared clock restarted) disagrees wildly and is not anchored.
        let anchored =
            sup_offset
                .filter(|(sup, _)| *sup != proc)
                .and_then(|(_, (sup, sup_wall))| {
                    let (own, own_wall) = anchor_offset(&group)?;
                    let shift = own - sup;
                    ((shift - (own_wall - sup_wall)).abs() <= ANCHOR_TOLERANCE_MS).then_some(shift)
                });
        let shift = if let Some(shift) = anchored {
            out.placed.insert(proc);
            shift
        } else if let Some((start_mono, start_at)) = references.get(&proc) {
            out.placed.insert(proc);
            // A child's monotone zero sits at wall time `at - mono`; place it
            // between the supervisor's `proc_start` sample and that wall time.
            match group
                .iter()
                .find(|l| l.k == Kind::Boot)
                .or_else(|| group.first())
            {
                Some(first) => {
                    let zero_wall = as_i64(first.at) - as_i64(first.mono);
                    as_i64(*start_mono) + zero_wall - as_i64(*start_at)
                }
                None => 0,
            }
        } else {
            0
        };
        out.shift.insert(proc, shift);
        for pair in group.windows(2) {
            let d_at = as_i64(pair[1].at) - as_i64(pair[0].at);
            let d_mono = as_i64(pair[1].mono) - as_i64(pair[0].mono);
            // Wall clock standing still or going backwards while the monotone
            // clock advances: this window cannot be placed on the axis.
            if d_mono > 0 && d_at + 1000 < d_mono {
                out.conflicted.insert(proc);
            }
            if d_at < -1000 {
                out.conflicted.insert(proc);
            }
        }
    }
    out
}

/// The reducer's projection onto the supervisor's monotone axis, for callers
/// outside this module that must compare a line (or a live snapshot) with
/// the supervisor's `mono_now()` (findings 3 and 4: never subtract across
/// clock axes).
pub struct Projection {
    pub(super) axes: Axes,
    pub(super) supervisors: HashSet<Id>,
}

impl Projection {
    pub fn new(lines: &[TimelineLine]) -> Self {
        let supervisors = lines
            .iter()
            .filter(|l| l.k == Kind::RunStart)
            .map(|l| l.proc)
            .collect();
        Self {
            axes: axes(lines),
            supervisors,
        }
    }

    /// `mono` of `proc` on the supervisor axis, or `None` when that process
    /// has no reference that places it there.
    pub fn mono(&self, proc: Id, mono: u64) -> Option<i64> {
        (self.supervisors.contains(&proc) || self.axes.placed.contains(&proc))
            .then(|| project(&self.axes, proc, mono))
    }

    /// Whether `proc`'s wall and monotone clocks disagree (a clock jump).
    pub fn clock_jump(&self, proc: Id) -> bool {
        self.axes.conflicted.contains(&proc)
    }
}

/// One line with its projected monotone timestamp.
pub(super) struct Rec<'a> {
    pub(super) line: &'a TimelineLine,
    pub(super) mono: i64,
}

pub(super) fn recs<'a>(lines: &'a [TimelineLine], axes: &Axes) -> Vec<Rec<'a>> {
    let mut out: Vec<Rec<'_>> = lines
        .iter()
        .map(|line| Rec {
            line,
            mono: project(axes, line.proc, line.mono),
        })
        .collect();
    out.sort_by(|a, b| a.mono.cmp(&b.mono).then(a.line.seq.cmp(&b.line.seq)));
    out
}

/// The newest dispatch and the `proc → dispatch` table derived from
/// `run_start` / `proc_start`. A journal without any dispatch marker (a
/// worker-only file) yields `None`, meaning "one anonymous dispatch".
pub(super) fn dispatch_table(
    lines: &[TimelineLine],
    axes: &Axes,
) -> (Option<Id>, HashMap<Id, Option<Id>>) {
    let mut table: HashMap<Id, Option<Id>> = HashMap::new();
    let mut run: Option<(i64, Id)> = None;
    let mut proc: Option<(i64, Id)> = None;
    for line in lines {
        match line.k {
            Kind::RunStart => {
                if let Some(dispatch) = line.dispatch {
                    table.insert(line.proc, Some(dispatch));
                    let at = project(axes, line.proc, line.mono);
                    if run.is_none_or(|(seen, _)| at >= seen) {
                        run = Some((at, dispatch));
                    }
                }
            }
            Kind::ProcStart => {
                if let (Some(dispatch), Some(target)) = (line.dispatch, line.target_proc) {
                    table.insert(target, Some(dispatch));
                    let at = project(axes, line.proc, line.mono);
                    if proc.is_none_or(|(seen, _)| at >= seen) {
                        proc = Some((at, dispatch));
                    }
                }
            }
            _ => {}
        }
    }
    (run.map(|(_, d)| d).or(proc.map(|(_, d)| d)), table)
}

pub(super) fn in_dispatch(
    rec: &Rec<'_>,
    primary: Option<Id>,
    table: &HashMap<Id, Option<Id>>,
) -> bool {
    match primary {
        None => true,
        Some(pid) => match rec.line.dispatch {
            Some(dispatch) => dispatch == pid,
            None => matches!(table.get(&rec.line.proc), Some(Some(dispatch)) if *dispatch == pid),
        },
    }
}

// ---------------------------------------------------------------------------
// Span rebuild
// ---------------------------------------------------------------------------

/// A rebuilt span. `end` is `None` while the span is still open.
pub(super) struct Span {
    pub(super) proc: Id,
    pub(super) id: u32,
    pub(super) ph: Phase,
    pub(super) start: i64,
    pub(super) end: Option<i64>,
    /// Had a real `end` (or is a self-sufficient `end` line).
    pub(super) closed: bool,
    pub(super) outcome: Option<Outcome>,
    pub(super) tool: Option<ToolKind>,
    pub(super) turn: Option<u32>,
    pub(super) batch: Option<u32>,
    pub(super) req: Option<u32>,
    pub(super) try_: Option<u32>,
    pub(super) call: Option<u32>,
    pub(super) job: Option<Id>,
    pub(super) corr: Option<Id>,
    pub(super) out_bytes: Option<u64>,
    pub(super) status: Option<u16>,
    pub(super) cause: Option<Cause>,
    pub(super) exit_code: Option<i32>,
    pub(super) wait_ms: Option<u64>,
    /// Projected time of the last byte progress a `progress` sample reported
    /// (`mono - quiet_ms`), for the span's own `quiet_ms` (finding 17).
    pub(super) quiet_from: Option<i64>,
}

impl Span {
    pub(super) fn from_line(rec: &Rec<'_>, id: u32, ph: Phase, start: i64) -> Self {
        let line = rec.line;
        Self {
            proc: line.proc,
            id,
            ph,
            start,
            end: None,
            closed: false,
            outcome: None,
            tool: line.tool,
            turn: line.turn,
            batch: line.batch,
            req: line.req,
            try_: line.try_,
            call: line.call,
            job: line.job,
            corr: line.corr,
            out_bytes: line.out_bytes,
            status: line.status,
            cause: line.cause,
            exit_code: line.exit_code,
            wait_ms: line.wait_ms,
            quiet_from: None,
        }
    }

    pub(super) fn absorb(&mut self, line: &TimelineLine) {
        self.outcome = line.outcome.or(self.outcome);
        self.tool = line.tool.or(self.tool);
        self.turn = line.turn.or(self.turn);
        self.batch = line.batch.or(self.batch);
        self.req = line.req.or(self.req);
        self.try_ = line.try_.or(self.try_);
        self.call = line.call.or(self.call);
        self.job = line.job.or(self.job);
        self.corr = line.corr.or(self.corr);
        self.out_bytes = line.out_bytes.or(self.out_bytes);
        self.status = line.status.or(self.status);
        self.cause = line.cause.or(self.cause);
        self.exit_code = line.exit_code.or(self.exit_code);
        self.wait_ms = line.wait_ms.or(self.wait_ms);
    }

    /// Merge the scope ids of a post-end id amend (a re-`begin` line for a
    /// span that already closed): never its clock, outcome or labels.
    pub(super) fn amend(&mut self, line: &TimelineLine) {
        self.turn = self.turn.or(line.turn);
        self.batch = self.batch.or(line.batch);
        self.req = self.req.or(line.req);
        self.try_ = self.try_.or(line.try_);
        self.call = self.call.or(line.call);
        self.job = line.job.or(self.job);
        self.corr = line.corr.or(self.corr);
    }

    pub(super) fn duration(&self, now_or_end: i64) -> i64 {
        self.end.unwrap_or(now_or_end).max(self.start) - self.start
    }
}

/// Pair `begin`/`end` by `(proc, id)`; a self-sufficient `end` (with
/// `from_mono`) becomes a span on its own. Unclosed spans keep `end: None`.
pub(super) fn rebuild(recs: &[Rec<'_>]) -> Vec<Span> {
    let mut open: HashMap<(Id, u32), Span> = HashMap::new();
    let mut spans: Vec<Span> = Vec::new();
    // Where each closed `(proc, id)` landed in `spans`: a later `begin` for
    // it is an id amend written after the end (`TimelineWriter::amend_ids`
    // on a `job_*` tool span), not a new span.
    let mut closed: HashMap<(Id, u32), usize> = HashMap::new();
    let mut synthetic = 0u32;
    for rec in recs {
        let line = rec.line;
        match line.k {
            Kind::Begin => {
                if let (Some(id), Some(ph)) = (line.id, line.ph) {
                    if !open.contains_key(&(line.proc, id)) {
                        if let Some(&at) = closed.get(&(line.proc, id)) {
                            spans[at].amend(line);
                            continue;
                        }
                    }
                    let span = Span::from_line(rec, id, ph, rec.mono);
                    // A cancelled-then-restarted id never happens (ids are
                    // unique per process); keep the older start if it does.
                    open.entry((line.proc, id)).or_insert(span);
                }
            }
            Kind::Progress => {
                // Samples on an open span: output growth and the time of the
                // last byte, for the live per-span `quiet_ms`.
                if let Some(id) = line.id {
                    if let Some(span) = open.get_mut(&(line.proc, id)) {
                        span.out_bytes = line.out_bytes.or(span.out_bytes);
                        if let Some(q) = line.quiet_ms {
                            span.quiet_from = Some(rec.mono - as_i64(q));
                        } else if line.out_bytes.is_some() || line.bytes.is_some() {
                            span.quiet_from = Some(rec.mono);
                        }
                    }
                }
            }
            Kind::End => {
                if let (Some(id), Some(ph)) = (line.id, line.ph) {
                    if let Some(mut span) = open.remove(&(line.proc, id)) {
                        span.end = Some(rec.mono);
                        span.closed = true;
                        span.absorb(line);
                        closed.insert((line.proc, id), spans.len());
                        spans.push(span);
                        continue;
                    }
                    // Self-sufficient record: `end + from_mono + ph`.
                    if let Some(from) = line.from_mono {
                        let mut span = Span::from_line(rec, id, ph, project_of(rec, from));
                        span.end = Some(rec.mono);
                        span.closed = true;
                        span.absorb(line);
                        closed.insert((line.proc, id), spans.len());
                        spans.push(span);
                    }
                } else if let (Some(ph), Some(from)) = (line.ph, line.from_mono) {
                    // `complete()` writes no span id: give it a synthetic one.
                    synthetic += 1;
                    let mut span =
                        Span::from_line(rec, u32::MAX - synthetic, ph, project_of(rec, from));
                    span.end = Some(rec.mono);
                    span.closed = true;
                    span.absorb(line);
                    spans.push(span);
                }
            }
            _ => {}
        }
    }
    spans.extend(open.into_values());
    spans
}

/// Project a `from_mono` value of the same process onto the shared axis.
pub(super) fn project_of(rec: &Rec<'_>, from_mono: u64) -> i64 {
    // rec.mono is already projected: reuse the line's own offset.
    rec.mono - as_i64(rec.line.mono) + as_i64(from_mono)
}

/// Where an unclosed span must stop: the process's `proc_exit`, else the last
/// line that process wrote (design §5.1 step 1).
pub(super) fn cuts(recs: &[Rec<'_>], limit: i64) -> HashMap<Id, (i64, bool)> {
    let mut exits: HashMap<Id, i64> = HashMap::new();
    let mut lasts: HashMap<Id, i64> = HashMap::new();
    for rec in recs {
        if rec.line.k == Kind::ProcExit {
            if let Some(target) = rec.line.target_proc {
                let slot = exits.entry(target).or_insert(rec.mono);
                if rec.mono > *slot {
                    *slot = rec.mono;
                }
            }
        }
        let last = lasts.entry(rec.line.proc).or_insert(rec.mono);
        if rec.mono > *last {
            *last = rec.mono;
        }
    }
    let mut out = HashMap::new();
    for (proc, last) in lasts {
        let (cut, exited) = match exits.get(&proc) {
            Some(at) => (*at, true),
            None => (last, false),
        };
        out.insert(proc, (cut.min(limit), exited));
    }
    for (proc, at) in exits {
        out.entry(proc).or_insert((at.min(limit), true));
    }
    out
}
