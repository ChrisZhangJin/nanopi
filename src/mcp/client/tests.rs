use super::*;
use std::collections::BTreeMap;
use std::time::Instant;

fn config(script: &str) -> ServerConfig {
    ServerConfig::stdio(
        "fake",
        "sh",
        vec!["-c".to_string(), script.to_string()],
        BTreeMap::new(),
    )
}

/// Short timeouts so a hung server costs a test a fraction of a
/// second; every non-hanging test is bounded by the transport's own
/// death detection instead.
fn quick() -> ClientOptions {
    ClientOptions {
        initialize_timeout: Duration::from_secs(10),
        list_timeout: Duration::from_secs(10),
        call_timeout: Duration::from_secs(10),
    }
}

/// A shell fragment that answers `initialize` with `@VERSION@`
/// substituted and then consumes `notifications/initialized`.
/// Rejects the request if we did not ask for `2025-06-18`, so a
/// regression in the version we send fails the handshake test.
fn after_handshake(version: &str, body: &str) -> String {
    format!(
        r#"
            IFS= read -r line
            id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
            case "$line" in
                *'"protocolVersion":"2025-06-18"'*) ;;
                *) printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32602,"message":"wrong version"}}}}\n' "$id"; exit 9 ;;
            esac
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"{version}","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"fake","version":"1.0"}}}}}}\n' "$id"
            IFS= read -r line
            {body}
            "#
    )
}

/// A full fake: answers every method (`@VERSION@` is substituted), pages `tools/list` over three
/// cursors, and reports in `tools/call` whether it had seen
/// `notifications/initialized` — proving the ordering end to end.
const SERVER_LOOP: &str = r#"
        inited=0
        while IFS= read -r line; do
            id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
            case "$line" in
                *'"method":"initialize"'*)
                    case "$line" in
                        *'"protocolVersion":"2025-06-18"'*) ;;
                        *) printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"wrong version"}}\n' "$id"; exit 9 ;;
                    esac
                    printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"@VERSION@","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1.0"}}}\n' "$id" ;;
                *'"method":"notifications/initialized"'*) inited=1 ;;
                *'"method":"tools/list"'*)
                    cursor=$(printf '%s' "$line" | sed -n 's/.*"cursor":"\([^"]*\)".*/\1/p')
                    case "$cursor" in
                        "") printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"a","inputSchema":{"type":"object"}},{"name":"b","inputSchema":{"type":"object"}}],"nextCursor":"p2"}}\n' "$id" ;;
                        p2) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"c","inputSchema":{"type":"object"}},{"name":"d","inputSchema":{"type":"object"}}],"nextCursor":"p3"}}\n' "$id" ;;
                        *) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"e","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
                    esac ;;
                *'"method":"tools/call"'*)
                    case "$line" in
                        *'"name":"boom"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"kaput"}],"isError":true}}\n' "$id" ;;
                        *'"name":"nope"'*) printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"Unknown tool: nope"}}\n' "$id" ;;
                        *) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"inited=%s"}]}}\n' "$id" "$inited" ;;
                    esac ;;
            esac
        done
    "#;

fn full_server(version: &str) -> String {
    SERVER_LOOP.replace("@VERSION@", version)
}

#[cfg(unix)]
fn group_alive(pgid: u32) -> bool {
    unsafe { libc::killpg(pgid as libc::pid_t, 0) == 0 }
}

/// Every test that spawned a process ends here: shut down, then
/// require the whole group — server and anything it backgrounded —
/// to be gone.
#[cfg(unix)]
async fn assert_no_stray_process(client: McpClient) {
    let pid = client.pid().expect("a spawned server has a pid");
    client.shutdown().await;
    wait_for_group_exit(pid).await;
}

#[cfg(unix)]
async fn wait_for_group_exit(pid: u32) {
    for _ in 0..200 {
        if !group_alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("process group {pid} survived");
}

fn failed_reason(client: &McpClient) -> String {
    match client.state() {
        ConnectionState::Failed { reason } => reason,
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_handshake_completes_end_to_end() {
    let client = McpClient::connect_with(&config(&full_server("2025-06-18")), quick()).await;

    assert_eq!(client.state(), ConnectionState::Ready);
    assert_eq!(client.protocol_version(), Some("2025-06-18"));
    let info = &client.initialize_result().unwrap().server_info;
    assert_eq!(info.name, "fake");

    // The server only says `inited=1` if `initialized` reached it
    // before this call — the ordering the spec requires.
    let result = client.call_tool("echo", Map::new()).await.unwrap();
    assert!(!result.is_error);
    match &result.content[..] {
        [crate::mcp::protocol::ContentBlock::Text { text, .. }] => {
            assert_eq!(text, "inited=1")
        }
        other => panic!("unexpected content {other:?}"),
    }

    assert_no_stray_process(client).await;
}

#[cfg(unix)]
#[tokio::test]
async fn an_older_supported_version_is_accepted() {
    let client = McpClient::connect_with(&config(&full_server("2025-03-26")), quick()).await;
    assert_eq!(client.state(), ConnectionState::Ready);
    assert_eq!(client.protocol_version(), Some("2025-03-26"));
    assert_no_stray_process(client).await;
}

#[cfg(unix)]
#[tokio::test]
async fn an_unsupported_version_is_refused_and_the_server_stopped() {
    // `sleep` backgrounded so a lingering group would be visible.
    let script = format!("sleep 120 & {}", after_handshake("2099-01-01", "sleep 120"));
    let client = McpClient::connect_with(&config(&script), quick()).await;

    let reason = failed_reason(&client);
    assert!(reason.contains("2099-01-01"), "{reason}");
    assert!(
        reason.contains("2025-06-18"),
        "should say what we do speak: {reason}"
    );
    assert!(matches!(
        client.list_tools().await,
        Err(ClientError::NotReady { .. })
    ));
    // `connect` itself must have stopped it — a refused server is
    // not left running behind a `Failed` row.
    wait_for_group_exit(client.pid().unwrap()).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_paginated_list_returns_every_tool() {
    let client = McpClient::connect_with(&config(&full_server("2025-06-18")), quick()).await;

    let tools = client.list_tools().await.unwrap();
    let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "c", "d", "e"]);

    assert_no_stray_process(client).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_tool_error_and_a_protocol_error_stay_distinct() {
    let client = McpClient::connect_with(&config(&full_server("2025-06-18")), quick()).await;

    // The tool ran and failed: `Ok`, flagged, readable by the model.
    let failed = client.call_tool("boom", Map::new()).await.unwrap();
    assert!(failed.is_error);

    // The protocol refused the call: `Err(Rpc)`, with the code kept.
    match client.call_tool("nope", Map::new()).await {
        Err(ClientError::Rpc(e)) => {
            assert_eq!(e.code, crate::mcp::protocol::error_code::INVALID_PARAMS)
        }
        other => panic!("expected an RPC error, got {other:?}"),
    }
    // Neither is a dead connection.
    assert_eq!(client.state(), ConnectionState::Ready);

    assert_no_stray_process(client).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_server_that_dies_in_initialize_ends_failed_with_stderr() {
    let client = McpClient::connect_with(
        &config("echo 'npm ERR! 404 Not Found: @scope/server' >&2; exit 1"),
        quick(),
    )
    .await;

    let reason = failed_reason(&client);
    assert!(
        reason.contains("exit code 1"),
        "lost the exit status: {reason}"
    );
    assert!(reason.contains("npm ERR! 404"), "lost the stderr: {reason}");
    // Reachable as a state without anything aborting.
    assert!(matches!(
        client.call_tool("x", Map::new()).await,
        Err(ClientError::NotReady { .. })
    ));

    assert_no_stray_process(client).await;
}

#[tokio::test]
async fn a_server_that_cannot_be_spawned_is_failed_not_fatal() {
    let cfg = ServerConfig::stdio(
        "fake",
        "definitely-not-a-program-xyz",
        Vec::new(),
        BTreeMap::new(),
    );
    let client = McpClient::connect_with(&cfg, quick()).await;

    let reason = failed_reason(&client);
    assert!(reason.contains("definitely-not-a-program-xyz"), "{reason}");
    assert!(client.pid().is_none());
    // Idempotent and harmless with no process behind it.
    client.shutdown().await;
}

/// A dead `http` server is an ordinary `Failed` row: no panic, no
/// hang, a reason that says what could not be reached.
#[tokio::test]
async fn an_unreachable_http_server_ends_failed() {
    let cfg = ServerConfig::http("remote", "http://127.0.0.1:1/mcp", BTreeMap::new());
    let client = tokio::time::timeout(
        Duration::from_secs(5),
        McpClient::connect_with(&cfg, quick()),
    )
    .await
    .expect("connect must not hang");

    let reason = failed_reason(&client);
    assert!(reason.contains("cannot connect to 127.0.0.1:1"), "{reason}");
    assert!(client.pid().is_none());
    assert!(matches!(
        client.list_tools().await,
        Err(ClientError::NotReady { .. })
    ));
    client.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_server_that_answers_initialize_with_an_error_ends_failed() {
    let script = r#"
            IFS= read -r line
            id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"license expired"}}\n' "$id"
            echo 'checking license' >&2
            while IFS= read -r line; do :; done
        "#;
    let client = McpClient::connect_with(&config(script), quick()).await;

    let reason = failed_reason(&client);
    assert!(reason.contains("license expired"), "{reason}");
    assert_no_stray_process(client).await;
}

/// A hung server must cost startup its timeout and no more, and
/// must not outlive the failure that the timeout declared.
#[cfg(unix)]
#[tokio::test]
async fn a_hung_initialize_times_out_and_leaves_no_process() {
    let started = Instant::now();
    let client = McpClient::connect_with(
        &config("sleep 120 & while IFS= read -r line; do :; done"),
        ClientOptions {
            initialize_timeout: Duration::from_millis(300),
            ..quick()
        },
    )
    .await;

    let reason = failed_reason(&client);
    assert!(reason.contains("timed out"), "{reason}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    wait_for_group_exit(client.pid().unwrap()).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_server_that_repeats_a_cursor_is_stopped_loudly() {
    let script = after_handshake(
        "2025-06-18",
        r#"while IFS= read -r line; do
                id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"t","inputSchema":{"type":"object"}}],"nextCursor":"same"}}\n' "$id"
            done"#,
    );
    let client = McpClient::connect_with(&config(&script), quick()).await;
    assert_eq!(client.state(), ConnectionState::Ready);

    match client.list_tools().await {
        Err(ClientError::Protocol(msg)) => assert!(msg.contains("same"), "{msg}"),
        other => panic!("expected a protocol error, got {other:?}"),
    }
    // The listing was untrustworthy, the connection was not.
    assert_eq!(client.state(), ConnectionState::Ready);

    assert_no_stray_process(client).await;
}

/// Distinct cursors defeat the repeat check, so the page cap is
/// what stands between a hostile server and an endless startup.
#[cfg(unix)]
#[tokio::test]
async fn a_server_minting_endless_cursors_hits_the_page_cap() {
    let script = after_handshake(
        "2025-06-18",
        r#"n=0
            while IFS= read -r line; do
                id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                n=$((n+1))
                printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[],"nextCursor":"c%s"}}\n' "$id" "$n"
            done"#,
    );
    let client = McpClient::connect_with(&config(&script), quick()).await;

    match client.list_tools().await {
        Err(ClientError::Protocol(msg)) => {
            assert!(msg.contains(&MAX_LIST_PAGES.to_string()), "{msg}")
        }
        other => panic!("expected a protocol error, got {other:?}"),
    }

    assert_no_stray_process(client).await;
}

/// `tools/*` before `initialize` has completed is refused locally.
/// Asserted on the wire, not just on the return value: the server
/// logs every line it receives and must have received none.
#[cfg(unix)]
#[tokio::test]
async fn calls_before_ready_are_refused_without_sending_anything() {
    let log =
        std::env::temp_dir().join(format!("nanopi-mcp-client-{}-notready", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let script = format!(
        "while IFS= read -r line; do printf '%s\\n' \"$line\" >> '{}'; done",
        log.display()
    );
    let transport = Transport::connect(&config(&script)).await.unwrap();
    // Built directly: `connect` never hands out a `Connecting` client.
    let client = McpClient {
        name: "fake".to_string(),
        transport: Some(transport),
        state: Mutex::new(ConnectionState::Connecting),
        handshake: None,
        recovery: SessionRecovery::default(),
        options: quick(),
    };

    match client.list_tools().await {
        Err(ClientError::NotReady { state, .. }) => {
            assert!(state.contains("connecting"), "{state}")
        }
        other => panic!("expected NotReady, got {other:?}"),
    }
    assert!(matches!(
        client.call_tool("x", Map::new()).await,
        Err(ClientError::NotReady { .. })
    ));

    // Generous: a request that *was* sent would have been logged in
    // microseconds.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let logged = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&log);
    assert!(logged.is_empty(), "a request reached the server: {logged}");

    assert_no_stray_process(client).await;
}

/// Dies while idle: nobody is mid-call to notice, so the state has
/// to be learned from the transport.
#[cfg(unix)]
#[tokio::test]
async fn a_server_that_dies_while_idle_is_reported_failed() {
    let script = after_handshake("2025-06-18", "echo 'segfault in plugin' >&2; exit 4");
    let client = McpClient::connect_with(&config(&script), quick()).await;
    assert!(matches!(
        client.state(),
        ConnectionState::Ready | ConnectionState::Failed { .. }
    ));

    let mut reason = None;
    for _ in 0..200 {
        if let ConnectionState::Failed { reason: r } = client.state() {
            reason = Some(r);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let reason = reason.expect("the death was never reflected in state");
    assert!(reason.contains("exit code 4"), "{reason}");
    assert!(reason.contains("segfault in plugin"), "{reason}");

    assert_no_stray_process(client).await;
}

/// Dies during a call: the call errors, and state agrees with it
/// immediately rather than after some later observation.
#[cfg(unix)]
#[tokio::test]
async fn a_server_that_dies_mid_call_fails_the_call_and_the_state() {
    let script = after_handshake("2025-06-18", "IFS= read -r line; echo 'oom' >&2; exit 5");
    let client = McpClient::connect_with(&config(&script), quick()).await;
    assert_eq!(client.state(), ConnectionState::Ready);

    match client.call_tool("anything", Map::new()).await {
        Err(ClientError::Transport(TransportError::Closed(_))) => {}
        other => panic!("expected a closed transport, got {other:?}"),
    }
    let reason = failed_reason(&client);
    assert!(reason.contains("exit code 5"), "{reason}");
    assert!(reason.contains("oom"), "{reason}");
    // And the next call is refused locally, naming the cause.
    match client.call_tool("anything", Map::new()).await {
        Err(ClientError::NotReady { state, .. }) => {
            assert!(state.contains("exit code 5"), "{state}")
        }
        other => panic!("expected NotReady, got {other:?}"),
    }

    assert_no_stray_process(client).await;
}

/// A slow tool is not a dead server.
#[cfg(unix)]
#[tokio::test]
async fn a_call_timeout_leaves_the_client_ready() {
    let script = after_handshake("2025-06-18", "while IFS= read -r line; do :; done");
    let client = McpClient::connect_with(&config(&script), quick()).await;

    let err = client
        .call_tool_with_timeout("slow", Map::new(), Duration::from_millis(150))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ClientError::Transport(TransportError::Timeout { .. })),
        "{err:?}"
    );
    assert_eq!(client.state(), ConnectionState::Ready);

    assert_no_stray_process(client).await;
}

/// Declared-nothing servers (prompts/resources only) are healthy.
#[cfg(unix)]
#[tokio::test]
async fn a_server_without_the_tools_capability_lists_nothing() {
    let script = r#"
            IFS= read -r line
            id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
            printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"prompts":{}},"serverInfo":{"name":"p","version":"1"}}}\n' "$id"
            while IFS= read -r line; do
                case "$line" in
                    *'"method":"tools/'*) echo "unexpected: $line" >&2 ;;
                esac
            done
        "#;
    let client = McpClient::connect_with(&config(script), quick()).await;
    assert_eq!(client.state(), ConnectionState::Ready);

    assert!(client.list_tools().await.unwrap().is_empty());
    // Nothing was sent: the server complains on stderr if it got a line.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !client.diagnostics().contains("unexpected"),
        "{}",
        client.diagnostics()
    );

    assert_no_stray_process(client).await;
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_reads_back_as_failed_and_is_idempotent() {
    let client = McpClient::connect_with(&config(&full_server("2025-06-18")), quick()).await;
    client.shutdown().await;
    client.shutdown().await;

    let reason = failed_reason(&client);
    assert!(reason.contains("shut down"), "{reason}");
    assert!(matches!(
        client.list_tools().await,
        Err(ClientError::NotReady { .. })
    ));
    assert_no_stray_process(client).await;
}
