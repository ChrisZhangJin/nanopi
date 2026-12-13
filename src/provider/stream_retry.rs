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

use std::time::{Duration, Instant};

use super::retry::RetryConfig;
use super::Diagnostic;
use crate::agent::worker_timeline::{self as tl, Fields, Ids, Outcome, Phase, RequestIds};
use crate::diagnostics::{Label, Span};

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
