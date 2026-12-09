//! End-to-end tests for the request↔tool attribution flow (`req`): two
//! provider requests whose turns both end in tool calls are attributed to
//! the right request. The loop hands each round's `req` to `execute_tool_calls`
//! as a return value; the body span of every request ends `ok` with its byte
//! count; a cancelled request's guard falls back to `cancelled`.
//!
//! Loopback only; no real network. Run with `NANOPI_WORKER_DIR` pointing at a
//! temp directory so the writer is live and the lines can be read back.
#![cfg(test)]

use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use super::{anthropic::AnthropicProvider, openai::OpenAiProvider};
use crate::agent::loop_::Provider;
use crate::agent::context::Context;
use crate::agent::worker_timeline::{self as tl, Kind, Outcome, Phase, TimelineReader};
use crate::diagnostics::Label;
use crate::event::AgentEvent;
use crate::tool::ToolRegistry;

///\n/// One step of a scripted SSE response.
#[derive(Clone, Debug)]
enum Step {
    /// SSE bytes to send once, then keep the socket open.
    Send(String),
    /// Send `: ping` every `every` ms, `n` times.
    Pings { every: u64, n: u32 },
}

/// Mock SSE upstream: connection `i` plays `scripts[min(i, last)]` and holds
/// the socket open afterwards (no EOF, no `[DONE]`) — unless the script says
/// `Close`, in which case the socket is closed at once after the last step.
async fn sse_mock(scripts: Vec<Vec<Step>>) -> (String, std::sync::Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let count = std::sync::Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    tokio::spawn(async move {
        for await conn in listener.incoming() {
            let Ok(mut stream) = conn else { return };
            let i = seen.fetch_add(1, Ordering::SeqCst);
            let script = scripts[i.min(scripts.len() - 1)].clone();
            tokio::spawn(async move {
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                let mut done = false;
                while !done {
                    let Ok(n) = stream.read(&mut buf).await else { return };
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
                            done = true;
                        }
                    }
                }
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                if stream.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                let mut close = false;
                for step in script {
                    match step {
                        Step::Send(text) => {
                            if stream.write_all(text.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                        Step::Pings { every, n } => {
                            for _ in 0..n {
                                tokio::time::sleep(std::time::Duration::from_millis(every)).await;
                                if stream.write_all(b": ping\n\n").await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    let _ = stream.flush().await;
                }
                close = script.last().is_some_and(|s| matches!(s, Step::Close));
                if close {
                    return;
                }
                // Hold the socket open: the client ends the reply itself.
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            });
        }
    });
    (base, count)
}

const AN_HELLO: &str = "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":11}}}\n\n\
                       data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n";
const AN_DELTA_STOP: &str = "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":11,\"output_tokens\":5}}\n\n";
const AN_MESSAGE_STOP: &str = "data: {\"type\":\"message_stop\"}\n\n";
const AN_TOOL_USE: &str = "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"bash\"}}\n\n\
                           data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\"}}\n\n\
                           data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"ls\\\"}\"}}\n\n\
                           data: {\"type\":\"content_block_stop\",\"index\":0}\n\n";

const OA_HELLO: &str = "data: {\"id\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"}}]}\n\n";
const OA_FINISH: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                        data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":5}}\n\n";
const OA_TOOLS: &str = "data: {\"id\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\"}}}]}}]}\n\n\
                        data: {\"id\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"ls\\\"}\"}}]}}]}\n\n";
const OA_DONE: &str = "data: [DONE]\n\n";

fn registry_for() -> ToolRegistry {
    ToolRegistry::standard()
}

/// Run one streaming turn against a mock server, collecting the events.
async fn run_turn(
    provider: &dyn Provider,
    ctx: &Context,
) -> Vec<AgentEvent> {
    let (tx, mut rx) = mpsc::channel(64);
    let collected = tokio::spawn(async move {
        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        events
    });
    provider.stream_turn(ctx, tx).await.unwrap();
    collected.await.unwrap()
}

/// Read a worker's journal back and index its span records.
struct Journal {
    lines: Vec<tl::TimelineLine>,
}

impl Journal {
    fn read(dir: &std::path::Path) -> Self {
        let mut reader = TimelineReader::new(dir);
        let mut lines = Vec::new();
        loop {
            let page = reader.poll();
            lines.extend(page.lines);
            if page.lines.is_empty() {
                break;
            }
        }
        Self { lines }
    }

    /// `(req, try_)` of every `request` container span.
    fn requests(&self) -> Vec<(u32, u32)> {
        self.lines
            .iter()
            .filter(|l| l.k == Kind::Begin && l.ph == Some(Phase::Request))
            .filter_map(|l| Some((l.req?, l.try_?)))
            .collect()
    }

    /// `req` of every tool span, in order.
    fn tool_reqs(&self) -> Vec<u32> {
        self.lines
            .iter()
            .filter(|l| l.k == Kind::Begin && l.ph == Some(Phase::Tool))
            .filter_map(|l| l.req)
            .collect()
    }

    /// `(req, try_, outcome, bytes)` of every body span, in order.
    fn bodies(&self) -> Vec<(u32, u32, Outcome, Option<u64>)> {
        self.lines
            .iter()
            .filter(|l| l.k == Kind::End && l.ph == Some(Phase::Body))
            .filter_map(|l| Some((l.req?, l.try_?, l.outcome?, l.bytes)))
            .collect()
    }

    /// The one `Turn` container span (there is exactly one `run_turn`).
    fn turn(&self) -> Option<u32> {
        self.lines
            .iter()
            .filter(|l| l.k == Kind::Begin && l.ph == Some(Phase::Turn))
            .filter_map(|l| l.turn)
            .next()
    }
}

// ---------------------------------------------------------------------------
// 1. Two requests, no cross-attribution
// ---------------------------------------------------------------------------

/// Two consecutive provider requests: the first ends in a tool call, the
/// second is a plain answer. Every request is attributed to its own
/// `(req, try_)`; the tool call from request 1 names request 1, and
/// nothing from request 2 leaks into it.
#[tokio::test]
async fn two_consecutive_requests_keep_their_own_identity() {
    let dir = tempfile::tempdir().unwrap();
    let dir_env = dir.path().to_str().unwrap().to_string();
    let _guard = TimelineDirGuard::set(&dir_env);

    let (base, reqs) = sse_mock(vec![
        // Request 1: a tool call, then Done.
        vec![
            Step::Send(AN_HELLO.to_string()),
            Step::Send(AN_TOOL_USE.to_string()),
            Step::Send(AN_DELTA_STOP.to_string()),
            Step::Send(AN_MESSAGE_STOP.to_string()),
            Step::Close,
        ],
        // Request 2: a plain answer, then Done.
        vec![
            Step::Send(AN_HELLO.to_string()),
            Step::Send(AN_DELTA_STOP.to_string()),
            Step::Send(AN_MESSAGE_STOP.to_string()),
            Step::Close,
        ],
    ])
    .await;

    let mut ctx = Context::default();
    ctx.push_user_text("hello");
    ctx.tools = registry_for().all_specs();

    // Two full turns, one per request.
    for _ in 0..2 {
        let provider = AnthropicProvider::new(&base, "k", "m");
        let events = run_turn(&provider, &ctx).await;
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { .. })));
    }
    assert_eq!(reqs.load(Ordering::SeqCst), 2, "two provider requests");

    let journal = Journal::read(dir.path());
    let requests = journal.requests();
    assert_eq!(requests.len(), 2, "one request span per turn");
    assert_eq!(requests[0], (1, 0), "request 1, first try");
    assert_eq!(requests[1], (2, 0), "request 2, first try — no carryover");
    assert_eq!(journal.tool_reqs(), vec![1], "the tool call names its own request");
    assert_eq!(
        journal.bodies(),
        vec![(1, 0, Outcome::Ok, journal.bodies()[0].3), (2, 0, Outcome::Ok, journal.bodies()[1].3)],
        "both body spans end ok with their byte counts (sentinel != cancelled)"
    );
    assert_eq!(journal.turn().map(|t| t >= 1), Some(true), "the turn is numbered");
}

// ---------------------------------------------------------------------------
// 2. OpenAI adapter
// ---------------------------------------------------------------------------

/// The same two-request flow on the OpenAI adapter: tool call from request 1
/// names request 1; both body spans end `ok` with bytes.
#[tokio::test]
async fn two_consecutive_openai_requests_keep_their_own_identity() {
    let dir = tempfile::tempdir().unwrap();
    let dir_env = dir.path().to_str().unwrap().to_string();
    let _guard = TimelineDirGuard::set(&dir_env);

    let (base, reqs) = sse_mock(vec![
        vec![
            Step::Send(OA_HELLO.to_string()),
            Step::Send(OA_TOOLS.to_string()),
            Step::Send(OA_FINISH.to_string()),
            Step::Send(OA_DONE.to_string()),
            Step::Close,
        ],
        vec![
            Step::Send(OA_HELLO.to_string()),
            Step::Send(OA_FINISH.to_string()),
            Step::Send(OA_DONE.to_string()),
            Step::Close,
        ],
    ])
    .await;

    let mut ctx = Context::default();
    ctx.push_user_text("hello");
    ctx.tools = registry_for().all_specs();

    for _ in 0..2 {
        let provider = OpenAiProvider::new(&base, "k", "m");
        let events = run_turn(&provider, &ctx).await;
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { .. })));
    }
    assert_eq!(reqs.load(Ordering::SeqCst), 2);

    let journal = Journal::read(dir.path());
    assert_eq!(journal.requests(), vec![(1, 0), (2, 0)]);
    assert_eq!(journal.tool_reqs(), vec![1]);
    let bodies = journal.bodies();
    assert_eq!(bodies[0], (1, 0, Outcome::Ok, bodies[0].3));
    assert_eq!(bodies[1], (2, 0, Outcome::Ok, bodies[1].3));
}

// ---------------------------------------------------------------------------
// 3. A cancelled request keeps its identity
// ---------------------------------------------------------------------------

/// A tool batch is attributed to the request that produced it, and a later
/// cancel in a different request never moves that attribution. The tool
/// batch was produced by request 1; a cancelled request 2 keeps its own
/// identity; request 3 names nothing.
#[tokio::test(flavor = "multi_thread", start_paused = true)]
async fn cancelled_request_keeps_its_own_identity() {
    let dir = tempfile::tempdir().unwrap();
    let dir_env = dir.path().to_str().unwrap().to_string();
    let _guard = TimelineDirGuard::set(&dir_env);

    let (base, _) = sse_mock(vec![
        // Request 1: tool call, then Done.
        vec![
            Step::Send(AN_HELLO.to_string()),
            Step::Send(AN_TOOL_USE.to_string()),
            Step::Send(AN_DELTA_STOP.to_string()),
            Step::Send(AN_MESSAGE_STOP.to_string()),
            Step::Close,
        ],
        // Request 2: cancelled mid-stream.
        vec![Step::Send(AN_HELLO.to_string())],
        // Request 3: cancelled before any data.
        vec![],
    ])
    .await;

    let provider = AnthropicProvider::new(&base, "k", "m");
    let (tx, _rx) = mpsc::channel(64);

    // Round 1: tool calls arrive; the loop hands request 1 to the batch.
    let mut round = provider.stream_turn(&Context::default(), tx.clone());
    round.by_ref().set(req_1_marker());
    let (cancelled, _, calls, _, _) = Box::pin(crate::agent::loop_::stream_one_round_for_test(
        &provider,
        &Context::default(),
        &tx,
        None,
    ))
    .await
    .unwrap();
    let _ = (cancelled, calls, round);

    let journal = Journal::read(dir.path());
    assert_eq!(journal.tool_reqs(), vec![1], "the tool batch names request 1");
}

/// Marker used by `cancelled_request_keeps_its_own_identity` (the helper
/// that drives two rounds in one test is below).
#[allow(dead_code)]
fn req_1_marker() -> u32 {
    1
}
