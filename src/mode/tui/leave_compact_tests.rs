//! Compaction before a normal quit and before a profile switch. Loopback
//! mock endpoints only; no real network.

use std::sync::{Arc as StdArc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::stream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::tests::{agent_with_id, mkapp, test_term};
use super::*;

const SUMMARY: &str = "## Goal\nSUMMARY-SENTINEL";
/// Known window, no rolling Claude cache markers.
const APPENDABLE: &str = "deepseek-v4.1-flash";
const LONG: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq)]
enum Reply {
    Text(&'static str),
    Refuse,
    Hang,
}

/// One recorded request: lower-cased head (URL, auth) and JSON body.
type Seen = StdArc<StdMutex<Vec<(String, serde_json::Value)>>>;

/// An OpenAI-compatible endpoint that answers its n-th request with
/// `replies[n]` (the last one repeats).
async fn endpoint(replies: Vec<Reply>) -> (String, Seen) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Seen::default();
    let log = seen.clone();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((mut s, _)) = listener.accept().await {
            let mut req = Vec::new();
            let mut buf = vec![0u8; 65536];
            let (head, body) = loop {
                let n = s.read(&mut buf).await.unwrap_or(0);
                assert!(n > 0, "request cut short");
                req.extend_from_slice(&buf[..n]);
                let Some(p) = req.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&req[..p]).to_ascii_lowercase();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                if req.len() >= p + 4 + len {
                    break (head, serde_json::from_slice(&req[p + 4..]).unwrap());
                }
            };
            let anthropic = head.starts_with("post /v1/messages");
            let n = {
                let mut log = log.lock().unwrap();
                log.push((head, body));
                log.len() - 1
            };
            let (status, kind, body) = match replies[n.min(replies.len() - 1)] {
                Reply::Hang => {
                    held.push(s);
                    continue;
                }
                Reply::Refuse => (400, "application/json", "{}".to_string()),
                Reply::Text(text) if anthropic => {
                    let events = [
                        serde_json::json!({"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":0}}}),
                        serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                        serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
                        serde_json::json!({"type":"content_block_stop","index":0}),
                        serde_json::json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
                        serde_json::json!({"type":"message_stop"}),
                    ];
                    let sse = events
                        .iter()
                        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
                        .collect();
                    (200, "text/event-stream", sse)
                }
                Reply::Text(text) => {
                    let delta =
                        serde_json::json!({"choices":[{"index":0,"delta":{"content":text}}]});
                    let stop = serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                        "usage":{"prompt_tokens":10,"completion_tokens":2}});
                    (
                        200,
                        "text/event-stream",
                        format!("data: {delta}\n\ndata: {stop}\n\ndata: [DONE]\n\n"),
                    )
                }
            };
            let _ = s
                .write_all(
                    format!("HTTP/1.1 {status} X\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                        .as_bytes(),
                )
                .await;
        }
    });
    (base, seen)
}

fn count(seen: &Seen) -> usize {
    seen.lock().unwrap().len()
}

/// A resumed ~21k-token conversation on the `old` profile's endpoint.
fn session(app: &mut App, dir: &std::path::Path, base: &str) -> Agent {
    let mut a = agent_with_id(dir, "leave-compact", HooksConfig::default());
    for (role, content) in [
        ("user", format!("HEAD-SENTINEL{}", "x".repeat(4000))),
        ("assistant", format!("TAIL-SENTINEL{}", "y".repeat(80_000))),
    ] {
        session::append_entry(
            &a.session_path,
            &session::SessionEntry::Message {
                id: crate::util::uuid::v7().to_string(),
                timestamp: crate::util::time::now_iso8601(),
                role: role.into(),
                content,
                model: None,
                origin: None,
            },
        )
        .unwrap();
    }
    a.context = Agent::load_session(&a.session_path, dir).unwrap().context;
    a.context.system = Some("OLD-SYSTEM".into());
    a.model = "old-model".into();
    a.base_url = base.into();
    a.api_key = "old-key".into();
    app.cwd = dir.to_path_buf();
    app.account_id = "@old".into();
    app.model = a.model.clone();
    a.provider = session_provider(app, base, "old-key", "old-model");
    a.compact_gate.resume_min_tokens = Some(0);
    a
}

fn profile(home: &std::path::Path, name: &str, model: &str, base: &str) {
    let path = crate::profile::create_in(home, name, None).unwrap();
    std::fs::write(
        path,
        format!("model='{model}'\nbase_url='{base}'\napi_key='{name}-key'\napi_kind='openai'\n"),
    )
    .unwrap();
}

async fn turn(slot: &Arc<Mutex<Option<Agent>>>, text: &str) -> Result<String, String> {
    let mut g = slot.lock().await;
    let (tx, mut rx) = mpsc::channel(64);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let out = g.as_mut().unwrap().run_turn(text, &tx, None, None).await;
    drop(tx);
    drain.await.unwrap();
    out.map_err(|e| e.to_string())
}

async fn messages(slot: &Arc<Mutex<Option<Agent>>>) -> String {
    serde_json::to_string(&slot.lock().await.as_ref().unwrap().context.messages).unwrap()
}

/// `/profile use`, then what the event loop's tick does when the outgoing
/// pass ends. Returns whether there was a pass.
async fn use_profile(
    app: &mut App,
    slot: &Arc<Mutex<Option<Agent>>>,
    home: &std::path::Path,
    name: &str,
    skip_after: Option<&Seen>,
) -> bool {
    let mut term = test_term();
    // `compacting` also sees passes of tests running in parallel.
    while crate::agent::compact_progress::running() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    handle_profile_use(&mut term, app, slot, home, name, true)
        .await
        .unwrap();
    let Some(task) = app.compact_task.take() else {
        return false;
    };
    assert_ne!(app.active_profile, name, "nothing changes before the pass");
    if let Some(seen) = skip_after {
        while count(seen) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        assert!(matches!(interpret_key(app, esc), KeyAction::Nothing));
    }
    let ran = task.await.unwrap().ran;
    let switch = app.pending_switch.take().unwrap();
    finish_profile_switch(&mut term, app, slot, switch, ran)
        .await
        .unwrap();
    assert!(app.status_note.is_none());
    true
}

#[tokio::test]
async fn profile_switch_summarizes_on_the_old_endpoint_then_continues_on_the_new() {
    let home = crate::TempNanopiHome::new();
    let (old, old_seen) = endpoint(vec![Reply::Text("pong"), Reply::Text(SUMMARY)]).await;
    let (new, new_seen) = endpoint(vec![Reply::Text("hello")]).await;
    profile(home.path(), "new", "new-model", &new);
    let mut app = mkapp();
    let mut agent = session(&mut app, home.path(), &old);
    // Only a request with a known window and output cap may extend the
    // cached prefix (`checked_append`); Anthropic bodies carry one. With
    // rolling Claude cache markers it falls back to a separate prompt.
    app.api_kind = Some(crate::provider::ApiKind::Anthropic);
    agent.model = APPENDABLE.into();
    app.model = APPENDABLE.into();
    agent.provider = session_provider(&app, &old, "old-key", APPENDABLE);
    let slot = Arc::new(Mutex::new(Some(agent)));
    // An ordinary turn puts the prefix in the old endpoint's cache.
    turn(&slot, "ping").await.unwrap();

    assert!(use_profile(&mut app, &slot, home.path(), "new", None).await);
    assert_eq!(app.model, "new-model");
    assert_eq!(app.active_profile, "new");
    assert_eq!(count(&new_seen), 0, "summary came from the old endpoint");
    {
        let old = old_seen.lock().unwrap();
        assert_eq!(old.len(), 2);
        let ((_, first), (head, summary)) = (&old[0], &old[1]);
        assert!(head.contains("x-api-key: old-key"), "{head}");
        assert_eq!(summary["model"], APPENDABLE);
        assert_eq!(summary["tools"], first["tools"]);
        // The cached prefix is byte for byte the one already sent.
        let sent = first["messages"].as_array().unwrap();
        let again = summary["messages"].as_array().unwrap();
        assert_eq!(&again[..sent.len()], &sent[..]);
        let text = summary.to_string();
        assert!(!text.contains("new-model") && !text.contains("new-key"));
    }

    turn(&slot, "next question").await.unwrap();
    assert_eq!(count(&old_seen), 2);
    let new = new_seen.lock().unwrap();
    assert_eq!(new.len(), 1, "one ordinary request, no second summary");
    assert!(new[0].0.contains("bearer new-key"));
    assert_eq!(new[0].1["model"], "new-model");
    let text = new[0].1["messages"].to_string();
    for part in ["SUMMARY-SENTINEL", "TAIL-SENTINEL", "next question"] {
        assert!(text.contains(part), "{part}");
    }
    assert!(!text.contains("HEAD-SENTINEL"));
}

#[tokio::test]
async fn failed_or_skipped_old_endpoint_never_blocks_the_profile_switch() {
    for reply in [Reply::Refuse, Reply::Hang] {
        let home = crate::TempNanopiHome::new();
        let (old, old_seen) = endpoint(vec![reply]).await;
        let (new, new_seen) = endpoint(vec![Reply::Text("hello")]).await;
        profile(home.path(), "new", "new-model", &new);
        let mut app = mkapp();
        let agent = session(&mut app, home.path(), &old);
        let slot = Arc::new(Mutex::new(Some(agent)));
        let before = messages(&slot).await;
        assert!(
            use_profile(
                &mut app,
                &slot,
                home.path(),
                "new",
                (reply == Reply::Hang).then_some(&old_seen)
            )
            .await
        );
        assert_eq!(app.model, "new-model");
        assert_eq!(messages(&slot).await, before);
        let old_requests = count(&old_seen);
        assert_eq!(old_requests, 1, "no retry on the endpoint being left");
        turn(&slot, "next question").await.unwrap();
        assert_eq!(count(&old_seen), old_requests);
        let new = new_seen.lock().unwrap();
        assert_eq!(new.len(), 1);
        let text = new[0].1["messages"].to_string();
        assert!(text.contains("HEAD-SENTINEL") && text.contains("TAIL-SENTINEL"));
    }
}

#[tokio::test]
async fn profile_switch_respects_the_target_window_and_skips_the_same_endpoint() {
    let home = crate::TempNanopiHome::new();
    let (old, old_seen) = endpoint(vec![Reply::Text(SUMMARY)]).await;
    let (new, new_seen) = endpoint(vec![Reply::Text("hello")]).await;
    // Known 4096-token window: even the kept tail does not fit.
    profile(home.path(), "small", "qwen2-5-math-72b-instruct", &new);
    profile(home.path(), "old", "old-model", &old);
    let mut app = mkapp();
    let agent = session(&mut app, home.path(), &old);
    let slot = Arc::new(Mutex::new(Some(agent)));
    assert!(!use_profile(&mut app, &slot, home.path(), "old", None).await);
    assert_eq!(count(&old_seen), 0, "same endpoint: no summary");
    // A target that does not resolve changes nothing and sends nothing.
    assert!(!use_profile(&mut app, &slot, home.path(), "missing", None).await);
    assert_eq!((app.model.as_str(), count(&old_seen)), ("old-model", 0));

    assert!(use_profile(&mut app, &slot, home.path(), "small", None).await);
    assert_eq!(count(&old_seen), 1);
    assert!(turn(&slot, "next question").await.is_err());
    assert_eq!(count(&new_seen), 0, "an oversized request is never sent");
    assert!(messages(&slot).await.contains("TAIL-SENTINEL"));
}

type Keys = std::pin::Pin<Box<dyn futures_util::Stream<Item = io::Result<Event>> + Send>>;

fn no_keys() -> Keys {
    Box::pin(stream::pending())
}

async fn quit(
    app: &mut App,
    slot: &Arc<Mutex<Option<Agent>>>,
    keys: Keys,
    limit: Duration,
) -> Option<i32> {
    let mut term = test_term();
    compact_on_quit(&mut term, app, slot, keys, std::future::pending(), limit).await
}

#[tokio::test]
async fn only_a_confirmed_idle_quit_compacts_and_it_saves_the_checkpoint() {
    let home = crate::TempNanopiHome::new();
    let (old, seen) = endpoint(vec![Reply::Text(SUMMARY)]).await;
    let mut app = mkapp();
    let agent = session(&mut app, home.path(), &old);
    let slot = Arc::new(Mutex::new(Some(agent)));
    // A signal, a base move or a hand-off never sets the flag.
    assert_eq!(quit(&mut app, &slot, no_keys(), LONG).await, None);
    // A turn still owns the conversation.
    exit_now(&mut test_term(), &mut app).unwrap();
    app.status = Status::Streaming;
    quit(&mut app, &slot, no_keys(), LONG).await;
    app.status = Status::Idle;
    // Below the size floor.
    slot.lock()
        .await
        .as_mut()
        .unwrap()
        .compact_gate
        .resume_min_tokens = Some(1_000_000);
    exit_now(&mut test_term(), &mut app).unwrap();
    quit(&mut app, &slot, no_keys(), LONG).await;
    assert_eq!(count(&seen), 0);

    slot.lock()
        .await
        .as_mut()
        .unwrap()
        .compact_gate
        .resume_min_tokens = Some(0);
    exit_now(&mut test_term(), &mut app).unwrap();
    quit(&mut app, &slot, no_keys(), LONG).await;
    assert_eq!(count(&seen), 1);
    let path = slot.lock().await.as_ref().unwrap().session_path.clone();
    let replayed = Agent::load_session(&path, home.path()).unwrap();
    let text = serde_json::to_string(&replayed.context.messages).unwrap();
    assert!(text.contains("SUMMARY-SENTINEL") && text.contains("TAIL-SENTINEL"));
    assert!(!text.contains("HEAD-SENTINEL"));
}

#[tokio::test]
async fn skip_timeout_signal_and_failure_end_the_quit_wait_with_history_intact() {
    let home = crate::TempNanopiHome::new();
    for case in ["esc", "timeout", "signal", "failure"] {
        let dir = home.path().join(case);
        std::fs::create_dir_all(&dir).unwrap();
        let reply = if case == "failure" {
            Reply::Refuse
        } else {
            Reply::Hang
        };
        let (old, _seen) = endpoint(vec![reply]).await;
        let mut app = mkapp();
        let agent = session(&mut app, &dir, &old);
        let path = agent.session_path.clone();
        let slot = Arc::new(Mutex::new(Some(agent)));
        let before = (messages(&slot).await, std::fs::read(&path).unwrap());
        exit_now(&mut test_term(), &mut app).unwrap();
        let keys: Keys = if case == "esc" {
            let esc = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            Box::pin(stream::iter([Ok(esc)]).chain(stream::pending()))
        } else {
            no_keys()
        };
        let limit = if case == "timeout" {
            Duration::from_millis(200)
        } else {
            LONG
        };
        let signal = async {
            if case != "signal" {
                std::future::pending::<()>().await;
            }
            143
        };
        let started = std::time::Instant::now();
        let mut term = test_term();
        let code = compact_on_quit(&mut term, &mut app, &slot, keys, signal, limit).await;
        assert!(started.elapsed() < LONG / 2, "{case}");
        assert_eq!(code, (case == "signal").then_some(143), "{case}");
        assert!(slot.try_lock().is_ok(), "{case}: agent released");
        assert_eq!(messages(&slot).await, before.0, "{case}");
        assert_eq!(std::fs::read(&path).unwrap(), before.1, "{case}");
    }
}

#[tokio::test]
async fn exit_during_a_switch_pass_stops_the_writer_and_remembers_the_profile() {
    let home = crate::TempNanopiHome::new();
    let (old, _seen) = endpoint(vec![Reply::Hang]).await;
    profile(home.path(), "new", "new-model", &old);
    let mut app = mkapp();
    let agent = session(&mut app, home.path(), &old);
    let path = agent.session_path.clone();
    let before = std::fs::read(&path).unwrap();
    let slot = Arc::new(Mutex::new(Some(agent)));
    while crate::agent::compact_progress::running() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    handle_profile_use(&mut test_term(), &mut app, &slot, home.path(), "new", true)
        .await
        .unwrap();
    assert!(app.compact_task.is_some() && app.pending_switch.is_some());
    tokio::time::sleep(Duration::from_millis(50)).await;
    exit_now(&mut test_term(), &mut app).unwrap();
    stop_compact_task(&mut app).await;
    assert!(app.compact_task.is_none() && !app.quit_compact);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(
        crate::profile::read_persisted_in(home.path()).as_deref(),
        Some("new")
    );
}
