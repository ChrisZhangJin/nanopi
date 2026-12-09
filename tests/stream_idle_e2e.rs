//! Real CLI + loopback SSE: idle deadlines, terminal events and heartbeats.
//! Each child receives its own timeout setting; tests never mutate process env.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
enum Case {
    Stalled,
    Finished,
    Heartbeats,
    FinishedHeartbeats,
    Retry,
}

fn accept_request(listener: &TcpListener, stopped: &Receiver<()>) -> Option<TcpStream> {
    let mut socket = loop {
        if stopped.try_recv().is_ok() {
            return None;
        }
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("accept: {e}"),
        }
    };
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    socket
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") {
        if socket.read_exact(&mut byte).is_err() {
            return None;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let len = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|n| n.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if socket.read_exact(&mut vec![0; len]).is_err() {
        return None;
    }
    Some(socket)
}

struct Server {
    url: String,
    stop: mpsc::Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    fn new(api: &str, case: Case) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let (stop, stopped) = mpsc::channel();
        let anthropic = api == "anthropic";
        let worker = std::thread::spawn(move || {
            let Some(mut socket) = accept_request(&listener, &stopped) else {
                return;
            };
            if matches!(case, Case::Retry) {
                socket.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                drop(socket);
                let Some(next) = accept_request(&listener, &stopped) else {
                    return;
                };
                socket = next;
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
            let first = if anthropic {
                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":11}}}\n\n\
                 data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n"
            } else {
                "data: {\"id\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"}}]}\n\n"
            };
            socket.write_all(first.as_bytes()).unwrap();
            socket.flush().unwrap();
            if matches!(case, Case::Heartbeats) {
                for _ in 0..8 {
                    if stopped.recv_timeout(Duration::from_millis(250)).is_ok() {
                        return;
                    }
                    if socket.write_all(b": ping\n\n").is_err() {
                        return;
                    }
                    socket.flush().unwrap();
                }
            }
            if !matches!(case, Case::Stalled) {
                let last = if anthropic && matches!(case, Case::FinishedHeartbeats) {
                    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":11,\"output_tokens\":5}}\n\n"
                } else if anthropic {
                    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":11,\"output_tokens\":5}}\n\n\
                     data: {\"type\":\"message_stop\"}\n\n"
                } else {
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                     data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":5}}\n\n"
                };
                socket.write_all(last.as_bytes()).unwrap();
                socket.flush().unwrap();
            }
            if matches!(case, Case::FinishedHeartbeats) {
                for _ in 0..32 {
                    if stopped.recv_timeout(Duration::from_millis(250)).is_ok() {
                        return;
                    }
                    if socket.write_all(b": ping\n\n").is_err() {
                        return;
                    }
                    socket.flush().unwrap();
                }
            }
            // Deliberately send neither EOF nor [DONE]. Only the client's
            // timeout/terminal-event handling can finish this request.
            let _ = stopped.recv_timeout(Duration::from_secs(10));
        });
        Self {
            url,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}

fn check(api: &str, case: Case) {
    let home = tempfile::tempdir().unwrap();
    let diagnostics = home.path().join("diagnostics");
    let server = Server::new(api, case);
    let mut child = Command::new(env!("CARGO_BIN_EXE_nanopi"))
        .current_dir(home.path())
        .args([
            "-p",
            "--output",
            "json",
            "--no-session",
            "--no-hooks",
            "--no-skills",
            "--no-context-files",
        ])
        .args([
            "--base-url",
            &server.url,
            "--api-kind",
            api,
            "--model",
            "fixture",
            "--api-key",
            "diagnostic-key-sentinel",
            "-m",
            "diagnostic-prompt-sentinel",
            "--diagnostics",
            diagnostics.to_str().unwrap(),
        ])
        .env("NANOPI_HOME", home.path())
        .env("NANOPI_STREAM_IDLE_TIMEOUT_SECS", "1")
        .env("NO_PROXY", "*")
        .env_remove("NANOPI_AGENT_ID")
        .env_remove("NANOPI_PARENT_PID")
        .env_remove("NANOPI_RUN_ID")
        .env_remove("NANOPI_PROFILE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut wedged = false;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            wedged = true;
            child.kill().unwrap();
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        !wedged,
        "{api} {case:?} hung: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let run = std::fs::read_dir(&diagnostics)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let text = std::fs::read_to_string(run.join("events.jsonl")).unwrap();
    for sensitive in [
        "diagnostic-key-sentinel",
        "diagnostic-prompt-sentinel",
        "hello",
        &server.url,
        home.path().to_str().unwrap(),
    ] {
        assert!(!text.contains(sensitive), "diagnostics leaked {sensitive}");
    }
    let records: Vec<serde_json::Value> = text
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let request = records
        .iter()
        .find(|r| r["operation"] == "provider_request")
        .unwrap();
    let turn = records.iter().find(|r| r["operation"] == "turn").unwrap();
    assert_eq!(request["parent_span_id"], turn["span_id"]);
    assert_eq!(
        request["outcome"],
        if matches!(case, Case::Stalled) {
            "error"
        } else {
            "ok"
        }
    );
    assert_eq!(request["label"], api);
    for operation in [
        "http_headers",
        "first_byte",
        "first_content",
        "response_body",
    ] {
        let event = records
            .iter()
            .find(|r| r["operation"] == operation)
            .unwrap();
        assert_eq!(
            event["parent_span_id"], request["span_id"],
            "{api} {operation}"
        );
        assert!(event["duration_ms"].as_f64().unwrap() >= 0.0);
    }
    if matches!(case, Case::Retry) {
        let attempts: Vec<_> = records
            .iter()
            .filter(|r| r["operation"] == "http_headers")
            .collect();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0]["numbers"]["status"], 429);
        assert_eq!(attempts[1]["numbers"]["status"], 200);
        let retry = records
            .iter()
            .find(|r| r["operation"] == "retry_backoff")
            .unwrap();
        assert_eq!(retry["parent_span_id"], request["span_id"]);
        assert_eq!(retry["label"], api);
        assert_eq!(retry["outcome"], "ok");
    }
    assert!(
        records
            .iter()
            .find(|r| r["operation"] == "response_body")
            .unwrap()["numbers"]["bytes"]
            .as_u64()
            .unwrap()
            > 0
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{api} {case:?}: {e}: {}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    if matches!(case, Case::Stalled) {
        assert!(!out.status.success());
        assert_eq!(value["status"], "failed");
        assert!(value["error"]
            .as_str()
            .unwrap()
            .contains("stream idle timeout"));
    } else {
        assert!(out.status.success(), "{api} {case:?}: {value}");
        assert_eq!(value["status"], "completed");
        assert!(
            value["messages"].to_string().contains("hello"),
            "{api} {case:?}: {value}"
        );
    }
}

#[test]
fn stalled_bodies_fail_with_an_idle_timeout() {
    for api in ["openai", "anthropic"] {
        check(api, Case::Stalled);
    }
}

#[test]
fn finished_replies_return_without_eof() {
    for api in ["openai", "anthropic"] {
        check(api, Case::Finished);
    }
}

#[test]
fn heartbeats_allow_responses_longer_than_the_idle_budget() {
    for api in ["openai", "anthropic"] {
        check(api, Case::Heartbeats);
    }
}

#[test]
fn heartbeats_cannot_extend_an_already_finished_reply() {
    for api in ["openai", "anthropic"] {
        check(api, Case::FinishedHeartbeats);
    }
}

#[test]
fn provider_retries_record_both_attempts_and_backoff() {
    for api in ["openai", "anthropic"] {
        check(api, Case::Retry);
    }
}
