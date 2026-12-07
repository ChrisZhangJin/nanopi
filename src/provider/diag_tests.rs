//! End to end: mock upstream -> Anthropic/OpenAI adapter -> latency wrapper ->
//! health cache -> the text the worker and the UIs read. Loopback only; no
//! real network.
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use super::{anthropic::AnthropicProvider, openai::OpenAiProvider, Cause, Diagnostic, ErrorKind};
use crate::agent::{context::Context, loop_::Provider};

const KEY: &str = "sk-ant-SECRETKEY0123456789abcdefABCDEF";
const BODY: &str = r#"{"error":{"message":"upstream https://user:pw@internal.corp.example/v1/x?token=TOPSECRET failed; Authorization: Bearer LEAKEDBEARER123456789012345678901234"}}"#;

/// Answers every connection with `status` and `body` after reading the request.
async fn mock(status: u16, body: &'static str) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
                let mut req = Vec::new();
                let mut buf = [0u8; 2048];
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
                let resp = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });
    base
}

/// Accepts connections and never answers: a gateway that hangs before headers.
async fn silent() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = listener.accept().await { held.push(s); }
    });
    base
}

fn no_retry() -> super::retry::RetryConfig {
    super::retry::RetryConfig { max_attempts: 0, transient_max_attempts: 0, ..Default::default() }
}

async fn run(p: Box<dyn Provider>) -> String {
    let (tx, _rx) = mpsc::channel(8);
    p.stream_turn(&Context::default(), tx).await.unwrap_err()
}

fn anthropic(base: &str) -> AnthropicProvider {
    let mut p = AnthropicProvider::new(base, KEY, "m")
        .with_client(reqwest::Client::builder().no_proxy().build().unwrap());
    p.retry = no_retry();
    p
}

fn openai(base: &str) -> OpenAiProvider {
    let mut p = OpenAiProvider::new(base, KEY, "m")
        .with_client(reqwest::Client::builder().no_proxy().build().unwrap());
    p.retry = no_retry();
    p
}

fn assert_no_leaks(text: &str) {
    for leak in [KEY, "TOPSECRET", "LEAKEDBEARER", "user:pw", "internal.corp"] {
        assert!(!text.contains(leak), "leaked {leak:?} in: {text}");
    }
}

/// HTTP failure: the status survives, secrets in the body do not, in either
/// adapter, and the classification still drives the cooldown.
#[tokio::test]
async fn http_failure_keeps_status_and_scrubs_the_body_in_both_adapters() {
    let base = mock(503, BODY).await;
    for (name, err) in [
        ("anthropic", run(Box::new(anthropic(&base))).await),
        ("openai", run(Box::new(openai(&base))).await),
    ] {
        assert!(err.contains("503"), "{name}: status lost: {err}");
        assert_no_leaks(&err);
        assert_eq!(ErrorKind::classify(&err), ErrorKind::Server, "{name}: {err}");
        assert_eq!(Diagnostic::from_error(&err).status, Some(503), "{name}: {err}");
    }
}

/// The whole chain: a real HTTP 429 through `latency::wrap` into the health
/// cache, then into the block text the worker parses.
#[tokio::test]
async fn http_failure_reaches_the_health_block_without_the_body() {
    let base = mock(429, BODY).await;
    let home = tempfile::tempdir().unwrap();
    let wrapped = super::latency::wrap(Box::new(openai(&base)), Some(home.path().into()), "acct", "org/model");
    let first = run(wrapped).await;
    assert_no_leaks(&first);
    assert_eq!(ErrorKind::classify(&first), ErrorKind::RateLimit, "{first}");

    // Second call is refused from the cache, and says so.
    let wrapped = super::latency::wrap(Box::new(openai(&base)), Some(home.path().into()), "acct", "org/model");
    let refused = run(wrapped).await;
    assert!(refused.contains("model temporarily unavailable: rate limited"), "{refused}");
    assert!(refused.contains("(recorded failure: HTTP 429 (response body omitted))"), "{refused}");
    assert!(refused.contains("(retry in "), "{refused}");
    assert_no_leaks(&refused);

    // The worker's parser still reads the cooldown from exactly this text.
    let block = super::health::snapshot(home.path()).block("acct", "org/model").unwrap();
    let secs = crate::tool::agent::retry_in_secs_for_test(&block).expect("cooldown must stay parsable");
    assert!((1..=60).contains(&secs), "{secs}");
    // Nothing from the response is on disk.
    let disk = std::fs::read_to_string(home.path().join("model-health.json")).unwrap();
    assert_no_leaks(&disk);
    assert!(disk.contains("\"status\":429"), "{disk}");
}

/// A real header timeout (server accepts and stays silent).
#[tokio::test]
async fn header_timeout_is_reported_as_such_and_marks_health() {
    let base = silent().await;
    let home = tempfile::tempdir().unwrap();
    for kind in ["anthropic", "openai"] {
        let inner: Box<dyn Provider> = if kind == "anthropic" {
            let mut p = anthropic(&base);
            p.header_timeout = Duration::from_millis(250);
            Box::new(p)
        } else {
            let mut p = openai(&base);
            p.header_timeout = Duration::from_millis(250);
            Box::new(p)
        };
        let err = run(inner).await;
        assert!(err.contains("no response headers after 60s") || err.contains("no response headers"), "{kind}: {err}");
        assert_eq!(ErrorKind::classify(&err), ErrorKind::Network, "{kind}: {err}");
        assert_eq!(Diagnostic::from_error(&err).cause, Some(Cause::NoHeaders), "{kind}: {err}");
    }
    // Through the wrapper into the cache.
    let mut p = anthropic(&base);
    p.header_timeout = Duration::from_millis(250);
    let wrapped = super::latency::wrap(Box::new(p), Some(home.path().into()), "acct", "org/model");
    run(wrapped).await;
    let block = super::health::snapshot(home.path()).block("acct", "org/model").unwrap();
    assert!(block.contains("response interrupted or timed out") && block.contains("recorded failure: no response headers"), "{block}");
    assert!(block.contains("raw error text omitted") && block.ends_with("s)"), "{block}");
}

/// A refused connection: cause is named; the address never is.
#[tokio::test]
async fn connection_refused_names_the_cause_not_the_address() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    for err in [run(Box::new(anthropic(&base))).await, run(Box::new(openai(&base))).await] {
        assert_eq!(ErrorKind::classify(&err), ErrorKind::Connect, "{err}");
        assert_eq!(Diagnostic::from_error(&err).cause, Some(Cause::ConnectionRefused), "{err}");
        assert!(!err.contains(KEY), "{err}");
    }
}

#[test]
fn diagnostic_reads_adapter_prefixes_only_never_bodies() {
    assert_eq!(Diagnostic::from_error("HTTP 500: connection refused").cause, None);
    assert_eq!(Diagnostic::from_error("HTTP 500: x").status, Some(500));
    assert_eq!(Diagnostic::from_error("provider error: HTTP 502: x").status, Some(502));
    assert_eq!(Diagnostic::from_error("provider returned status 429: x").status, Some(429));
    assert_eq!(Diagnostic::from_error("HTTP 99999: x"), Diagnostic::default());
    assert_eq!(Diagnostic::from_error("some other text with timeout"), Diagnostic::default());
    assert_eq!(Diagnostic::from_error("provider connection failed: dns error: failed to lookup address").cause, Some(Cause::Dns));
    assert_eq!(Diagnostic::from_error("provider transport failed: tls handshake eof").cause, Some(Cause::Tls));
    assert_eq!(Diagnostic::from_error("provider connection failed: weird").cause, Some(Cause::ConnectFailed));
    assert_eq!(Diagnostic::from_error("the response stream was closed after 9s before").cause, Some(Cause::StreamClosed));
}

#[test]
fn scrub_removes_urls_credentials_and_headers() {
    let s = super::scrub_error_text(&format!(
        "error sending request for url (https://u:p@host.example:8443/v1/x?key={KEY}) Authorization: Bearer {KEY} \"http://10.0.0.5/a\""));
    assert_no_leaks(&s);
    for leak in ["host.example", "10.0.0.5", "u:p"] {
        assert!(!s.contains(leak), "{leak}: {s}");
    }
    assert!(s.contains("[url]"), "{s}");
    // Plain prose is left readable.
    assert_eq!(super::scrub_error_text("model is overloaded, try later"), "model is overloaded, try later");
}

/// Cache vs upstream: the cooldown cache line is labelled as a recorded
/// failure; a hold with nothing recorded makes no claim at all; an old cache
/// without the field still loads.
#[test]
fn cache_summary_is_never_presented_as_the_upstream_error() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    super::health::observe(h, "a", "org/m", super::health::now(), Some(ErrorKind::Network)).unwrap();
    let plain = super::health::snapshot(h).block("a", "org/m").unwrap();
    assert!(!plain.contains("recorded failure") && plain.contains("temporarily unavailable"), "{plain}");
    super::health::observe_detail(h, "a", "org/m2", super::health::now(), Some(ErrorKind::Server), Diagnostic::from_status(500)).unwrap();
    let with = super::health::snapshot(h).block("a", "org/m2").unwrap();
    assert!(with.contains("recorded failure: HTTP 500 (response body omitted)"), "{with}");
    assert!(!with.contains("upstream said") && !with.to_lowercase().contains("original"), "{with}");
}
