//! The retry envelope both `stream_turn` adapters share.
//!
//! [`anthropic::stream_turn`](super::anthropic) and
//! [`openai::stream_turn`](super::openai) are one loop wearing two wire
//! protocols: escalate the header wait for every try that lost its headers,
//! classify a failed try against the same retry policy, and record the wait
//! the same way — note line, worker event, timeline span — before moving to
//! the next physical try.
//!
//! What differs between the adapters is what a failure *says*: its error
//! type and its message. That stays in the adapter. Everything that decides
//! *whether* to try again and *how long* to wait lives here.
//!
//! [`run`] is the whole request: the attempt loop, the header wait, the
//! status-failure and transport-error handling, the SSE read loop with its
//! finish grace and idle deadline, and every diagnostics / timeline span. A
//! provider plugs in by implementing [`Protocol`] — build the HTTP request
//! (`request`), say how its error body is worded (`extract_error`), hand out
//! a fresh [`Decoder`] per try (`decoder`: one SSE `data:` payload in, the
//! `AgentEvent`s and a [`Decoded`] verdict out), and turn a [`Failure`] into
//! its own error type (`error`). Retry counts, backoff, timeouts, error
//! classification and the span bookkeeping then come for free, and a fix to
//! any of them lands once for every provider.

use std::time::{Duration, Instant};

use futures_util::StreamExt;
use tokio::sync::mpsc;

use super::retry::{is_retryable_message, is_transient_message, truncate, RetryConfig};
use super::sse::{SseError, SseStream};
use super::Diagnostic;
use crate::agent::worker_timeline::{self as tl, Fields, Ids, Outcome, Phase, RequestIds};
use crate::diagnostics::{Label, Span};
use crate::event::{AgentEvent, Usage};

/// Why a retry is being scheduled — the one line `note!` prints for it.
#[derive(Debug, Clone)]
pub(crate) enum What {
    /// `send timeout: no response headers after 60s`
    SendTimeout(String),
    /// `HTTP 502 <error body, flattened to one line>`
    Status { status: u16, body: String },
    /// `<message>`, already clipped to the note's cap.
    Message(String),
    /// `stream closed before any data`
    StreamClosed,
}

/// One retry decision, written the same way by both adapters.
pub(crate) struct Plan {
    /// The error class earned a retry at all (status / message match).
    /// Without it no note, event or span is recorded — matching the
    /// adapters' old `!retryable || !should_retry` bail-out.
    pub(crate) retryable: bool,
    /// Transient class: the longer budget and the transient delay caps.
    pub(crate) transient: bool,
    /// Server `Retry-After`, when the failure carried one.
    pub(crate) hint: Option<Duration>,
    pub(crate) what: What,
    /// Category the worker's retry-wait event is recorded under
    /// (`status_category`, `"transport error"`, the header-timeout text…).
    pub(crate) category: String,
    pub(crate) diag: Diagnostic,
}

impl Plan {
    /// A try that got no response headers within `text`'s timeout.
    fn send_timeout(text: String) -> Self {
        Self {
            retryable: true,
            transient: true,
            hint: None,
            what: What::SendTimeout(text.clone()),
            category: text,
            diag: Diagnostic {
                status: None,
                cause: Some(super::Cause::NoHeaders),
            },
        }
    }

    /// A non-success HTTP response, as [`read_status_failure`] classified it.
    fn status(f: &StatusFailure) -> Self {
        Self {
            retryable: f.retryable,
            transient: f.transient,
            hint: f.hint,
            what: What::Status {
                status: f.status,
                body: super::retry::flatten_error_body(&f.clean, 100),
            },
            category: super::retry::status_category(f.status).into(),
            diag: Diagnostic::from_status(f.status),
        }
    }

    /// The one place a failed `.send()` is classified: transient when the
    /// message says so or reqwest calls it a connect / timeout error.
    pub(crate) fn transport(e: &reqwest::Error, key: &str, base_url: &str) -> Self {
        let msg = super::redact_diagnostic(&e.to_string(), key, base_url);
        let mut plan = Self::message(
            &msg,
            Diagnostic::from_transport(&super::request_error_detail(e, key, base_url)),
        );
        plan.transient = plan.transient || e.is_connect() || e.is_timeout();
        plan
    }

    /// A failure known only by its (already redacted) message: a stream
    /// that broke, or an error event inside a 200 response.
    pub(crate) fn message(msg: &str, diag: Diagnostic) -> Self {
        Self {
            retryable: is_retryable_message(msg),
            transient: is_transient_message(msg),
            hint: None,
            what: What::Message(truncate(msg, 100)),
            category: "transport error".into(),
            diag,
        }
    }

    /// The stream closed with no end marker and nothing delivered yet.
    fn stream_closed() -> Self {
        Self {
            retryable: true,
            transient: true,
            hint: None,
            what: What::StreamClosed,
            category: "transport error".into(),
            diag: Diagnostic {
                status: None,
                cause: Some(super::Cause::StreamClosed),
            },
        }
    }
}

/// One logical provider request's retry state.
///
/// Identical in both adapters, so the escalating header wait, the retry
/// budget and the timeline's `request` container live here rather than
/// being written out twice.
pub(crate) struct Envelope {
    /// Retry policy for this request.
    cfg: RetryConfig,
    /// Which adapter is running — the `retry_wait` span's label.
    label: Label,
    /// Physical tries made so far (`0` = the original request).
    attempt: u32,
    /// When the logical request started; the total retry budget is
    /// measured from here.
    started_at: Instant,
    /// Header timeouts so far in this request: only these lengthen the
    /// next try's header wait (`header_timeout_for`); 429/5xx retries
    /// do not.
    header_timeouts: u32,
    /// The timeline's `request` container. `try_` moves with each retry.
    pub(crate) tl_request: RequestIds,
}

impl Envelope {
    pub(crate) fn new(label: Label, cfg: RetryConfig) -> Self {
        Self {
            cfg,
            label,
            attempt: 0,
            started_at: Instant::now(),
            header_timeouts: 0,
            tl_request: RequestIds::next(),
        }
    }

    /// Physical try about to start (`0` = the original request).
    pub(crate) fn attempt(&self) -> u32 {
        self.attempt
    }

    /// Wall clock since the logical request started — what the budget and
    /// the "stream was closed after Ns" error are measured from.
    pub(crate) fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    /// Header wait for the try about to start: the base, then base ×
    /// (tries that lost their headers + 1), capped at 3×.
    pub(crate) fn try_timeout(&self, base: Duration) -> Duration {
        super::header_timeout_for(base, self.header_timeouts)
    }

    /// This try lost its headers to the timeout; the next one waits
    /// longer. Counted whether or not the budget allows that next try.
    pub(crate) fn note_header_timeout(&mut self) {
        self.header_timeouts = self.header_timeouts.saturating_add(1);
    }

    /// Decide the next try and, when one is allowed, record it: the shared
    /// note line, the worker's retry-wait event, and the timeline's
    /// `retry_wait` span — which is also the sleep before the next try.
    /// Then the request moves to its next physical try.
    ///
    /// Returns `Some(delay)` when a retry was scheduled (the caller
    /// `continue`s its `'retry` loop) and `None` when the plan is not
    /// retryable or the budget is spent — in which case nothing at all
    /// was recorded and the caller returns its own provider-specific
    /// error.
    pub(crate) async fn schedule(
        &mut self,
        diagnostics: &Span,
        attempt_ids: Ids,
        plan: Plan,
    ) -> Option<Duration> {
        let Plan {
            retryable,
            transient,
            hint,
            what,
            category,
            diag,
        } = plan;
        if !retryable {
            return None;
        }
        let delay =
            self.cfg
                .next_delay(self.attempt, transient, hint, self.started_at.elapsed())?;
        // `attempt` and the budget are read BEFORE the counter moves: the
        // note and the event name the try that is being retried, not the
        // one about to start.
        let n = self.attempt + 1;
        let budget = self.cfg.budget(transient);
        let secs = delay.as_secs_f64();
        match &what {
            What::SendTimeout(text) => {
                crate::note!("[retrying ({n}/{budget}) after {secs:.1}s: send timeout: {text}]")
            }
            What::Status { status, body } => {
                crate::note!("[retrying ({n}/{budget}) after {secs:.1}s: HTTP {status} {body}]")
            }
            What::Message(msg) => crate::note!("[retrying ({n}/{budget}) after {secs:.1}s: {msg}]"),
            What::StreamClosed => {
                crate::note!(
                    "[retrying ({n}/{budget}) after {secs:.1}s: stream closed before any data]"
                )
            }
        }
        crate::agent::worker_events::record_retry_wait(&category, diag, delay.as_secs(), n);
        crate::provider::timeline::retry_wait(
            self.label,
            diagnostics.id(),
            attempt_ids,
            delay,
            diag,
        )
        .await;
        self.tl_request.retry();
        self.attempt = n;
        Some(delay)
    }

    /// The request completed: mark the `ProviderRequest` span Ok, clear
    /// the timeline's retry marker when a retried try finally succeeded
    /// (design §2.2 rule 3) and close the `request` container.
    pub(crate) fn finish_ok(&mut self, diagnostics: &mut Span) {
        diagnostics.finish(true);
        if self.tl_request.try_ > 0 {
            tl::recovered(self.tl_request.req, self.tl_request.try_);
        }
        tl::request_completed(self.tl_request.req);
    }
}

/// One physical try's header phase: the `HttpHeaders` diagnostics span,
/// the timeline's `headers` span, and the instant the request went on the
/// wire. Both adapters run the same bookkeeping on them.
pub(crate) struct TryHeaders {
    diagnostics: Option<Span>,
    tl: Option<tl::SpanGuard>,
    started: Instant,
}

impl TryHeaders {
    /// Open the try's spans: the `HttpHeaders` child span (tagged with
    /// the try number) and the timeline's `headers` span, then start the
    /// per-try clock the header wait is measured from.
    pub(crate) fn begin(parent: &Span, label: Label, attempt: u32, attempt_ids: Ids) -> Self {
        let mut diagnostics = parent.child(crate::diagnostics::Metric::HttpHeaders, label);
        diagnostics.numbers().attempt = Some(u64::from(attempt));
        let tl = tl::span(Phase::Headers, attempt_ids);
        crate::stats::model_response::begin_try();
        Self {
            diagnostics: Some(diagnostics),
            tl: Some(tl),
            started: Instant::now(),
        }
    }

    /// The try lost its headers to the timeout: end the timeline span as
    /// timed out, then name the timeout on the diagnostics span (dropped
    /// here, its outcome left `Incomplete` exactly as before).
    pub(crate) fn on_timeout(&mut self, try_timeout: Duration) {
        if let Some(span) = self.tl.take() {
            span.end(
                Outcome::Timeout,
                Fields::failure(None, Some(super::Cause::NoHeaders)),
            );
        }
        if let Some(mut span) = self.diagnostics.take() {
            span.detail(|| {
                crate::diagnostics::Detail::default()
                    .reason(&crate::provider::no_headers_text(try_timeout))
            });
        }
    }

    /// `.send()` resolved: mark the `HttpHeaders` span done — status, and
    /// on a retry which try got its headers under which timeout — then
    /// drop it, and finally close the timeline's `headers` span by the
    /// send's outcome.
    pub(crate) fn finish(
        mut self,
        send_res: &Result<reqwest::Response, reqwest::Error>,
        try_timeout: Duration,
        attempt: u32,
        key: &str,
        base_url: &str,
    ) {
        if let Some(mut span) = self.diagnostics.take() {
            span.finish(send_res.is_ok());
            if let Ok(response) = send_res {
                span.numbers().status = Some(response.status().as_u16());
                if attempt > 0 {
                    // A retry got headers: which try, under which timeout.
                    span.detail(|| {
                        crate::diagnostics::Detail::default().reason(&format!(
                            "headers on try {attempt} (timeout {})",
                            crate::provider::no_headers_text(try_timeout)
                                .trim_start_matches(crate::provider::NO_HEADERS_PREFIX)
                        ))
                    });
                }
            }
            // Dropped here: the span's `Drop` is what records it.
        }
        if let Some(span) = self.tl.take() {
            match send_res {
                Ok(response) => {
                    crate::stats::model_response::note_headers(
                        self.started.elapsed().as_millis() as u64
                    );
                    span.end(
                        Outcome::Ok,
                        Fields {
                            status: Some(response.status().as_u16()),
                            ..Fields::default()
                        },
                    );
                }
                Err(e) => span.end(
                    Outcome::Error,
                    crate::provider::timeline::failure_fields(
                        None,
                        Diagnostic::from_transport(&crate::provider::request_error_detail(
                            e, key, base_url,
                        )),
                    ),
                ),
            }
        }
    }
}

/// A non-success response, read and classified the way both adapters do it.
pub(crate) struct StatusFailure {
    /// The status that decided the class.
    pub(crate) status: u16,
    /// The body as it arrived (capped) — what `http_diagnostic` sniffs for
    /// a structured "model unavailable" code.
    pub(crate) raw: String,
    /// The body as the adapter reports it: `extract`ed, then redacted.
    pub(crate) clean: String,
    pub(crate) retryable: bool,
    pub(crate) transient: bool,
    pub(crate) hint: Option<Duration>,
}

/// Read a non-success response body (capped), apply the adapter's own
/// message extraction, strip credentials, and classify the result against
/// the shared retry policy.
///
/// `extract` is the only part that differs: Anthropic shows the redacted
/// body as-is, the OpenAI adapter first pulls the message out of its JSON
/// envelope.
pub(crate) async fn read_status_failure(
    resp: reqwest::Response,
    cap: usize,
    key: &str,
    base_url: &str,
    extract: impl FnOnce(&str) -> String,
) -> StatusFailure {
    let status = resp.status().as_u16();
    let hint = super::retry::parse_retry_after(resp.headers());
    let raw = super::read_error_body(resp, cap).await;
    let clean = super::redact_diagnostic(&extract(&raw), key, base_url);
    StatusFailure {
        status,
        retryable: super::retry::is_retryable_status(status)
            || super::retry::is_retryable_message(&clean),
        transient: super::retry::is_transient_status(status)
            || super::retry::is_transient_message(&clean),
        hint,
        raw,
        clean,
    }
}

/// Where and how a provider's request is sent.
pub(crate) struct Endpoint<'a> {
    pub(crate) model: &'a str,
    pub(crate) api_key: &'a str,
    pub(crate) base_url: &'a str,
    pub(crate) retry: &'a RetryConfig,
    /// Base header wait; grows per header timeout (`Envelope::try_timeout`).
    pub(crate) header_timeout: Duration,
    /// Longest silence between body chunks; `None` waits forever.
    pub(crate) idle_timeout: Option<Duration>,
}

/// Why a request (or one try of it) failed — what [`Protocol::error`] words
/// in the provider's own error type. Texts arrive redacted.
pub(crate) enum Failure {
    /// No response headers within the try's timeout; carries the fixed
    /// `no_headers_text`.
    SendTimeout(String),
    /// Non-success HTTP status: the capped body as it arrived and as
    /// extracted + redacted.
    Status {
        status: u16,
        raw: String,
        clean: String,
    },
    /// `.send()` failed before any status.
    Send(reqwest::Error),
    /// The body stream broke or stalled (redacted message).
    Stream(String),
    /// The SSE parser failed for another reason (redacted message).
    Sse(String),
    /// A payload that is not this protocol's JSON and not a gateway error.
    /// Decoder-raised only.
    Json(serde_json::Error),
    /// A gateway-shaped error inside a 200 response. The decoder passes
    /// the raw message; the driver redacts it.
    Gateway(String),
    /// The protocol's own `error` event. Raw from the decoder, redacted by
    /// the driver.
    Api(String),
    /// The stream ended with no end marker; the fixed cut-off text.
    CutOff(String),
}

/// What a decoder made of one SSE payload.
pub(crate) enum Decoded {
    /// Keep reading.
    Continue,
    /// The reply is whole (`finish_reason` / `stop_reason`): mark the body
    /// complete and wait at most `FINISH_GRACE` for the trailer.
    Finished,
    /// The protocol's last event: mark complete and stop reading.
    End,
    /// An error payload. [`Failure::Gateway`] / [`Failure::Api`] retry while
    /// nothing was delivered; [`Failure::Json`] never does. No events may
    /// accompany it.
    Error(Failure),
}

/// One try's wire decoder: fresh per try, so no state leaks across retries.
pub(crate) trait Decoder {
    /// Decode one `data:` payload, pushing the events it yields to `out` in
    /// send order. The first payload that is not an error must yield the
    /// `Start` event: the driver treats the first delivered event as the
    /// point past which a retry would duplicate output.
    fn decode(&mut self, data: &str, out: &mut Vec<AgentEvent>) -> Decoded;
    /// The stream ended whole: flush what is still buffered into `out` and
    /// return the final usage.
    fn finish(&mut self, out: &mut Vec<AgentEvent>) -> Usage;
}

/// A provider's side of [`run`]: request, wording and wire decoder.
pub(crate) trait Protocol: Sync {
    type Decoder: Decoder + Send;
    type Error;

    fn label(&self) -> Label;
    fn endpoint(&self) -> Endpoint<'_>;
    /// The request for one try (built fresh each time).
    fn request(&self) -> reqwest::RequestBuilder;
    /// The message inside a non-success body; the default is the body.
    fn extract_error(&self, raw: &str) -> String {
        raw.to_string()
    }
    /// How a body-stream transport error reads inside the SSE error text.
    fn body_error(&self, e: reqwest::Error) -> String;
    fn decoder(&self) -> Self::Decoder;
    fn error(&self, failure: Failure) -> Self::Error;
}

/// A body-stream error already worded by [`Protocol::body_error`].
struct BodyError(String);

impl std::fmt::Display for BodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Run one logical provider request: retry on header timeouts, retryable
/// statuses, transport errors and mid-stream failures that arrive before an
/// event reached `tx`, and stream the decoded events to `tx`. `append`
/// disables retries (a prefix-append turn must not be re-sent).
pub(crate) async fn run<P: Protocol>(
    p: &P,
    append: bool,
    tx: &mpsc::Sender<AgentEvent>,
) -> Result<Usage, P::Error> {
    use crate::agent::worker_timeline::{self as tl, Ids, Phase};
    let ep = p.endpoint();
    let label = p.label();
    // Diagnostics: Error unless the success path below marks it Ok.
    let mut diagnostics_request = Span::new(crate::diagnostics::Metric::ProviderRequest, label);
    diagnostics_request.finish(false);
    diagnostics_request.detail(|| crate::diagnostics::Detail::default().model(ep.model));
    // Timeline: one `request` container per logical request, one `headers`
    // span per physical try (design §1.2). A no-op outside a worker.
    let mut retry = ep.retry.clone();
    if append {
        retry.max_attempts = 0;
        retry.transient_max_attempts = 0;
    }
    let mut env = Envelope::new(label, retry);
    let tl_turn = crate::agent::loop_::timeline_turn();
    let tl_request_span = tl::span(
        Phase::Request,
        env.tl_request.with(Ids::new().with_turn(tl_turn)),
    );
    let final_usage;

    'retry: loop {
        // Reqwest has no send timeout: a gateway that accepts the TCP
        // connection but never sends headers would hang `.send()` forever.
        // The wait for THIS try grows per header timeout (60 s → 120 s →
        // 180 s); the body gets an idle deadline instead, since a streaming
        // completion legitimately lasts minutes.
        let send_fut = p.request().send();
        let try_timeout = env.try_timeout(ep.header_timeout);
        let tl_attempt_ids = env.tl_request.with(Ids::new().with_turn(tl_turn));
        let mut headers =
            TryHeaders::begin(&diagnostics_request, label, env.attempt(), tl_attempt_ids);
        let send_res = match tokio::time::timeout(try_timeout, send_fut).await {
            Ok(res) => res,
            Err(_elapsed) => {
                headers.on_timeout(try_timeout);
                // The next try waits longer; counted whether or not the
                // budget allows that next try.
                env.note_header_timeout();
                let text = super::no_headers_text(try_timeout);
                if env
                    .schedule(
                        &diagnostics_request,
                        tl_attempt_ids,
                        Plan::send_timeout(text.clone()),
                    )
                    .await
                    .is_some()
                {
                    continue 'retry;
                }
                return Err(p.error(Failure::SendTimeout(text)));
            }
        };
        // Both header spans close here: the diagnostics one records the
        // status and, on a retry, which try got headers under which
        // timeout; the timeline one by the send's outcome.
        headers.finish(
            &send_res,
            try_timeout,
            env.attempt(),
            ep.api_key,
            ep.base_url,
        );
        let resp = match send_res {
            Ok(resp) if resp.status().is_success() => resp,
            Ok(resp) => {
                let f = read_status_failure(
                    resp,
                    super::ERROR_BODY_CAP,
                    ep.api_key,
                    ep.base_url,
                    |raw| p.extract_error(raw),
                )
                .await;
                if env
                    .schedule(&diagnostics_request, tl_attempt_ids, Plan::status(&f))
                    .await
                    .is_some()
                {
                    continue 'retry;
                }
                // `retryable` above saw the full body; only the
                // user-facing string is flattened, by the adapter.
                return Err(p.error(Failure::Status {
                    status: f.status,
                    raw: f.raw,
                    clean: f.clean,
                }));
            }
            Err(e) => {
                if env
                    .schedule(
                        &diagnostics_request,
                        tl_attempt_ids,
                        Plan::transport(&e, ep.api_key, ep.base_url),
                    )
                    .await
                    .is_some()
                {
                    continue 'retry;
                }
                return Err(p.error(Failure::Send(e)));
            }
        };

        // Headers arrived; the header wait no longer applies. The body gets
        // an idle deadline between raw chunks (heartbeats count).
        let (byte_stream, tl_body) = super::sse::timeline_body(
            super::sse::with_idle_timeout(
                super::sse::observed_bytes(
                    resp.bytes_stream()
                        .map(|r| r.map_err(|e| BodyError(p.body_error(e.without_url())))),
                    label,
                    diagnostics_request.id(),
                ),
                ep.idle_timeout,
            ),
            super::sse::body_span(tl_attempt_ids),
        );
        let mut stream = SseStream::with_max_event(byte_stream, super::sse::MAX_EVENT_BYTES);

        let mut decoder = p.decoder();
        let mut out: Vec<AgentEvent> = Vec::new();
        // An event reached `tx`: past here a retry would duplicate output.
        let mut started = false;
        // The reply is whole: a late stream error cannot fail it.
        let mut finished = false;
        // Set at the first finish marker: wait at most FINISH_GRACE more
        // for the trailer and EOF / `[DONE]`.
        let mut finish_deadline: Option<tokio::time::Instant> = None;

        loop {
            let next = match finish_deadline {
                Some(deadline) => match tokio::time::timeout_at(deadline, stream.next()).await {
                    Ok(next) => next,
                    Err(_) => {
                        crate::diagnostics::emit(
                            crate::diagnostics::Metric::FinishGraceExpired,
                            label,
                            Default::default(),
                        );
                        break;
                    }
                },
                None => stream.next().await,
            };
            let Some(event) = next else { break };
            let ev = match event {
                Ok(ev) => ev,
                // The reply is already complete: a gateway that never
                // closes, or a late stream error, cannot fail it.
                Err(_) if finished => break,
                Err(e) => {
                    let msg = super::redact_diagnostic(&e.to_string(), ep.api_key, ep.base_url);
                    tl_body.fail();
                    if !matches!(e, SseError::Stream(_)) {
                        return Err(p.error(Failure::Sse(msg)));
                    }
                    // Cut or stalled before anything reached `tx`: retry
                    // like a failed send.
                    if !started
                        && env
                            .schedule(
                                &diagnostics_request,
                                tl_attempt_ids,
                                Plan::message(&msg, Diagnostic::from_transport(&msg)),
                            )
                            .await
                            .is_some()
                    {
                        continue 'retry;
                    }
                    return Err(p.error(Failure::Stream(msg)));
                }
            };
            out.clear();
            let step = decoder.decode(&ev.data, &mut out);
            if let Decoded::Error(failure) = step {
                tl_body.fail();
                let (msg, gateway) = match failure {
                    Failure::Gateway(m) => (m, true),
                    Failure::Api(m) => (m, false),
                    other => return Err(p.error(other)),
                };
                let msg = super::redact_diagnostic(&msg, ep.api_key, ep.base_url);
                // Retryable error BEFORE anything went to `tx` → back to
                // the top of 'retry.
                if !started
                    && env
                        .schedule(
                            &diagnostics_request,
                            tl_attempt_ids,
                            Plan::message(&msg, Diagnostic::default()),
                        )
                        .await
                        .is_some()
                {
                    continue 'retry;
                }
                return Err(p.error(if gateway {
                    Failure::Gateway(msg)
                } else {
                    Failure::Api(msg)
                }));
            }
            if matches!(step, Decoded::Finished | Decoded::End) {
                finished = true;
                tl_body.complete();
                if matches!(step, Decoded::Finished) {
                    finish_deadline.get_or_insert_with(|| {
                        tokio::time::Instant::now() + super::sse::FINISH_GRACE
                    });
                }
            }
            for event in out.drain(..) {
                started = true;
                let _ = tx.send(event).await;
            }
            if matches!(step, Decoded::End) {
                // The protocol's last event: stop instead of waiting for
                // the server to close the connection.
                break;
            }
        }

        // The read loop is over (end marker, the grace after the finish
        // marker, `[DONE]` or EOF): close the body span by the same
        // completeness rule as below, instead of leaving the dropped stream
        // to record `cancelled`.
        tl_body.finish(finished || stream.saw_done());
        // Closed with neither a finish marker nor `[DONE]`: the connection
        // was cut mid-reply. Nothing reached the caller yet → retry like
        // any transport failure; otherwise say so instead of passing the
        // fragment off as a complete reply.
        if !finished && !stream.saw_done() {
            if !started
                && env
                    .schedule(&diagnostics_request, tl_attempt_ids, Plan::stream_closed())
                    .await
                    .is_some()
            {
                continue 'retry;
            }
            return Err(p.error(Failure::CutOff(super::cut_off_error(env.elapsed()))));
        }
        let usage = decoder.finish(&mut out);
        for event in out.drain(..) {
            let _ = tx.send(event).await;
        }
        final_usage = usage;
        break 'retry;
    }
    // The request completed: clear its retry marker immediately when a
    // retried try finally succeeded (design §2.2 rule 3) and close the
    // container span.
    env.finish_ok(&mut diagnostics_request);
    tl_request_span.end(tl::Outcome::Ok, tl::Fields::usage(&final_usage));
    Ok(final_usage)
}
