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
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut req = Vec::new();
                let mut buf = [0u8; 2048];
                loop {
                    let Ok(n) = s.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if let Some(p) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&req[..p]).to_ascii_lowercase();
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length: "))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if req.len() >= p + 4 + len {
                            break;
                        }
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
        while let Ok((s, _)) = listener.accept().await {
            held.push(s);
        }
    });
    base
}

fn no_retry() -> super::retry::RetryConfig {
    super::retry::RetryConfig {
        max_attempts: 0,
        transient_max_attempts: 0,
        ..Default::default()
    }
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
        assert_eq!(
            ErrorKind::classify(&err),
            ErrorKind::Server,
            "{name}: {err}"
        );
        assert_eq!(
            Diagnostic::from_error(&err).status,
            Some(503),
            "{name}: {err}"
        );
    }
}

/// The whole chain: a real HTTP 429 through `latency::wrap` into the health
/// cache, then into the block text the worker parses.
#[tokio::test]
async fn http_failure_reaches_the_health_block_without_the_body() {
    let base = mock(429, BODY).await;
    let home = tempfile::tempdir().unwrap();
    let wrapped = super::latency::wrap(
        Box::new(openai(&base)),
        Some(home.path().into()),
        "acct",
        "org/model",
    );
    let first = run(wrapped).await;
    assert_no_leaks(&first);
    assert_eq!(ErrorKind::classify(&first), ErrorKind::RateLimit, "{first}");

    // Second call is refused from the cache, and says so.
    let wrapped = super::latency::wrap(
        Box::new(openai(&base)),
        Some(home.path().into()),
        "acct",
        "org/model",
    );
    let refused = run(wrapped).await;
    assert!(
        refused.contains("model temporarily unavailable: rate limited"),
        "{refused}"
    );
    assert!(
        refused.contains("(recorded failure: HTTP 429 (response body omitted))"),
        "{refused}"
    );
    assert!(refused.contains("(retry in "), "{refused}");
    assert_no_leaks(&refused);

    // The worker's parser still reads the cooldown from exactly this text.
    let block = super::health::snapshot(home.path())
        .block("acct", "org/model")
        .unwrap();
    let secs =
        crate::tool::agent::retry_in_secs_for_test(&block).expect("cooldown must stay parsable");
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
        assert!(
            err.contains("no response headers after 250ms"),
            "{kind}: {err}"
        );
        assert_eq!(
            ErrorKind::classify(&err),
            ErrorKind::Network,
            "{kind}: {err}"
        );
        assert_eq!(
            Diagnostic::from_error(&err).cause,
            Some(Cause::NoHeaders),
            "{kind}: {err}"
        );
    }
    // Through the wrapper into the cache.
    let mut p = anthropic(&base);
    p.header_timeout = Duration::from_millis(250);
    let wrapped = super::latency::wrap(Box::new(p), Some(home.path().into()), "acct", "org/model");
    run(wrapped).await;
    let block = super::health::snapshot(home.path())
        .block("acct", "org/model")
        .unwrap();
    assert!(
        block.contains("response interrupted or timed out")
            && block.contains("recorded failure: no response headers"),
        "{block}"
    );
    assert!(
        block.contains("raw error text omitted") && block.ends_with("s)"),
        "{block}"
    );
}

/// A refused connection: cause is named; the address never is.
#[tokio::test]
async fn connection_refused_names_the_cause_not_the_address() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let base = format!("http://127.0.0.1:{port}");
    for err in [
        run(Box::new(anthropic(&base))).await,
        run(Box::new(openai(&base))).await,
    ] {
        assert_eq!(ErrorKind::classify(&err), ErrorKind::Connect, "{err}");
        assert_eq!(
            Diagnostic::from_error(&err).cause,
            Some(Cause::ConnectionRefused),
            "{err}"
        );
        assert!(!err.contains(KEY), "{err}");
    }
}

#[test]
fn diagnostic_reads_adapter_prefixes_only_never_bodies() {
    assert_eq!(
        Diagnostic::from_error("HTTP 500: connection refused").cause,
        None
    );
    assert_eq!(Diagnostic::from_error("HTTP 500: x").status, Some(500));
    assert_eq!(
        Diagnostic::from_error("provider error: HTTP 502: x").status,
        Some(502)
    );
    assert_eq!(
        Diagnostic::from_error("provider returned status 429: x").status,
        Some(429)
    );
    assert_eq!(
        Diagnostic::from_error("HTTP 99999: x"),
        Diagnostic::default()
    );
    assert_eq!(
        Diagnostic::from_error("some other text with timeout"),
        Diagnostic::default()
    );
    assert_eq!(
        Diagnostic::from_error("provider connection failed: dns error: failed to lookup address")
            .cause,
        Some(Cause::Dns)
    );
    assert_eq!(
        Diagnostic::from_error("provider transport failed: tls handshake eof").cause,
        Some(Cause::Tls)
    );
    assert_eq!(
        Diagnostic::from_error("provider connection failed: weird").cause,
        Some(Cause::ConnectFailed)
    );
    assert_eq!(
        Diagnostic::from_error("the response stream was closed after 9s before").cause,
        Some(Cause::StreamClosed)
    );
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
    assert_eq!(
        super::scrub_error_text("model is overloaded, try later"),
        "model is overloaded, try later"
    );
}

/// Cache vs upstream: the cooldown cache line is labelled as a recorded
/// failure; a hold with nothing recorded makes no claim at all; an old cache
/// without the field still loads.
#[test]
fn cache_summary_is_never_presented_as_the_upstream_error() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    super::health::observe(
        h,
        "a",
        "org/m",
        super::health::now(),
        Some(ErrorKind::Network),
    )
    .unwrap();
    let plain = super::health::snapshot(h).block("a", "org/m").unwrap();
    assert!(
        !plain.contains("recorded failure") && plain.contains("temporarily unavailable"),
        "{plain}"
    );
    super::health::observe_detail(
        h,
        "a",
        "org/m2",
        super::health::now(),
        Some(ErrorKind::Server),
        Diagnostic::from_status(500),
    )
    .unwrap();
    let with = super::health::snapshot(h).block("a", "org/m2").unwrap();
    assert!(
        with.contains("recorded failure: HTTP 500 (response body omitted)"),
        "{with}"
    );
    assert!(
        !with.contains("upstream said") && !with.to_lowercase().contains("original"),
        "{with}"
    );
}

// ---- Body deadlines after headers (`sse::with_idle_timeout`, FINISH_GRACE) ----

/// One step of a scripted streaming response.
#[derive(Clone, Copy)]
enum Step {
    Send(&'static str),
    /// Send `: ping` every `every` ms, `n` times.
    Pings {
        every: u64,
        n: u32,
    },
}

/// SSE upstream: 200 headers, then connection `i` plays `scripts[min(i, last)]`
/// and keeps the socket open (no EOF, no `[DONE]`) for 30 s. Returns the
/// base URL and a counter of accepted requests.
async fn sse_mock(
    scripts: Vec<Vec<Step>>,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::Ordering;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = count.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            let i = seen.fetch_add(1, Ordering::SeqCst);
            let script = scripts[i.min(scripts.len() - 1)].clone();
            tokio::spawn(async move {
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let Ok(n) = s.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if let Some(p) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&req[..p]).to_ascii_lowercase();
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length: "))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if req.len() >= p + 4 + len {
                            break;
                        }
                    }
                }
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                if s.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                for step in script {
                    match step {
                        Step::Send(text) => {
                            if s.write_all(text.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                        Step::Pings { every, n } => {
                            for _ in 0..n {
                                tokio::time::sleep(Duration::from_millis(every)).await;
                                if s.write_all(b": ping\n\n").await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    let _ = s.flush().await;
                }
                tokio::time::sleep(Duration::from_secs(30)).await;
            });
        }
    });
    (base, count)
}

const OA_HELLO: &str =
    "data: {\"id\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"}}]}\n\n";
const OA_FINISH: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                         data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":5}}\n\n";
const AN_HELLO: &str = "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":11}}}\n\n\
                        data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n";
const AN_DELTA_STOP: &str = "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":11,\"output_tokens\":5}}\n\n";
const AN_MESSAGE_STOP: &str = "data: {\"type\":\"message_stop\"}\n\n";

const IDLE: Duration = Duration::from_millis(400);

fn idle_provider(kind: &str, base: &str) -> Box<dyn Provider> {
    if kind == "anthropic" {
        let mut p = anthropic(base);
        p.idle_timeout = Some(IDLE);
        Box::new(p)
    } else {
        let mut p = openai(base);
        p.idle_timeout = Some(IDLE);
        Box::new(p)
    }
}

/// Runs a turn with a hard 10 s cap (a hang fails the test, it does not
/// wedge the suite). Returns the result, the streamed text and the time.
async fn timed_turn(
    p: Box<dyn Provider>,
) -> (Result<crate::event::Usage, String>, String, Duration) {
    let (tx, mut rx) = mpsc::channel(8);
    let text = tokio::spawn(async move {
        let mut text = String::new();
        while let Some(ev) = rx.recv().await {
            if let crate::event::AgentEvent::TextDelta { text: t, .. } = ev {
                text.push_str(&t);
            }
        }
        text
    });
    let started = std::time::Instant::now();
    let res = tokio::time::timeout(
        Duration::from_secs(10),
        p.stream_turn(&Context::default(), tx),
    )
    .await
    .expect("stream_turn hung past 10s");
    let elapsed = started.elapsed();
    (res, text.await.unwrap(), elapsed)
}

/// Headers arrive, some content streams, then the body goes silent: the
/// turn fails with a classified, transient timeout that names neither the
/// endpoint nor the key, instead of hanging forever.
#[tokio::test]
async fn stalled_body_after_headers_fails_with_idle_timeout() {
    for (kind, hello) in [("openai", OA_HELLO), ("anthropic", AN_HELLO)] {
        let (base, _) = sse_mock(vec![vec![Step::Send(hello)]]).await;
        let (res, text, elapsed) = timed_turn(idle_provider(kind, &base)).await;
        let err = res.unwrap_err();
        assert_eq!(text, "hello", "{kind}");
        assert!(err.contains("stream idle timeout"), "{kind}: {err}");
        assert!(
            elapsed < IDLE + Duration::from_secs(3),
            "{kind}: {elapsed:?}"
        );
        assert_no_leaks(&err);
        assert!(
            !err.contains(&base) && !err.contains("127.0.0.1"),
            "{kind}: {err}"
        );
        assert_eq!(
            ErrorKind::classify(&err),
            ErrorKind::Network,
            "{kind}: {err}"
        );
        assert_eq!(
            Diagnostic::from_error(&err).cause,
            Some(Cause::Timeout),
            "{kind}: {err}"
        );
        assert!(
            super::retry::is_retryable_message(&err) && super::retry::is_transient_message(&err),
            "{kind}: {err}"
        );
    }
}

/// A body that stalls before any content is retried like a failed send; the
/// second attempt answers.
#[tokio::test]
async fn stall_before_content_is_retried() {
    for (kind, hello, finish) in [
        ("openai", OA_HELLO, OA_FINISH),
        ("anthropic", AN_HELLO, AN_DELTA_STOP),
    ] {
        let (base, count) =
            sse_mock(vec![vec![], vec![Step::Send(hello), Step::Send(finish)]]).await;
        // Fast retries (the other helpers use none).
        let retry = super::retry::RetryConfig {
            base_delay: Duration::from_millis(10),
            jitter: 0.0,
            ..Default::default()
        };
        let p: Box<dyn Provider> = if kind == "anthropic" {
            let mut a = anthropic(&base);
            a.idle_timeout = Some(IDLE);
            a.retry = retry;
            Box::new(a)
        } else {
            let mut o = openai(&base);
            o.idle_timeout = Some(IDLE);
            o.retry = retry;
            Box::new(o)
        };
        let (res, text, _) = timed_turn(p).await;
        assert!(res.is_ok(), "{kind}: {res:?}");
        assert_eq!(text, "hello", "{kind}");
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2, "{kind}");
    }
}

/// The model finished but the gateway never sends `[DONE]`/`message_stop`
/// nor closes: the reply completes within FINISH_GRACE, with its usage.
#[tokio::test]
async fn finish_without_eof_completes_within_grace() {
    for (kind, hello, finish) in [
        ("openai", OA_HELLO, OA_FINISH),
        ("anthropic", AN_HELLO, AN_DELTA_STOP),
    ] {
        let (base, _) = sse_mock(vec![vec![Step::Send(hello), Step::Send(finish)]]).await;
        // No idle timer: only the finish deadline can end this turn.
        let p: Box<dyn Provider> = if kind == "anthropic" {
            let mut a = anthropic(&base);
            a.idle_timeout = None;
            Box::new(a)
        } else {
            let mut o = openai(&base);
            o.idle_timeout = None;
            Box::new(o)
        };
        let (res, text, elapsed) = timed_turn(p).await;
        let usage = res.unwrap_or_else(|e| panic!("{kind}: {e}"));
        assert_eq!(text, "hello", "{kind}");
        assert_eq!(usage.output_tokens, 5, "{kind}");
        assert!(
            elapsed < super::sse::FINISH_GRACE + Duration::from_millis(1500),
            "{kind}: {elapsed:?}"
        );
    }
}

/// Anthropic's `message_stop` is the last event: the adapter returns at
/// once without waiting for EOF or the grace period.
#[tokio::test]
async fn anthropic_message_stop_returns_without_eof() {
    let (base, _) = sse_mock(vec![vec![
        Step::Send(AN_HELLO),
        Step::Send(AN_DELTA_STOP),
        Step::Send(AN_MESSAGE_STOP),
    ]])
    .await;
    let (res, text, elapsed) = timed_turn(idle_provider("anthropic", &base)).await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(text, "hello");
    assert!(elapsed < Duration::from_millis(1500), "{elapsed:?}");
}

/// Heartbeats every 150 ms for ~1.2 s keep a 400 ms idle budget alive: the
/// budget is silence, not total duration.
#[tokio::test]
async fn heartbeats_keep_a_response_longer_than_the_idle_budget_alive() {
    for (kind, hello, finish) in [
        ("openai", OA_HELLO, OA_FINISH),
        ("anthropic", AN_HELLO, AN_DELTA_STOP),
    ] {
        let (base, _) = sse_mock(vec![vec![
            Step::Send(hello),
            Step::Pings { every: 150, n: 8 },
            Step::Send(finish),
        ]])
        .await;
        let (res, text, elapsed) = timed_turn(idle_provider(kind, &base)).await;
        assert!(res.is_ok(), "{kind}: {res:?}");
        assert_eq!(text, "hello", "{kind}");
        assert!(elapsed > IDLE * 2, "{kind}: {elapsed:?}");
    }
}

/// After the finish marker, heartbeats do not hold the reply open past
/// FINISH_GRACE, and the late silence is not turned into an error.
#[tokio::test]
async fn heartbeats_after_finish_do_not_extend_past_grace() {
    for (kind, hello, finish) in [
        ("openai", OA_HELLO, OA_FINISH),
        ("anthropic", AN_HELLO, AN_DELTA_STOP),
    ] {
        let (base, _) = sse_mock(vec![vec![
            Step::Send(hello),
            Step::Send(finish),
            Step::Pings { every: 100, n: 100 },
        ]])
        .await;
        let (res, text, elapsed) = timed_turn(idle_provider(kind, &base)).await;
        assert!(res.is_ok(), "{kind}: {res:?}");
        assert_eq!(text, "hello", "{kind}");
        assert!(elapsed >= super::sse::FINISH_GRACE, "{kind}: {elapsed:?}");
        assert!(
            elapsed < super::sse::FINISH_GRACE + Duration::from_millis(1500),
            "{kind}: {elapsed:?}"
        );
    }
}

/// A finished reply whose stream then goes idle (idle budget < grace)
/// still completes: errors after the finish marker are ignored.
#[tokio::test]
async fn idle_timeout_after_finish_is_not_an_error() {
    for (kind, hello, finish) in [
        ("openai", OA_HELLO, OA_FINISH),
        ("anthropic", AN_HELLO, AN_DELTA_STOP),
    ] {
        let (base, _) = sse_mock(vec![vec![Step::Send(hello), Step::Send(finish)]]).await;
        let (res, _, elapsed) = timed_turn(idle_provider(kind, &base)).await;
        assert!(res.is_ok(), "{kind}: {res:?}");
        assert!(
            elapsed < IDLE + Duration::from_millis(1500),
            "{kind}: {elapsed:?}"
        );
    }
}

#[test]
fn idle_timeout_text_maps_to_timeout_cause() {
    let err = "provider transport failed: SSE stream error: stream idle timeout: no response data for 120s";
    assert_eq!(Diagnostic::from_error(err).cause, Some(Cause::Timeout));
    assert_eq!(ErrorKind::classify(err), ErrorKind::Network);
}

// ---- Escalating header timeout (`provider::header_timeout_for`) ----

/// Upstream whose connection `i` waits `delays_ms[min(i, last)]` before
/// sending 200 headers and a complete reply. Returns the base URL and the
/// accepted-request counter.
async fn delayed_headers_mock(
    delays_ms: Vec<u64>,
    reply: &'static str,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::Ordering;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = count.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            let i = seen.fetch_add(1, Ordering::SeqCst);
            let delay = delays_ms[i.min(delays_ms.len() - 1)];
            tokio::spawn(async move {
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let Ok(n) = s.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if let Some(p) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&req[..p]).to_ascii_lowercase();
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length: "))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if req.len() >= p + 4 + len {
                            break;
                        }
                    }
                }
                // `u64::MAX` = answer a 503 at once (a non-timeout retry).
                let resp = if delay == u64::MAX {
                    "HTTP/1.1 503 X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                } else {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{reply}")
                };
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.flush().await;
            });
        }
    });
    (base, count)
}

const BASE_HDR: Duration = Duration::from_millis(100);

fn escalating(kind: &str, base: &str, retries: u32) -> Box<dyn Provider> {
    let retry = super::retry::RetryConfig {
        base_delay: Duration::from_millis(10),
        jitter: 0.0,
        max_attempts: retries,
        transient_max_attempts: retries,
        ..Default::default()
    };
    if kind == "anthropic" {
        let mut a = anthropic(base);
        a.header_timeout = BASE_HDR;
        a.retry = retry;
        Box::new(a)
    } else {
        let mut o = openai(base);
        o.header_timeout = BASE_HDR;
        o.retry = retry;
        Box::new(o)
    }
}

/// Headers take 160 ms every time: try 0 is cut at the 100 ms base, try 1
/// waits 200 ms and gets the reply. A fixed per-try deadline would have
/// failed every try.
#[tokio::test]
async fn retry_waits_longer_for_headers_and_succeeds() {
    let an_reply: &'static str =
        Box::leak(format!("{AN_HELLO}{AN_DELTA_STOP}{AN_MESSAGE_STOP}").into_boxed_str());
    let oa_reply: &'static str =
        Box::leak(format!("{OA_HELLO}{OA_FINISH}data: [DONE]\n\n").into_boxed_str());
    for (kind, reply) in [("anthropic", an_reply), ("openai", oa_reply)] {
        let (base, count) = delayed_headers_mock(vec![160], reply).await;
        let (res, text, elapsed) = timed_turn(escalating(kind, &base, 3)).await;
        assert!(res.is_ok(), "{kind}: {res:?}");
        assert_eq!(text, "hello", "{kind}");
        assert_eq!(
            count.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "{kind}: exactly one timed-out try, then success"
        );
        assert!(
            elapsed >= BASE_HDR + Duration::from_millis(160),
            "{kind}: {elapsed:?}"
        );
    }
}

/// Every try times out: the final error names the timeout of the LAST try
/// (2 × base on try 1), not a fixed 60 s, and still classifies as NoHeaders.
#[tokio::test]
async fn final_header_timeout_error_reports_the_actual_timeout() {
    let base = silent().await;
    for kind in ["anthropic", "openai"] {
        let (res, _, elapsed) = timed_turn(escalating(kind, &base, 1)).await;
        let err = res.unwrap_err();
        assert!(
            err.contains("no response headers after 200ms"),
            "{kind}: {err}"
        );
        assert!(!err.contains("60s"), "{kind}: {err}");
        assert_eq!(
            Diagnostic::from_error(&err).cause,
            Some(Cause::NoHeaders),
            "{kind}: {err}"
        );
        assert_eq!(
            ErrorKind::classify(&err),
            ErrorKind::Network,
            "{kind}: {err}"
        );
        assert!(
            elapsed >= Duration::from_millis(300),
            "{kind}: 100 ms + 200 ms of header waits, got {elapsed:?}"
        );
    }
}

/// Only header timeouts lengthen the wait: a 503 retry keeps the base, so
/// try 1 (after the 503) is still cut at 100 ms and try 2 waits 200 ms.
#[tokio::test]
async fn non_timeout_retries_do_not_lengthen_the_header_wait() {
    let an_reply: &'static str =
        Box::leak(format!("{AN_HELLO}{AN_DELTA_STOP}{AN_MESSAGE_STOP}").into_boxed_str());
    let oa_reply: &'static str =
        Box::leak(format!("{OA_HELLO}{OA_FINISH}data: [DONE]\n\n").into_boxed_str());
    for (kind, reply) in [("anthropic", an_reply), ("openai", oa_reply)] {
        let (base, count) = delayed_headers_mock(vec![u64::MAX, 160], reply).await;
        let (res, text, _) = timed_turn(escalating(kind, &base, 3)).await;
        assert!(res.is_ok(), "{kind}: {res:?}");
        assert_eq!(text, "hello", "{kind}");
        assert_eq!(
            count.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "{kind}: 503, base-timeout cut, escalated success"
        );
    }
}
