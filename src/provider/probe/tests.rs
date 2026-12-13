use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn serve(
    kind: ApiKind,
    status: &str,
    body: &str,
    delay: Duration,
) -> (ResolvedEndpoint, tokio::task::JoinHandle<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/gateway", listener.local_addr().unwrap());
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buf = [0; 1024];
        loop {
            let n = socket.read(&mut buf).await.unwrap();
            assert!(n > 0);
            request.extend_from_slice(&buf[..n]);
            if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&request[..pos]).to_ascii_lowercase();
                let len: usize = headers
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                if request.len() >= pos + 4 + len {
                    break;
                }
            }
        }
        tokio::time::sleep(delay).await;
        let _ = socket.write_all(response.as_bytes()).await;
        String::from_utf8(request).unwrap()
    });
    let api_kind = Some(
        match kind {
            ApiKind::Openai => "openai",
            ApiKind::Anthropic => "anthropic",
        }
        .into(),
    );
    (
        ResolvedEndpoint {
            account_id: "office".into(),
            model: "gpt-5.6".into(),
            base_url,
            api_kind,
            api_key: "test-key".into(),
            provider: None,
            inline_think_tags: None,
            legacy_inline_key: false,
        },
        server,
    )
}

#[tokio::test]
async fn model_probe_uses_session_paths_auth_and_only_a_generic_prompt() {
    for (kind, path, auth, response) in [
        (
            ApiKind::Openai,
            "/gateway/chat/completions",
            "authorization: Bearer test-key",
            "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}]}\n\n",
        ),
        (
            ApiKind::Anthropic,
            "/gateway/v1/messages",
            "x-api-key: test-key",
            "data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"OK\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n",
        ),
    ] {
        let (ep, server) = serve(kind, "200 OK", response, Duration::ZERO).await;
        check(&ep, Duration::from_secs(2)).await.unwrap();
        let request = server.await.unwrap();
        assert!(
            request.starts_with(&format!("POST {path} HTTP/1.1")) && request.contains(auth),
            "{request}"
        );
        let body: Value =
            serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(
            body["messages"],
            json!([{"role":"user","content":"Say OK."}])
        );
        assert_eq!(body["model"], "gpt-5.6");
        assert!(body.get("tools").is_none() && body["stream"] == true);
    }
}

#[tokio::test]
async fn model_probe_rejects_http_errors_error_frames_truncation_and_timeouts() {
    for (status, body, expected) in [
        ("503 Unavailable", "private body", "HTTP 503"),
        (
            "200 OK",
            "data: {\"error\":{\"message\":\"private body\"}}\n\n",
            "endpoint reported a stream error",
        ),
        (
            "200 OK",
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
            "endpoint did not return a complete model reply",
        ),
    ] {
        let (ep, server) = serve(ApiKind::Openai, status, body, Duration::ZERO).await;
        assert_eq!(
            check(&ep, Duration::from_secs(2)).await.unwrap_err(),
            expected
        );
        server.await.unwrap();
    }
    let (ep, server) = serve(ApiKind::Openai, "200 OK", "", Duration::from_secs(5)).await;
    assert_eq!(
        check(&ep, Duration::from_millis(100)).await.unwrap_err(),
        "probe timed out"
    );
    server.abort();
}
