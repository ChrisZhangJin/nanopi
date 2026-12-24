//! Writer handle, span guards and progress handles.

use super::*;

// Writer
// ---------------------------------------------------------------------------

pub(super) enum Msg {
    Line(Box<TimelineLine>),
    Flush(mpsc::Sender<()>),
    /// The process is exiting: publish the last snapshot, then no more.
    Close(mpsc::Sender<()>),
}

pub(super) struct Inner {
    pub(super) dir: PathBuf,
    pub(super) caps: Caps,
    pub(super) proc: Id,
    /// Execution this writer belongs to, when the supervisor handed one
    /// over through [`DISPATCH_ENV`]. Every line then carries it, so the
    /// child's own records are attributed to the same dispatch.
    pub(super) dispatch: Option<Id>,
    pub(super) seq: AtomicU64,
    /// Real losses only: a failed enqueue (full queue) or a failed write.
    pub(super) dropped: AtomicU64,
    /// Lines the cap policy deliberately skipped (design §1.4). Not a loss:
    /// never counted as `dropped` and never an `unknown: dropped` reason.
    pub(super) cap_rejected: AtomicU64,
    /// Whether this writer owns `timeline.live`. Only the worker's own
    /// writer publishes it; the supervisor's `for_dir` writer never does, so
    /// two processes never fight over one snapshot file (finding 4).
    pub(super) live: bool,
    /// `timeline.live` replaces performed (tests check the 1 Hz throttle).
    pub(super) live_writes: AtomicU64,
    pub(super) tx: mpsc::SyncSender<Msg>,
    pub(super) span_ids: AtomicU64,
    pub(super) reqs: AtomicU64,
    pub(super) turns: AtomicU64,
    pub(super) batches: AtomicU64,
    pub(super) calls: AtomicU64,
}

impl Inner {
    pub(super) fn line(&self, k: Kind) -> TimelineLine {
        TimelineLine {
            v: VERSION,
            seq: self.seq.fetch_add(1, Ordering::Relaxed),
            proc: self.proc,
            at: crate::util::time::now_millis(),
            mono: mono_now(),
            k,
            step: None,
            dispatch: self.dispatch,
            target_proc: None,
            attempt: None,
            cont: None,
            id: None,
            parent: None,
            turn: None,
            batch: None,
            req: None,
            try_: None,
            call: None,
            job: None,
            corr: None,
            ph: None,
            tool: None,
            outcome: None,
            status: None,
            cause: None,
            exit_code: None,
            bytes: None,
            out_bytes: None,
            ttfb_ms: None,
            quiet_ms: None,
            wait_ms: None,
            from_mono: None,
            dropped: None,
            anchor_mono: None,
            in_tok: None,
            out_tok: None,
            cache_read_tok: None,
            cache_write_tok: None,
        }
    }

    pub(super) fn send(&self, line: TimelineLine) {
        if self.tx.try_send(Msg::Line(Box::new(line))).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(super) fn next(&self, counter: &AtomicU64) -> u32 {
        u32::try_from(counter.fetch_add(1, Ordering::Relaxed) + 1).unwrap_or(u32::MAX)
    }
}

/// Handle to one worker directory's journal.
///
/// Cloning is cheap (an `Arc`); a writer that is not active (no worker
/// directory) turns every call into a no-op, so hook points need no guard.
#[derive(Clone)]
pub struct TimelineWriter {
    pub(super) inner: Option<Arc<Inner>>,
}

impl Default for TimelineWriter {
    fn default() -> Self {
        Self { inner: None }
    }
}

impl std::fmt::Debug for TimelineWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.inner {
            Some(i) => f
                .debug_struct("TimelineWriter")
                .field("dir", &i.dir)
                .field("proc", &i.proc)
                .finish(),
            None => f.write_str("TimelineWriter(inactive)"),
        }
    }
}

/// This process's own writer, once something used it.
pub(super) static GLOBAL: OnceLock<TimelineWriter> = OnceLock::new();

/// Normal-exit drain of this process's writer (design §1.4: "normal exit is
/// drained by the background writer"; finding 12). The writer thread is a
/// detached OS thread that dies with the process, so a worker that returns
/// from `main` must wait for its queued tail (final `end` records) first.
/// Bounded: at most `budget`, then give up (the summary is partial). A no-op
/// when the writer was never started — it never starts one.
pub fn shutdown(budget: Duration) -> bool {
    let Some(writer) = GLOBAL.get() else {
        return true;
    };
    if !writer.active() {
        return true;
    }
    let deadline = Instant::now() + budget;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        // A full queue rejects the flush message: retry until the deadline.
        if writer.close_within(left) {
            return true;
        }
        std::thread::sleep(
            Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

/// The supervisor-side writers, one per worker directory ([`TimelineWriter::for_dir`]).
pub(super) fn dir_writers() -> std::sync::MutexGuard<'static, HashMap<PathBuf, TimelineWriter>> {
    static DIRS: OnceLock<Mutex<HashMap<PathBuf, TimelineWriter>>> = OnceLock::new();
    DIRS.get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// `(proc, next seq)` of evicted supervisor writers, per directory: a few
/// dozen bytes each instead of a thread.
pub(super) fn retired_identities() -> std::sync::MutexGuard<'static, HashMap<PathBuf, (Id, u64)>> {
    static RETIRED: OnceLock<Mutex<HashMap<PathBuf, (Id, u64)>>> = OnceLock::new();
    RETIRED
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// A cached writer whose run ended is evicted after this much quiet.
#[cfg(not(test))]
pub(super) const EVICT_AFTER_END: Duration = Duration::from_secs(30);
#[cfg(test)]
pub(super) const EVICT_AFTER_END: Duration = Duration::from_millis(300);
/// A cached writer that never saw `run_end` is evicted after this much quiet.
pub(super) const EVICT_IDLE: Duration = Duration::from_secs(600);

/// Writer thread: drop this writer's [`dir_writers`] entry when nothing but
/// the cache and the thread itself still holds it. Checked under the map
/// lock, and new handles are only cloned out under that lock, so no
/// producer can appear after the check. Returns whether the thread may exit.
pub(super) fn evict_if_unused(inner: &Arc<Inner>) -> bool {
    let mut map = dir_writers();
    let ours = map
        .get(&inner.dir)
        .and_then(|w| w.inner.as_ref())
        .is_some_and(|i| Arc::ptr_eq(i, inner));
    // 2 = the cache entry + this thread's own reference.
    if ours && Arc::strong_count(inner) == 2 {
        map.remove(&inner.dir);
        retired_identities().insert(
            inner.dir.clone(),
            (inner.proc, inner.seq.load(Ordering::Relaxed)),
        );
        return true;
    }
    false
}

impl TimelineWriter {
    /// This process's writer, built from [`DIR_ENV`]. `inactive` outside a
    /// worker: no directory, no thread, no allocation.
    pub fn global() -> Self {
        GLOBAL
            .get_or_init(|| match std::env::var_os(DIR_ENV).map(PathBuf::from) {
                // The supervisor hands the child its `proc` and `dispatch` so
                // both sides of one execution share an identity (see
                // [`PROC_ENV`] / [`DISPATCH_ENV`]); without them the writer
                // picks its own random proc id.
                Some(dir) => Self::start_adopting(dir),
                None => Self::default(),
            })
            .clone()
    }

    /// Prefer the child's adopted identity. A standalone `--brief` run
    /// has no supervisor-provided writer, so use its archive directly.
    pub(crate) fn for_worker_archive(dir: &Path) -> Self {
        let worker = Self::global();
        if worker
            .inner
            .as_ref()
            .is_some_and(|inner| fs::canonicalize(&inner.dir).is_ok_and(|path| path == dir))
        {
            worker
        } else {
            Self::for_dir(dir)
        }
    }

    /// Writer for a child's directory, for the supervisor side (queue,
    /// startup, process boundaries, merge/verify, pause and continuation
    /// cooldown). Cached per path, so repeated lookups are cheap.
    ///
    /// The cache does not pin the thread forever (finding 14): once the run
    /// ended (or after a long idle spell) and no handle besides the cache is
    /// left, the writer thread evicts its own entry and exits; a later
    /// lookup starts a fresh one.
    pub fn for_dir(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        let mut map = dir_writers();
        map.entry(dir.clone())
            .or_insert_with(|| {
                // A writer re-created after eviction keeps this process's
                // identity for the directory: same `proc` (same clock axis,
                // already placed by the earlier `run_start`) and `seq`
                // continuing above the last one, so `(proc, seq)` stays unique.
                let retired = retired_identities().remove(&dir);
                let writer = Self::start_seeded(
                    dir,
                    Caps::default(),
                    retired.map(|(proc, _)| (Some(proc), None)),
                    false,
                );
                if let (Some(inner), Some((_, seq))) = (&writer.inner, retired) {
                    inner.seq.store(seq, Ordering::Relaxed);
                }
                writer
            })
            .clone()
    }

    /// An uncached supervisor-style writer (tests).
    #[cfg(test)]
    pub(super) fn start(dir: PathBuf) -> Self {
        Self::start_seeded(dir, Caps::default(), None, false)
    }

    /// Writer with explicit journal budgets (used by the cap tests).
    #[cfg(test)]
    pub(super) fn start_with(dir: PathBuf, caps: Caps) -> Self {
        Self::start_seeded(dir, caps, None, true)
    }

    /// The worker's own writer: adopt the identity the supervisor passed on
    /// its command line, so `proc_start.target_proc` and `run_start.dispatch`
    /// line up with the records this process writes.
    pub(super) fn start_adopting(dir: PathBuf) -> Self {
        Self::start_seeded(dir, Caps::default(), adopted_identity(), true)
    }

    pub(super) fn start_seeded(
        dir: PathBuf,
        caps: Caps,
        adopted: Option<(Option<Id>, Option<Id>)>,
        live: bool,
    ) -> Self {
        let (proc, dispatch) = adopted.unwrap_or_default();
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let inner = Arc::new(Inner {
            dir: dir.clone(),
            caps,
            proc: proc.unwrap_or_else(Id::random),
            dispatch,
            seq: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            cap_rejected: AtomicU64::new(0),
            live,
            live_writes: AtomicU64::new(0),
            tx,
            span_ids: AtomicU64::new(0),
            reqs: AtomicU64::new(0),
            turns: AtomicU64::new(0),
            batches: AtomicU64::new(0),
            calls: AtomicU64::new(0),
        });
        if let Err(e) = fs::create_dir_all(&dir) {
            crate::note!("nanopi: cannot create timeline directory: {e}");
            return Self::default();
        }
        let thread_inner = inner.clone();
        // A dedicated OS thread: producers never wait for the disk, and the
        // TUI's async runtime is never blocked by this writer.
        let spawned = std::thread::Builder::new()
            .name("nanopi-timeline".into())
            .spawn(move || writer_loop(thread_inner, rx));
        if let Err(e) = spawned {
            crate::note!("nanopi: cannot start timeline writer: {e}");
            return Self::default();
        }
        Self { inner: Some(inner) }
    }

    /// Writer with explicit journal budgets (used by the cap tests).
    #[cfg(test)]
    pub(super) fn for_tests(dir: impl Into<PathBuf>, caps: Caps) -> Self {
        Self::start_with(dir.into(), caps)
    }

    /// Whether this handle writes anything.
    pub fn active(&self) -> bool {
        self.inner.is_some()
    }

    /// Worker directory this handle appends to.
    pub fn dir(&self) -> Option<&Path> {
        self.inner.as_ref().map(|i| i.dir.as_path())
    }

    /// This writer's random process id. The supervisor passes it as
    /// `target_proc` when it references a child.
    #[cfg(test)]
    pub fn proc_id(&self) -> Option<Id> {
        self.inner.as_ref().map(|i| i.proc)
    }

    /// Supervisor: start a dispatch, returning its id.
    pub fn begin_run(&self) -> Id {
        let dispatch = Id::random();
        if let Some(inner) = &self.inner {
            let mut line = inner.line(Kind::RunStart);
            line.dispatch = Some(dispatch);
            line.anchor_mono = anchor_now();
            inner.send(line);
        }
        dispatch
    }

    /// Supervisor: the dispatch reached a terminal state.
    pub fn end_run(&self, dispatch: Id, outcome: Outcome) {
        if let Some(inner) = &self.inner {
            let mut line = inner.line(Kind::RunEnd);
            line.dispatch = Some(dispatch);
            line.outcome = Some(outcome);
            inner.send(line);
        }
    }

    /// Supervisor: a child process started (queue → startup boundary).
    pub fn proc_start(&self, dispatch: Id, target: Id, attempt: u32, cont: u32) {
        if let Some(inner) = &self.inner {
            let mut line = inner.line(Kind::ProcStart);
            line.dispatch = Some(dispatch);
            line.target_proc = Some(target);
            line.attempt = Some(attempt);
            line.cont = Some(cont);
            line.anchor_mono = anchor_now();
            inner.send(line);
        }
    }

    /// Supervisor: a child process exited (`interrupted` when it was killed).
    pub fn proc_exit(&self, dispatch: Id, target: Id, outcome: Outcome, exit_code: Option<i32>) {
        if let Some(inner) = &self.inner {
            let mut line = inner.line(Kind::ProcExit);
            line.dispatch = Some(dispatch);
            line.target_proc = Some(target);
            line.outcome = Some(outcome);
            line.exit_code = exit_code;
            inner.send(line);
        }
    }

    /// Child: the loop is up. First record of every worker stream.
    ///
    /// Carries no `attempt`/`cont`: the child does not know them. They come
    /// only from the supervisor's `proc_start` (finding 3).
    pub fn boot(&self) {
        if let Some(inner) = &self.inner {
            let mut line = inner.line(Kind::Boot);
            line.anchor_mono = anchor_now();
            inner.send(line);
        }
    }

    pub(crate) fn step(&self, num: u8) {
        if let Some(inner) = &self.inner {
            let mut line = inner.line(Kind::Step);
            line.step = Some(num);
            inner.send(line);
        }
    }

    /// The request `(req, try)` succeeded. Clears the retry marker of that
    /// request immediately; no decay timer is involved (design §2.2 rule 3).
    pub fn recovered(&self, req: u32, try_: u32) {
        if let Some(inner) = &self.inner {
            let mut line = inner.line(Kind::Recovered);
            line.req = Some(req);
            line.try_ = Some(try_);
            inner.send(line);
        }
    }

    /// Begin a span; the guard ends it, or ends it as `cancelled` on drop.
    pub fn span(&self, phase: Phase, ids: Ids, tool: Option<ToolKind>) -> SpanGuard {
        let Some(inner) = &self.inner else {
            return SpanGuard::inactive();
        };
        let id = u32::try_from(inner.span_ids.fetch_add(1, Ordering::Relaxed)).unwrap_or(u32::MAX);
        let mut line = inner.line(Kind::Begin);
        ids.apply(&mut line);
        line.id = Some(id);
        line.ph = Some(phase);
        line.tool = tool;
        let start = line.mono;
        inner.send(line);
        SpanGuard {
            writer: self.clone(),
            id,
            phase,
            ids,
            tool,
            start_mono: start,
            last_progress: std::cell::Cell::new(start),
            ended: false,
            active: true,
        }
    }

    /// Write a span that is only known after the fact: `end + ph + from_mono`
    /// is a complete span by itself (design §1.2).
    pub fn complete(&self, phase: Phase, from_mono: u64, outcome: Outcome, fields: Fields) {
        let Some(inner) = &self.inner else { return };
        let mut line = inner.line(Kind::End);
        line.ph = Some(phase);
        line.from_mono = Some(from_mono);
        line.outcome = Some(outcome);
        fields.apply(&mut line);
        inner.send(line);
    }

    /// Write a span that both started and ended in the past
    /// (`from_mono..to_mono`), for a hook that measures one step of a longer
    /// block: supervisor merge and pre-merge verify run inside one blocking
    /// call that reports each duration only when it is over. Added as a
    /// minimal extension — [`TimelineWriter::complete`] always ends "now".
    pub fn complete_span(
        &self,
        phase: Phase,
        ids: Ids,
        from_mono: u64,
        to_mono: u64,
        outcome: Outcome,
        fields: Fields,
    ) {
        let Some(inner) = &self.inner else { return };
        let mut line = inner.line(Kind::End);
        ids.apply(&mut line);
        line.mono = to_mono.max(from_mono);
        line.ph = Some(phase);
        line.from_mono = Some(from_mono);
        line.outcome = Some(outcome);
        fields.apply(&mut line);
        inner.send(line);
    }

    /// Amend a live span's scope ids on a follow-up line (`id` + `ph` must
    /// match the open span; the reducer applies them and the live view keeps
    /// only the last value). Superseded by `SpanGuard::amend_ids`, which
    /// also updates the closing record.
    pub fn amend_ids(&self, id: u32, phase: Phase, ids: Ids) {
        let Some(inner) = &self.inner else { return };
        let mut line = inner.line(Kind::Begin);
        line.id = Some(id);
        line.ph = Some(phase);
        ids.apply(&mut line);
        inner.send(line);
    }

    /// One rate-limited mid-span sample (`progress` uses the same fields).
    pub fn progress(&self, guard: &SpanGuard, fields: Fields) -> bool {
        guard.progress_at(self, fields)
    }

    /// Next provider request id, `(proc, req)`.
    pub fn next_req(&self) -> u32 {
        self.inner.as_ref().map_or(0, |i| i.next(&i.reqs))
    }

    /// Next turn number inside this process.
    pub fn next_turn(&self) -> u32 {
        self.inner.as_ref().map_or(0, |i| i.next(&i.turns))
    }

    /// Next `execute_tool_calls` batch number.
    pub fn next_batch(&self) -> u32 {
        self.inner.as_ref().map_or(0, |i| i.next(&i.batches))
    }

    /// Next 1-based `tool_call` ordinal in this dispatch's transcript.
    pub fn next_call(&self) -> u32 {
        self.inner.as_ref().map_or(0, |i| i.next(&i.calls))
    }

    /// Continue the `call` ordinal after existing transcript entries (a child
    /// resuming an older transcript starts above them).
    pub fn set_call_base(&self, base: u32) {
        if let Some(inner) = &self.inner {
            inner.calls.fetch_max(u64::from(base), Ordering::Relaxed);
        }
    }

    /// Ask the writer thread to drain; waits at most one second. Returns
    /// whether the queue was drained (a `false` means the summary is partial).
    pub fn flush(&self) -> bool {
        self.flush_within(Duration::from_secs(1))
    }

    /// Ask the writer thread to drain without waiting for it (finding 22):
    /// for async contexts (a `Drop` on a tokio worker) that must not block
    /// a runtime thread behind the cross-process `.timeline.lock`. The
    /// writer appends after every burst anyway; this only nudges it.
    pub fn request_drain(&self) {
        if let Some(inner) = &self.inner {
            let (tx, _rx) = mpsc::channel();
            let _ = inner.tx.try_send(Msg::Flush(tx));
        }
    }

    /// [`Self::flush`] off the async runtime: the wait runs on the blocking
    /// pool, so a tokio worker is never parked for up to a second (finding 22).
    pub async fn flush_async(&self) -> bool {
        let writer = self.clone();
        tokio::task::spawn_blocking(move || writer.flush())
            .await
            .unwrap_or(false)
    }

    pub(super) fn flush_within(&self, wait: Duration) -> bool {
        self.ask(Msg::Flush, wait)
    }

    /// Like [`Self::flush_within`], but also waits for the snapshot replace:
    /// exiting during it would leave a `timeline.<uuid>.tmp` behind.
    pub(super) fn close_within(&self, wait: Duration) -> bool {
        self.ask(Msg::Close, wait)
    }

    fn ask(&self, msg: fn(mpsc::Sender<()>) -> Msg, wait: Duration) -> bool {
        let Some(inner) = &self.inner else {
            return true;
        };
        let (tx, rx) = mpsc::channel();
        if inner.tx.try_send(msg(tx)).is_err() {
            return false;
        }
        rx.recv_timeout(wait).is_ok()
    }

    /// Cumulative number of failed enqueues/writes in this process.
    pub fn dropped(&self) -> u64 {
        self.inner
            .as_ref()
            .map_or(0, |i| i.dropped.load(Ordering::Relaxed))
    }

    /// Cumulative number of lines the journal cap skipped on purpose. Kept
    /// apart from [`Self::dropped`]: a capped run lost nothing it promised.
    pub fn cap_rejected(&self) -> u64 {
        self.inner
            .as_ref()
            .map_or(0, |i| i.cap_rejected.load(Ordering::Relaxed))
    }
}

/// RAII span handle from [`TimelineWriter::span`] / [`span`].
///
/// Ends the span exactly once: [`SpanGuard::end`], or `cancelled` when the
/// guard is dropped without ending (an early return, a cancelled future).
pub struct SpanGuard {
    pub(super) writer: TimelineWriter,
    pub(super) id: u32,
    pub(super) phase: Phase,
    pub(super) ids: Ids,
    pub(super) tool: Option<ToolKind>,
    pub(super) start_mono: u64,
    pub(super) last_progress: std::cell::Cell<u64>,
    pub(super) ended: bool,
    pub(super) active: bool,
}

impl SpanGuard {
    /// A no-op guard for tests and for code that must hand back *something*
    /// without touching a writer (the job tools now only stash their `corr`
    /// and return one of these).
    pub fn inactive() -> Self {
        Self {
            writer: TimelineWriter::default(),
            id: 0,
            phase: Phase::Tool,
            ids: Ids::default(),
            tool: None,
            start_mono: 0,
            last_progress: std::cell::Cell::new(0),
            ended: true,
            active: false,
        }
    }

    /// Span key inside this process.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Phase this span was opened with.
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// Whether this guard writes anything (false outside a worker).
    pub fn active(&self) -> bool {
        self.active
    }

    /// Monotone start of the span (the writer's own clock).
    pub fn start_mono(&self) -> u64 {
        self.start_mono
    }

    /// A cloneable handle for reporting progress from another task that does
    /// not own this guard (the bash pipe reader, design §1.2 `out_bytes`).
    /// Minimal extension: the guard itself is neither `Sync` nor movable.
    pub fn handle(&self) -> ProgressHandle {
        ProgressHandle {
            writer: self.writer.clone(),
            id: self.id,
            phase: self.phase,
            ids: self.ids,
            tool: self.tool,
            start_mono: self.start_mono,
            last: Arc::new(AtomicU64::new(self.start_mono)),
            active: self.active,
        }
    }

    /// Amend a live span's scope ids: writes a fresh `begin` for the same
    /// `(id, ph)` carrying the merged ids (the reducer merges it into the
    /// open span, the live view keeps the existing entry) and updates the
    /// guard so the closing `end` carries them too. Minimal extension: the
    /// dispatch loop learns the job `corr` only after `job_start` returns
    /// (it is generated inside the `JobManager`), while its `Phase::Tool`
    /// span is already open — the loop amends `corr` onto that span instead
    /// of letting the job tools emit a second duplicate span (design §6.7).
    pub fn amend_ids(&mut self, ids: Ids) {
        if ids.job.is_some() {
            self.ids.job = ids.job;
        }
        if ids.corr.is_some() {
            self.ids.corr = ids.corr;
        }
        if !self.active {
            return;
        }
        let Some(inner) = &self.writer.inner else {
            return;
        };
        let mut line = inner.line(Kind::Begin);
        line.id = Some(self.id);
        line.ph = Some(self.phase);
        self.ids.apply(&mut line);
        inner.send(line);
    }

    /// End the span with a terminal outcome and typed fields.
    pub fn end(mut self, outcome: Outcome, fields: Fields) {
        self.ended = true;
        if !self.active {
            return;
        }
        let Some(inner) = &self.writer.inner else {
            return;
        };
        let mut line = inner.line(Kind::End);
        self.ids.apply(&mut line);
        line.id = Some(self.id);
        line.ph = Some(self.phase);
        line.tool = self.tool;
        line.outcome = Some(outcome);
        line.from_mono = Some(self.start_mono);
        fields.apply(&mut line);
        inner.send(line);
    }

    /// End the span as successful.
    pub fn ok(self) {
        self.end(Outcome::Ok, Fields::default());
    }

    /// End the span as failed.
    pub fn failed(self, fields: Fields) {
        self.end(Outcome::Error, fields);
    }

    /// Returns whether a sample was queued (false when rate-limited or
    /// inactive), so a caller can keep unreported progress for the next one.
    pub(super) fn progress_at(&self, writer: &TimelineWriter, fields: Fields) -> bool {
        if !self.active {
            return false;
        }
        let now = mono_now();
        // At most one sample per span per 30 s (design §1.3, §7).
        if now.saturating_sub(self.last_progress.get()) < PROGRESS_INTERVAL_MS {
            return false;
        }
        self.last_progress.set(now);
        let Some(inner) = &writer.inner else {
            return false;
        };
        let mut line = inner.line(Kind::Progress);
        self.ids.apply(&mut line);
        line.id = Some(self.id);
        line.ph = Some(self.phase);
        line.tool = self.tool;
        line.from_mono = Some(self.start_mono);
        fields.apply(&mut line);
        inner.send(line);
        true
    }
}

impl Drop for SpanGuard {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        self.ended = true;
        if !self.active {
            return;
        }
        let Some(inner) = &self.writer.inner else {
            return;
        };
        let mut line = inner.line(Kind::End);
        self.ids.apply(&mut line);
        line.id = Some(self.id);
        line.ph = Some(self.phase);
        line.tool = self.tool;
        line.outcome = Some(Outcome::Cancelled);
        line.from_mono = Some(self.start_mono);
        inner.send(line);
    }
}

/// Cloneable identity of a live span, for a task that reports progress on a
/// span it does not own. Rate-limited exactly like [`progress`]: at most one
/// line per span per [`PROGRESS_INTERVAL_MS`], and the shared `last` stamp
/// means two handles of the same span still sample once.
#[derive(Clone, Debug)]
pub struct ProgressHandle {
    pub(super) writer: TimelineWriter,
    pub(super) id: u32,
    pub(super) phase: Phase,
    pub(super) ids: Ids,
    pub(super) tool: Option<ToolKind>,
    pub(super) start_mono: u64,
    pub(super) last: Arc<AtomicU64>,
    pub(super) active: bool,
}

impl ProgressHandle {
    /// Record one sample (dropped unless the interval has elapsed).
    pub fn progress(&self, fields: Fields) {
        if !self.active {
            return;
        }
        let now = mono_now();
        let last = self.last.load(Ordering::Relaxed);
        if now.saturating_sub(last) < PROGRESS_INTERVAL_MS {
            return;
        }
        if self
            .last
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let Some(inner) = &self.writer.inner else {
            return;
        };
        let mut line = inner.line(Kind::Progress);
        self.ids.apply(&mut line);
        line.id = Some(self.id);
        line.ph = Some(self.phase);
        line.tool = self.tool;
        line.from_mono = Some(self.start_mono);
        fields.apply(&mut line);
        inner.send(line);
    }
}

tokio::task_local! {
    /// Span that command output growth belongs to, for tools executed inline
    /// in the same task (see [`scope_command`]).
    static COMMAND_SPAN: ProgressHandle;
}

/// Run `f` with `handle` bound as the span that command output growth
/// belongs to. Hooks: `run_one_tool`'s `tool` span (see
/// [`command_output`]).
pub async fn scope_command<F: std::future::Future>(handle: ProgressHandle, f: F) -> F::Output {
    COMMAND_SPAN.scope(handle, f).await
}

/// Report cumulative command output bytes for the bound [`scope_command`]
/// span. A no-op outside a worker or outside a bound tool call — the bash
/// pipe reader calls it once per read, and the rate limit keeps the cost to
/// one relaxed atomic load.
pub fn command_output(out_bytes: u64) {
    let _ = COMMAND_SPAN.try_with(|handle| {
        handle.progress(Fields {
            out_bytes: Some(out_bytes),
            ..Fields::default()
        });
    });
}
