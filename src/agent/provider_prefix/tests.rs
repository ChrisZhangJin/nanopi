use super::*;
use crate::agent::loop_::Provider;
use crate::provider::{anthropic::AnthropicProvider, openai::OpenAiProvider};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

const MODEL: &str = "claude-opus-4-5";
const INSTRUCTION: &str = "Summarize the earlier messages.";
const ANTHROPIC_REPLY: &str = concat!(
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"fixture\"}}\n\n",
    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
);
const OPENAI_REPLY: &str = "data: {\"id\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"reply\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

fn context() -> Context {
    let mut ctx = Context {
        system: Some("Fixture system".into()),
        tools: vec![crate::agent::context::ToolSpec {
            name: "fixture".into(),
            description: "Fixture tool".into(),
            parameters: serde_json::json!({"type": "object"}),
        }],
        ..Default::default()
    };
    ctx.push_user_text("Fixture question");
    ctx
}

async fn fixture(replies: Vec<(&'static str, &'static str)>) -> (String, mpsc::Receiver<Vec<u8>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel(8);
    tokio::spawn(async move {
        for (status, reply) in replies {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut size = None;
            loop {
                let mut line = String::new();
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((key, value)) = line.split_once(':') {
                    if key.eq_ignore_ascii_case("content-length") {
                        size = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
            }
            let mut body = vec![0; size.unwrap()];
            socket.read_exact(&mut body).await.unwrap();
            tx.send(body).await.unwrap();
            let head = format!("HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", reply.len());
            let socket = socket.get_mut();
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    (base, rx)
}

async fn normal(provider: &dyn Provider, ctx: &Context) {
    let (tx, _rx) = mpsc::channel(16);
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        provider.stream_turn(ctx, tx),
    )
    .await
    .unwrap()
    .unwrap();
}

async fn append(
    provider: &dyn Provider,
    ctx: &Context,
) -> Result<Option<crate::event::Usage>, String> {
    let (tx, _rx) = mpsc::channel(16);
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        provider.stream_prefix_append(ctx, INSTRUCTION, tx),
    )
    .await
    .unwrap()
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

#[tokio::test]
async fn anthropic_sends_exact_checked_append() {
    let (base, mut captured) = fixture(vec![("200 OK", ANTHROPIC_REPLY); 2]).await;
    let p = AnthropicProvider::new(base, "fixture", MODEL)
        .with_client(client())
        .with_prompt_cache(Some(false));
    let ctx = context();
    let mut complete = ctx.clone();
    complete.push_assistant_text("reply");
    assert!(append(&p, &complete).await.unwrap().is_none());
    normal(&p, &ctx).await;
    let original = captured.recv().await.unwrap();
    assert_eq!(original, serde_json::to_vec(&p.wire_body(&ctx)).unwrap());
    assert!(append(&p, &ctx).await.unwrap().is_none());
    let mut changed = complete.clone();
    changed.system = Some("Different session prompt".into());
    assert!(append(&p, &changed).await.unwrap().is_none());
    changed = complete.clone();
    changed.push_assistant_text("x".repeat(250_000));
    assert!(append(&p, &changed).await.unwrap().is_none());
    assert!(append(&p, &complete).await.unwrap().is_some());
    let appended = captured.recv().await.unwrap();
    assert!(same_prefix_append(
        &p.wire_body(&complete),
        &serde_json::from_slice(&appended).unwrap()
    ));
    complete.push_user_text(INSTRUCTION);
    assert_eq!(
        appended,
        serde_json::to_vec(&p.wire_body(&complete)).unwrap()
    );
}

#[tokio::test]
async fn anthropic_does_not_retry_a_failed_append() {
    let (base, mut captured) = fixture(vec![
        ("200 OK", ANTHROPIC_REPLY),
        ("500 Internal Server Error", "fixture error"),
        ("200 OK", ANTHROPIC_REPLY),
    ])
    .await;
    let p = AnthropicProvider::new(base, "fixture", MODEL)
        .with_client(client())
        .with_prompt_cache(Some(false));
    let mut ctx = context();
    normal(&p, &ctx).await;
    captured.recv().await.unwrap();
    ctx.push_assistant_text("reply");
    assert!(append(&p, &ctx).await.unwrap_err().contains("500"));
    captured.recv().await.unwrap();
    assert!(captured.try_recv().is_err());
}

#[tokio::test]
async fn rolling_cache_markers_match_wire_bytes_and_prevent_append() {
    let (base_a, mut a) = fixture(vec![("200 OK", ANTHROPIC_REPLY)]).await;
    let (base_o, mut o) = fixture(vec![("200 OK", OPENAI_REPLY)]).await;
    let anthropic = AnthropicProvider::new(base_a, "fixture", MODEL)
        .with_client(client())
        .with_prompt_cache(Some(true));
    let openai = OpenAiProvider::new(base_o, "fixture", MODEL)
        .with_client(client())
        .with_prompt_cache(Some(true));
    let mut ctx = context();
    normal(&anthropic, &ctx).await;
    normal(&openai, &ctx).await;
    let body_a = anthropic.wire_body(&ctx);
    let body_o = openai.wire_body(&ctx);
    assert_eq!(
        a.recv().await.unwrap(),
        serde_json::to_vec(&body_a).unwrap()
    );
    assert_eq!(
        o.recv().await.unwrap(),
        serde_json::to_vec(&body_o).unwrap()
    );
    assert_eq!(
        body_a["messages"][0]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(body_o["messages"][1]["cache_control"]["type"], "ephemeral");
    ctx.push_assistant_text("reply");
    assert!(append(&anthropic, &ctx).await.unwrap().is_none());
    assert!(append(&openai, &ctx).await.unwrap().is_none());
    let before_a = anthropic.wire_body(&ctx);
    let before_o = openai.wire_body(&ctx);
    ctx.push_user_text(INSTRUCTION);
    assert!(!same_prefix_append(&before_a, &anthropic.wire_body(&ctx)));
    assert!(!same_prefix_append(&before_o, &openai.wire_body(&ctx)));
}
