//! Writer thread: queue, caps, append and live snapshot publication.

use super::*;

#[derive(Default)]
pub(super) struct LiveTrack {
    pub(super) ended: bool,
    pub(super) spans: BTreeMap<u32, LiveSpan>,
    pub(super) counters: LiveCounters,
    pub(super) dispatch: Option<Id>,
    pub(super) attempt: Option<u32>,
    pub(super) cont: Option<u32>,
    /// Recently ended span ids (bounded, oldest evicted first): a `begin`
    /// for one of them is a post-end id amend, never a new live span.
    pub(super) ended_ids: HashSet<u32>,
    pub(super) ended_order: std::collections::VecDeque<u32>,
}

/// How many ended span ids the live track remembers for amend detection.
/// An amend follows its `end` immediately, so a small window is plenty.
pub(super) const ENDED_IDS_CAP: usize = 1024;

pub(super) fn writer_loop(inner: Arc<Inner>, rx: mpsc::Receiver<Msg>) {
    let path = inner.dir.join(FILE);
    seal_torn_tail(&path);
    let mut len = file_len(&path);
    let caps = inner.caps;
    let mut soft = len >= caps.soft;
    let mut cap_sent = false;
    let mut track = LiveTrack::default();
    let mut last_live = Instant::now() - LIVE_INTERVAL - HEARTBEAT;
    let mut dirty = false;
    let mut last_msg = Instant::now();
    let mut close: Option<mpsc::Sender<()>> = None;
    let mut closed = false;
    loop {
        let idle = if track.spans.is_empty() {
            Duration::from_millis(1000)
        } else {
            Duration::from_millis(250)
        };
        let first = match rx.recv_timeout(idle) {
            Ok(msg) => {
                last_msg = Instant::now();
                Some(msg)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let quiet = last_msg.elapsed();
                if (quiet >= EVICT_AFTER_END && track.ended || quiet >= EVICT_IDLE)
                    && evict_if_unused(&inner)
                {
                    // No producer is left: whatever is still queued is
                    // written by the drain below, then the thread ends.
                    let mut out = Vec::new();
                    while let Ok(msg) = rx.try_recv() {
                        take_msg(
                            &inner,
                            msg,
                            &mut out,
                            &mut len,
                            &mut soft,
                            &mut cap_sent,
                            &mut track,
                            &mut dirty,
                        );
                    }
                    let _ = append(&inner, &path, &out);
                    break;
                }
                None
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // Drain whatever the producers already queued, then stop.
                let mut out = Vec::new();
                while let Ok(msg) = rx.try_recv() {
                    take_msg(
                        &inner,
                        msg,
                        &mut out,
                        &mut len,
                        &mut soft,
                        &mut cap_sent,
                        &mut track,
                        &mut dirty,
                    );
                }
                let _ = append(&inner, &path, &out);
                break;
            }
        };
        let mut out: Vec<String> = Vec::new();
        if let Some(msg) = first {
            close = take_msg(
                &inner,
                msg,
                &mut out,
                &mut len,
                &mut soft,
                &mut cap_sent,
                &mut track,
                &mut dirty,
            );
        }
        // Coalesce a burst into one append and one lock acquisition.
        for _ in 0..256 {
            match rx.try_recv() {
                Ok(msg) => {
                    close = close.take().or(take_msg(
                        &inner,
                        msg,
                        &mut out,
                        &mut len,
                        &mut soft,
                        &mut cap_sent,
                        &mut track,
                        &mut dirty,
                    ))
                }
                Err(_) => break,
            }
        }
        if !out.is_empty() {
            len = append(&inner, &path, &out).unwrap_or(len);
        }
        // A dirty snapshot is published at most once per LIVE_INTERVAL
        // (design §1.3, finding 13): a trickle of lines would otherwise cost
        // one atomic file replace per burst. `dirty` stays set, so the
        // change still lands on a later pass.
        let since = last_live.elapsed();
        if let Some(ack) = close.take() {
            if dirty {
                publish_live(&inner, &track, dirty);
            }
            closed = true;
            let _ = ack.send(());
        }
        if !closed && ((dirty && since >= LIVE_INTERVAL) || since >= HEARTBEAT) {
            publish_live(&inner, &track, dirty);
            dirty = false;
            last_live = Instant::now();
        }
    }
    if !closed {
        publish_live(&inner, &track, true);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn take_msg(
    inner: &Arc<Inner>,
    msg: Msg,
    out: &mut Vec<String>,
    len: &mut u64,
    soft: &mut bool,
    cap_sent: &mut bool,
    track: &mut LiveTrack,
    dirty: &mut bool,
) -> Option<mpsc::Sender<()>> {
    match msg {
        Msg::Flush(ack) => {
            if !out.is_empty() {
                if let Ok(written) = append(inner, &inner.dir.join(FILE), out) {
                    *len = written;
                }
                out.clear();
            }
            let _ = ack.send(());
        }
        Msg::Close(ack) => return Some(ack),
        Msg::Line(line) => {
            track.observe(&line);
            *dirty = true;
            if !admit(*len, *soft, *cap_sent, &line, &inner.caps) {
                // A deliberate cap skip, not a queue/disk loss (finding 9).
                inner.cap_rejected.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            if *len >= inner.caps.soft {
                *soft = true;
            }
            if line.k == Kind::CapReached {
                *cap_sent = true;
            }
            let mut line = *line;
            let dropped = inner.dropped.load(Ordering::Relaxed);
            if dropped > 0 {
                line.dropped = Some(dropped);
            }
            match serde_json::to_string(&line) {
                Ok(text) if text.len() <= MAX_LINE => {
                    *len += text.len() as u64 + 1;
                    out.push(text);
                }
                Ok(_) => {
                    inner.dropped.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => {
                    inner.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
            // Crossing the budget stops detail recording with one marker line.
            if !*cap_sent && *len >= inner.caps.soft {
                if let Some(marker) = cap_marker(inner) {
                    if let Ok(text) = serde_json::to_string(&marker) {
                        *len += text.len() as u64 + 1;
                        *cap_sent = true;
                        out.push(text);
                    }
                }
            }
        }
    }
    None
}

/// Cap policy (design §1.4): past the soft threshold `progress` samples and
/// low-priority `begin` lines stop; terminal and important records survive
/// until the hard budget, which is never crossed. Written lines are never
/// rotated or deleted.
pub(super) fn admit(
    len: u64,
    soft: bool,
    cap_sent: bool,
    line: &TimelineLine,
    caps: &Caps,
) -> bool {
    if line.k == Kind::CapReached {
        return !cap_sent && len < caps.hard;
    }
    if len >= caps.hard {
        // Absolute budget: the journal never grows past this.
        return false;
    }
    if len >= caps.hard.saturating_sub(caps.reserve) {
        // The reserve exists for the terminal records (design §1.4). Process
        // and run boundaries carry no `ph`, so only a span `end` is filtered
        // by phase importance.
        return match line.k {
            Kind::RunEnd | Kind::ProcExit | Kind::Recovered | Kind::Step => true,
            Kind::End => line.ph.is_some_and(Phase::important),
            _ => false,
        };
    }
    if soft || len >= caps.soft {
        return match line.k {
            Kind::Progress => false,
            Kind::Begin => line.ph.is_some_and(Phase::important),
            _ => true,
        };
    }
    true
}

pub(super) fn cap_marker(inner: &Inner) -> Option<TimelineLine> {
    let mut line = inner.line(Kind::CapReached);
    line.dropped = Some(inner.dropped.load(Ordering::Relaxed));
    Some(line)
}

/// Append whole lines under the sidecar lock. Returns the new file length.
pub(super) fn append(inner: &Arc<Inner>, path: &Path, lines: &[String]) -> io::Result<u64> {
    if lines.is_empty() {
        return Ok(file_len(path));
    }
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(inner.dir.join(LOCK))?;
    lock.lock()?;
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let mut written = 0u64;
    for line in lines {
        // Line and newline in one write: with O_APPEND a single write lands
        // contiguously, so even a writer that lost the lock cannot split a
        // record from its terminator (finding 28).
        let mut record = Vec::with_capacity(line.len() + 1);
        record.extend_from_slice(line.as_bytes());
        record.push(b'\n');
        if let Err(e) = file.write_all(&record) {
            inner.dropped.fetch_add(1, Ordering::Relaxed);
            crate::note!("nanopi: cannot append timeline: {e}");
            break;
        }
        written += line.len() as u64 + 1;
    }
    let _ = file.flush();
    let len = file.metadata().map(|m| m.len()).unwrap_or(written);
    // Dropping `lock` releases the advisory lock.
    Ok(len)
}

/// A crash can leave a half line; closing it keeps the next append from being
/// swallowed into a broken record (design §1.4).
///
/// Runs under the sidecar `.timeline.lock` (finding 11): the other process
/// appends only while holding it, so the last byte cannot change between
/// the check and the write. The newline goes through `O_APPEND`, so it
/// lands at the true end even if the length moved before the lock.
pub(super) fn seal_torn_tail(path: &Path) {
    let Some(dir) = path.parent() else { return };
    let Ok(lock) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join(LOCK))
    else {
        return;
    };
    if lock.lock().is_err() {
        return;
    }
    let Ok(mut file) = OpenOptions::new().read(true).append(true).open(path) else {
        return;
    };
    let Ok(meta) = file.metadata() else { return };
    if meta.len() == 0 {
        return;
    }
    let mut last = [0u8; 1];
    if file
        .seek(SeekFrom::End(-1))
        .and_then(|_| file.read_exact(&mut last))
        .is_ok()
        && last[0] != b'\n'
    {
        let _ = file.write_all(b"\n");
    }
    // Dropping `lock` releases the advisory lock.
}

pub(super) fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

pub(super) fn publish_live(inner: &Arc<Inner>, track: &LiveTrack, _changed: bool) {
    if !inner.live {
        return;
    }
    if track.ended {
        // The dispatch reached a terminal state: the snapshot must not keep
        // breathing for a process that is gone.
        return;
    }
    let mut active: Vec<LiveSpan> = track.spans.values().cloned().collect();
    // Keep the request/pause spans and the longest tools (design §1.3).
    active.sort_by(|a, b| {
        let rank = |s: &LiveSpan| match s.ph {
            Phase::Pause | Phase::RetryWait => 0u8,
            Phase::Request | Phase::Headers | Phase::Body => 1,
            Phase::Tool | Phase::Job => 2,
            _ => 3,
        };
        rank(a).cmp(&rank(b)).then(b.ms.cmp(&a.ms))
    });
    active.truncate(LIVE_SPANS);
    let mut snapshot = LiveSnapshot {
        v: VERSION,
        proc: inner.proc,
        seq: inner.seq.load(Ordering::Relaxed),
        at: crate::util::time::now_millis(),
        mono: mono_now(),
        dispatch: track.dispatch,
        attempt: track.attempt,
        cont: track.cont,
        active,
        counters: track.counters,
    };
    // 4 KiB budget: drop the least important spans until it fits.
    loop {
        let Ok(body) = serde_json::to_string(&snapshot) else {
            return;
        };
        if body.len() <= LIVE_BYTES {
            let _ = crate::migration::publish(&inner.dir.join(LIVE_FILE), &body, true);
            inner.live_writes.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if snapshot.active.pop().is_none() {
            return;
        }
    }
}

impl LiveTrack {
    pub(super) fn observe(&mut self, line: &TimelineLine) {
        if let Some(dispatch) = line.dispatch {
            self.dispatch = Some(dispatch);
        }
        if line.attempt.is_some() {
            self.attempt = line.attempt;
        }
        if line.cont.is_some() {
            self.cont = line.cont;
        }
        match line.k {
            Kind::Begin => {
                if let (Some(id), Some(ph)) = (line.id, line.ph) {
                    // A re-`begin` for a live span id is an id amend (see
                    // `TimelineWriter::amend_ids`): merge into the existing
                    // entry instead of resetting it — an amend line carries
                    // no `tool` label and must not clear one. A re-`begin`
                    // for an id that already ended is a post-end amend (the
                    // `job_*` link): the live view needs no job/corr, so it
                    // is ignored instead of reopening the span.
                    use std::collections::btree_map::Entry;
                    if self.ended_ids.contains(&id) {
                        // Nothing to open; fall through to the age refresh.
                    } else if let Entry::Vacant(e) = self.spans.entry(id) {
                        let at = line.mono;
                        e.insert(LiveSpan {
                            id,
                            ph,
                            tool: line.tool,
                            req: line.req,
                            try_: line.try_,
                            since_ms: at,
                            ms: 0,
                            out_bytes: line.out_bytes,
                            quiet_ms: line.quiet_ms,
                            wait_ms: line.wait_ms,
                        });
                        match ph {
                            Phase::Job => self.counters.jobs += 1,
                            Phase::Tool => self.counters.tools += 1,
                            Phase::RetryWait => self.counters.retries += 1,
                            Phase::Request => self.counters.requests += 1,
                            Phase::Turn => self.counters.turns += 1,
                            _ => {}
                        }
                    }
                }
            }
            Kind::RunEnd => self.ended = true,
            Kind::End | Kind::Recovered => {
                if let Some(id) = line.id {
                    if self.spans.remove(&id).is_some() && self.ended_ids.insert(id) {
                        self.ended_order.push_back(id);
                        if self.ended_order.len() > ENDED_IDS_CAP {
                            if let Some(old) = self.ended_order.pop_front() {
                                self.ended_ids.remove(&old);
                            }
                        }
                    }
                }
            }
            Kind::Progress => {
                if let Some(id) = line.id {
                    if let Some(span) = self.spans.get_mut(&id) {
                        span.out_bytes = line.out_bytes.or(span.out_bytes);
                        span.quiet_ms = line.quiet_ms.or(span.quiet_ms);
                        span.ms = line.mono.saturating_sub(span.since_ms);
                    }
                }
            }
            _ => {}
        }
        self.counters.dropped = line.dropped.unwrap_or(self.counters.dropped);
        let now = line.mono;
        for span in self.spans.values_mut() {
            span.ms = now.saturating_sub(span.since_ms);
        }
    }
}

/// `timeline.live` payload (design §1.3). Not a history: it is replaced at
/// most once a second and disappears with the archive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveSnapshot {
    pub v: u8,
    pub proc: Id,
    pub seq: u64,
    pub at: u64,
    pub mono: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cont: Option<u32>,
    #[serde(default)]
    pub active: Vec<LiveSpan>,
    #[serde(default)]
    pub counters: LiveCounters,
}

/// One active span in the live snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LiveSpan {
    pub id: u32,
    pub ph: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<ToolKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub req: Option<u32>,
    #[serde(default, rename = "try", skip_serializing_if = "Option::is_none")]
    pub try_: Option<u32>,
    /// Monotone start of the span (projected onto the supervisor axis when it
    /// was derived from the journal).
    pub since_ms: u64,
    /// Age at the time of the snapshot.
    pub ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
}

/// Counters carried by the live snapshot.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LiveCounters {
    #[serde(default)]
    pub turns: u32,
    #[serde(default)]
    pub requests: u32,
    #[serde(default)]
    pub retries: u32,
    #[serde(default)]
    pub tools: u32,
    #[serde(default)]
    pub jobs: u32,
    #[serde(default)]
    pub dropped: u64,
}
