//! HTTP retry policy for LLM provider calls.
//!
//! Modeled after PI's `retryProviderRequest` (see
//! `pi/packages/ai/src/utils/provider-retry.ts`) with the same three
//! moving parts: retryable-error detection, `Retry-After` header
//! parsing, and exponential-backoff-with-jitter delay computation.
//!
//! Only the OPEN of the SSE stream is retried — once the stream is
//! producing events, retries become "did I already stream half a
//! response?" and require buffering. That's a v0.7 problem.

use std::time::Duration;

use reqwest::header::HeaderMap;

/// Retry knobs. All configurable via `[retry]` in config.toml (v0.7);
/// for now these are the defaults everyone gets.
#[derive(Debug, Clone)]
pub struct RetryConfig {
    /// Max number of retries AFTER the initial attempt. `3` means up to
    /// 4 total requests (1 original + 3 retries).
    pub max_attempts: u32,
    /// Base for exponential backoff. Delay = base * 2^attempt.
    pub base_delay: Duration,
    /// Cap for a single delay. Server-suggested Retry-After beyond this
    /// aborts the retry loop.
    pub max_delay: Duration,
    /// Jitter fraction: delay is multiplied by (1 - rand*jitter).
    /// 0.25 = up to 25% earlier than the raw exponential value.
    pub jitter: f64,
    /// Longer retry budget for *transient* outages (send timeout,
    /// connection reset, 5xx, 429, "overloaded"): these usually clear
    /// within a minute or two, and giving up kills the whole agent.
    pub transient_max_attempts: u32,
    /// Cap for a single exponential delay on a transient error.
    pub transient_max_delay: Duration,
    /// Cap for a server-suggested `Retry-After` on a transient error.
    pub transient_max_hint: Duration,
    /// Total wall-time budget per request (all attempts + sleeps). No
    /// retry is scheduled whose backoff would end past this; a try already
    /// started is never cut by it. Sized for the escalating header wait
    /// (`provider::header_timeout_for`: 60 + 120 + 180 s of header waits
    /// alone is 360 s), so a queueing gateway still gets 4 tries.
    pub max_total: Duration,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_delay: Duration::from_secs(2),
            max_delay: Duration::from_secs(60),
            jitter: 0.25,
            transient_max_attempts: 6,
            transient_max_delay: Duration::from_secs(30),
            transient_max_hint: Duration::from_secs(60),
            max_total: Duration::from_secs(600),
        }
    }
}

impl RetryConfig {
    /// Retry budget for an error of this class.
    pub fn budget(&self, transient: bool) -> u32 {
        if transient {
            self.transient_max_attempts.max(self.max_attempts)
        } else {
            self.max_attempts
        }
    }

    /// Delay before retry `attempt` (0-indexed). Transient errors back
    /// off exponentially capped at `transient_max_delay`, honouring a
    /// `Retry-After` hint up to `transient_max_hint`; other errors use
    /// the classic `compute_delay`.
    pub fn delay_for(
        &self,
        attempt: u32,
        transient: bool,
        server_hint: Option<Duration>,
        now_rand: f64,
    ) -> Duration {
        if !transient {
            return compute_delay(attempt, self, server_hint, now_rand);
        }
        if let Some(h) = server_hint {
            return h.min(self.transient_max_hint);
        }
        let capped = RetryConfig {
            max_delay: self.transient_max_delay,
            ..self.clone()
        };
        compute_delay(attempt, &capped, None, now_rand)
    }

    /// Should retry `attempt` (0-indexed count of retries already made)
    /// happen, given the time already spent and the planned delay?
    pub fn should_retry(
        &self,
        attempt: u32,
        transient: bool,
        elapsed: Duration,
        delay: Duration,
    ) -> bool {
        attempt < self.budget(transient) && elapsed.saturating_add(delay) <= self.max_total
    }

    /// `Some(delay)` when another retry is allowed, else `None`.
    pub fn next_delay(
        &self,
        attempt: u32,
        transient: bool,
        server_hint: Option<Duration>,
        elapsed: Duration,
    ) -> Option<Duration> {
        let d = self.delay_for(attempt, transient, server_hint, rand01());
        self.should_retry(attempt, transient, elapsed, d)
            .then_some(d)
    }
}

/// Transient outage classes that earn the longer retry budget: 429 and
/// every 5xx (incl. Anthropic's 529 "overloaded").
pub fn is_transient_status(status: u16) -> bool {
    matches!(status, 429 | 500..=599)
}

/// Transient outage messages: send timeouts, connection resets/refusals,
/// overload / rate-limit / 5xx wording. Billing / quota errors are never
/// transient.
pub fn is_transient_message(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    for bad in [
        "insufficient_quota",
        "out of budget",
        "quota exceeded",
        "billing",
    ] {
        if m.contains(bad) {
            return false;
        }
    }
    [
        "send timeout",
        "timed out",
        "timeout",
        "connection reset",
        "connection refused",
        "connection lost",
        "connection closed",
        "socket hang up",
        "reset before headers",
        "stream ended before",
        "stream closed before",
        "overloaded",
        "rate limit",
        "rate_limit",
        "too many requests",
        "service unavailable",
        "service_unavailable",
        "bad gateway",
        "gateway timeout",
        "internal server error",
    ]
    .iter()
    .any(|p| m.contains(p))
}

/// Does this HTTP status warrant a retry? Mirrors PI's list.
///  408 Request Timeout, 409 Conflict, 429 Rate Limited, 5xx Server errors.
pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 409 | 429 | 500..=599)
}

/// Does this transport / stream error message look retryable? These
/// patterns are the ones PI's `RETRYABLE_PROVIDER_ERROR_PATTERN` lists,
/// trimmed to what actually appears in reqwest / SSE stack traces.
pub fn is_retryable_message(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    // Non-retryable "you're out of money" errors trump retryable ones.
    for bad in [
        "insufficient_quota",
        "out of budget",
        "quota exceeded",
        "billing",
    ] {
        if m.contains(bad) {
            return false;
        }
    }
    for pat in [
        "overloaded",
        "rate limit",
        "rate_limit",
        "service unavailable",
        "service_unavailable",
        "try your request again",
        "please retry",
        "you can retry",
        "queue_timeout",
        "queue timeout",
        // Some gateways return a transient "OAuth access token has
        // expired. Re-authenticate to continue." on the first request
        // after cold-start / pool churn; the SECOND request works. Try
        // 2-3 more times with backoff before giving up.
        "oauth access token has expired",
        "re-authenticate to continue",
        // Stream / socket death
        "socket hang up",
        "connection reset",
        "connection lost",
        "reset before headers",
        "stream ended before",
        "ended without",
        "http2 request did not get a response",
        // DNS / connect
        "enotfound",
        "eai_again",
        "getaddrinfo",
        "connection refused",
        "timed out",
        "timeout",
    ] {
        if m.contains(pat) {
            return true;
        }
    }
    false
}

/// Extract a suggested delay from `Retry-After` / `Retry-After-Ms`
/// headers. Anthropic uses `retry-after` (seconds); some proxies expose
/// `retry-after-ms` (milliseconds). Returns None if unset or unparseable.
pub fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    if let Some(v) = headers.get("retry-after-ms") {
        if let Ok(s) = v.to_str() {
            if let Ok(ms) = s.parse::<u64>() {
                return Some(Duration::from_millis(ms));
            }
        }
    }
    if let Some(v) = headers.get("retry-after") {
        if let Ok(s) = v.to_str() {
            if let Ok(secs) = s.parse::<u64>() {
                return Some(Duration::from_secs(secs));
            }
        }
    }
    None
}

/// Cheap 0..1 pseudo-random from the current nanosecond of the clock.
/// Good enough for retry jitter — we don't need cryptographic entropy.
/// Lives here so every provider that reaches for `compute_delay` can also
/// grab a jitter source without duplicating the same 4 lines.
pub(crate) fn rand01() -> f64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    (now.subsec_nanos() as f64) / 1_000_000_000.0
}

/// Truncate a string to at most `n` characters, appending `…` when cut.
/// Used by retry logging to keep noisy gateway error bodies from wrapping.
pub(crate) use crate::util::text::clip as truncate;

/// Flatten a gateway error body into one printable line, capped at `n`
/// characters.
///
/// Gateways answer with multi-line HTML — an nginx/openresty 404 page
/// is six lines of tag soup — and the TUI redraws over its own lines
/// while the spinner runs, so a multi-line body gets shredded on the
/// way to the terminal: the user sees `<html>\nFound</h1></center>t
/// Found</title></head>` and none of the status code that actually
/// mattered. Strip the tags, collapse the whitespace, cut it short.
pub(crate) fn flatten_error_body(s: &str, n: usize) -> String {
    let text = if looks_like_html(s) {
        strip_tags(s)
    } else {
        s.to_string()
    };
    truncate(&crate::util::text::collapse_ws(&text), n)
}

/// Cheap sniff — enough to catch the error pages gateways actually
/// serve. A JSON or plain-text body must not match, or we'd eat the
/// `<` in a legitimate error message.
fn looks_like_html(s: &str) -> bool {
    let head: String = s
        .trim_start()
        .chars()
        .take(200)
        .collect::<String>()
        .to_ascii_lowercase();
    head.starts_with("<!doctype html") || head.starts_with("<html") || head.contains("<html>")
}

/// Drop everything between `<` and `>`. Unclosed `<` swallows the rest,
/// which is the right call for a truncated error page.
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

/// Compute the delay for attempt `n` (0-indexed): exponential base *
/// 2^n, then jitter (subtract up to `jitter` fraction), then cap.
/// A server-provided `Retry-After` always wins (still capped by
/// `max_delay`).
pub fn compute_delay(
    attempt: u32,
    cfg: &RetryConfig,
    server_hint: Option<Duration>,
    now_rand: f64, // 0.0..1.0; parameter so tests can inject
) -> Duration {
    let hint = server_hint.map(|d| d.min(cfg.max_delay));
    if let Some(d) = hint {
        return d;
    }
    // exponential (saturating to avoid overflow on high attempts)
    let mul = 1u64 << attempt.min(20) as u64;
    let raw = cfg.base_delay.saturating_mul(mul as u32);
    // apply jitter: multiply by (1 - now_rand * jitter)
    let factor = 1.0 - now_rand.clamp(0.0, 1.0) * cfg.jitter;
    let jittered = Duration::from_secs_f64((raw.as_secs_f64() * factor).max(0.0));
    jittered.min(cfg.max_delay)
}

/// Fixed diagnostic category for an HTTP status. Never includes the body.
pub(crate) fn status_category(status: u16) -> &'static str {
    match status {
        429 => "rate limited",
        500..=599 => "provider service error",
        402 => "payment required",
        401 | 403 => "authentication failed",
        _ => "other",
    }
}

#[cfg(test)]
mod tests;
