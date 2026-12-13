use super::*;
use serde_json::json;
use std::collections::BTreeMap;

fn config(script: &str) -> ServerConfig {
    ServerConfig::stdio(
        "fake",
        "sh",
        vec!["-c".to_string(), script.to_string()],
        BTreeMap::new(),
    )
}

/// Echo every request back as a success whose `result` carries the
/// id we were given, so the test proves correlation rather than
/// "something came back".
const ECHO: &str = r#"
        while IFS= read -r line; do
            id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
            m=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
            printf '{"jsonrpc":"2.0","id":%s,"result":{"method":"%s"}}\n' "$id" "$m"
        done
    "#;

/// `kill(pid, 0)` is true for a zombie too, so this is only a valid
/// "no stray process" assertion after the transport has reaped.
#[cfg(unix)]
fn group_alive(pgid: u32) -> bool {
    unsafe { libc::killpg(pgid as libc::pid_t, 0) == 0 }
}

/// Every test ends here. A transport that shuts down cleanly must
/// leave nothing behind — not the server, and not anything the
/// server backgrounded.
#[cfg(unix)]
async fn assert_no_stray_process(transport: StdioTransport) {
    let pid = transport.pid().expect("spawned child has a pid");
    transport.shutdown().await;
    for _ in 0..200 {
        if !group_alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("process group {pid} survived shutdown");
}

#[cfg(unix)]
#[tokio::test]
async fn a_request_is_answered_by_its_own_id() {
    let t = StdioTransport::spawn(&config(ECHO)).await.unwrap();

    let first = t.request("tools/list", None).await.unwrap();
    assert_eq!(first["method"], json!("tools/list"));
    // A second request proves the id counter advances and the
    // reader keeps routing after the first reply.
    let second = t
        .request("tools/call", Some(json!({"name": "x"})))
        .await
        .unwrap();
    assert_eq!(second["method"], json!("tools/call"));

    assert_no_stray_process(t).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_protocol_error_is_an_error_not_a_result() {
    let script = r#"
            while IFS= read -r line; do
                id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"Unknown tool"}}\n' "$id"
            done
        "#;
    let t = StdioTransport::spawn(&config(script)).await.unwrap();

    match t.request("tools/call", None).await {
        Err(TransportError::Rpc(e)) => {
            assert_eq!(e.code, error_code::INVALID_PARAMS);
            assert_eq!(e.message, "Unknown tool");
        }
        other => panic!("expected an RPC error, got {other:?}"),
    }

    assert_no_stray_process(t).await;
}

/// The failure mode that matters most: the request must resolve,
/// and it must resolve long before its timeout would have fired.
#[cfg(unix)]
#[tokio::test]
async fn a_server_that_exits_mid_request_fails_it_instead_of_hanging() {
    let t = StdioTransport::spawn(&config("IFS= read -r line; exit 3"))
        .await
        .unwrap();

    let started = Instant::now();
    let err = t
        .request_with_timeout("tools/list", None, Duration::from_secs(30))
        .await
        .unwrap_err();

    assert!(
        matches!(err, TransportError::Closed(_)),
        "expected a closed connection, got {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?} — it waited for the timeout rather than noticing the death",
        started.elapsed()
    );
    // And the connection stays closed, rather than letting the next
    // caller park on a dead pipe.
    assert!(t.close_reason().is_some());
    assert!(matches!(
        t.request("tools/list", None).await,
        Err(TransportError::Closed(_))
    ));

    assert_no_stray_process(t).await;
}

/// A server that dies on startup says why on stderr and nowhere
/// else, so that text has to survive to the failed request.
#[cfg(unix)]
#[tokio::test]
async fn stderr_survives_the_death_that_produced_it() {
    let t = StdioTransport::spawn(&config(
        "echo 'npm ERR! 404 Not Found: @scope/server' >&2; exit 1",
    ))
    .await
    .unwrap();

    let err = t
        .request_with_timeout("initialize", None, Duration::from_secs(10))
        .await
        .unwrap_err();
    assert!(matches!(err, TransportError::Closed(_)), "got {err:?}");
    assert!(
        t.diagnostics().contains("npm ERR! 404"),
        "diagnostics lost the cause: {:?}",
        t.diagnostics()
    );

    assert_no_stray_process(t).await;
}

/// The write side has its own way of noticing a dead server —
/// `EPIPE` — and it must not leak out as a second spelling of the
/// same condition.
#[cfg(unix)]
#[tokio::test]
async fn a_server_already_dead_before_the_write_still_reports_closed() {
    let t = StdioTransport::spawn(&config("echo 'boom' >&2; exit 7"))
        .await
        .unwrap();
    // Long enough that the write is guaranteed to hit a closed pipe
    // rather than a buffer nobody will ever read.
    tokio::time::sleep(Duration::from_millis(300)).await;

    let err = t
        .request_with_timeout("initialize", None, Duration::from_secs(10))
        .await
        .unwrap_err();
    match err {
        TransportError::Closed(reason) => {
            assert!(reason.contains("exit code 7"), "lost the status: {reason}");
        }
        other => panic!("expected Closed, got {other:?}"),
    }
    assert!(t.diagnostics().contains("boom"), "{:?}", t.diagnostics());

    assert_no_stray_process(t).await;
}

/// Wrapper scripts print banners and some servers log to stdout by
/// mistake. Neither may cost the connection — and the raw line has
/// to be recoverable, because serde's untagged error alone ("data
/// did not match any variant") identifies nothing.
#[cfg(unix)]
#[tokio::test]
async fn garbage_on_stdout_is_recorded_and_survived() {
    let script = format!(
        "printf 'Debugger listening on ws://127.0.0.1:9229\\n'; \
             printf '{{\"broken\\n'; \
             printf '\\n'; \
             {ECHO}"
    );
    let t = StdioTransport::spawn(&config(&script)).await.unwrap();

    let result = t
        .request_with_timeout("tools/list", None, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(result["method"], json!("tools/list"));

    let diagnostics = t.diagnostics();
    assert!(
        diagnostics.contains("Debugger listening on ws://127.0.0.1:9229"),
        "the raw line was not kept: {diagnostics:?}"
    );
    assert!(diagnostics.contains("{\"broken"), "got {diagnostics:?}");

    assert_no_stray_process(t).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_request_the_server_never_answers_times_out() {
    // Consumes stdin so the write succeeds, then says nothing.
    let t = StdioTransport::spawn(&config("while IFS= read -r line; do :; done"))
        .await
        .unwrap();

    let err = t
        .request_with_timeout("tools/call", None, Duration::from_millis(150))
        .await
        .unwrap_err();
    match err {
        TransportError::Timeout { method, .. } => assert_eq!(method, "tools/call"),
        other => panic!("expected a timeout, got {other:?}"),
    }
    // A timeout is not a dead connection: the next request must
    // still be allowed through.
    assert!(t.close_reason().is_none());

    assert_no_stray_process(t).await;
}

/// A server that asks us something blocks until answered, so the
/// reply has to carry both `-32601` and the server's own id.
#[cfg(unix)]
#[tokio::test]
async fn a_server_initiated_request_gets_method_not_found() {
    let script = r#"
            IFS= read -r req
            id=$(printf '%s' "$req" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
            printf '{"jsonrpc":"2.0","id":"srv-1","method":"sampling/createMessage","params":{}}\n'
            IFS= read -r reply
            code=$(printf '%s' "$reply" | sed -n 's/.*"code":\(-*[0-9]*\).*/\1/p')
            rid=$(printf '%s' "$reply" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
            printf '{"jsonrpc":"2.0","id":%s,"result":{"code":%s,"rid":"%s"}}\n' "$id" "$code" "$rid"
        "#;
    let t = StdioTransport::spawn(&config(script)).await.unwrap();

    let seen = t
        .request_with_timeout("tools/list", None, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(seen["code"], json!(error_code::METHOD_NOT_FOUND));
    assert_eq!(seen["rid"], json!("srv-1"));

    assert_no_stray_process(t).await;
}

/// `process_group(0)` earns its keep here: closing stdin stops the
/// server itself, but the helper it backgrounded — `npx` spawning
/// node, a server spawning a headless browser — only dies if the
/// whole group is signalled.
#[cfg(unix)]
#[tokio::test]
async fn shutdown_kills_what_the_server_backgrounded() {
    let script = format!("sleep 120 & {ECHO}");
    let t = StdioTransport::spawn(&config(&script)).await.unwrap();

    // Round-trip first, so the shell has definitely reached the
    // read loop and the `sleep` is definitely running.
    t.request("tools/list", None).await.unwrap();

    assert_no_stray_process(t).await;
}

/// A server that logs every line it receives, and never answers.
#[cfg(unix)]
fn logging_server(log: &std::path::Path) -> ServerConfig {
    config(&format!(
        "while IFS= read -r line; do printf '%s\\n' \"$line\" >> '{}'; done",
        log.display()
    ))
}

/// Wait for `log` to contain `needle`; the deadline only fires on a
/// genuine failure.
#[cfg(unix)]
async fn wait_for_log(log: &std::path::Path, needle: &str) -> String {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        if text.contains(needle) {
            return text;
        }
        assert!(Instant::now() < until, "never saw {needle:?} in {text:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The reason the transport exposes a request's id at all: a caller
/// that gives up must be able to stop the server's work, and only
/// the transport knows which id that is.
#[cfg(unix)]
#[tokio::test]
async fn abandoning_a_request_tells_the_server_to_cancel_it() {
    let log = std::env::temp_dir().join(format!("nanopi-stdio-cancel-{}", crate::util::uuid::v7()));
    let t = Arc::new(StdioTransport::spawn(&logging_server(&log)).await.unwrap());

    let call = {
        let t = Arc::clone(&t);
        tokio::spawn(async move { t.request("tools/call", Some(json!({"name": "slow"}))).await })
    };
    // The server has the request: the cancellation has something to
    // refer to, and the abort below lands mid-wait rather than
    // before the write.
    let text = wait_for_log(&log, "\"tools/call\"").await;
    let sent: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    call.abort();
    let _ = call.await;

    let text = wait_for_log(&log, "notifications/cancelled").await;
    let cancelled: serde_json::Value =
        serde_json::from_str(text.lines().find(|l| l.contains("cancelled")).unwrap()).unwrap();
    assert_eq!(
        cancelled["params"]["requestId"], sent["id"],
        "named the wrong request"
    );
    assert!(
        cancelled.get("id").is_none(),
        "a notification carries no id"
    );

    // The abandoned slot is gone, and the connection still works.
    assert!(t.close_reason().is_none());
    let _ = std::fs::remove_file(&log);
    let t = Arc::try_unwrap(t).expect("the aborted task released its handle");
    assert_no_stray_process(t).await;
}

/// A timeout is not an abandonment: the caller is told, and the
/// documented behaviour (no server-side cancel) is unchanged.
#[cfg(unix)]
#[tokio::test]
async fn a_timed_out_request_is_not_cancelled() {
    let log =
        std::env::temp_dir().join(format!("nanopi-stdio-nocancel-{}", crate::util::uuid::v7()));
    let t = StdioTransport::spawn(&logging_server(&log)).await.unwrap();

    let err = t
        .request_with_timeout("tools/call", None, Duration::from_millis(150))
        .await
        .unwrap_err();
    assert!(matches!(err, TransportError::Timeout { .. }), "{err:?}");
    // A later request round-trips through the same pipe, so by the
    // time its line is logged anything the timeout had queued would
    // be too.
    let probe = t.notify("probe", None).await;
    assert!(probe.is_ok());
    let text = wait_for_log(&log, "\"probe\"").await;
    assert!(!text.contains("cancelled"), "{text}");

    let _ = std::fs::remove_file(&log);
    assert_no_stray_process(t).await;
}

/// The spec forbids cancelling `initialize`; the only way it is
/// abandoned is startup giving up, and the server dies anyway.
#[cfg(unix)]
#[tokio::test]
async fn initialize_is_never_cancelled() {
    let log = std::env::temp_dir().join(format!("nanopi-stdio-init-{}", crate::util::uuid::v7()));
    let t = Arc::new(StdioTransport::spawn(&logging_server(&log)).await.unwrap());

    let init = {
        let t = Arc::clone(&t);
        tokio::spawn(async move { t.request("initialize", None).await })
    };
    wait_for_log(&log, "\"initialize\"").await;
    init.abort();
    let _ = init.await;
    let probe = t.notify("probe", None).await;
    assert!(probe.is_ok());
    let text = wait_for_log(&log, "\"probe\"").await;
    assert!(!text.contains("cancelled"), "{text}");

    let _ = std::fs::remove_file(&log);
    let t = Arc::try_unwrap(t).expect("the aborted task released its handle");
    assert_no_stray_process(t).await;
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_is_idempotent() {
    let t = StdioTransport::spawn(&config(ECHO)).await.unwrap();
    t.shutdown().await;
    t.shutdown().await;
    assert!(t.close_reason().is_some());
    assert_no_stray_process(t).await;
}

#[tokio::test]
async fn spawning_a_missing_command_is_an_error_not_a_panic() {
    let err = StdioTransport::spawn(&config_for("definitely-not-a-program-xyz"))
        .await
        .unwrap_err();
    assert!(matches!(err, TransportError::Spawn { .. }), "got {err:?}");
}

fn config_for(command: &str) -> ServerConfig {
    ServerConfig::stdio("missing", command, Vec::new(), BTreeMap::new())
}

/// The framing invariant, asserted rather than assumed: a newline
/// anywhere in a serialised message would split it into two frames
/// and desynchronise every message after it.
#[test]
fn a_serialised_message_never_contains_a_newline() {
    let nasty = json!({
        "text": "line one\nline two\r\nline three",
        "tab": "\t",
        "nested": { "deep": ["a\nb", "c\u{2028}d"] },
    });
    let request = Request::new(7, "tools/call", Some(nasty));
    let line = serde_json::to_string(&request).unwrap();
    assert!(!line.contains('\n'), "{line}");
    assert!(!line.contains('\r'), "{line}");
    // And it still round-trips, i.e. the escaping is lossless.
    let back: Request = serde_json::from_str(&line).unwrap();
    assert_eq!(back, request);
}

/// A server that writes more than `MAX_LINE` without a newline must
/// be cut off at the limit. Before the bound moved into `read_line`
/// the reader kept buffering until a newline that never came, so the
/// request below hung to its timeout with memory growing.
#[cfg(unix)]
#[tokio::test]
async fn an_endless_stdout_line_is_cut_off_at_the_limit() {
    let over = MAX_LINE + 1024 * 1024;
    let script = format!("head -c {over} /dev/zero | tr '\\0' x; exec sleep 30");
    let t = StdioTransport::spawn(&config(&script)).await.unwrap();

    let err = t
        .request_with_timeout("tools/list", None, Duration::from_secs(20))
        .await
        .unwrap_err();
    match err {
        TransportError::Closed(reason) => {
            assert!(
                reason.contains("MiB"),
                "not the overlong-line reason: {reason}"
            );
        }
        other => panic!("expected Closed for an overlong line, got {other:?}"),
    }

    assert_no_stray_process(t).await;
}

/// The last message may arrive without a trailing newline when the
/// server exits right after writing it; stdio has always kept it.
#[cfg(unix)]
#[tokio::test]
async fn a_final_stdout_line_without_a_newline_is_still_delivered() {
    let script = r#"
            IFS= read -r line
            id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
            printf '{"jsonrpc":"2.0","id":%s,"result":{"last":true}}' "$id"
        "#;
    let t = StdioTransport::spawn(&config(script)).await.unwrap();

    let result = t
        .request_with_timeout("tools/list", None, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(result["last"], json!(true));

    assert_no_stray_process(t).await;
}

/// An overlong stderr line is dropped — all of it, not just the
/// first `MAX_STDERR_LINE` bytes — and the lines around it survive.
/// Before the cap, the 1 MiB line was buffered whole and its size
/// alone evicted `before` from the diagnostics tail.
#[cfg(unix)]
#[tokio::test]
async fn an_overlong_stderr_line_is_dropped_and_reading_continues() {
    let script = "printf 'before\\n' >&2; \
                      head -c 1048576 /dev/zero | tr '\\0' y >&2; \
                      printf '\\nafter\\n' >&2; \
                      printf 'tail-without-newline' >&2; \
                      exit 3";
    let t = StdioTransport::spawn(&config(script)).await.unwrap();

    let err = t
        .request_with_timeout("initialize", None, Duration::from_secs(10))
        .await
        .unwrap_err();
    assert!(matches!(err, TransportError::Closed(_)), "got {err:?}");

    let diagnostics = t.diagnostics();
    assert!(diagnostics.contains("before"), "{diagnostics:?}");
    assert!(diagnostics.contains("after"), "{diagnostics:?}");
    assert!(
        diagnostics.contains("tail-without-newline"),
        "{diagnostics:?}"
    );
    assert!(
        !diagnostics.contains("yyyyyyyy"),
        "the overlong line leaked: {} bytes",
        diagnostics.len()
    );

    assert_no_stray_process(t).await;
}

#[test]
fn the_diagnostics_tail_is_bounded_and_keeps_the_end() {
    let mut d = Diagnostics::new();
    for i in 0..100_000 {
        d.push(Source::Stderr, format!("line {i}"));
    }
    let rendered = d.render();
    assert!(rendered.len() <= STDERR_CAP + 64, "{}", rendered.len());
    assert!(rendered.contains("line 99999"), "the tail was dropped");
    assert!(!rendered.contains("line 0\n"), "the head was kept");
}

/// stdout noise has its own budget so a server that chatters on the
/// wrong pipe cannot evict the stderr line that explains its death.
#[test]
fn stdout_noise_cannot_evict_stderr() {
    let mut d = Diagnostics::new();
    d.push(Source::Stderr, "npm ERR! 404 Not Found".to_string());
    for i in 0..10_000 {
        d.push(Source::Stdout, format!("noise {i}"));
    }
    assert!(d.render().contains("npm ERR! 404 Not Found"));
}
