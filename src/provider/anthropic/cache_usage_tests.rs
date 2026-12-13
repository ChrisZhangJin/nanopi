use super::*;

#[test]
fn cumulative_usage_preserves_uncached_input_and_excludes_writes_from_hits() {
    let parse = |body| serde_json::from_str::<WireUsage>(body).unwrap();
    let mut w = parse(
        r#"{"input_tokens":60,"cache_read_input_tokens":0,"cache_creation_input_tokens":20}"#,
    );
    assert_eq!(w.normalized().cache_sample.unwrap().hits, 0);
    w.merge(parse(r#"{"output_tokens":5,"cache_read_input_tokens":20}"#));
    w.merge(parse(r#"{"output_tokens":12}"#));
    let u = w.normalized();
    assert_eq!(
        (u.input_tokens, u.output_tokens, u.cache_write_tokens),
        (100, 12, 20)
    );
    let sample = u.cache_sample.unwrap();
    assert_eq!((sample.hits, sample.input), (20, 100));
    assert!(
        parse(r#"{"input_tokens":100,"cache_creation_input_tokens":5}"#)
            .normalized()
            .cache_sample
            .is_none()
    );
}

/// A refused connection must say WHY it failed (the reqwest source
/// chain), not just "error sending request".
#[tokio::test]
async fn connect_failure_reports_underlying_cause() {
    use crate::provider::Provider;
    let p = AnthropicProvider::new("http://127.0.0.1:1", "sk-secret-fixture", "m")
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

// Body span outcomes over a loopback gateway: the timeline must record
// a reply that ended on the protocol's terms as `ok`, not `cancelled`.
use crate::agent::worker_timeline::Outcome;
use crate::provider::sse::{test_body_ends as body_ends, test_serve_sse as serve};
use crate::provider::Provider;

const START: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"usage\":{\"input_tokens\":3}}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n";
const STOP_REASON: &str = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n";
const MESSAGE_STOP: &str = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

fn leak(parts: &[&str]) -> &'static str {
    Box::leak(parts.concat().into_boxed_str())
}

fn provider(base: &str) -> AnthropicProvider {
    let mut p = AnthropicProvider::new(base, "k", "m")
        .with_client(reqwest::Client::builder().no_proxy().build().unwrap());
    p.retry = crate::provider::retry::RetryConfig {
        max_attempts: 0,
        transient_max_attempts: 0,
        ..Default::default()
    };
    p
}

async fn turn(p: &AnthropicProvider) -> Result<Usage, String> {
    let (tx, _rx) = mpsc::channel(64);
    Provider::stream_turn(p, &Context::default(), tx).await
}

/// `message_stop` with the connection still open: the adapter stops
/// reading and the body span ends `ok` with the bytes received.
#[tokio::test]
async fn body_span_message_stop_ends_body_ok() {
    let body = leak(&[START, STOP_REASON, MESSAGE_STOP]);
    let p = provider(&serve(body, true).await);
    let (res, ends) = body_ends(tokio::time::timeout(
        std::time::Duration::from_secs(10),
        turn(&p),
    ))
    .await;
    res.expect("returns at message_stop").expect("reply ok");
    assert_eq!(ends, vec![(Outcome::Ok, Some(body.len() as u64))]);
}

/// `stop_reason`, then a gateway that never closes: the grace runs
/// out and the reply (and its body span) is complete.
#[tokio::test]
async fn body_span_stop_reason_then_grace_ends_body_ok() {
    let body = leak(&[START, STOP_REASON]);
    let p = provider(&serve(body, true).await);
    let (res, ends) = body_ends(turn(&p)).await;
    res.expect("reply ok");
    assert_eq!(ends, vec![(Outcome::Ok, Some(body.len() as u64))]);
}

/// Closed before any stop marker: a cut-off reply, never `ok`.
#[tokio::test]
async fn body_span_cut_before_stop_is_not_ok() {
    let p = provider(&serve(START, false).await);
    let (res, ends) = body_ends(turn(&p)).await;
    assert!(res.is_err(), "a cut-off reply is an error");
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert_eq!(ends[0].0, Outcome::Error);
}

/// The caller drops the request mid-body (user cancel): `cancelled`.
#[tokio::test]
async fn body_span_dropped_mid_body_stays_cancelled() {
    let p = provider(&serve(START, true).await);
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

const ERROR_HEAD: &str =
    "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n";

/// An HTTP error body is read only up to `ERROR_BODY_CAP`: a gateway
/// that streams a huge error page and never closes cannot hang the
/// turn (or grow memory) waiting for its end.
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
    assert!(err.starts_with("HTTP 500: "), "{err}");
}

/// One SSE event larger than the per-event cap is a stream error, not
/// an unbounded buffer.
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

/// `tool_use` blocks get the same treatment as OpenAI tool calls: a
/// missing id becomes `call_{index}` (instead of the call vanishing),
/// gateway-mangled names are normalized, and an empty name surfaces
/// as `unknown`.
#[tokio::test]
async fn tool_use_without_id_gets_a_synthetic_id_and_normalized_name() {
    const TOOLS: &str = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\"}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"name\":\"Bash_tool\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\\\"ls\\\"}\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_2\",\"name\":\"\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );
    let p = provider(&serve(TOOLS, false).await);
    let (tx, mut rx) = mpsc::channel(64);
    Provider::stream_turn(&p, &Context::default(), tx)
        .await
        .expect("reply ok");
    let mut calls = Vec::new();
    while let Some(ev) = rx.recv().await {
        if let AgentEvent::ToolCall { call, .. } = ev {
            calls.push((call.id, call.name, call.arguments));
        }
    }
    assert_eq!(
        calls,
        vec![
            (
                "call_1".to_string(),
                "bash".to_string(),
                serde_json::json!({"command": "ls"})
            ),
            (
                "toolu_2".to_string(),
                "unknown".to_string(),
                serde_json::json!({})
            ),
        ]
    );
}
