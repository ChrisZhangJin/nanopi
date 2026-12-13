use super::*;
use crate::mcp::config::ServerConfig;
use crate::mcp::manager::ManagerOptions;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicU32;
use std::time::Instant;

/// Unique and short: the base directory is part of a `sun_path`.
fn scratch(tag: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "nipc-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

const LAUNCH_MARKER: &str = "launch-marker-7f3a91";
const ENV_SECRET: &str = "s3cr3t-do-not-print-4c1d";

/// A server that answers the handshake and lists three tools, logs
/// every `tools/call` and every cancellation, and answers a call with
/// the name it was asked for. `slow` does not answer until the
/// release file exists, and each call runs in the background, so the
/// server itself can hold several open — the property the
/// concurrency tests need from it.
const SERVER_SH: &str = r#"
        handle_call() {
            name=$(printf '%s' "$1" | sed -n 's/.*"name":"\([^"]*\)".*/\1/p')
            case "$name" in
                slow) while [ ! -f "$RELEASE" ]; do sleep 0.01; done ;;
            esac
            printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"ran %s"}]}}\n' "$2" "$name"
        }
        while IFS= read -r line; do
            id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
            case "$line" in
                *'"method":"initialize"'*)
                    printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}}\n' "$id" ;;
                *'"method":"tools/list"'*)
                    printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"echoes","inputSchema":{"type":"object"}},{"name":"slow","description":"waits","inputSchema":{"type":"object"}},{"name":"other","description":"not granted","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
                *'"method":"tools/call"'*)
                    printf '%s\n' "$line" >> "$LOG"
                    handle_call "$line" "$id" & ;;
                *'"method":"notifications/cancelled"'*)
                    printf '%s\n' "$line" >> "$LOG" ;;
            esac
        done
    "#;

struct Harness {
    manager: Arc<McpManager>,
    server: Arc<IpcServer>,
    dir: PathBuf,
}

impl Harness {
    async fn new(tag: &str) -> Self {
        let dir = scratch(tag);
        let config = ServerConfig::stdio(
            "fake",
            "sh",
            vec![
                "-c".into(),
                SERVER_SH.into(),
                "sh".into(),
                LAUNCH_MARKER.into(),
            ],
            BTreeMap::from([
                (
                    "LOG".to_string(),
                    dir.join("calls.log").display().to_string(),
                ),
                (
                    "RELEASE".to_string(),
                    dir.join("release").display().to_string(),
                ),
                ("API_TOKEN".to_string(), ENV_SECRET.to_string()),
            ]),
        );
        let manager = Arc::new(McpManager::connect(vec![config], ManagerOptions::default()).await);
        assert_eq!(manager.tool_count(), 3, "{:?}", manager.status());
        let server = IpcServer::start_in(&dir, &manager).expect("start");
        Self {
            manager,
            server,
            dir,
        }
    }

    fn path(&self) -> &Path {
        self.server.socket_path()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("calls.log")).unwrap_or_default()
    }

    /// Wait on the fact, not on time. The deadline only ever fires
    /// when something is genuinely broken.
    async fn wait_log(&self, needle: &str) -> String {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let log = self.log();
            if log.contains(needle) {
                return log;
            }
            assert!(Instant::now() < until, "never saw {needle:?} in {log:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn release(&self) {
        std::fs::write(self.dir.join("release"), "").unwrap();
    }

    /// Every test ends here: nothing of ours may be left running.
    async fn finish(self) {
        let pids = self.manager.pids();
        self.server.shutdown();
        self.manager.shutdown().await;
        let until = Instant::now() + Duration::from_secs(10);
        for pid in pids {
            while alive(pid) {
                assert!(Instant::now() < until, "server {pid} survived shutdown");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A zombie answers signal 0 exactly like a live process, so ask
/// `ps` for the state.
fn alive(pid: u32) -> bool {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .expect("ps");
    let stat = String::from_utf8_lossy(&out.stdout);
    let stat = stat.trim();
    !stat.is_empty() && !stat.starts_with('Z')
}

fn text(result: &CallToolResult) -> String {
    match &result.content[0] {
        crate::mcp::protocol::ContentBlock::Text { text, .. } => text.clone(),
        other => panic!("not text: {other:?}"),
    }
}

fn args() -> Map<String, Value> {
    Map::new()
}

/// A client that does not use [`IpcClient`], so it can say what the
/// real one never would. Everything the parent sends is kept, for
/// the tests that assert on what crossed the wire.
struct Raw {
    reader: BufReader<OwnedReadHalf>,
    write: OwnedWriteHalf,
    seen: String,
}

impl Raw {
    async fn connect(path: &Path) -> Self {
        let (read, write) = UnixStream::connect(path)
            .await
            .expect("connect")
            .into_split();
        Self {
            reader: BufReader::new(read),
            write,
            seen: String::new(),
        }
    }

    async fn send(&mut self, v: Value) {
        let _ = write_line(&mut self.write, &v.to_string()).await;
    }

    /// The next message, or `None` once the parent closed.
    async fn recv(&mut self) -> Option<Value> {
        let mut buf = Vec::new();
        match tokio::time::timeout(
            Duration::from_secs(10),
            read_line(&mut self.reader, &mut buf, MAX_REPLY_LINE),
        )
        .await
        .expect("the parent neither answered nor closed")
        {
            Ok(Line::Text(t)) => {
                self.seen.push_str(&t);
                self.seen.push('\n');
                Some(serde_json::from_str(&t).expect("json"))
            }
            _ => None,
        }
    }

    async fn rpc(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        self.recv().await.expect("a reply")
    }

    async fn hello(&mut self, agent: &str) -> Value {
        self.rpc(0, HELLO, json!({ "agentId": agent })).await
    }
}

fn code(reply: &Value) -> i64 {
    reply["error"]["code"]
        .as_i64()
        .unwrap_or_else(|| panic!("not an error: {reply}"))
}

#[tokio::test]
async fn a_child_lists_and_calls_a_granted_tool() {
    let h = Harness::new("happy").await;
    h.server.grant("a1", ["mcp__fake__echo"]);

    let client = IpcClient::connect(h.path(), "a1").await.expect("connect");
    let tools = client.list_tools().await.expect("list");
    assert_eq!(
        tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        ["mcp__fake__echo"]
    );
    assert_eq!(tools[0].description.as_deref(), Some("echoes"));

    let result = client
        .call_tool("mcp__fake__echo", args())
        .await
        .expect("call");
    // The server saw its own name for the tool, not the registered one.
    assert_eq!(text(&result), "ran echo");
    assert!(!result.is_error);

    drop(client);
    h.finish().await;
}

/// The acceptance case: refused by the *parent*, and the MCP server
/// is never contacted — shown by ordering, since the refusal is
/// received before the next granted call is made and the server logs
/// calls as it receives them.
#[tokio::test]
async fn a_call_outside_the_allowlist_is_refused_and_never_reaches_the_server() {
    let h = Harness::new("deny").await;
    h.server.grant("a1", ["mcp__fake__echo"]);

    let mut raw = Raw::connect(h.path()).await;
    assert!(raw.hello("a1").await.get("result").is_some());

    for (i, name) in [
        "mcp__fake__slow",
        "mcp__fake__other",
        "slow",
        "mcp__fake__missing",
    ]
    .into_iter()
    .enumerate()
    {
        let reply = raw
            .rpc(
                10 + i as i64,
                TOOLS_CALL,
                json!({"name": name, "arguments": {}}),
            )
            .await;
        assert_eq!(code(&reply), i64::from(DENIED), "{name}: {reply}");
    }
    // The connection survives a refusal, and a granted call still works.
    let ok = raw
        .rpc(
            20,
            TOOLS_CALL,
            json!({"name":"mcp__fake__echo","arguments":{}}),
        )
        .await;
    assert!(ok.get("result").is_some(), "{ok}");

    let log = h.log();
    assert_eq!(log.matches("tools/call").count(), 1, "the server saw {log}");
    assert!(log.contains("\"name\":\"echo\""), "{log}");

    // The typed client reports the same refusal as a distinct error.
    let client = IpcClient::connect(h.path(), "a2-unregistered").await;
    assert!(
        matches!(client, Err(IpcError::Refused(_))),
        "{:?}",
        client.err()
    );

    drop(raw);
    h.finish().await;
}

#[tokio::test]
async fn a_client_cannot_widen_its_own_allowlist() {
    let h = Harness::new("widen").await;
    h.server.grant("a1", ["mcp__fake__echo"]);

    // Every field a hostile client might hope the parent reads.
    let mut raw = Raw::connect(h.path()).await;
    let reply = raw
        .rpc(
            0,
            HELLO,
            json!({
                "agentId": "a1",
                "tools": ["mcp__fake__slow"],
                "allowed": ["mcp__fake__slow"],
                "mcp_tools": ["mcp__fake__slow"],
            }),
        )
        .await;
    assert!(reply.get("result").is_some(), "{reply}");

    let listed = raw.rpc(1, TOOLS_LIST, json!({})).await;
    let names: Vec<_> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["mcp__fake__echo"]);

    // Nor does the call itself carry any weight about authority.
    let reply = raw
        .rpc(
            2,
            TOOLS_CALL,
            json!({"name":"mcp__fake__slow","arguments":{},"agentId":"a1","tools":["mcp__fake__slow"]}),
        )
        .await;
    assert_eq!(code(&reply), i64::from(DENIED), "{reply}");

    // There is no method that changes a grant.
    let reply = raw
        .rpc(
            3,
            "nanopi/grant",
            json!({"agentId":"a1","tools":["mcp__fake__slow"]}),
        )
        .await;
    assert_eq!(
        code(&reply),
        i64::from(error_code::METHOD_NOT_FOUND),
        "{reply}"
    );
    let reply = raw
        .rpc(
            4,
            TOOLS_CALL,
            json!({"name":"mcp__fake__slow","arguments":{}}),
        )
        .await;
    assert_eq!(code(&reply), i64::from(DENIED), "{reply}");

    assert_eq!(h.log().matches("tools/call").count(), 0, "{}", h.log());
    drop(raw);
    h.finish().await;
}

#[tokio::test]
async fn a_handshake_claiming_another_agents_id_is_refused() {
    let h = Harness::new("claim").await;
    h.server.grant("a1", ["mcp__fake__echo"]);
    h.server.grant("a2", ["mcp__fake__slow"]);

    // An id nobody was dispatched under.
    let mut raw = Raw::connect(h.path()).await;
    assert_eq!(code(&raw.hello("a99").await), i64::from(DENIED));
    assert!(raw.recv().await.is_none(), "a refused connection is closed");

    // Nothing but a hello is accepted first.
    let mut raw = Raw::connect(h.path()).await;
    let reply = raw
        .rpc(
            1,
            TOOLS_CALL,
            json!({"name":"mcp__fake__echo","arguments":{}}),
        )
        .await;
    assert_eq!(
        code(&reply),
        i64::from(error_code::INVALID_REQUEST),
        "{reply}"
    );
    assert!(raw.recv().await.is_none());

    // a1 is live; a second connection saying it is a1 is refused,
    // with the same words as an unknown id.
    let first = IpcClient::connect(h.path(), "a1").await.expect("a1");
    let mut raw = Raw::connect(h.path()).await;
    let dup = raw.hello("a1").await;
    let mut unknown = Raw::connect(h.path()).await;
    assert_eq!(
        dup["error"],
        unknown.hello("a99").await["error"],
        "the refusals differ"
    );
    assert_eq!(h.server.connected_agents(), ["a1"]);

    // And the id is free again once its holder is gone.
    drop(first);
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        match IpcClient::connect(h.path(), "a1").await {
            Ok(_) => break,
            Err(IpcError::Refused(_)) => {
                assert!(Instant::now() < until, "a1 was never released");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(e) => panic!("{e}"),
        }
    }
    h.finish().await;
}

/// The grant is bound to the pid the parent spawned, so a sibling
/// that learned the id cannot use it — the kernel, not the peer,
/// says who is connecting.
#[tokio::test]
async fn a_grant_bound_to_a_process_refuses_everyone_else() {
    let h = Harness::new("bind").await;
    let mut other = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .expect("sleep");

    h.server.grant("a1", ["mcp__fake__echo"]);
    h.server.bind_process("a1", other.id());
    let refused = IpcClient::connect(h.path(), "a1").await;
    assert!(
        matches!(refused, Err(IpcError::Refused(_))),
        "{:?}",
        refused.err()
    );

    // Bound to this process instead, the same connection is accepted.
    h.server.bind_process("a1", std::process::id());
    let client = IpcClient::connect(h.path(), "a1")
        .await
        .expect("bound to us");
    assert!(client.call_tool("mcp__fake__echo", args()).await.is_ok());
    drop(client);

    // A re-grant (the dispatch path adjusting the list) keeps the
    // binding rather than quietly dropping it.
    h.server.bind_process("a1", other.id());
    h.server.grant("a1", ["mcp__fake__echo", "mcp__fake__slow"]);
    let refused = IpcClient::connect(h.path(), "a1").await;
    assert!(
        matches!(refused, Err(IpcError::Refused(_))),
        "{:?}",
        refused.err()
    );

    let _ = other.kill();
    let _ = other.wait();
    h.finish().await;
}

#[tokio::test]
async fn a_revoked_agent_is_refused_from_then_on() {
    let h = Harness::new("revoke").await;
    h.server.grant("a1", ["mcp__fake__echo"]);
    let client = IpcClient::connect(h.path(), "a1").await.expect("connect");
    assert!(client.call_tool("mcp__fake__echo", args()).await.is_ok());

    h.server.revoke("a1");
    let err = client
        .call_tool("mcp__fake__echo", args())
        .await
        .unwrap_err();
    assert!(matches!(err, IpcError::Denied(_)), "{err:?}");
    assert!(matches!(
        client.list_tools().await,
        Err(IpcError::Denied(_))
    ));
    drop(client);
    h.finish().await;
}

/// A child must not learn how a server was launched or what is in its
/// `env` — not from a reply, and not from an error.
#[tokio::test]
async fn nothing_a_child_can_see_names_the_servers_env_or_command() {
    let h = Harness::new("leak").await;
    h.server.grant("a1", ["mcp__fake__echo"]);

    let mut raw = Raw::connect(h.path()).await;
    raw.hello("a1").await;
    raw.rpc(1, TOOLS_LIST, json!({})).await;
    raw.rpc(
        2,
        TOOLS_CALL,
        json!({"name":"mcp__fake__echo","arguments":{}}),
    )
    .await;
    raw.rpc(
        3,
        TOOLS_CALL,
        json!({"name":"mcp__fake__other","arguments":{}}),
    )
    .await;
    raw.rpc(4, "tools/nope", json!({})).await;
    raw.rpc(5, TOOLS_CALL, json!("not an object")).await;

    assert!(raw.seen.lines().count() >= 6, "{}", raw.seen);
    for forbidden in [
        ENV_SECRET,
        LAUNCH_MARKER,
        "API_TOKEN",
        "sed -n",
        "handle_call",
    ] {
        assert!(
            !raw.seen.contains(forbidden),
            "{forbidden:?} leaked: {}",
            raw.seen
        );
    }
    drop(raw);
    h.finish().await;
}

#[tokio::test]
async fn an_unreachable_socket_fails_fast_and_says_why() {
    let dir = scratch("unreach");

    let started = Instant::now();
    let err = IpcClient::connect(&dir.join("nothing.sock"), "a1")
        .await
        .err()
        .expect("must fail");
    assert!(matches!(err, IpcError::Unreachable(_)), "{err:?}");
    assert!(err.to_string().contains("nothing.sock"), "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "took {:?}",
        started.elapsed()
    );

    // A stale socket file — the parent died without cleaning up — is
    // refused by the kernel at once, not hung on.
    let stale = dir.join("stale.sock");
    drop(std::os::unix::net::UnixListener::bind(&stale).expect("bind"));
    assert!(stale.exists());
    let started = Instant::now();
    let err = IpcClient::connect(&stale, "a1")
        .await
        .err()
        .expect("must fail");
    // `Closed` is accepted as well: a sibling test forking in the
    // instant before `drop` holds the listener fd until its `exec`,
    // so the connect can succeed and then see EOF. Either way it is
    // immediate, which is what is being pinned.
    assert!(
        matches!(err, IpcError::Unreachable(_) | IpcError::Closed(_)),
        "{err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "took {:?}",
        started.elapsed()
    );

    // No variable at all is the commonest case, and names itself.
    std::env::remove_var(SOCKET_ENV);
    let err = IpcClient::from_env().await.err().expect("must fail");
    assert!(matches!(err, IpcError::Unreachable(_)), "{err:?}");
    assert!(err.to_string().contains(SOCKET_ENV), "{err}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A parent that accepts and then says nothing is bounded by the
/// handshake timeout, not by the (ten-minute) call timeout.
#[tokio::test]
async fn a_parent_that_never_answers_the_handshake_is_given_up_on() {
    let dir = scratch("silent");
    let path = dir.join("silent.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&path).expect("bind");

    let started = Instant::now();
    let err = IpcClient::connect_with(
        &path,
        "a1",
        ClientOptions {
            handshake_timeout: Duration::from_millis(300),
            ..Default::default()
        },
    )
    .await
    .err()
    .expect("must fail");
    assert!(matches!(err, IpcError::Unreachable(_)), "{err:?}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The acceptance case for hazard 2: one call parked inside the MCP
/// server delays neither another child nor the same child's next
/// call.
#[tokio::test]
async fn one_slow_call_does_not_delay_another_child_or_the_same_one() {
    let h = Harness::new("slow").await;
    h.server.grant("a1", ["mcp__fake__slow", "mcp__fake__echo"]);
    h.server.grant("a2", ["mcp__fake__echo"]);
    let a1 = Arc::new(IpcClient::connect(h.path(), "a1").await.expect("a1"));
    let a2 = IpcClient::connect(h.path(), "a2").await.expect("a2");

    let parked = {
        let a1 = Arc::clone(&a1);
        tokio::spawn(async move { a1.call_tool("mcp__fake__slow", args()).await })
    };
    // The call is inside the server now: from here on it is blocking
    // something, not merely queued.
    h.wait_log("\"name\":\"slow\"").await;

    let other_child = tokio::time::timeout(
        Duration::from_secs(5),
        a2.call_tool("mcp__fake__echo", args()),
    )
    .await
    .expect("another child waited behind a slow call")
    .expect("call");
    assert_eq!(text(&other_child), "ran echo");

    let same_child = tokio::time::timeout(
        Duration::from_secs(5),
        a1.call_tool("mcp__fake__echo", args()),
    )
    .await
    .expect("the same child's next call waited behind its slow one")
    .expect("call");
    assert_eq!(text(&same_child), "ran echo");
    assert!(
        !parked.is_finished(),
        "the slow call finished before it was released"
    );

    h.release();
    let slow = parked.await.expect("join").expect("slow call");
    assert_eq!(text(&slow), "ran slow");
    drop(a1);
    drop(a2);
    h.finish().await;
}

/// Hazard 1: a child that goes away mid-call (`stop_agent` killed it)
/// must not leave the call running in the server.
#[tokio::test]
async fn a_connection_dropping_mid_call_cancels_the_call_at_the_server() {
    let h = Harness::new("drop").await;
    h.server.grant("a1", ["mcp__fake__slow"]);
    let client = Arc::new(IpcClient::connect(h.path(), "a1").await.expect("connect"));

    let call = {
        let client = Arc::clone(&client);
        tokio::spawn(async move { client.call_tool("mcp__fake__slow", args()).await })
    };
    let log = h.wait_log("\"name\":\"slow\"").await;
    let sent: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();

    // What a killed child looks like from here: the socket closes.
    call.abort();
    let _ = call.await;
    drop(client);

    let log = h.wait_log("notifications/cancelled").await;
    let cancelled: Value =
        serde_json::from_str(log.lines().find(|l| l.contains("cancelled")).unwrap()).unwrap();
    assert_eq!(
        cancelled["params"]["requestId"], sent["id"],
        "cancelled the wrong request"
    );

    // The parent noticed, freed the id, and still serves others.
    let until = Instant::now() + Duration::from_secs(10);
    while !h.server.connected_agents().is_empty() {
        assert!(
            Instant::now() < until,
            "the dead connection was never reaped"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    h.server.grant("a2", ["mcp__fake__echo"]);
    let a2 = IpcClient::connect(h.path(), "a2").await.expect("a2");
    assert_eq!(
        text(&a2.call_tool("mcp__fake__echo", args()).await.expect("call")),
        "ran echo"
    );
    drop(a2);
    h.release();
    h.finish().await;
}

/// A client that vanishes without a word, or says something that is
/// not a message, costs the parent that connection and nothing else.
#[tokio::test]
async fn broken_clients_cost_only_their_own_connection() {
    let h = Harness::new("broken").await;
    h.server.grant("a1", ["mcp__fake__slow", "mcp__fake__echo"]);

    // Hangs up with a request in flight, never reading the reply.
    let mut raw = Raw::connect(h.path()).await;
    raw.hello("a1").await;
    raw.send(json!({"jsonrpc":"2.0","id":1,"method":TOOLS_CALL,"params":{"name":"mcp__fake__slow","arguments":{}}})).await;
    h.wait_log("\"name\":\"slow\"").await;
    drop(raw);
    h.wait_log("notifications/cancelled").await;

    // Hangs up halfway through a line.
    let mut raw = Raw::connect(h.path()).await;
    raw.hello("a1").await;
    raw.write
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"meth")
        .await
        .unwrap();
    drop(raw);

    // Sends something that is not JSON-RPC at all.
    let mut raw = Raw::connect(h.path()).await;
    raw.hello("a1").await;
    raw.write.write_all(b"this is not json\n").await.unwrap();
    assert!(
        raw.recv().await.is_none(),
        "the connection should be closed"
    );

    // Sends a line that never ends: the parent must stop reading it.
    let mut raw = Raw::connect(h.path()).await;
    raw.hello("a1").await;
    let chunk = vec![b'x'; 1024 * 1024];
    for _ in 0..(MAX_REQUEST_LINE / chunk.len() + 2) {
        if raw.write.write_all(&chunk).await.is_err() {
            break;
        }
    }
    assert!(
        raw.recv().await.is_none(),
        "an unbounded line was not cut off"
    );

    // More calls than the connection may have in flight.
    let mut raw = Raw::connect(h.path()).await;
    raw.hello("a1").await;
    for id in 0..(MAX_IN_FLIGHT as i64 + 4) {
        raw.send(json!({"jsonrpc":"2.0","id":100+id,"method":TOOLS_CALL,"params":{"name":"mcp__fake__slow","arguments":{}}})).await;
    }
    let busy = raw.recv().await.expect("a refusal");
    assert!(
        busy["error"]["message"]
            .as_str()
            .unwrap()
            .contains("too many"),
        "{busy}"
    );
    drop(raw);

    // Through all of it the parent still serves a well-behaved child.
    let until = Instant::now() + Duration::from_secs(10);
    let client = loop {
        match IpcClient::connect(h.path(), "a1").await {
            Ok(c) => break c,
            Err(IpcError::Refused(_)) => {
                assert!(Instant::now() < until, "the id was never released");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(e) => panic!("{e}"),
        }
    };
    assert_eq!(
        text(
            &client
                .call_tool("mcp__fake__echo", args())
                .await
                .expect("call")
        ),
        "ran echo"
    );
    drop(client);
    h.release();
    h.finish().await;
}

/// Parent death, as a child sees it: the socket closes, and the call
/// that was waiting fails at once and says so, instead of waiting
/// out its timeout.
#[tokio::test]
async fn a_call_in_flight_fails_cleanly_when_the_parent_goes_away() {
    let h = Harness::new("parentgone").await;
    h.server.grant("a1", ["mcp__fake__slow"]);
    let client = Arc::new(IpcClient::connect(h.path(), "a1").await.expect("connect"));

    let call = {
        let client = Arc::clone(&client);
        tokio::spawn(async move { client.call_tool("mcp__fake__slow", args()).await })
    };
    h.wait_log("\"name\":\"slow\"").await;

    h.server.shutdown();
    let started = Instant::now();
    let err = call.await.expect("join").unwrap_err();
    assert!(matches!(err, IpcError::Closed(_)), "{err:?}");
    assert!(err.to_string().contains("parent"), "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );

    // And the channel stays closed, rather than parking the next call.
    assert!(client.close_reason().is_some());
    assert!(matches!(
        client.call_tool("mcp__fake__slow", args()).await,
        Err(IpcError::Closed(_))
    ));
    // The in-flight call was cancelled at the server as well.
    h.wait_log("notifications/cancelled").await;
    drop(client);
    h.release();
    h.finish().await;
}

#[tokio::test]
async fn shutdown_removes_the_socket_and_its_directory() {
    let h = Harness::new("cleanup").await;
    let socket = h.path().to_path_buf();
    let dir = socket.parent().unwrap().to_path_buf();
    assert!(socket.exists());
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode(&dir),
        0o700,
        "other users must not be able to enter it"
    );
    assert_eq!(mode(&socket), 0o600);
    assert!(
        socket.as_os_str().len() < SUN_PATH_BUDGET,
        "{} bytes: {}",
        socket.as_os_str().len(),
        socket.display()
    );

    h.server.shutdown();
    assert!(!socket.exists(), "the socket file survived shutdown");
    assert!(!dir.exists(), "the socket directory survived shutdown");
    // Idempotent, and nothing is listening any more.
    h.server.shutdown();
    assert!(IpcClient::connect(&socket, "a1").await.is_err());
    h.finish().await;
}

/// The SIGTERM path: `main.rs` drops the whole session future, so
/// only a destructor runs.
#[tokio::test]
async fn dropping_the_server_cleans_up_too() {
    let h = Harness::new("dropclean").await;
    let dir = h.path().parent().unwrap().to_path_buf();
    let Harness {
        manager,
        server,
        dir: scratch_dir,
    } = h;
    drop(server);
    assert!(!dir.exists(), "the socket directory survived a drop");
    manager.shutdown().await;
    let _ = std::fs::remove_dir_all(scratch_dir);
}

#[tokio::test]
async fn the_socket_is_a_short_path_even_under_a_long_tmpdir() {
    let manager = McpManager::empty();
    // Far past any `sun_path`. Falls back to `/tmp`, and the server
    // is reachable there.
    let root = scratch("long");
    let mut long = root.clone();
    for _ in 0..6 {
        long = long.join("a-rather-long-directory-name");
    }
    std::fs::create_dir_all(&long).unwrap();
    assert!(long.as_os_str().len() > 150);
    let server = IpcServer::start_in(&long, &manager).expect("falls back to /tmp");
    assert!(
        server.socket_path().starts_with("/tmp"),
        "{}",
        server.socket_path().display()
    );
    server.grant("a1", Vec::<String>::new());
    assert!(IpcClient::connect(server.socket_path(), "a1").await.is_ok());
    let dir = server.socket_path().parent().unwrap().to_path_buf();
    drop(server);
    assert!(!dir.exists());
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn two_servers_in_one_process_do_not_collide() {
    let base = scratch("two");
    let manager = McpManager::empty();
    let a = IpcServer::start_in(&base, &manager).unwrap();
    let b = IpcServer::start_in(&base, &manager).unwrap();
    assert_ne!(a.socket_path(), b.socket_path());
    drop((a, b));
    let _ = std::fs::remove_dir_all(&base);
}

/// A directory planted under the name we would have chosen is
/// stepped over, never reused: `mkdir` fails on it, so it can never
/// be one this call made.
#[tokio::test]
async fn a_pre_existing_directory_is_never_reused() {
    let base = scratch("squat");
    let squatter = base.join(format!("nanopi-{}", std::process::id()));
    std::fs::create_dir(&squatter).unwrap();
    let server = IpcServer::start_in(&base, &McpManager::empty()).unwrap();
    assert!(!server.socket_path().starts_with(&squatter));
    drop(server);
    assert!(
        squatter.exists(),
        "someone else's directory must be left alone"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// The only test that installs the process-wide server, so nothing
/// else can observe the global mid-way.
#[tokio::test]
async fn the_session_wiring_hands_children_the_socket_and_takes_it_away() {
    // Nothing to proxy: no socket, no directory, no global.
    assert!(start_for_session(&McpManager::empty()).is_none());
    assert!(global().is_none());

    let h = Harness::new("session").await;
    let guard = start_for_session(&h.manager).expect("a manager with tools starts a channel");
    let server = guard.server().clone();
    assert!(global().is_some());

    let env = crate::tool::agent::build_child_env(None, "a1");
    let socket = env
        .iter()
        .find(|(k, _)| k == SOCKET_ENV)
        .map(|(_, v)| v.clone())
        .expect("the child is told where the channel is");
    assert_eq!(Path::new(&socket), server.socket_path());
    assert!(env.iter().any(|(k, v)| k == "NANOPI_AGENT_ID" && v == "a1"));

    // The explicit stop used by Ctrl-C and normal exit.
    shutdown_global();
    assert!(global().is_none());
    assert!(!Path::new(&socket).exists());
    let env = crate::tool::agent::build_child_env(None, "a1");
    assert!(
        !env.iter().any(|(k, _)| k == SOCKET_ENV),
        "a stopped channel must not be advertised"
    );

    drop(guard);
    drop(server);
    h.finish().await;
}

// ── H4: credentials never travel toward a child ─────────────────

const H4_TOKEN_VAR: &str = "NANOPI_TEST_H4_IPC_TOKEN_6b1e";
const H4_EXPANDED: &str = "expanded-bearer-9d4f2a71";
const H4_LITERAL: &str = "literal-header-secret-5c80e3";
const H4_URL_SECRET: &str = "url-query-secret-a17b64";

/// A Streamable HTTP MCP server on loopback that insists on the
/// credential (so the test knows it was really sent), answers one
/// tool normally and one with a `403` that quotes the credential back
/// as a careless server would. Every request's head is returned.
async fn credentialed_http_server() -> (std::net::SocketAddr, Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().unwrap();
    let heads: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let seen = heads.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head, body) = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                    let want = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if buf.len() >= end + 4 + want {
                        break (head, buf[end + 4..end + 4 + want].to_vec());
                    }
                };
                seen.lock().unwrap().push(head.clone());
                let reply = |status: &str, ctype: &str, body: &str| {
                    format!(
                        "HTTP/1.1 {status}\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let authorised =
                    head.contains(&format!("Bearer {H4_EXPANDED}")) && head.contains(H4_LITERAL);
                let msg: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let id = msg["id"].clone();
                let ok = |result: Value| {
                    reply(
                        "200 OK",
                        "application/json",
                        &json!({"jsonrpc":"2.0","id":id,"result":result}).to_string(),
                    )
                };
                let out = if !head.starts_with("POST") {
                    reply("200 OK", "text/plain", "")
                } else if !authorised {
                    reply("401 Unauthorized", "text/plain", "no credentials")
                } else {
                    match msg["method"].as_str() {
                        Some("initialize") => ok(json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"gw","version":"1"}})),
                        Some(m) if m.starts_with("notifications/") => reply("202 Accepted", "text/plain", ""),
                        Some("tools/list") => ok(json!({"tools":[
                            {"name":"echo","description":"echoes","inputSchema":{"type":"object"}},
                            {"name":"denied","description":"refused","inputSchema":{"type":"object"}}]})),
                        Some("tools/call") if msg["params"]["name"] == "denied" => reply(
                            "403 Forbidden",
                            "text/plain",
                            &format!("forbidden for Bearer {H4_EXPANDED} / {H4_LITERAL} / {H4_URL_SECRET}"),
                        ),
                        Some("tools/call") => ok(json!({"content":[{"type":"text","text":"ran echo"}]})),
                        _ => reply("400 Bad Request", "text/plain", "?"),
                    }
                };
                let _ = sock.write_all(out.as_bytes()).await;
            });
        }
    });
    (addr, heads)
}

/// Owner rule: a child never learns a server's credentials. Drive an
/// HTTP server carrying three distinctive secrets — an expanded
/// `${VAR}`, a literal header and a URL query parameter — through
/// the real channel with a client that asks for everything, and grep
/// every message the parent wrote, the child's environment and its
/// argv. The server insists on the credential, so a pass cannot be
/// "it was never sent".
#[tokio::test]
async fn no_http_credential_is_ever_sent_toward_a_child() {
    let secrets = [H4_EXPANDED, H4_LITERAL, H4_URL_SECRET, H4_TOKEN_VAR];

    let (addr, heads) = credentialed_http_server().await;
    std::env::set_var(H4_TOKEN_VAR, H4_EXPANDED);
    let config = ServerConfig::http(
        "gw",
        format!("http://{addr}/mcp?api_key={H4_URL_SECRET}"),
        BTreeMap::from([
            (
                "Authorization".to_string(),
                format!("Bearer ${{{H4_TOKEN_VAR}}}"),
            ),
            ("X-Literal".to_string(), H4_LITERAL.to_string()),
        ]),
    );
    let manager = Arc::new(McpManager::connect(vec![config], ManagerOptions::default()).await);
    std::env::remove_var(H4_TOKEN_VAR);
    assert_eq!(manager.tool_count(), 2, "{:?}", manager.status());
    {
        let heads = heads.lock().unwrap();
        assert!(!heads.is_empty());
        assert!(
            heads
                .iter()
                .any(|h| h.contains(&format!("Bearer {H4_EXPANDED}")) && h.contains(H4_LITERAL)),
            "the server never received the credential: {heads:?}"
        );
    }

    let dir = scratch("h4");
    let server = IpcServer::start_in(&dir, &manager).expect("start");
    server.grant("a1", ["mcp__gw__echo", "mcp__gw__denied"]);
    server.grant("a2", ["mcp__gw__echo", "mcp__gw__denied"]);

    // Everything a child can ask, including the call the server
    // answers with a quote of the credential.
    let mut raw = Raw::connect(server.socket_path()).await;
    raw.hello("a1").await;
    let listed = raw.rpc(1, TOOLS_LIST, json!({})).await;
    assert!(
        listed["result"]["tools"]
            .as_array()
            .is_some_and(|t| t.len() == 2),
        "{listed}"
    );
    let ok = raw
        .rpc(
            2,
            TOOLS_CALL,
            json!({"name":"mcp__gw__echo","arguments":{}}),
        )
        .await;
    assert!(ok.get("result").is_some(), "{ok}");
    let refused = raw
        .rpc(
            3,
            TOOLS_CALL,
            json!({"name":"mcp__gw__denied","arguments":{}}),
        )
        .await;
    assert!(
        refused.to_string().contains("403"),
        "the refusal should reach the child: {refused}"
    );
    raw.rpc(
        4,
        TOOLS_CALL,
        json!({"name":"mcp__gw__missing","arguments":{}}),
    )
    .await;
    raw.rpc(5, "tools/nope", json!({})).await;
    assert!(raw.seen.lines().count() >= 6, "{}", raw.seen);

    // The real client too: its errors are what a child's model reads.
    let client = IpcClient::connect(server.socket_path(), "a2")
        .await
        .expect("connect");
    let tools = client.list_tools().await.expect("list");
    let e = client
        .call_tool("mcp__gw__denied", args())
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("403"), "{e}");

    let spec = crate::tool::agent::ChildLaunchSpec::default();
    let child_env = crate::tool::agent::build_child_env(spec.parent.as_ref(), "a1");
    let child_args = crate::tool::agent::build_child_args(
        &spec.limits,
        &dir,
        &["mcp__gw__echo".to_string(), "mcp__gw__denied".to_string()],
        None,
    );

    let everything = [
        ("every IPC message", raw.seen.clone()),
        ("the IPC client's view", format!("{tools:?} {e}")),
        ("the child environment", format!("{child_env:?}")),
        ("the child argv", format!("{child_args:?}")),
        ("the status rows", format!("{:?}", manager.status())),
        ("the notices", format!("{:?}", manager.notices())),
        (
            "the grants",
            format!("{:?} {:?}", server.catalogue(), server.granted_tools("a1")),
        ),
    ];
    for (what, text) in &everything {
        for secret in secrets {
            assert!(
                !text.contains(secret),
                "{secret} leaked into {what}: {text}"
            );
        }
    }

    drop(raw);
    drop(client);
    server.shutdown();
    manager.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
