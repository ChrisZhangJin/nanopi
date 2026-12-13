use super::*;

#[test]
fn nested_and_flat_cache_reports_distinguish_zero_from_missing() {
    let parse = |body| {
        serde_json::from_str::<WireUsage>(body)
            .unwrap()
            .normalized()
    };
    let u = parse(
        r#"{"prompt_tokens":100,"cached_tokens":45,"prompt_tokens_details":{"cached_tokens":30}}"#,
    );
    assert_eq!((u.input_tokens, u.cache_read_tokens), (100, 30));
    assert_eq!(u.cache_sample.unwrap().input, 100);
    let u = parse(r#"{"prompt_tokens":100,"cached_tokens":20,"prompt_tokens_details":{}}"#);
    assert_eq!(u.cache_sample.unwrap().hits, 20);
    let u = parse(
        r#"{"prompt_tokens":100,"cached_tokens":20,"prompt_tokens_details":{"cached_tokens":0}}"#,
    );
    assert_eq!(u.cache_sample.unwrap().hits, 0);
    assert!(parse(r#"{"prompt_tokens":100,"prompt_tokens_details":{}}"#)
        .cache_sample
        .is_none());
}

/// Real LiteLLM 1.110 usage (docs/design/claude-prompt-cache.md §2),
/// plus a variant that wrote and read the cache. `prompt_tokens`
/// already counts both, so it is not added to again.
#[test]
fn litellm_usage_reads_cache_write_and_top_level_fields() {
    let parse = |body| {
        serde_json::from_str::<WireUsage>(body)
            .unwrap()
            .normalized()
    };
    let u = parse(
        r#"{"completion_tokens":4,"prompt_tokens":7994,"total_tokens":7998,"prompt_tokens_details":{"cached_tokens":0,"text_tokens":7994,"cache_write_tokens":0,"cache_creation_tokens":0},"cache_creation_input_tokens":0,"cache_read_input_tokens":0}"#,
    );
    assert_eq!(
        (
            u.input_tokens,
            u.output_tokens,
            u.cache_read_tokens,
            u.cache_write_tokens
        ),
        (7994, 4, 0, 0)
    );
    assert_eq!(u.cache_sample.unwrap().hits, 0);

    let u = parse(
        r#"{"completion_tokens":4,"prompt_tokens":7994,"total_tokens":7998,"prompt_tokens_details":{"cached_tokens":1000,"text_tokens":994,"cache_write_tokens":6000,"cache_creation_tokens":6000},"cache_creation_input_tokens":6000,"cache_read_input_tokens":1000}"#,
    );
    assert_eq!(
        (
            u.input_tokens,
            u.output_tokens,
            u.cache_read_tokens,
            u.cache_write_tokens
        ),
        (7994, 4, 1000, 6000)
    );

    // Fallbacks: details.cache_creation_tokens, then the top level.
    let u = parse(r#"{"prompt_tokens":50,"prompt_tokens_details":{"cache_creation_tokens":7}}"#);
    assert_eq!(
        (u.input_tokens, u.cache_read_tokens, u.cache_write_tokens),
        (50, 0, 7)
    );
    let u = parse(
        r#"{"prompt_tokens":50,"cache_creation_input_tokens":9,"cache_read_input_tokens":11}"#,
    );
    assert_eq!(
        (u.input_tokens, u.cache_read_tokens, u.cache_write_tokens),
        (50, 11, 9)
    );
    assert_eq!(u.cache_sample.unwrap().hits, 11);
}

/// A refused connection must say WHY it failed (the reqwest source
/// chain), not just "error sending request".
#[tokio::test]
async fn connect_failure_reports_underlying_cause() {
    use crate::provider::Provider;
    let p = OpenAiProvider::new("http://127.0.0.1:1/v1", "sk-secret-fixture", "m")
        .with_client(reqwest::Client::builder().no_proxy().build().unwrap());
    let (tx, _rx) = mpsc::channel(8);
    let err = Provider::stream_turn(&p, &Context::default(), tx)
        .await
        .unwrap_err();
    assert!(err.starts_with("provider connection failed: "), "{err}");
    assert!(
        err.to_ascii_lowercase().contains("refused"),
        "missing cause: {err}"
    );
    assert!(!err.contains("sk-secret-fixture"), "{err}");
}

// Body span outcomes over a loopback gateway (see the Anthropic twin).
use crate::agent::worker_timeline::Outcome;
use crate::provider::sse::{test_body_ends as body_ends, test_serve_sse as serve};
use crate::provider::Provider;

const DELTA: &str =
    "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n";
const FINISH: &str =
    "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
const DONE: &str = "data: [DONE]\n\n";

fn leak(parts: &[&str]) -> &'static str {
    Box::leak(parts.concat().into_boxed_str())
}

fn provider(base: &str) -> OpenAiProvider {
    let mut p = OpenAiProvider::new(base, "k", "m")
        .with_client(reqwest::Client::builder().no_proxy().build().unwrap());
    p.retry = crate::provider::retry::RetryConfig {
        max_attempts: 0,
        transient_max_attempts: 0,
        ..Default::default()
    };
    p
}

async fn turn(p: &OpenAiProvider) -> Result<Usage, String> {
    let (tx, _rx) = mpsc::channel(64);
    Provider::stream_turn(p, &Context::default(), tx).await
}

/// `finish_reason` then `[DONE]` on a connection left open.
#[tokio::test]
async fn body_span_finish_and_done_end_body_ok() {
    let body = leak(&[DELTA, FINISH, DONE]);
    let p = provider(&serve(body, true).await);
    let (res, ends) = body_ends(tokio::time::timeout(
        std::time::Duration::from_secs(10),
        turn(&p),
    ))
    .await;
    res.expect("returns at [DONE]").expect("reply ok");
    assert_eq!(ends, vec![(Outcome::Ok, Some(body.len() as u64))]);
}

/// `finish_reason`, no `[DONE]`, never closed: the grace runs out.
#[tokio::test]
async fn body_span_finish_then_grace_ends_body_ok() {
    let body = leak(&[DELTA, FINISH]);
    let p = provider(&serve(body, true).await);
    let (res, ends) = body_ends(turn(&p)).await;
    res.expect("reply ok");
    assert_eq!(ends, vec![(Outcome::Ok, Some(body.len() as u64))]);
}

/// `finish_reason` then a plain EOF (no `[DONE]`).
#[tokio::test]
async fn body_span_finish_then_eof_ends_body_ok() {
    let body = leak(&[DELTA, FINISH]);
    let p = provider(&serve(body, false).await);
    let (res, ends) = body_ends(turn(&p)).await;
    res.expect("reply ok");
    assert_eq!(ends, vec![(Outcome::Ok, Some(body.len() as u64))]);
}

/// Closed before `finish_reason` / `[DONE]`: cut off, never `ok`.
#[tokio::test]
async fn body_span_cut_before_finish_is_not_ok() {
    let p = provider(&serve(DELTA, false).await);
    let (res, ends) = body_ends(turn(&p)).await;
    assert!(res.is_err(), "a cut-off reply is an error");
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert_eq!(ends[0].0, Outcome::Error);
}

/// Silent before `finish_reason` for the idle budget: `timeout`.
#[tokio::test]
async fn body_span_idle_before_finish_is_timeout() {
    let mut p = provider(&serve(DELTA, true).await);
    p.idle_timeout = Some(std::time::Duration::from_millis(200));
    let (res, ends) = body_ends(turn(&p)).await;
    assert!(res.is_err(), "an idle stream is an error");
    assert_eq!(
        ends.iter().map(|e| e.0).collect::<Vec<_>>(),
        vec![Outcome::Timeout]
    );
}

/// The caller drops the request mid-body (user cancel): `cancelled`.
#[tokio::test]
async fn body_span_dropped_mid_body_stays_cancelled() {
    let p = provider(&serve(DELTA, true).await);
    let (res, ends) = body_ends(tokio::time::timeout(
        std::time::Duration::from_millis(500),
        turn(&p),
    ))
    .await;
    assert!(res.is_err(), "still reading when dropped");
    assert_eq!(
        ends.iter().map(|e| e.0).collect::<Vec<_>>(),
        vec![Outcome::Cancelled]
    );
}

const SSE_HEAD: &str =
    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
const ERROR_HEAD: &str =
    "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n";

/// An HTTP error body is read only up to `ERROR_BODY_CAP`: an endless
/// error page cannot hang the turn or grow memory.
#[tokio::test]
async fn error_body_is_read_up_to_the_cap_only() {
    let body: &'static str = Box::leak(
        "x".repeat(crate::provider::ERROR_BODY_CAP * 2)
            .into_boxed_str(),
    );
    let base = crate::provider::sse::test_serve_raw(vec![(ERROR_HEAD, body)], true).await;
    let p = provider(&base);
    let res = tokio::time::timeout(std::time::Duration::from_secs(10), turn(&p))
        .await
        .expect("an endless error body must not hang the turn");
    let err = res.unwrap_err();
    assert!(err.starts_with("provider returned status 500: "), "{err}");
}

/// One SSE event larger than the per-event cap is a stream error.
#[tokio::test]
async fn oversized_sse_event_is_a_stream_error() {
    let big = format!(
        "data: {}",
        "x".repeat(crate::provider::sse::MAX_EVENT_BYTES + 1024)
    );
    let body: &'static str = Box::leak(big.into_boxed_str());
    let mut p = provider(&serve(body, true).await);
    p.idle_timeout = Some(std::time::Duration::from_secs(5));
    let (res, ends) = body_ends(tokio::time::timeout(
        std::time::Duration::from_secs(30),
        turn(&p),
    ))
    .await;
    let err = res.expect("bounded").unwrap_err();
    assert!(err.contains("larger than"), "{err}");
    assert_eq!(
        ends.iter().map(|e| e.0).collect::<Vec<_>>(),
        vec![Outcome::Error]
    );
}

/// A gateway error in a shape `WireChunk` cannot parse is recognized
/// by the shared `extract_gateway_error` and retried by the same rule
/// as Anthropic (nothing reached the caller yet, retryable message).
#[tokio::test]
async fn gateway_error_event_is_retried_like_anthropic() {
    const GATEWAY: &str =
        "data: {\"error\":{\"message\":\"overloaded, please retry\"},\"choices\":null}\n\n";
    let ok = leak(&[DELTA, FINISH, DONE]);
    let base =
        crate::provider::sse::test_serve_raw(vec![(SSE_HEAD, GATEWAY), (SSE_HEAD, ok)], false)
            .await;
    let mut p = provider(&base);
    p.retry = crate::provider::retry::RetryConfig {
        max_attempts: 2,
        transient_max_attempts: 2,
        base_delay: std::time::Duration::from_millis(1),
        jitter: 0.0,
        ..Default::default()
    };
    let (tx, mut rx) = mpsc::channel(64);
    Provider::stream_turn(&p, &Context::default(), tx)
        .await
        .expect("second try succeeds");
    let mut text = String::new();
    while let Some(ev) = rx.recv().await {
        if let AgentEvent::TextDelta { text: t, .. } = ev {
            text.push_str(&t);
        }
    }
    assert_eq!(text, "hi");
}

/// The same gateway error with retries exhausted surfaces as a
/// `gateway:` error and the body span ends `error`.
#[tokio::test]
async fn gateway_error_event_without_retries_is_an_error() {
    const GATEWAY: &str = "data: {\"error\":\"Claude API error\",\"status\":401,\"details\":\"nope\",\"choices\":null}\n\n";
    let p = provider(&serve(GATEWAY, true).await);
    let (res, ends) = body_ends(tokio::time::timeout(
        std::time::Duration::from_secs(10),
        turn(&p),
    ))
    .await;
    let err = res.expect("bounded").unwrap_err();
    assert!(err.contains("Claude API error"), "{err}");
    assert_eq!(
        ends.iter().map(|e| e.0).collect::<Vec<_>>(),
        vec![Outcome::Error]
    );
}

/// A non-JSON event that is no gateway error fails the turn through
/// the normal error path: the body span ends `error`, not `cancelled`.
#[tokio::test]
async fn non_json_event_is_an_error_with_body_span_error() {
    let p = provider(&serve("data: <html>bad gateway</html>\n\n", true).await);
    let (res, ends) = body_ends(tokio::time::timeout(
        std::time::Duration::from_secs(10),
        turn(&p),
    ))
    .await;
    let err = res.expect("bounded").unwrap_err();
    assert!(err.contains("JSON parse error"), "{err}");
    assert_eq!(
        ends.iter().map(|e| e.0).collect::<Vec<_>>(),
        vec![Outcome::Error]
    );
}
