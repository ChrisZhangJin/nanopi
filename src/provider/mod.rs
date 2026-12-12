//! LLM provider adapters — OpenAI-compatible + Anthropic-native.

pub mod anthropic;
pub mod balance;
#[cfg(test)]
mod diag_tests;
pub(crate) mod health;
pub(crate) mod latency;
pub mod openai;
pub(crate) mod probe;
pub mod retry;
pub mod sse;
pub(crate) mod stream_retry;
pub mod think_tags;
pub(crate) mod timeline;

use crate::agent::loop_::Provider;

/// Base wait for response headers on the FIRST try of a request (both
/// adapters); later tries wait longer (`header_timeout_for`). The watchdog's
/// default `headers_slow` threshold is derived from it
/// (`config::WatchdogConfig`), so the rule fires before any try is cut.
pub const HEADER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Largest multiple of the base header timeout a retry may wait.
pub const HEADER_TIMEOUT_MAX_FACTOR: u32 = 3;

/// Header wait for try `attempt` (0-based) of one request: the base, then
/// base × (attempt + 1), capped at base × `HEADER_TIMEOUT_MAX_FACTOR`
/// (60 s → 120 s → 180 s → 180 s …). Gateways that queue a request for
/// 60–90 s answer a longer try instead of being cut at the same deadline
/// every time.
pub fn header_timeout_for(base: std::time::Duration, attempt: u32) -> std::time::Duration {
    base.saturating_mul(attempt.saturating_add(1).min(HEADER_TIMEOUT_MAX_FACTOR))
}

/// Error/category text for a header timeout of `timeout`, e.g. `no response
/// headers after 120s` (whole seconds) or `... after 250ms` (test bases).
pub fn no_headers_text(timeout: std::time::Duration) -> String {
    if timeout.as_millis() >= 1000 && timeout.subsec_millis() == 0 {
        format!("{NO_HEADERS_PREFIX}{}s", timeout.as_secs())
    } else {
        format!("{NO_HEADERS_PREFIX}{}ms", timeout.as_millis())
    }
}

/// Fixed prefix of every header-timeout message; classification keys on it.
pub(crate) const NO_HEADERS_PREFIX: &str = "no response headers after ";

/// Most bytes of a non-success HTTP response body either adapter reads.
/// The text only feeds retry matching and a flattened diagnostic, so a
/// gateway's multi-megabyte (or endless) error page is cut here instead
/// of being buffered whole.
pub(crate) const ERROR_BODY_CAP: usize = 64 * 1024;

/// Read at most `cap` bytes of an error response body, lossily decoded.
/// Reading stops at the cap (the rest is never pulled off the wire); a
/// transport error mid-body keeps what arrived so far. Mirrors
/// `mcp::http::read_capped`.
pub(crate) async fn read_error_body(resp: reqwest::Response, cap: usize) -> String {
    use futures_util::StreamExt;
    let mut stream = resp.bytes_stream();
    let mut out: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else { break };
        let room = cap - out.len();
        if chunk.len() >= room {
            out.extend_from_slice(&chunk[..room]);
            break;
        }
        out.extend_from_slice(&chunk);
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Extract a human-readable error message from any SSE event body that
/// looks like an error but doesn't match the adapter's own wire shape.
/// Shared by both adapters.
///
/// Real gateways this catches:
/// - LiteLLM-style: `{"error":"Claude API error","status":401,"details":"..."}`
/// - Bare Anthropic/OpenAI-like: `{"error":{"message":"..."}}`
/// - Wrapped inside a `details` field that itself carries the real
///   Anthropic error payload as a JSON-encoded string.
///
/// Returns `None` if nothing error-shaped is present — the Anthropic
/// caller silently skips non-error unknown events (heartbeats, etc.).
pub(crate) fn extract_gateway_error(v: &serde_json::Value) -> Option<String> {
    let err = v.get("error")?;

    // `error` as object with `message` — Anthropic's own shape.
    if let Some(msg) = err.get("message").and_then(|m| m.as_str()) {
        return Some(msg.to_string());
    }

    // `error` as bare string — LiteLLM-style wrapper.
    if let Some(s) = err.as_str() {
        let mut msg = s.to_string();
        if let Some(status) = v.get("status").and_then(|s| s.as_u64()) {
            msg = format!("{msg} (status {status})");
        }
        // If `details` is itself a JSON string carrying the real
        // Anthropic error, pull the inner message out.
        if let Some(d) = v.get("details").and_then(|d| d.as_str()) {
            if let Ok(inner) = serde_json::from_str::<serde_json::Value>(d) {
                if let Some(inner_msg) = inner
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                {
                    msg = format!("{msg}: {inner_msg}");
                } else {
                    msg = format!("{msg}: {d}");
                }
            } else {
                msg = format!("{msg}: {d}");
            }
        }
        return Some(msg);
    }

    None
}

/// Provider failures eligible for worker failover, serialized in print-mode JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    RateLimit,
    Server,
    Auth,
    Billing,
    Connect,
    Network,
    ModelUnavailable,
    #[serde(other)]
    Other,
}

impl ErrorKind {
    /// The Provider trait still returns a display string. Only inspect the
    /// adapter-owned prefix, never text from an HTTP error response body.
    pub(crate) fn classify(error: &str) -> Self {
        for prefix in ["provider returned status ", "HTTP "] {
            if let Some((status, body)) = error.strip_prefix(prefix).and_then(|s| s.split_once(':')) {
                return match status.parse::<u16>() {
                    Ok(402) => Self::Billing,
                    Ok(400 | 403 | 404 | 503) if body.starts_with(" [model unavailable]") => Self::ModelUnavailable,
                    Ok(429) => Self::RateLimit,
                    Ok(401 | 403) => Self::Auth,
                    Ok(500..=599) => Self::Server,
                    _ => Self::Other,
                };
            }
        }
        if error.starts_with("provider connection failed: ") {
            return Self::Connect;
        }
        if error.starts_with("provider transport failed: ")
            || error.starts_with("the response stream was closed after ")
        {
            Self::Network
        } else {
            Self::Other
        }
    }
}

/// Fixed set of network/adapter causes that are safe to persist and show.
/// A cause is *recognised* from the adapter's own error text by keyword; the
/// text itself is never kept (it can carry hosts, URLs, IPs or echoed keys),
/// so a `Cause` is a category the UI labels as such, not the raw message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    NoHeaders,
    StreamClosed,
    ConnectionRefused,
    ConnectionReset,
    Dns,
    Timeout,
    Tls,
    UnexpectedEof,
    ConnectFailed,
    TransportFailed,
}

impl Cause {
    pub(crate) fn label(self) -> &'static str {
        match self {
            // The timeout differs per try; the cause alone does not know it.
            Self::NoHeaders => "no response headers before the timeout",
            Self::StreamClosed => "response stream closed before end marker",
            Self::ConnectionRefused => "connection refused",
            Self::ConnectionReset => "connection reset",
            Self::Dns => "DNS lookup failed",
            Self::Timeout => "timed out",
            Self::Tls => "TLS/certificate error",
            Self::UnexpectedEof => "unexpected end of stream",
            Self::ConnectFailed => "connection failed",
            Self::TransportFailed => "transport error",
        }
    }
}

/// What can safely be said about the upstream failure: an HTTP status
/// (digits taken from the adapter's own prefix, never from a body) and/or a
/// recognised network cause. Never holds provider text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Diagnostic {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
}

impl Diagnostic {
    pub(crate) fn is_empty(&self) -> bool {
        self.status.is_none() && self.cause.is_none()
    }

    pub(crate) fn from_status(status: u16) -> Self {
        Self { status: Some(status).filter(|s| (100..=599).contains(s)), cause: None }
    }

    /// Recognise a cause in a local transport/connect error message.
    pub(crate) fn from_transport(msg: &str) -> Self {
        Self { status: None, cause: Some(Cause::from_transport_text(msg)) }
    }

    /// Diagnose an adapter error string by its adapter-owned prefix only.
    /// Response bodies are never scanned: only the status digits after
    /// `HTTP ` / `provider returned status ` are read.
    pub(crate) fn from_error(error: &str) -> Self {
        // `AgentError::Provider` displays as "provider error: <adapter text>".
        let error = error.strip_prefix("provider error: ").unwrap_or(error);
        for prefix in ["provider returned status ", "HTTP "] {
            if let Some((status, _)) = error.strip_prefix(prefix).and_then(|s| s.split_once(':')) {
                return status.parse::<u16>().map(Self::from_status).unwrap_or_default();
            }
        }
        if error.starts_with("the response stream was closed after ") {
            return Self { status: None, cause: Some(Cause::StreamClosed) };
        }
        if error.contains(NO_HEADERS_PREFIX) && error.starts_with("provider transport failed: ") {
            return Self { status: None, cause: Some(Cause::NoHeaders) };
        }
        if let Some(rest) = error.strip_prefix("provider connection failed: ") {
            let c = Cause::from_transport_text(rest);
            return Self { status: None, cause: Some(if c == Cause::TransportFailed { Cause::ConnectFailed } else { c }) };
        }
        if let Some(rest) = error.strip_prefix("provider transport failed: ") {
            return Self::from_transport(rest);
        }
        Self::default()
    }

    /// One honest line. It names what was kept and says what was left out,
    /// so a reader cannot mistake it for the provider's own message.
    pub(crate) fn text(&self) -> String {
        match (self.status, self.cause) {
            (Some(s), _) => format!("HTTP {s} (response body omitted)"),
            (None, Some(c)) => format!("{} (raw error text omitted)", c.label()),
            (None, None) => String::new(),
        }
    }
}

impl Cause {
    fn from_transport_text(msg: &str) -> Self {
        let l = msg.to_ascii_lowercase();
        let has = |w: &str| l.contains(w);
        if has(NO_HEADERS_PREFIX) { Self::NoHeaders }
        // Body went silent after headers (`sse::with_idle_timeout`).
        else if has("stream idle timeout") { Self::Timeout }
        else if has("connection refused") { Self::ConnectionRefused }
        else if has("connection reset") || has("broken pipe") { Self::ConnectionReset }
        else if has("dns") || has("failed to lookup") || has("name or service not known") || has("no such host") { Self::Dns }
        else if has("certificate") || has("tls") || has("ssl") || has("handshake") { Self::Tls }
        else if has("timed out") || has("timeout") || has("deadline") { Self::Timeout }
        else if has("unexpected eof") || has("end of file") || has("incomplete message") || has("connection closed") { Self::UnexpectedEof }
        else { Self::TransportFailed }
    }
}

// Do not treat a generic 404 (wrong route) or arbitrary prose as evidence
// that a model is down. Check only known structured provider error codes.
pub(super) fn explicit_model_error(body: &str) -> bool {
    let Ok(body) = serde_json::from_str::<serde_json::Value>(body.trim()) else { return false };
    let error = &body["error"];
    ["code", "type"].into_iter().any(|key| matches!(error[key].as_str(),
        Some("model_not_found" | "model_unavailable" | "model_not_available")))
}

/// Last-line scrub for provider text that is about to be shown to a user:
/// every URL token (credentials, hosts, query strings) becomes `[url]`, then
/// authorization headers, bearer values and high-entropy runs are masked.
/// Applied on top of the exact key/base-URL replacement, which only knows
/// the two literals it was given. Best effort by nature: unknown secret
/// shapes, paths and user data echoed by the provider can still pass. Its
/// output is not a guarantee of safety: `detailed` diagnostics persist it
/// to local files, which must be reviewed before sharing.
pub(crate) fn scrub_error_text(text: &str) -> String {
    let no_urls = text.split(' ').map(|w| match w.find("://") {
        Some(i) => {
            // Keep any leading punctuation/quote that is not part of the scheme.
            let start = w[..i].rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))).map_or(0, |p| p + 1);
            let end = w[i..].find(['"', '\'', ')', '>', ',']).map_or(w.len(), |e| i + e);
            format!("{}[url]{}", &w[..start], &w[end..])
        }
        None => w.to_string(),
    }).collect::<Vec<_>>().join(" ");
    crate::mode::agents_strip::redact(&no_urls)
}

fn http_diagnostic(status: u16, raw: &str, redacted: &str) -> String {
    let text = scrub_error_text(&retry::flatten_error_body(redacted, 300));
    if matches!(status, 400 | 403 | 404 | 503) && explicit_model_error(raw) {
        format!("[model unavailable] {text}")
    } else if text.starts_with("[model unavailable]") {
        // This marker belongs to the adapter, not the provider response.
        format!("response: {text}")
    } else {
        text
    }
}

/// Wire-protocol kind. Determines which Provider impl talks to
/// `base_url`. Parsed from `api_kind` in config / `--api-kind` CLI
/// flag; unrecognized inputs collapse to `Openai` (the default).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiKind {
    /// OpenAI's chat/completions API — endpoint suffix
    /// `/chat/completions`, works for OpenAI itself plus every
    /// gateway (oneapi, newapi, litellm, DeepSeek, Groq, …) that
    /// exposes the OpenAI-compat surface.
    Openai,
    /// Anthropic's native messages API — endpoint suffix
    /// `/v1/messages`. Use for Anthropic direct or a proxy that
    /// speaks the Anthropic protocol natively.
    Anthropic,
}

impl ApiKind {
    /// Best-effort parse from a config string. `None` and unknown
    /// values → `Openai` so an empty config stays working.
    pub fn from_config(s: Option<&str>) -> Self {
        Self::from_config_opt(s).unwrap_or(ApiKind::Openai)
    }

    /// Like `from_config`, but preserves "the user didn't say" as
    /// `None` instead of collapsing it to `Openai`.
    ///
    /// That distinction is load-bearing: `build` only lets a vendor
    /// override the wire protocol when the user was silent. Absent it,
    /// an explicit `api_kind = "anthropic"` was indistinguishable from
    /// the default and got discarded by the vendor sniff — which is how
    /// `base_url = ".../anthropic"` ended up POSTing to
    /// `.../anthropic/chat/completions` and 404ing.
    ///
    /// Unknown strings are *not* explicit (they're typos), so they also
    /// yield `None` and fall through to the vendor.
    pub fn from_config_opt(s: Option<&str>) -> Option<Self> {
        match s.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("anthropic") | Some("claude") => Some(ApiKind::Anthropic),
            Some("openai") | Some("gpt") => Some(ApiKind::Openai),
            _ => None,
        }
    }
}

/// Resolve the wire protocol a request will actually use.
///
/// Precedence: an explicit `api_kind` (config or `--api-kind`) wins
/// outright; otherwise the vendor picks, given the base_url; with no
/// vendor at all we default to OpenAI-compat.
///
/// Exposed separately from `build` so the startup banner can announce
/// the protocol we're *really* about to speak rather than the one the
/// config asked for.
/// The error for a response stream that ended before the model
/// finished: the connection was closed (by the server, a gateway or a
/// proxy) without the protocol's end marker. Treating that as a normal
/// end used to make a long reasoning pass just stop, with no answer and
/// no error, so the turn looked finished when it had been cut off.
pub(crate) fn cut_off_error(elapsed: std::time::Duration) -> String {
    format!(
        "the response stream was closed after {}s before the model finished \
         (no end-of-response marker) — the reply was cut off, likely by the \
         server, a gateway or a proxy timeout. Say \"continue\" to resume.",
        elapsed.as_secs()
    )
}

pub fn effective_kind(
    configured: Option<ApiKind>,
    vendor: Option<&dyn crate::vendor::Vendor>,
    base_url: &str,
) -> ApiKind {
    match (configured, vendor) {
        (Some(k), _) => k,
        (None, Some(v)) => v.transport_for(base_url),
        (None, None) => ApiKind::Openai,
    }
}

/// Whether requests for `model` carry Claude prompt-cache breakpoints
/// (docs/design/claude-prompt-cache.md §4.2): the account's
/// `prompt_cache` when set, otherwise on exactly for Claude models
/// (`claude-*` after dropping routing prefixes such as
/// `office/anthropic/`). Other models get none: they cache prefixes on
/// their own and may reject the unknown field.
pub fn prompt_cache_enabled(model: &str, account_override: Option<bool>) -> bool {
    account_override.unwrap_or_else(|| {
        crate::agent::thinking::normalize_model_id(model).starts_with("claude-")
    })
}

/// The `{"type":"ephemeral"}` marker placed on each cache breakpoint.
pub(crate) fn cache_marker() -> serde_json::Value {
    serde_json::json!({"type": "ephemeral"})
}

/// Build a Provider trait object for the given wire kind. Callers
/// hand the returned Box straight to Agent.provider.
///
/// v0.9.3: `vendor` (from `crate::vendor::pick_vendor`) governs
/// thinking-block / reasoning_effort emission. Pass `None` for the
/// legacy behavior (Anthropic emits its own thinking; OpenAI omits
/// reasoning params).
///
/// `kind` is `None` when neither config nor CLI named a protocol — only
/// then does the vendor get to choose the transport (that's what keeps
/// MinimaxVendor's Anthropic-only gateway working out of the box, while
/// still honoring an explicit `api_kind`).
/// `inline_think_tags` is `Config::inline_think_tags` — the escape hatch
/// for the inline `<think>…</think>` splitter (`provider::think_tags`),
/// which is on by default for every OpenAI-wire vendor. `None` leaves
/// the default on; `Some(_)` is final. `prompt_cache` is the account's
/// override for `prompt_cache_enabled` (`None` = by model). Only meaningful for the
/// OpenAI-compat transport; ignored for Anthropic (which already gets
/// reasoning via its own `thinking` block).
pub fn build(
    kind: Option<ApiKind>,
    base_url: &str,
    api_key: &str,
    model: &str,
    vendor: Option<Box<dyn crate::vendor::Vendor>>,
    inline_think_tags: Option<bool>,
    prompt_cache: Option<bool>,
) -> Box<dyn Provider> {
    // Every provider is wrapped, so each request path (turns, compaction,
    // goal checks, summaries, Dream) applies the memory disclosure check.
    Box::new(crate::memory::DisclosureGuard {
        inner: build_unguarded(kind, base_url, api_key, model, vendor, inline_think_tags, prompt_cache, None),
        endpoint: base_url.to_string(),
    })
}

/// Strip credential and endpoint literals before shortening a provider
/// diagnostic, so truncation cannot disclose the start of a credential.
pub(crate) fn redact_diagnostic(text: &str, key: &str, base_url: &str) -> String {
    crate::util::redact::mask(text, [key, base_url.trim_end_matches('/')], "[redacted]")
}

/// A reqwest error plus its `source()` chain ("error sending request:
/// client error (Connect): tcp connect error: Connection refused"), so a
/// failed request says why. Redacted like `redact_diagnostic`.
pub(crate) fn request_error_detail(e: &reqwest::Error, key: &str, base_url: &str) -> String {
    let mut parts = vec![e.to_string()];
    let mut source = std::error::Error::source(e);
    while let Some(cause) = source {
        let text = cause.to_string();
        if !parts.last().is_some_and(|last| last.contains(&text)) { parts.push(text); }
        source = cause.source();
    }
    scrub_error_text(&redact_diagnostic(&parts.join(": "), key, base_url))
}

/// A Dream worker must not follow redirects to a different endpoint.
pub(crate) fn build_pinned(
    kind: ApiKind,
    ep: &crate::profile::Endpoint,
    vendor: Box<dyn crate::vendor::Vendor>,
    prompt_cache: Option<bool>,
) -> Result<Box<dyn Provider>, reqwest::Error> {
    let client = crate::net::client_builder().redirect(reqwest::redirect::Policy::none()).build()?;
    Ok(Box::new(crate::memory::DisclosureGuard {
        inner: build_unguarded(Some(kind), &ep.base_url, &ep.api_key, &ep.model, Some(vendor), ep.inline_think_tags, prompt_cache, Some(client)),
        endpoint: ep.base_url.clone(),
    }))
}

fn build_unguarded(
    kind: Option<ApiKind>,
    base_url: &str,
    api_key: &str,
    model: &str,
    vendor: Option<Box<dyn crate::vendor::Vendor>>,
    inline_think_tags: Option<bool>,
    prompt_cache: Option<bool>,
    client: Option<reqwest::Client>,
) -> Box<dyn Provider> {
    let effective = effective_kind(kind, vendor.as_deref(), base_url);
    match effective {
        ApiKind::Openai => {
            let p = openai::OpenAiProvider::new(base_url, api_key, model).with_prompt_cache(prompt_cache);
            let p = if let Some(c) = client { p.with_client(c) } else { p };
            let p = match vendor {
                Some(v) => p.with_vendor(v),
                None => p,
            };
            let p = match inline_think_tags {
                Some(on) => p.with_inline_think(on),
                None => p,
            };
            Box::new(p)
        }
        ApiKind::Anthropic => {
            let p = anthropic::AnthropicProvider::new(base_url, api_key, model).with_prompt_cache(prompt_cache);
            let p = if let Some(c) = client { p.with_client(c) } else { p };
            Box::new(match vendor {
                Some(v) => p.with_vendor(v),
                None => p,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `extract_gateway_error` is shared by both adapters (moved here from
    /// `anthropic.rs`; its shape tests stay there).
    #[test]
    fn gateway_error_extractor_is_shared() {
        let v: serde_json::Value = serde_json::from_str(r#"{"error":"bad","status":502}"#).unwrap();
        assert_eq!(extract_gateway_error(&v).as_deref(), Some("bad (status 502)"));
        assert_eq!(extract_gateway_error(&serde_json::json!({"choices": []})), None);
    }

    /// `read_error_body` keeps at most `cap` bytes, decodes lossily, and
    /// stops reading once the cap is reached (the server here never ends
    /// the body).
    #[tokio::test]
    async fn read_error_body_caps_and_stops_reading() {
        const HEAD: &str = "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n";
        let body: &'static str = Box::leak("é".repeat(100).into_boxed_str());
        let base = sse::test_serve_raw(vec![(HEAD, body)], true).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client.get(&base).send().await.unwrap();
        // 7 bytes = three whole `é` and half of the fourth.
        let text = tokio::time::timeout(std::time::Duration::from_secs(5), read_error_body(resp, 7))
            .await
            .expect("does not wait for the end of an endless body");
        assert_eq!(text, "ééé\u{FFFD}");

        const SHORT: &str = "HTTP/1.1 400 Bad Request\r\nContent-Length: 5\r\n\r\n";
        let base = sse::test_serve_raw(vec![(SHORT, "hello")], false).await;
        let resp = client.get(&base).send().await.unwrap();
        assert_eq!(read_error_body(resp, ERROR_BODY_CAP).await, "hello");
    }

    #[test]
    fn header_timeout_escalates_per_try_and_caps() {
        let s = std::time::Duration::from_secs;
        let got: Vec<_> = (0..5).map(|a| header_timeout_for(HEADER_TIMEOUT, a)).collect();
        assert_eq!(got, [s(60), s(120), s(180), s(180), s(180)]);
        assert_eq!(header_timeout_for(HEADER_TIMEOUT, u32::MAX), s(180));
        // Scales from whatever base is set (tests use tiny ones).
        let ms = std::time::Duration::from_millis;
        assert_eq!(header_timeout_for(ms(100), 0), ms(100));
        assert_eq!(header_timeout_for(ms(100), 1), ms(200));
        assert_eq!(header_timeout_for(ms(100), 7), ms(300));
    }

    #[test]
    fn no_headers_text_reports_the_actual_timeout_and_classifies() {
        assert_eq!(no_headers_text(std::time::Duration::from_secs(120)), "no response headers after 120s");
        assert_eq!(no_headers_text(std::time::Duration::from_millis(250)), "no response headers after 250ms");
        for t in [60, 120, 180] {
            let e = format!("provider transport failed: send timeout: {}", no_headers_text(std::time::Duration::from_secs(t)));
            assert_eq!(Diagnostic::from_error(&e).cause, Some(Cause::NoHeaders), "{e}");
            assert_eq!(ErrorKind::classify(&e), ErrorKind::Network, "{e}");
            assert!(retry::is_transient_message(&e) && retry::is_retryable_message(&e), "{e}");
        }
    }

    #[test]
    fn error_kind_uses_adapter_status_not_response_text() {
        assert_eq!(ErrorKind::classify("HTTP 402: private"), ErrorKind::Billing);
        assert!(explicit_model_error(r#"{"error":{"code":"model_not_found"}}"#));
        assert_eq!(ErrorKind::classify("HTTP 404: [model unavailable]"), ErrorKind::ModelUnavailable);
        assert_eq!(ErrorKind::classify("HTTP 404: model_not_found"), ErrorKind::Other);
        assert_eq!(ErrorKind::classify("provider connection failed: DNS"), ErrorKind::Connect);
        assert_eq!(ErrorKind::classify("provider returned status 429: slow"), ErrorKind::RateLimit);
        assert_eq!(ErrorKind::classify("HTTP 503: unavailable"), ErrorKind::Server);
        assert_eq!(ErrorKind::classify("HTTP 403: forbidden"), ErrorKind::Auth);
        assert_eq!(ErrorKind::classify("provider transport failed: connection refused"), ErrorKind::Network);
        assert_eq!(ErrorKind::classify("HTTP 400: rate limit HTTP 401"), ErrorKind::Other);
        assert_eq!(ErrorKind::classify("api: HTTP 429"), ErrorKind::Other);
        assert_eq!(serde_json::from_str::<ErrorKind>("\"future\"").unwrap(), ErrorKind::Other);
    }

    #[test]
    fn api_kind_parse_defaults_to_openai() {
        assert_eq!(ApiKind::from_config(None), ApiKind::Openai);
        assert_eq!(ApiKind::from_config(Some("")), ApiKind::Openai);
        assert_eq!(ApiKind::from_config(Some("nonsense")), ApiKind::Openai);
        assert_eq!(ApiKind::from_config(Some("openai")), ApiKind::Openai);
        assert_eq!(ApiKind::from_config(Some("OPENAI")), ApiKind::Openai);
    }

    #[test]
    fn api_kind_parse_recognizes_anthropic() {
        assert_eq!(ApiKind::from_config(Some("anthropic")), ApiKind::Anthropic);
        assert_eq!(ApiKind::from_config(Some("Anthropic")), ApiKind::Anthropic);
        assert_eq!(ApiKind::from_config(Some("claude")), ApiKind::Anthropic);
    }

    #[test]
    fn from_config_opt_preserves_unset_and_rejects_typos() {
        assert_eq!(ApiKind::from_config_opt(None), None);
        assert_eq!(ApiKind::from_config_opt(Some("")), None);
        assert_eq!(ApiKind::from_config_opt(Some("anthropik")), None);
        assert_eq!(
            ApiKind::from_config_opt(Some(" Anthropic ")),
            Some(ApiKind::Anthropic)
        );
        assert_eq!(ApiKind::from_config_opt(Some("openai")), Some(ApiKind::Openai));
    }

    /// When config is SILENT, a vendor's transport wins. Regression for
    /// the MiniMax 401: the Minimax vendor exposes the Anthropic
    /// protocol (`api.minimax.chat/anthropic`), so with no `api_kind`
    /// set we must still build an AnthropicProvider — otherwise the
    /// gateway rejects the request with "Please carry the API secret key
    /// in the 'X-Api-Key' field of the request header".
    #[test]
    fn vendor_transport_wins_when_config_is_silent() {
        let v: Box<dyn crate::vendor::Vendor> = Box::new(crate::vendor::MinimaxVendor);
        let p = build(None, "https://x", "k", "minimax-M3", Some(v), None, None);
        assert_eq!(p.id(), "anthropic");

        // Vendor agrees with config → no surprise, still Anthropic.
        let v: Box<dyn crate::vendor::Vendor> = Box::new(crate::vendor::MinimaxVendor);
        let p = build(Some(ApiKind::Anthropic), "https://x", "k", "minimax-M3", Some(v), None, None);
        assert_eq!(p.id(), "anthropic");

        // No vendor, no config → OpenAI-compat default.
        let p = build(None, "https://x", "k", "gpt-4o", None, None, None);
        assert_eq!(p.id(), "openai");
    }

    /// The MiMo 404. `api_kind = "anthropic"` + a `/anthropic` base_url
    /// used to be overridden by XiaomiVendor's OpenAI transport, sending
    /// the request to `…/anthropic/chat/completions` (openresty 404)
    /// while the startup banner advertised `…/anthropic/v1/messages`.
    #[test]
    fn explicit_api_kind_survives_the_vendor_sniff() {
        let base = "https://token-plan-cn.xiaomimimo.com/anthropic";
        let v = crate::vendor::pick_vendor(None, Some(base), "mimo-v2.5");
        assert_eq!(v.id(), "xiaomi", "base_url sniff still picks Xiaomi");
        let p = build(Some(ApiKind::Anthropic), base, "k", "mimo-v2.5", Some(v), None, None);
        assert_eq!(p.id(), "anthropic");
    }

    /// Same endpoint with NO api_kind at all: the vendor must notice the
    /// `/anthropic` surface on its own rather than defaulting to
    /// `/chat/completions`.
    #[test]
    fn anthropic_surface_url_switches_transport_without_config() {
        for base in [
            "https://token-plan-cn.xiaomimimo.com/anthropic",
            "https://token-plan-sgp.xiaomimimo.com/anthropic/",
        ] {
            let v = crate::vendor::pick_vendor(None, Some(base), "mimo-v2.5-pro");
            let p = build(None, base, "k", "mimo-v2.5-pro", Some(v), None, None);
            assert_eq!(p.id(), "anthropic", "{base} should route Anthropic-native");
        }

        // The OpenAI-compat surface on the same host stays OpenAI.
        let base = "https://token-plan-cn.xiaomimimo.com/v1";
        let v = crate::vendor::pick_vendor(None, Some(base), "mimo-v2.5-pro");
        let p = build(None, base, "k", "mimo-v2.5-pro", Some(v), None, None);
        assert_eq!(p.id(), "openai");
    }

    /// An explicit `openai` is honored even when it contradicts the
    /// URL — the user gets what they asked for (main.rs warns).
    #[test]
    fn explicit_openai_overrides_anthropic_surface_url() {
        let base = "https://token-plan-cn.xiaomimimo.com/anthropic";
        let v = crate::vendor::pick_vendor(None, Some(base), "mimo-v2.5");
        let p = build(Some(ApiKind::Openai), base, "k", "mimo-v2.5", Some(v), None, None);
        assert_eq!(p.id(), "openai");
    }
}
