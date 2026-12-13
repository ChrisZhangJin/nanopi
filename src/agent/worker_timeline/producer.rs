//! Module-level producer API: no-ops outside a worker.

use super::*;

/// Begin a span on this process's writer. Outside a worker this returns an
/// inactive guard and allocates nothing.
///
/// Hook points: `run_turn` (`Phase::Turn`), the adapter's `HttpHeaders` child
/// span (`Phase::Headers`), the body reader (`Phase::Body`), `backoff`
/// (`Phase::RetryWait`), `run_one_tool` (`Phase::Tool`, `Phase::Exec`),
/// `maybe_compact` (`Phase::Compact`).
pub fn span(phase: Phase, ids: Ids) -> SpanGuard {
    TimelineWriter::global().span(phase, ids, None)
}

/// Begin a span with a tool class. Hook points: `run_one_tool`
/// (`Phase::Tool`), its `ToolExecute` inner span (`Phase::Exec`) and
/// `JobManager` (`Phase::Job`, design §6.7).
pub fn span_tool(phase: Phase, ids: Ids, tool: ToolKind) -> SpanGuard {
    TimelineWriter::global().span(phase, ids, Some(tool))
}

/// Write a span that is already over (`end + ph + from_mono`), for hooks that
/// only know the start afterwards: `WorkerClock::{start,stop}`
/// (`Phase::Queue`, `Phase::Startup`), supervisor merge/verify
/// (`Phase::Merge`, `Phase::Verify`) and `pause.ack`→resume (`Phase::Pause`).
pub fn complete(phase: Phase, from_mono: u64, outcome: Outcome, fields: Fields) {
    TimelineWriter::global().complete(phase, from_mono, outcome, fields);
}

/// Rate-limited mid-span sample (≤1 per 30 s per span).
///
/// Hook points: `sse::observed_bytes` (`bytes`), `BashOutput`
/// (`out_bytes`) and a job's output growth.
pub fn progress(guard: &SpanGuard, fields: Fields) -> bool {
    guard.progress_at(&TimelineWriter::global(), fields)
}

/// The request `(req, try)` succeeded: clear its retry marker now.
///
/// Hook point: the adapter, when a retried request finally completed — not on
/// HTTP 2xx (design §2.2 rule 3).
pub fn recovered(req: u32, try_: u32) {
    TimelineWriter::global().recovered(req, try_);
}

/// First record of this worker process. Hook point: worker startup, after the
/// prompts are built and before the first provider request.
pub fn boot() {
    TimelineWriter::global().boot();
}

/// Provider request ids: `req` is allocated once per logical request, `try_`
/// counts its physical attempts from 0 (design §1.2).
///
/// Hook point: the adapter request loop in `provider::{anthropic,openai}` —
/// allocate once per `ProviderRequest`, then use [`RequestIds::ids`] for each
/// attempt and [`RequestIds::retry`] before the next try. Pair the retry with
/// [`recovered`] once the request finally succeeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestIds {
    /// `(proc, req)` key of this request.
    pub req: u32,
    /// Physical attempt, from 0.
    pub try_: u32,
}

impl RequestIds {
    /// Allocate a new request on this process's writer (`req` is 0 outside a
    /// worker, where every hook is a no-op anyway).
    pub fn next() -> Self {
        Self {
            req: next_req(),
            try_: 0,
        }
    }

    /// Scope ids for the current attempt: `(req, try_)`.
    pub fn ids(&self) -> Ids {
        Ids::new().with_request(self.req, self.try_)
    }

    /// Scope ids for the current attempt plus `extra` (turn, batch, …).
    pub fn with(&self, extra: Ids) -> Ids {
        Ids {
            req: Some(self.req),
            try_: Some(self.try_),
            ..extra
        }
    }

    /// Move to the next physical attempt of the same request.
    pub fn retry(&mut self) -> Ids {
        self.try_ = self.try_.saturating_add(1);
        self.ids()
    }
}

/// `req` of the last provider request that completed successfully in this
/// process (`0` = none since the last [`take_completed_request`]). A worker
/// runs one provider request at a time, so the loop can clear it before a
/// round and read it after: the value then names the request whose response
/// carried that round's tool calls. Never guessed from timing.
pub(super) static COMPLETED_REQ: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

/// Hook point: the adapter, when a logical request completed (next to the
/// `request` span's `ok`). A no-op for `req == 0` (outside a worker).
pub fn request_completed(req: u32) {
    if req != 0 {
        COMPLETED_REQ.store(req, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Read and clear the last completed request (`None` when none completed
/// since the previous call).
pub fn take_completed_request() -> Option<u32> {
    let req = COMPLETED_REQ.swap(0, std::sync::atomic::Ordering::Relaxed);
    (req != 0).then_some(req)
}

/// Next provider request id for this process (`0` outside a worker).
pub fn next_req() -> u32 {
    TimelineWriter::global().next_req()
}

/// Next turn number for this process (`0` outside a worker).
pub fn next_turn() -> u32 {
    TimelineWriter::global().next_turn()
}

/// Next tool batch number for this process (`0` outside a worker).
pub fn next_batch() -> u32 {
    TimelineWriter::global().next_batch()
}

/// Next `tool_call` ordinal for this process (`0` outside a worker).
pub fn next_call() -> u32 {
    TimelineWriter::global().next_call()
}

/// Continue the `call` ordinal above an existing transcript's entries.
pub fn set_call_base(base: u32) {
    TimelineWriter::global().set_call_base(base);
}
