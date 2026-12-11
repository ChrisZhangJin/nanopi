//! Generic Server-Sent Events (SSE) parser.
//!
//! Takes a `Stream<Item = Result<Bytes, E>>` (the typical reqwest response
//! stream shape) and yields `SseEvent` values: events whose `data` has been
//! extracted as a string.
//!
//! SSE wire format (WHATWG HTML, "Server-sent events"):
//!   - lines end in `\n`, `\r\n` or a bare `\r`
//!   - a blank line ends an event
//!   - a line is `field: value` (or `field:value`; one leading space of the
//!     value is dropped) or, with no colon, `field` alone
//!   - a line starting with `:` is a comment
//!   - the field we care about is `data`; several `data` lines in one event
//!     are joined with `\n`. `event`, `id`, `retry` are accepted and
//!     dropped. An event with no `data` line yields nothing.
//!
//! The special payload `[DONE]` is **not** yielded as an event; callers
//! detect stream end themselves by noticing the stream finish. It is the
//! whole joined `data` of an event, not one line of a longer one.
//!
//! This parser is byte-stream-aware: HTTP chunks may split mid-line, mid-
//! `\r\n` or even mid-event. The parser buffers until it has a complete line.

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

/// Default idle budget between raw body chunks of a streamed response.
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// After the model's finish marker (`finish_reason` / `stop_reason`) the
/// adapters wait at most this long for EOF / `[DONE]`. Usage may follow
/// the marker, but heartbeats must not keep a completed reply open
/// indefinitely, and a gateway that never closes cannot hang the turn.
pub(crate) const FINISH_GRACE: Duration = Duration::from_secs(2);

/// Idle budget for provider response bodies: `NANOPI_STREAM_IDLE_TIMEOUT_SECS`
/// when it parses as whole seconds (`0` disables the timer), otherwise
/// 120 s. Read once per provider construction.
pub(crate) fn stream_idle_timeout() -> Option<Duration> {
    parse_idle_timeout(std::env::var("NANOPI_STREAM_IDLE_TIMEOUT_SECS").ok().as_deref())
}

fn parse_idle_timeout(value: Option<&str>) -> Option<Duration> {
    match value.and_then(|s| s.trim().parse::<u32>().ok()) {
        Some(0) => None,
        Some(secs) => Some(Duration::from_secs(secs.into())),
        None => Some(DEFAULT_IDLE_TIMEOUT),
    }
}

/// A byte-stream failure: the inner stream's own error, or no bytes at all
/// for the idle budget. The idle text is fixed adapter wording (no URL, no
/// provider text); it contains "timeout", so retry/transient matching and
/// `Cause::from_transport_text` classify it as a timeout.
#[derive(Debug)]
pub enum StreamFault<E> {
    Inner(E),
    Idle(Duration),
}

impl<E: fmt::Display> fmt::Display for StreamFault<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StreamFault::Inner(e) => e.fmt(f),
            StreamFault::Idle(d) => write!(
                f,
                "stream idle timeout: no response data for {}s",
                d.as_secs_f64()
            ),
        }
    }
}

/// Bound the wait between raw body chunks. Applied to the byte stream, not
/// to parsed events, so partial lines and SSE heartbeats (`: ping`) reset
/// the deadline too. The timer only runs while the consumer is waiting for
/// network data, so UI backpressure does not count against the server.
/// `None` disables it. After an idle timeout the stream ends.
pub(crate) fn with_idle_timeout<S, E>(
    stream: S,
    idle: Option<Duration>,
) -> impl Stream<Item = Result<Bytes, StreamFault<E>>> + Unpin
where
    S: Stream<Item = Result<Bytes, E>>,
{
    Box::pin(futures_util::stream::unfold(
        (Box::pin(stream), false),
        move |(mut stream, ended)| async move {
            if ended {
                return None;
            }
            let next = match idle {
                Some(budget) => match tokio::time::timeout(budget, stream.next()).await {
                    Ok(next) => next,
                    Err(_) => {
                        crate::diagnostics::emit(
                            crate::diagnostics::Metric::StreamIdleTimeout,
                            crate::diagnostics::Label::None,
                            crate::diagnostics::Numbers {
                                items: Some(budget.as_secs()),
                                ..Default::default()
                            },
                        );
                        return Some((Err(StreamFault::Idle(budget)), (stream, true)));
                    }
                },
                None => stream.next().await,
            };
            next.map(|r| (r.map_err(StreamFault::Inner), (stream, false)))
        },
    ))
}

/// Count body bytes and time the first byte for diagnostics. A cheap
/// pass-through when diagnostics are off.
pub(crate) fn observed_bytes<S, E>(
    stream: S,
    label: crate::diagnostics::Label,
    parent: u64,
) -> impl Stream<Item = Result<Bytes, E>> + Unpin
where
    S: Stream<Item = Result<Bytes, E>>,
{
    Box::pin(futures_util::stream::unfold(
        (Box::pin(stream), crate::diagnostics::Body::new(label, parent)),
        |(mut stream, mut metrics)| async move {
            match stream.next().await {
                Some(result) => {
                    match &result {
                        Ok(bytes) => metrics.chunk(bytes.len()),
                        Err(_) => metrics.finish(false),
                    }
                    Some((result, (stream, metrics)))
                }
                None => {
                    metrics.finish(true);
                    None
                }
            }
        },
    ))
}

/// Incremental SSE byte classifier for the timeline (finding 5): which body
/// bytes are *content* (the `data:` lines of a real event) and which are only
/// liveness (`: comment` heartbeats, `event: ping` events and their data,
/// `event:`/`id:`/`retry:` field lines). Chunk boundaries may fall anywhere,
/// so the classifier keeps the current line's field name and the current
/// event's name across chunks; it never stores payload text.
#[derive(Debug, Default)]
pub(crate) struct SseContent {
    /// Bytes of the current line's field name seen so far (up to the ':').
    field: Vec<u8>,
    /// The field name is complete; this line's kind is known.
    kind: Option<LineKind>,
    /// Value bytes of an `event:` line (bounded), to spot `ping`.
    event_value: Vec<u8>,
    /// The current event (until its blank line) is a ping.
    ping: bool,
    /// The previous byte was a `\r`; a following `\n` belongs to it.
    cr: bool,
    /// Nothing but the line terminator seen on this line yet.
    empty_line: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineKind {
    Data,
    Event,
    Other,
}

impl SseContent {
    /// Feed one chunk; returns how many of its bytes are content.
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> u64 {
        let mut content = 0u64;
        for &b in bytes {
            if b == b'\n' && self.cr {
                self.cr = false;
                continue;
            }
            self.cr = b == b'\r';
            if b == b'\n' || b == b'\r' {
                self.end_line();
                continue;
            }
            match self.kind {
                None => {
                    self.empty_line = false;
                    if b == b':' {
                        self.kind = Some(match self.field.as_slice() {
                            b"data" => LineKind::Data,
                            b"event" => LineKind::Event,
                            // `:` first = a comment; anything else is a
                            // non-content field (`id`, `retry`, unknown).
                            _ => LineKind::Other,
                        });
                    } else if self.field.len() < 8 {
                        self.field.push(b);
                    } else {
                        self.kind = Some(LineKind::Other);
                    }
                }
                Some(LineKind::Data) => {
                    if !self.ping {
                        content += 1;
                    }
                }
                Some(LineKind::Event) => {
                    if self.event_value.len() < 16 {
                        self.event_value.push(b);
                    }
                }
                Some(LineKind::Other) => {}
            }
        }
        content
    }

    fn end_line(&mut self) {
        if self.empty_line {
            // Blank line: the event is dispatched; the next one starts fresh.
            self.ping = false;
        } else {
            match self.kind {
                // `data` with no colon is a data line with an empty value.
                None if self.field.as_slice() == b"data" => {}
                Some(LineKind::Event) => {
                    self.ping = self.event_value.trim_ascii().eq_ignore_ascii_case(b"ping");
                }
                _ => {}
            }
        }
        self.field.clear();
        self.event_value.clear();
        self.kind = None;
        self.empty_line = true;
    }
}

/// The adapter's handle on a `body` timeline span (see [`timeline_body`]).
///
/// The byte stream alone cannot tell a finished reply from a cut one, and
/// the adapters stop reading at the protocol's end marker (`message_stop`,
/// `stop_reason` / `finish_reason` plus [`FINISH_GRACE`], `[DONE]`) without
/// waiting for EOF. So the adapter marks the reply [`complete`](Self::complete)
/// when it sees the end marker and [`finish`](Self::finish)es the span after
/// its read loop. Outcomes:
/// - `ok` (with the bytes received): marked complete, then EOF, a late
///   stream error, or `finish(true)`;
/// - `error` / `timeout`: the stream failed or hit its idle budget before
///   the reply was complete, or `finish(false)` (EOF with no end marker);
/// - `cancelled`: nobody ended it (user cancel, dropped mid-body).
pub(crate) struct BodySpan(std::sync::Arc<std::sync::Mutex<BodyState>>);

struct BodyState {
    guard: Option<crate::agent::worker_timeline::SpanGuard>,
    /// Raw body bytes received so far.
    total: u64,
    /// Monotone timestamp of actual model content, excluding keepalives.
    last_content: Option<u64>,
    /// The adapter saw the protocol's end marker.
    complete: bool,
    /// When the body started (for the cross-session response statistics).
    started: std::time::Instant,
}

impl BodyState {
    fn end(&mut self, outcome: crate::agent::worker_timeline::Outcome, cause: Option<crate::provider::Cause>) {
        use crate::agent::worker_timeline::Fields;
        if let Some(span) = self.guard.take() {
            crate::stats::model_response::note_body(self.started.elapsed().as_millis() as u64);
            let quiet_ms = self.last_content.map(|at| crate::agent::worker_timeline::mono_now().saturating_sub(at));
            span.end(outcome, Fields { bytes: Some(self.total), quiet_ms, cause, ..Fields::default() });
        }
    }
}

fn lock_body(state: &std::sync::Mutex<BodyState>) -> std::sync::MutexGuard<'_, BodyState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

impl BodySpan {
    /// The reply reached its protocol end: whatever the transport does
    /// next (EOF, a late error, nothing at all), the body was received.
    pub(crate) fn complete(&self) {
        lock_body(&self.0).complete = true;
    }

    /// The adapter gave up on this body (a parse failure, an error event,
    /// a parser limit): end the span `error` if the stream has not ended
    /// it already. Without this, returning early drops the span and it
    /// records `cancelled`, which is reserved for a caller that went away.
    pub(crate) fn fail(&self) {
        lock_body(&self.0).end(crate::agent::worker_timeline::Outcome::Error, None);
    }

    /// End the span once the read loop is over, if the stream has not
    /// already: `ok` when the reply is whole (`complete` here or earlier),
    /// otherwise `error` (closed before any end marker).
    pub(crate) fn finish(&self, complete: bool) {
        use crate::agent::worker_timeline::Outcome;
        let mut st = lock_body(&self.0);
        if complete || st.complete {
            st.end(Outcome::Ok, None);
        } else {
            st.end(Outcome::Error, Some(crate::provider::Cause::StreamClosed));
        }
    }
}

/// Open the `body` span for one physical try on this process's writer.
/// Tests can route it to a writer of their own with [`TEST_TIMELINE`].
pub(crate) fn body_span(ids: crate::agent::worker_timeline::Ids) -> crate::agent::worker_timeline::SpanGuard {
    use crate::agent::worker_timeline::{self as tl, Phase};
    #[cfg(test)]
    if let Ok(writer) = TEST_TIMELINE.try_with(|w| w.clone()) {
        return writer.span(Phase::Body, ids, None);
    }
    tl::span(Phase::Body, ids)
}

#[cfg(test)]
tokio::task_local! {
    /// Writer [`body_span`] uses inside a test's scope.
    pub(crate) static TEST_TIMELINE: crate::agent::worker_timeline::TimelineWriter;
}

/// Test support for the adapters' loopback tests: serves `body` as an SSE
/// response (no length, so the body ends at close), then closes the
/// connection, or holds it open when `hold`.
#[cfg(test)]
pub(crate) async fn test_serve_sse(body: &'static str, hold: bool) -> String {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
    test_serve_raw(vec![(head, body)], hold).await
}

/// Test support: answers one connection per `(head, body)` pair, in order.
/// `head` is the raw status line and headers (ending in the blank line);
/// `body` follows with no length, so it ends at close. When `hold`, the
/// LAST response's connection is held open instead of closed.
#[cfg(test)]
pub(crate) async fn test_serve_raw(responses: Vec<(&'static str, &'static str)>, hold: bool) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let last = responses.len().saturating_sub(1);
        for (i, (head, body)) in responses.into_iter().enumerate() {
            let Ok((mut s, _)) = listener.accept().await else { return };
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let Ok(n) = s.read(&mut buf).await else { return };
                if n == 0 { return; }
                req.extend_from_slice(&buf[..n]);
                if let Some(p) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&req[..p]).to_ascii_lowercase();
                    let len: usize = head.lines().find_map(|l| l.strip_prefix("content-length: ")).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
                    if req.len() >= p + 4 + len { break; }
                }
            }
            let _ = s.write_all(head.as_bytes()).await;
            let _ = s.write_all(body.as_bytes()).await;
            let _ = s.flush().await;
            if hold && i == last {
                std::future::pending::<()>().await;
            }
            drop(s);
        }
    });
    base
}

/// Test support: run `fut` with `body` spans going to a fresh journal;
/// returns its output and the `(outcome, bytes)` of every body span end.
#[cfg(test)]
pub(crate) async fn test_body_ends<F: std::future::Future>(
    fut: F,
) -> (F::Output, Vec<(crate::agent::worker_timeline::Outcome, Option<u64>)>) {
    use crate::agent::worker_timeline::{Kind, Phase, TimelineWriter};
    let dir = tempfile::tempdir().unwrap();
    let writer = TimelineWriter::for_dir(dir.path());
    let out = TEST_TIMELINE.scope(writer.clone(), fut).await;
    assert!(writer.flush_async().await, "timeline drained");
    let ends = crate::agent::worker_timeline::read_lines(dir.path())
        .into_iter()
        .filter(|l| l.k == Kind::End && l.ph == Some(Phase::Body))
        .map(|l| (l.outcome.unwrap(), l.bytes))
        .collect();
    (out, ends)
}

/// Time a `body` timeline span over a byte stream and report progress
/// samples (design §1.2, §1.3). The returned [`BodySpan`] ends it.
///
/// Only *content* moves the span's progress (finding 5): a sample carries
/// cumulative `bytes` only when real event data arrived since the previous
/// sample. While the server sends heartbeats alone, the sample carries just
/// `quiet_ms` (time since the last content byte) — liveness for the reducer,
/// never content progress — so `stream_silence` still sees the stream as
/// quiet and its `progress_age_ms` keeps growing.
///
/// A pass-through that costs one `Option` check per chunk outside a worker:
/// the span it wraps is inactive there and every call on it is a no-op.
pub(crate) fn timeline_body<S, E>(
    stream: S,
    guard: crate::agent::worker_timeline::SpanGuard,
) -> (impl Stream<Item = Result<Bytes, StreamFault<E>>> + Unpin, BodySpan)
where
    S: Stream<Item = Result<Bytes, StreamFault<E>>> + Unpin,
{
    timeline_body_with(stream, guard, |span, fields| crate::agent::worker_timeline::progress(span, fields))
}

/// [`timeline_body`] with the progress sink injected (tests use a writer of
/// their own instead of the process-global one).
pub(crate) fn timeline_body_with<S, E, P>(
    stream: S,
    guard: crate::agent::worker_timeline::SpanGuard,
    progress: P,
) -> (impl Stream<Item = Result<Bytes, StreamFault<E>>> + Unpin, BodySpan)
where
    S: Stream<Item = Result<Bytes, StreamFault<E>>> + Unpin,
    P: Fn(&crate::agent::worker_timeline::SpanGuard, crate::agent::worker_timeline::Fields) -> bool + Send + 'static,
{
    use crate::agent::worker_timeline::{mono_now, Fields, Outcome};
    struct State {
        content: u64,
        /// `content` when the last content sample was attempted.
        reported: u64,
        last_content: u64,
        classify: SseContent,
    }
    let shared = std::sync::Arc::new(std::sync::Mutex::new(BodyState { guard: Some(guard), total: 0, last_content: None, complete: false, started: std::time::Instant::now() }));
    let state = State { content: 0, reported: 0, last_content: mono_now(), classify: SseContent::default() };
    let stream = Box::pin(futures_util::stream::unfold(
        (Box::pin(stream), shared.clone(), state, progress),
        |(mut stream, shared, mut st, progress)| async move {
            let item = stream.next().await;
            let mut body = lock_body(&shared);
            match &item {
                Some(Ok(bytes)) => {
                    body.total = body.total.saturating_add(bytes.len() as u64);
                    let content = st.classify.feed(bytes);
                    let now = mono_now();
                    if content > 0 {
                        st.content = st.content.saturating_add(content);
                        st.last_content = now;
                        body.last_content = Some(now);
                    }
                    if let Some(span) = body.guard.as_ref() {
                        // `quiet_ms` = time since the last content byte; the
                        // reducer dates a byte sample at `mono - quiet_ms`.
                        let quiet = Some(now.saturating_sub(st.last_content));
                        let fresh = st.content > st.reported;
                        let fields = if fresh {
                            Fields { bytes: Some(body.total), quiet_ms: quiet, ..Fields::default() }
                        } else {
                            Fields { quiet_ms: quiet, ..Fields::default() }
                        };
                        // Rate-limited inside (one sample per span per 30 s):
                        // content counts as reported only once a sample with
                        // it was actually queued.
                        if progress(span, fields) && fresh {
                            st.reported = st.content;
                        }
                    }
                }
                // A late failure cannot undo a reply that already ended.
                Some(Err(_)) | None if body.complete => body.end(Outcome::Ok, None),
                Some(Err(StreamFault::Idle(_))) => body.end(Outcome::Timeout, Some(crate::provider::Cause::Timeout)),
                Some(Err(StreamFault::Inner(_))) => body.end(Outcome::Error, None),
                // EOF before the end marker: the SSE parser may still hold
                // a final unterminated event that completes the reply, so
                // the adapter's `finish` decides. (`[DONE]` never gets here:
                // the parser stops reading at it.)
                None => {}
            }
            drop(body);
            item.map(|item| (item, (stream, shared, st, progress)))
        },
    ));
    (stream, BodySpan(shared))
}

/// One SSE event after parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// The `data:` payload, with the trailing newline stripped.
    pub data: String,
}

#[derive(Debug)]
pub enum SseError {
    /// Underlying stream error (reqwest connection drop, etc.).
    Stream(String),
    /// UTF-8 decoding failed for a line. The parser skips the bad line
    /// and continues (SSE allows comments / heartbeats to be non-UTF8).
    Utf8,
}

impl fmt::Display for SseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SseError::Stream(e) => write!(f, "SSE stream error: {e}"),
            SseError::Utf8 => write!(f, "SSE line is not valid UTF-8"),
        }
    }
}

impl std::error::Error for SseError {}

/// Default cap on the bytes of one SSE event (all its lines, terminators
/// included, up to the blank line that ends it). Far above any real
/// provider event; a server that never sends a newline or a blank line
/// would otherwise grow the parser's buffer until the process dies.
pub const MAX_EVENT_BYTES: usize = 8 * 1024 * 1024;

/// Buffered SSE parser wrapping a byte stream.
pub struct SseStream<S, E>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: fmt::Display,
{
    inner: S,
    /// Pending bytes not yet consumed as a complete line.
    buf: Vec<u8>,
    /// Prefix of `buf` already searched for a line terminator and found to
    /// have none. Without it every arriving chunk rescans the whole partial
    /// line, so one n-byte line delivered in small chunks costs O(n^2) —
    /// seconds of CPU for a multi-megabyte `data:` line.
    scanned: usize,
    /// The last line ended in a `\r` that was the final byte of `buf`: a
    /// `\n` arriving first in the next chunk is the other half of that
    /// line ending, not an empty line.
    skip_lf: bool,
    /// The event being assembled: its `data:` lines joined with `\n`.
    data: String,
    /// At least one `data` field line has been seen for the current event
    /// (`data` alone cannot tell "no data lines" from "one empty line").
    has_data: bool,
    /// Set to true when we hit `[DONE]`; we'll yield no more events.
    done: bool,
    /// The inner stream has ended and everything buffered has been flushed.
    ended: bool,
    /// Bytes of the current event already consumed as lines (since the
    /// last blank line). With the partial line in `buf` this is what the
    /// event costs so far.
    event_bytes: usize,
    /// Cap on `event_bytes` + the partial line; over it the stream fails
    /// with [`SseError::Stream`] and ends.
    max_event: usize,
    _phantom: std::marker::PhantomData<E>,
}

// `S: Unpin` + `Vec<u8>: Unpin` => SseStream is Unpin. Lets us use
// `Pin::get_mut(self)` to mutate `buf` and `inner` without unsafe.
impl<S, E> Unpin for SseStream<S, E>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: fmt::Display,
{
}

impl<S, E> SseStream<S, E>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: fmt::Display,
{
    /// Whether the server sent the `[DONE]` terminator, i.e. the stream
    /// ended on purpose rather than being cut off.
    pub fn saw_done(&self) -> bool {
        self.done
    }

    /// A parser with no per-event cap of its own (callers such as the MCP
    /// transport bound the bytes they feed it themselves). The provider
    /// adapters use [`SseStream::with_max_event`] with [`MAX_EVENT_BYTES`].
    pub fn new(inner: S) -> Self {
        Self::with_max_event(inner, usize::MAX)
    }

    /// A parser that fails the stream once one event needs more than
    /// `max_event` bytes before it completes.
    pub fn with_max_event(inner: S, max_event: usize) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            scanned: 0,
            skip_lf: false,
            data: String::new(),
            has_data: false,
            done: false,
            ended: false,
            event_bytes: 0,
            max_event,
            _phantom: std::marker::PhantomData,
        }
    }

    /// Fold one line (terminator already removed) into the event being
    /// assembled. Returns true for the blank line that ends an event.
    fn feed(&mut self, line: &[u8]) -> bool {
        if line.is_empty() {
            return true;
        }
        // `:comment`. Also covers a comment that looks like a field.
        if line[0] == b':' {
            return false;
        }
        let (field, value) = match line.iter().position(|&b| b == b':') {
            Some(i) => {
                let value = &line[i + 1..];
                (&line[..i], value.strip_prefix(b" ").unwrap_or(value))
            }
            // No colon: the whole line is the field name, value empty.
            None => (line, &line[..0]),
        };
        // `event`, `id`, `retry` and unknown fields are not exposed. Only
        // a `data` value has to be text; a stray non-UTF-8 line is
        // skipped rather than failing the stream.
        if field == b"data" {
            if let Ok(value) = std::str::from_utf8(value) {
                if self.has_data {
                    self.data.push('\n');
                }
                self.data.push_str(value);
                self.has_data = true;
            }
        }
        false
    }

    /// End of event: hand it out, unless it had no `data` lines.
    fn dispatch(&mut self) -> Dispatch {
        if !self.has_data {
            return Dispatch::Nothing;
        }
        self.has_data = false;
        let data = std::mem::take(&mut self.data);
        if data == "[DONE]" {
            self.done = true;
            return Dispatch::Done;
        }
        Dispatch::Event(SseEvent { data })
    }
}

enum Dispatch {
    Nothing,
    Event(SseEvent),
    Done,
}

impl<S, E> Stream for SseStream<S, E>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: fmt::Display,
{
    type Item = Result<SseEvent, SseError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // We marked SseStream: Unpin (all fields are Unpin), so this is safe.
        let this = self.get_mut();

        // If we've already emitted [DONE], end the stream.
        if this.done || this.ended {
            return Poll::Ready(None);
        }

        loop {
            // A `\n` completing a `\r\n` that straddled two chunks.
            if this.skip_lf && !this.buf.is_empty() {
                this.skip_lf = false;
                if this.buf[0] == b'\n' {
                    this.buf.remove(0);
                    this.scanned = this.scanned.saturating_sub(1);
                }
            }

            // Try to extract a complete line (any of \n, \r\n, \r) from buf.
            let end = this.buf[this.scanned..]
                .iter()
                .position(|&b| b == b'\n' || b == b'\r')
                .map(|i| this.scanned + i);
            if let Some(idx) = end {
                let term = match (this.buf[idx], this.buf.get(idx + 1)) {
                    (b'\r', Some(b'\n')) => 2,
                    (b'\r', None) => {
                        this.skip_lf = true;
                        1
                    }
                    _ => 1,
                };
                // `feed` borrows `self` mutably, so lift the line out of
                // `buf` first. Taking the bytes (not copying) leaves the
                // tail to be shifted down by the drain below.
                let line = std::mem::take(&mut this.buf);
                let blank = this.feed(&line[..idx]);
                this.buf = line;
                this.buf.drain(..idx + term);
                this.scanned = 0;
                this.event_bytes = if blank { 0 } else { this.event_bytes.saturating_add(idx + term) };
                if blank {
                    match this.dispatch() {
                        Dispatch::Event(ev) => return Poll::Ready(Some(Ok(ev))),
                        Dispatch::Done => return Poll::Ready(None),
                        Dispatch::Nothing => {}
                    }
                }
                continue;
            }

            // No complete line in buf: everything left belongs to the
            // event being assembled. Refuse to buffer more of it than the
            // cap (checked only here, so a big chunk holding many small
            // complete events never trips it).
            if this.event_bytes.saturating_add(this.buf.len()) > this.max_event {
                this.ended = true;
                this.buf = Vec::new();
                this.data = String::new();
                this.has_data = false;
                this.scanned = 0;
                return Poll::Ready(Some(Err(SseError::Stream(format!(
                    "an event is larger than {} bytes; refusing to buffer it",
                    this.max_event
                )))));
            }

            // No complete line in buf. Pull more bytes.
            this.scanned = this.buf.len();
            match Pin::new(&mut this.inner).poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    this.buf.extend_from_slice(&chunk);
                    // Loop back to check for new complete lines.
                }
                Poll::Ready(Some(Err(e))) => {
                    return Poll::Ready(Some(Err(SseError::Stream(e.to_string()))));
                }
                Poll::Ready(None) => {
                    // Stream ended mid-event. The spec drops such an event;
                    // we deliver it, as this parser always has, so a
                    // server that closes without the last blank line
                    // loses nothing.
                    this.ended = true;
                    let line = std::mem::take(&mut this.buf);
                    this.scanned = 0;
                    if !line.is_empty() {
                        this.feed(&line);
                    }
                    return match this.dispatch() {
                        Dispatch::Event(ev) => Poll::Ready(Some(Ok(ev))),
                        Dispatch::Nothing | Dispatch::Done => Poll::Ready(None),
                    };
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use futures_util::{stream, StreamExt};

    #[test]
    fn idle_timeout_configuration_is_bounded_and_optional() {
        assert_eq!(parse_idle_timeout(None), Some(DEFAULT_IDLE_TIMEOUT));
        assert_eq!(parse_idle_timeout(Some(" 9 ")), Some(Duration::from_secs(9)));
        assert_eq!(parse_idle_timeout(Some("0")), None);
        for invalid in ["", "bad", "-1", "1.5", "18446744073709551615"] {
            assert_eq!(parse_idle_timeout(Some(invalid)), Some(DEFAULT_IDLE_TIMEOUT), "{invalid:?}");
        }
    }

    #[tokio::test]
    async fn silent_stream_times_out_even_with_an_unterminated_event() {
        let source = stream::iter([Ok::<_, String>(Bytes::from_static(b"data: partial"))])
            .chain(stream::pending());
        let mut sse = SseStream::new(with_idle_timeout(source, Some(Duration::from_millis(30))));
        let event = tokio::time::timeout(Duration::from_secs(2), sse.next()).await.unwrap();
        let err = event.unwrap().unwrap_err().to_string();
        assert!(err.contains("stream idle timeout"), "{err}");
    }

    #[tokio::test]
    async fn byte_stream_ends_after_an_idle_timeout() {
        let mut bytes = with_idle_timeout(stream::pending::<Result<Bytes, String>>(), Some(Duration::from_millis(20)));
        assert!(bytes.next().await.unwrap().is_err());
        // Ends instead of starting another wait.
        assert!(tokio::time::timeout(Duration::from_secs(2), bytes.next()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn heartbeat_chunks_keep_a_long_response_alive() {
        let source = stream::unfold(0, |i| async move {
            if i == 16 {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            let bytes: &'static [u8] = if i == 15 { b"data: answer\n\n" } else { b": ping\n\n" };
            Some((Ok::<_, String>(Bytes::from_static(bytes)), i + 1))
        });
        let mut sse = SseStream::new(with_idle_timeout(source, Some(Duration::from_millis(200))));
        let before = tokio::time::Instant::now();
        assert_eq!(sse.next().await.unwrap().unwrap().data, "answer");
        assert!(before.elapsed() > Duration::from_millis(200), "the budget is idle time, not total time");
        assert!(sse.next().await.is_none());
    }

    /// Finding 5: SSE heartbeats are liveness, not content. Comments,
    /// `event: ping` events (and their data) and field lines count zero
    /// content bytes; `data:` lines of real events count, across any chunk
    /// split.
    #[test]
    fn sse_content_counts_only_real_event_data() {
        let mut c = SseContent::default();
        assert_eq!(c.feed(b": ping\n\n"), 0);
        assert_eq!(c.feed(b"event: ping\ndata: {}\n\n"), 0, "a ping event's data is not content");
        assert_eq!(c.feed(b"id: 7\nretry: 10\n\n"), 0);
        assert_eq!(c.feed(b"data: hello\n\n"), 6, "' hello' after the colon");
        // Split mid field name and mid value.
        let mut c = SseContent::default();
        assert_eq!(c.feed(b"da"), 0);
        assert_eq!(c.feed(b"ta:ab"), 2);
        assert_eq!(c.feed(b"c\r\n\r\n"), 1);
        // Split after an `event: ping` line: its data stays non-content
        // until the blank line ends that event.
        let mut c = SseContent::default();
        assert_eq!(c.feed(b"event: ping\r\n"), 0);
        assert_eq!(c.feed(b"data: x\r\n"), 0);
        assert_eq!(c.feed(b"\r\ndata: y\n\n"), 2);
        assert_eq!(c.feed(b"event: message_delta\ndata: z\n\n"), 2);
    }

    /// Finding 5 end to end: through `timeline_body`, heartbeats produce
    /// samples without `bytes` (so the reducer's `progress_age_ms` keeps
    /// growing and `stream_silence` stays reachable) while real data
    /// produces a byte sample dated at its last content byte.
    #[tokio::test]
    async fn timeline_body_reports_heartbeats_as_liveness_not_progress() {
        use crate::agent::worker_timeline::{Fields, Ids, Phase, TimelineWriter};
        use std::sync::{Arc, Mutex};
        let writer = TimelineWriter::default();
        let samples: Arc<Mutex<Vec<Fields>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = samples.clone();
        // Accept every sample (the real sink rate-limits to one per 30 s).
        let progress = move |_: &crate::agent::worker_timeline::SpanGuard, f: Fields| {
            sink.lock().unwrap().push(f);
            true
        };
        let chunks: Vec<Result<Bytes, StreamFault<String>>> = vec![
            Ok(Bytes::from_static(b"data: a\n\n")),
            Ok(Bytes::from_static(b": ping\n\n")),
            Ok(Bytes::from_static(b"event: ping\ndata: {}\n\n")),
        ];
        let (body, _span) = timeline_body_with(stream::iter(chunks), writer.span(Phase::Body, Ids::default(), None), progress);
        let got: Vec<_> = body.collect().await;
        assert_eq!(got.len(), 3, "a pass-through");
        let samples = samples.lock().unwrap().clone();
        assert_eq!(samples.len(), 3);
        assert!(samples[0].bytes.is_some(), "real data is content progress");
        assert!(samples[1].bytes.is_none() && samples[1].quiet_ms.is_some(), "a comment is liveness only");
        assert!(samples[2].bytes.is_none() && samples[2].quiet_ms.is_some(), "a ping event is liveness only");
    }

    #[tokio::test]
    async fn inner_errors_pass_through_unchanged() {
        let source = stream::iter([Err::<Bytes, _>("boom".to_string())]);
        let mut bytes = with_idle_timeout(source, Some(Duration::from_secs(5)));
        assert_eq!(bytes.next().await.unwrap().unwrap_err().to_string(), "boom");
    }

    #[tokio::test]
    async fn disabling_idle_timeout_keeps_the_source_pending() {
        let mut bytes = with_idle_timeout(stream::pending::<Result<Bytes, String>>(), None);
        assert!(tokio::time::timeout(Duration::from_millis(30), bytes.next()).await.is_err());
    }

    /// Helper: collect all events from an SseStream into a Vec<Result>.
    async fn collect<S, E>(sse: SseStream<S, E>) -> Vec<Result<SseEvent, SseError>>
    where
        S: Stream<Item = Result<Bytes, E>> + Unpin,
        E: fmt::Display,
    {
        sse.collect().await
    }

    /// Helper: convert Vec<&str> chunks into a byte stream.
    fn chunks(items: Vec<&'static str>) -> impl Stream<Item = Result<Bytes, String>> + Unpin {
        stream::iter(items.into_iter().map(|s| Ok(Bytes::from(s))))
    }

    /// Unwrap all Ok results from a Vec<Result<SseEvent, _>>.
    fn unwrap_ok(v: Vec<Result<SseEvent, SseError>>) -> Vec<SseEvent> {
        v.into_iter().map(|r| r.unwrap()).collect()
    }

    /// One event that never completes within `max_event` bytes is a
    /// stream error (and ends the stream), whether the bytes are one
    /// endless line or many short `data:` lines.
    #[tokio::test]
    async fn event_over_the_cap_is_a_stream_error() {
        let line = stream::iter((0..64).map(|_| Ok::<_, String>(Bytes::from_static(b"xxxxxxxxxxxxxxxx"))));
        let mut sse = SseStream::with_max_event(stream::iter([Ok(Bytes::from_static(b"data: "))]).chain(line), 100);
        let err = sse.next().await.unwrap().unwrap_err();
        assert!(matches!(err, SseError::Stream(_)), "{err}");
        assert!(err.to_string().contains("larger than 100 bytes"), "{err}");
        assert!(sse.next().await.is_none(), "the stream ends after the error");

        let lines = stream::iter((0..64).map(|_| Ok::<_, String>(Bytes::from_static(b"data: abcdefgh\n"))));
        let mut sse = SseStream::with_max_event(lines, 100);
        assert!(sse.next().await.unwrap().is_err());
    }

    /// Events under the cap pass, and the budget resets per event, so a
    /// long stream of small events is unbounded in total.
    #[tokio::test]
    async fn cap_is_per_event_not_per_stream() {
        let evs = stream::iter((0..50).map(|_| Ok::<_, String>(Bytes::from_static(b"data: 0123456789\n\n"))));
        let got = unwrap_ok(collect(SseStream::with_max_event(evs, 40)).await);
        assert_eq!(got.len(), 50);
        assert_eq!(SseStream::new(chunks(vec![])).max_event, usize::MAX, "opt-in: MCP bounds its own input");
    }

    #[tokio::test]
    async fn parses_single_event() {
        let s = chunks(vec!["data: hello\n\n"]);
        let events = unwrap_ok(collect(SseStream::new(s)).await);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "hello");
    }

    #[tokio::test]
    async fn parses_multiple_events() {
        let s = chunks(vec![
            "data: {\"a\":1}\n\n",
            "data: {\"a\":2}\n\n",
            "data: [DONE]\n\n",
        ]);
        let events = unwrap_ok(collect(SseStream::new(s)).await);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "{\"a\":1}");
        assert_eq!(events[1].data, "{\"a\":2}");
    }

    #[tokio::test]
    async fn handles_chunk_split_mid_line() {
        // Line `data: hello` split across two chunks.
        let s = chunks(vec!["da", "ta: hel", "lo\n\n"]);
        let events = unwrap_ok(collect(SseStream::new(s)).await);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "hello");
    }

    #[tokio::test]
    async fn newline_arriving_alone_in_a_later_chunk_is_found() {
        // The scan resumes where it stopped, so the newline that is the
        // whole of a chunk (and one right after a drained line) must
        // still be seen.
        let s = chunks(vec!["data: a", "\n", "\n", "data: b", "\n", "\n", "da", "ta: c\n"]);
        let events = unwrap_ok(collect(SseStream::new(s)).await);
        let data: Vec<_> = events.iter().map(|e| e.data.as_str()).collect();
        assert_eq!(data, ["a", "b", "c"]);
    }

    #[tokio::test]
    async fn handles_chunk_split_mid_event() {
        // Two events split such that second line is in the next chunk.
        let s = chunks(vec!["data: first\nevent: foo\n\n", "data: second\n\n"]);
        let events = unwrap_ok(collect(SseStream::new(s)).await);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "first");
        assert_eq!(events[1].data, "second");
    }

    #[tokio::test]
    async fn done_terminates_stream() {
        let s = chunks(vec![
            "data: a\n\n",
            "data: b\n\n",
            "data: [DONE]\n\n",
            "data: c\n\n",
        ]);
        let events = unwrap_ok(collect(SseStream::new(s)).await);
        // c should not appear.
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "a");
        assert_eq!(events[1].data, "b");
    }

    #[tokio::test]
    async fn skips_non_data_lines() {
        // OpenAI's actual stream format has fields like:
        //   data: {...}\n\n
        // but the parser must also tolerate `event:` and `id:` lines.
        let s = chunks(vec![
            "event: message\n",
            "data: {\"x\":1}\n",
            "id: 42\n",
            "\n", // event boundary
        ]);
        let events = unwrap_ok(collect(SseStream::new(s)).await);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "{\"x\":1}");
    }

    #[tokio::test]
    async fn crlf_line_endings() {
        let s = chunks(vec!["data: hello\r\n\r\n"]);
        let events = unwrap_ok(collect(SseStream::new(s)).await);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "hello");
    }

    #[tokio::test]
    async fn empty_stream_yields_no_events() {
        let s = chunks(vec![]);
        let events = unwrap_ok(collect(SseStream::new(s)).await);
        assert!(events.is_empty());
    }

    /// Helper: the `data` of every event, in order.
    async fn data_of(items: Vec<&'static str>) -> Vec<String> {
        unwrap_ok(collect(SseStream::new(chunks(items))).await)
            .into_iter()
            .map(|e| e.data)
            .collect()
    }

    /// Helper: the `data` of every event from raw byte chunks.
    async fn data_of_bytes(items: Vec<Vec<u8>>) -> Vec<String> {
        let s = stream::iter(items.into_iter().map(|b| Ok::<_, String>(Bytes::from(b))));
        unwrap_ok(collect(SseStream::new(s)).await)
            .into_iter()
            .map(|e| e.data)
            .collect()
    }

    #[tokio::test]
    async fn data_with_and_without_the_space_after_the_colon() {
        assert_eq!(data_of(vec!["data:x\n\n"]).await, ["x"]);
        assert_eq!(data_of(vec!["data: x\n\n"]).await, ["x"]);
    }

    #[tokio::test]
    async fn only_one_leading_space_is_stripped() {
        assert_eq!(data_of(vec!["data:  x\n\n"]).await, [" x"]);
        assert_eq!(data_of(vec!["data:   \n\n"]).await, ["  "]);
        // Trailing space is data too.
        assert_eq!(data_of(vec!["data: x \n\n"]).await, ["x "]);
    }

    #[tokio::test]
    async fn several_data_lines_are_one_event_joined_with_newline() {
        assert_eq!(
            data_of(vec!["data: {\ndata:   \"a\": 1\ndata: }\n\n"]).await,
            ["{\n  \"a\": 1\n}"]
        );
        // The event ends at the blank line, not before it.
        assert_eq!(
            data_of(vec!["data: a\n", "data: b\n", "\n", "data: c\n\n"]).await,
            ["a\nb", "c"]
        );
    }

    #[tokio::test]
    async fn an_empty_data_line_still_contributes_a_line() {
        assert_eq!(data_of(vec!["data: a\ndata:\ndata: b\n\n"]).await, ["a\n\nb"]);
        assert_eq!(data_of(vec!["data:\n\n"]).await, [""]);
    }

    #[tokio::test]
    async fn a_field_with_no_colon_is_the_field_name_with_an_empty_value() {
        // `data` alone is an empty data line; `event` alone is ignored.
        assert_eq!(data_of(vec!["data\n\n"]).await, [""]);
        assert_eq!(data_of(vec!["data: a\ndata\n\n"]).await, ["a\n"]);
        assert_eq!(data_of(vec!["event\ndata: a\n\n"]).await, ["a"]);
    }

    #[tokio::test]
    async fn other_fields_and_comments_between_data_lines_do_not_leak() {
        assert_eq!(
            data_of(vec![
                ": hello\nevent: message\nid: 7\ndata: a\nretry: 1000\n: mid\ndata: b\nevent: x\n\n"
            ])
            .await,
            ["a\nb"]
        );
        // Names that merely start with `data` are other fields.
        assert_eq!(data_of(vec!["database: no\ndata_x: no\ndata: yes\n\n"]).await, ["yes"]);
        // A comment that looks like a data line is still a comment.
        assert_eq!(data_of(vec![":data: no\ndata: yes\n\n"]).await, ["yes"]);
    }

    #[tokio::test]
    async fn an_event_with_no_data_lines_yields_nothing() {
        assert!(data_of(vec!["event: ping\nid: 1\nretry: 5\n\n"]).await.is_empty());
        assert!(data_of(vec![": keep-alive\n\n", "\n\n\n"]).await.is_empty());
        // ... and does not eat the event after it, nor carry its fields over.
        assert_eq!(data_of(vec!["event: ping\n\n", "data: a\n\n"]).await, ["a"]);
    }

    #[tokio::test]
    async fn every_line_ending_works_alone_and_mixed() {
        for wire in [
            "data: a\ndata: b\n\ndata: c\n\n",
            "data: a\r\ndata: b\r\n\r\ndata: c\r\n\r\n",
            "data: a\rdata: b\r\rdata: c\r\r",
            "data: a\r\ndata: b\n\rdata: c\r\n\n",
        ] {
            assert_eq!(data_of(vec![wire]).await, ["a\nb", "c"], "{wire:?}");
        }
    }

    #[tokio::test]
    async fn crlf_split_between_chunks_is_one_line_ending() {
        // `\r` ends a line; the `\n` that starts the next chunk belongs to
        // it and must not read as a blank line (which would cut the event).
        assert_eq!(
            data_of(vec!["data: a\r", "\ndata: b\r", "\n\r", "\n", "data: c\r\n\r\n"]).await,
            ["a\nb", "c"]
        );
    }

    #[tokio::test]
    async fn every_split_point_gives_the_same_events() {
        let wire = "event: m\r\nid: 1\r\ndata: {\r\ndata:  \"a\": 1\r\ndata: }\r\n\r\n: c\rdata:b\r\rdata: [DONE]\n\n";
        let want = ["{\n \"a\": 1\n}", "b"];
        for cut in 0..=wire.len() {
            let (a, b) = wire.as_bytes().split_at(cut);
            assert_eq!(data_of_bytes(vec![a.to_vec(), b.to_vec()]).await, want, "cut at {cut}");
        }
        // And one byte at a time.
        let bytes = wire.bytes().map(|b| vec![b]).collect();
        assert_eq!(data_of_bytes(bytes).await, want);
    }

    #[tokio::test]
    async fn done_is_matched_on_the_whole_event() {
        assert_eq!(data_of(vec!["data:[DONE]\n\ndata: x\n\n"]).await, Vec::<String>::new());
        // `[DONE]` as one line of several is data, not the sentinel.
        assert_eq!(data_of(vec!["data: a\ndata: [DONE]\n\n"]).await, ["a\n[DONE]"]);
        assert_eq!(
            data_of(vec!["data: a\n\ndata: [DONE]\r\n\r\ndata: x\n\n"]).await,
            ["a"]
        );
    }

    #[tokio::test]
    async fn an_event_cut_off_by_the_end_of_the_stream_is_still_delivered() {
        // Lenient on purpose (the parser always did this): a server that
        // closes without the final blank line loses nothing.
        assert_eq!(data_of(vec!["data: a\n\ndata: b"]).await, ["a", "b"]);
        assert_eq!(data_of(vec!["data: a\ndata: b\n"]).await, ["a\nb"]);
        assert_eq!(data_of(vec!["data: [DONE]"]).await, Vec::<String>::new());
        assert!(data_of(vec!["event: x\n"]).await.is_empty());
    }

    #[tokio::test]
    async fn a_line_that_is_not_utf8_is_skipped_not_fatal() {
        let got = data_of_bytes(vec![b"data: a\n\xff\xfe: x\ndata: b\n\n".to_vec()]).await;
        assert_eq!(got, ["a\nb"]);
    }

    #[tokio::test]
    async fn stream_error_propagates() {
        let s = stream::iter(vec![
            Ok::<_, String>(Bytes::from("data: ok\n\n")),
            Err("connection lost".to_string()),
            Ok(Bytes::from("data: never\n\n")), // never reached if we terminate
        ]);
        let mut sse = SseStream::new(s);
        let mut events = Vec::new();
        while let Some(item) = sse.next().await {
            match item {
                Ok(ev) => events.push(ev),
                Err(_) => break,
            }
        }
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "ok");
    }
}
