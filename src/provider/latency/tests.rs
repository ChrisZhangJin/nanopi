use std::sync::{Arc, Mutex};

use super::*;
use crate::provider::health;

/// What the fake's `stream_prefix_append` does.
#[derive(Clone, Copy, Default, PartialEq)]
enum Append {
    /// The adapter declines: nothing was sent, `Ok(None)`.
    #[default]
    Decline,
    /// Streams a reply and confirms the send.
    Send,
    /// Streams a reply, then fails after the request went out.
    SendThenFail,
}

struct Fake {
    text: bool,
    fail: bool,
    append: Append,
    /// Instructions received by `stream_prefix_append`.
    appends: Arc<Mutex<Vec<String>>>,
    /// Runs inside `stream_prefix_append` after the request has been
    /// handed to the wrapper, while the stream is still open: a hook
    /// for tests that flip outside state mid-flight. Shared behind a
    /// mutex because `Provider` requires `Sync`.
    flip: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
}

impl Default for Fake {
    fn default() -> Self {
        Self {
            text: true,
            fail: false,
            append: Append::default(),
            appends: Arc::new(Mutex::new(Vec::new())),
            flip: Arc::new(Mutex::new(None)),
        }
    }
}

#[async_trait::async_trait]
impl Provider for Fake {
    fn id(&self) -> &'static str {
        "fake"
    }
    async fn stream_prefix_append(
        &self,
        _ctx: &Context,
        instruction: &str,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Option<Usage>, String> {
        self.appends.lock().unwrap().push(instruction.to_string());
        match self.append {
            Append::Decline => Ok(None),
            Append::Send => {
                tx.send(AgentEvent::TextDelta {
                    content_index: 0,
                    text: "private response".into(),
                })
                .await
                .unwrap();
                if let Some(flip) = self.flip.lock().unwrap().take() {
                    // The request is out and streaming: a gate change
                    // here must not cancel this stream.
                    flip();
                }
                tx.send(AgentEvent::Done {
                    finish_reason: crate::event::FinishReason::Stop,
                    usage: Usage::default(),
                })
                .await
                .unwrap();
                Ok(Some(Usage::default()))
            }
            Append::SendThenFail => {
                tx.send(AgentEvent::TextDelta {
                    content_index: 0,
                    text: "partial".into(),
                })
                .await
                .unwrap();
                Err("HTTP 503: append failed after the request went out".into())
            }
        }
    }
    async fn stream_turn(
        &self,
        _: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        tx.send(AgentEvent::ThinkingDelta {
            content_index: 0,
            text: "private reasoning".into(),
        })
        .await
        .unwrap();
        if self.text {
            tx.send(AgentEvent::TextDelta {
                content_index: 0,
                text: "private response".into(),
            })
            .await
            .unwrap();
        }
        if self.fail {
            Err("private error".into())
        } else {
            Ok(Usage::default())
        }
    }
}

#[tokio::test]
async fn counts_success_only_and_excludes_thinking_from_visible() {
    let home = tempfile::tempdir().unwrap();
    for (account, text, fail) in [
        ("alpha", true, false),
        ("alpha", false, false),
        ("alpha", true, true),
        ("beta", false, false),
        ("@cli", true, false),
    ] {
        let p = wrap(
            Box::new(Fake {
                text,
                fail,
                ..Fake::default()
            }),
            Some(home.path().into()),
            account,
            "org/model",
        );
        let (tx, mut rx) = mpsc::channel(8);
        assert_eq!(p.stream_turn(&Context::default(), tx).await.is_err(), fail);
        assert!(matches!(
            rx.recv().await,
            Some(AgentEvent::ThinkingDelta { .. })
        ));
    }
    let stats = snapshot(home.path());
    assert_eq!(stats.len(), 2);
    let alpha = &stats["alpha/org/model"];
    assert_eq!((alpha.complete_count, alpha.visible_count), (2, 1));
    assert!(stats["beta/org/model"].mean_visible_ms().is_none());
    assert!(!fs::read_to_string(home.path().join(FILE))
        .unwrap()
        .contains("private"));
}

#[test]
fn concurrent_writers_keep_all_samples_and_independent_means() {
    let home = tempfile::tempdir().unwrap();
    std::thread::scope(|s| {
        for i in 1..=12 {
            let path = home.path();
            s.spawn(move || {
                record(
                    path,
                    "alpha/model",
                    Some(Duration::from_millis(i)),
                    Duration::from_millis(2 * i),
                )
                .unwrap()
            });
        }
    });
    let stats = snapshot(home.path());
    let alpha = &stats["alpha/model"];
    assert_eq!(alpha.complete_count, 12);
    assert_eq!(alpha.mean_complete_ms(), Some(13.));
    assert_eq!(alpha.mean_visible_ms(), Some(6.5));
}

/// Keys that differ only in case are one model. The snapshot keeps
/// every original key (the `/model` picker looks up whatever case the
/// server returned) and gives each of them the merged totals of the
/// whole case-insensitive group; an unrelated key is untouched.
#[test]
fn snapshot_merges_case_variant_keys_but_keeps_each_original_key() {
    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join(FILE),
        concat!(
            r#"{"Xing/Xing4.1-preview":{"complete_count":580,"complete_total_ms":58000,"visible_count":500,"visible_total_ms":40000},"#,
            r#""Xing/xing4.1-preview":{"complete_count":1,"complete_total_ms":100,"visible_count":1,"visible_total_ms":60},"#,
            r#""alpha/model":{"complete_count":3,"complete_total_ms":300,"visible_count":2,"visible_total_ms":100}}"#,
        ),
    )
    .unwrap();
    let stats = snapshot(home.path());
    // No key is dropped and none is added under a new spelling.
    assert_eq!(stats.len(), 3, "{:?}", stats.keys().collect::<Vec<_>>());
    for key in ["Xing/Xing4.1-preview", "Xing/xing4.1-preview"] {
        let merged = &stats[key];
        // (580 + 1) samples, (58000 + 100) ms.
        assert_eq!(merged.complete_count(), 581, "{key}");
        assert_eq!(merged.mean_complete_ms(), Some(100.), "{key}");
        // (500 + 1) visible, (40000 + 60) ms.
        assert_eq!(merged.visible_count, 501, "{key}");
        assert_eq!(merged.mean_visible_ms(), Some(40_060.0 / 501.0), "{key}");
    }
    // No case-insensitive conflict: the value stays as stored.
    let alpha = &stats["alpha/model"];
    assert_eq!(alpha.complete_count(), 3);
    assert_eq!(alpha.mean_complete_ms(), Some(100.));
    assert_eq!(alpha.mean_visible_ms(), Some(50.));
    // The file on disk keeps its original keys and totals; only the
    // snapshot merges.
    let text = fs::read_to_string(home.path().join(FILE)).unwrap();
    assert!(
        text.contains("Xing/Xing4.1-preview") && text.contains("Xing/xing4.1-preview"),
        "{text}"
    );
    assert!(text.contains(r#""complete_count":580"#), "{text}");
}

/// An error names the account and model it came from, after the
/// adapter prefix so `ErrorKind::classify` still works.
#[tokio::test]
async fn error_names_account_and_model() {
    let home = tempfile::tempdir().unwrap();
    let p = wrap(
        Box::new(Fake {
            text: false,
            fail: true,
            ..Fake::default()
        }),
        Some(home.path().into()),
        "alpha",
        "org/model",
    );
    let (tx, _rx) = mpsc::channel(8);
    let err = p.stream_turn(&Context::default(), tx).await.unwrap_err();
    assert!(err.starts_with("private error"), "{err}");
    assert!(
        err.contains("account `alpha`") && err.contains("model `org/model`"),
        "{err}"
    );
}

/// The profile/health gate runs before the append: a held model refuses
/// without contacting the provider, answers "nothing sent" and records
/// no sample. The caller's fallback request meets the same gate.
#[tokio::test]
async fn prefix_append_blocked_by_gate_sends_nothing() {
    let home = tempfile::tempdir().unwrap();
    health::observe(
        home.path(),
        "alpha",
        "org/model",
        health::now() - 1,
        Some(crate::provider::ErrorKind::RateLimit),
    )
    .unwrap();
    let appends = Arc::new(Mutex::new(Vec::new()));
    let p = wrap(
        Box::new(Fake {
            append: Append::Send,
            appends: appends.clone(),
            ..Fake::default()
        }),
        Some(home.path().into()),
        "alpha",
        "org/model",
    );
    let (tx, _rx) = mpsc::channel(8);
    let out = p
        .stream_prefix_append(&Context::default(), "summarize", tx)
        .await
        .unwrap();
    assert!(out.is_none(), "a refused append confirms nothing was sent");
    assert!(
        appends.lock().unwrap().is_empty(),
        "the gate must refuse before the inner provider is reached"
    );
    assert!(
        snapshot(home.path()).get("alpha/org/model").is_none(),
        "a refused append records no latency sample"
    );
    assert!(
        health::snapshot(home.path())
            .block("alpha", "org/model")
            .is_some(),
        "the hold stays in force"
    );
}

/// An append that failed after the request went out surfaces the error
/// once — no internal retry — and settles the health cooldown and the
/// response sample exactly like `stream_turn`.
#[tokio::test]
async fn prefix_append_error_after_send_is_reported_once() {
    let home = tempfile::tempdir().unwrap();
    let appends = Arc::new(Mutex::new(Vec::new()));
    let p = wrap(
        Box::new(Fake {
            append: Append::SendThenFail,
            appends: appends.clone(),
            ..Fake::default()
        }),
        Some(home.path().into()),
        "alpha",
        "org/model",
    );
    let (tx, mut rx) = mpsc::channel(8);
    let err = p
        .stream_prefix_append(&Context::default(), "summarize", tx)
        .await
        .unwrap_err();
    assert_eq!(
        appends.lock().unwrap().len(),
        1,
        "the wrapper must not retry a request that was sent"
    );
    assert!(err.contains("HTTP 503"), "{err}");
    assert!(
        err.contains("account `alpha`") && err.contains("model `org/model`"),
        "{err}"
    );
    while rx.recv().await.is_some() {}
    assert!(
        health::snapshot(home.path())
            .block("alpha", "org/model")
            .is_some(),
        "the failure settles the health cooldown"
    );
    assert!(
        snapshot(home.path()).get("alpha/org/model").is_none(),
        "latency totals stay success-only"
    );
    let store =
        crate::stats::tool_durations::Store::open(&crate::stats::db_path_in(home.path())).unwrap();
    let rows = store.model_responses(None).unwrap();
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].ok);
}

/// A confirmed append is timed and sampled like a `stream_turn` request.
#[tokio::test]
async fn prefix_append_success_is_timed_and_sampled() {
    let home = tempfile::tempdir().unwrap();
    let p = wrap(
        Box::new(Fake {
            append: Append::Send,
            ..Fake::default()
        }),
        Some(home.path().into()),
        "alpha",
        "org/model",
    );
    let (tx, mut rx) = mpsc::channel(8);
    let out = p
        .stream_prefix_append(&Context::default(), "summarize", tx)
        .await
        .unwrap();
    assert!(out.is_some());
    while rx.recv().await.is_some() {}
    assert_eq!(snapshot(home.path())["alpha/org/model"].complete_count(), 1);
    let store =
        crate::stats::tool_durations::Store::open(&crate::stats::db_path_in(home.path())).unwrap();
    let rows = store.model_responses(None).unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].ok);
}

/// A globally switched-off account or model (`accounts.toml`) holds the
/// send like a profile restriction or health cooldown: ordinary turns
/// and prefix appends both refuse before contacting the provider, a
/// refused append answers `Ok(None)` so the caller falls back, and a
/// stream that already started is never cancelled — the check runs
/// before the request, not mid-flight.
#[tokio::test]
async fn global_account_or_model_switch_blocks_the_next_send() {
    let _home = crate::TempNanopiHome::new();
    let home = crate::paths::nanopi_home().unwrap();
    let write = |body: &str| {
        std::fs::write(home.join(crate::account::FILE_NAME), body).unwrap();
    };
    let config = |account: &str, model: &str| {
        format!(
            "[accounts.alpha]\n\
             base_url = \"https://alpha.example/v1\"\n\
             key_env = \"ALPHA\"\n\
             enabled = {account}\n\
             [accounts.alpha.models.\"org/model\"]\n\
             enabled = {model}\n"
        )
    };
    let wrap_alpha = |appends: Arc<Mutex<Vec<String>>>| {
        wrap(
            Box::new(Fake {
                append: Append::Send,
                appends,
                ..Fake::default()
            }),
            crate::paths::nanopi_home(),
            "alpha",
            "org/model",
        )
    };
    // One streamed turn; reports whether the gate blocked it (no event
    // reached the receiver).
    macro_rules! turn {
        ($p:expr) => {{
            let (tx, mut rx) = mpsc::channel(8);
            let ctx = Context::default();
            let outcome = $p.stream_turn(&ctx, tx).await;
            (outcome, rx.recv().await.is_none())
        }};
    }
    // One prefix append; the first element is the `Ok(None)` refusal
    // contract, the receiver drain, then the recorded instructions.
    macro_rules! append_call {
        ($p:expr, $appends:expr) => {{
            let (tx, mut rx) = mpsc::channel(8);
            let ctx = Context::default();
            let outcome = $p.stream_prefix_append(&ctx, "summarize", tx).await;
            let drained = rx.recv().await.is_none();
            let declined = outcome.is_ok_and(|u| u.is_none());
            (declined, drained, $appends)
        }};
    }

    // Account off: both entry points refuse without reaching the fake.
    write(&config("false", "true"));
    let appends = Arc::new(Mutex::new(Vec::new()));
    let p = wrap_alpha(appends.clone());
    let (outcome, drained) = turn!(p);
    assert!(outcome.is_err(), "a disabled account blocks the next turn");
    assert!(
        outcome.as_ref().unwrap_err().contains("account disabled"),
        "{:?}",
        outcome.as_ref().unwrap_err()
    );
    assert!(drained, "a blocked turn sends no event");
    let (declined, drained, appends) = append_call!(p, appends);
    assert!(
        declined,
        "a blocked append confirms nothing was sent (Ok(None))"
    );
    assert!(drained, "a blocked append sends no event");
    assert!(
        appends.lock().unwrap().is_empty(),
        "the gate must refuse before the inner provider is reached"
    );
    assert!(
        snapshot(&home).get("alpha/org/model").is_none(),
        "a blocked send records no latency sample"
    );

    // Account on, model off: the same hold, same contracts.
    write(&config("true", "false"));
    let appends = Arc::new(Mutex::new(Vec::new()));
    let p = wrap_alpha(appends.clone());
    let (outcome, drained) = turn!(p);
    assert!(outcome.is_err(), "a disabled model blocks the next turn");
    assert!(
        outcome.as_ref().unwrap_err().contains("model disabled"),
        "{:?}",
        outcome.as_ref().unwrap_err()
    );
    assert!(drained, "a blocked turn sends no event");
    let (declined, drained, appends) = append_call!(p, appends);
    assert!(declined, "a blocked append confirms nothing was sent");
    assert!(drained, "a blocked append sends no event");
    assert!(appends.lock().unwrap().is_empty());

    // Switched back on: the send goes through again — the gate re-reads
    // the file on every send rather than caching the hold.
    write(&config("true", "true"));
    let appends = Arc::new(Mutex::new(Vec::new()));
    let p = wrap_alpha(appends.clone());
    let (outcome, drained) = turn!(p);
    assert!(outcome.is_ok(), "re-enabled, the turn goes through");
    assert!(!drained, "a successful turn streams an event");
    let (declined, drained, appends) = append_call!(p, appends);
    assert!(!declined, "a confirmed append is not a refusal");
    assert!(!drained, "a successful append streams an event");
    assert_eq!(appends.lock().unwrap().len(), 1);
}

/// A stream whose request already went out is never cancelled by a
/// later switch-off: the gate runs before the send, not mid-flight.
/// The flip fires while the fake's request is streaming; the caller
/// still sees the complete result.
#[tokio::test]
async fn in_flight_stream_survives_a_mid_flight_switch_off() {
    let _home = crate::TempNanopiHome::new();
    let home = crate::paths::nanopi_home().unwrap();
    std::fs::write(
        home.join(crate::account::FILE_NAME),
        "[accounts.alpha]\n\
         base_url = \"https://alpha.example/v1\"\n\
         key_env = \"ALPHA\"\n\
         enabled = true\n",
    )
    .unwrap();
    let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flip = {
        let home = home.clone();
        let reached = reached.clone();
        move || {
            std::fs::write(
                home.join(crate::account::FILE_NAME),
                "[accounts.alpha]\n\
                 base_url = \"https://alpha.example/v1\"\n\
                 key_env = \"ALPHA\"\n\
                 enabled = false\n",
            )
            .unwrap();
            reached.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    };
    let p = wrap(
        Box::new(Fake {
            append: Append::Send,
            flip: Arc::new(Mutex::new(Some(Box::new(flip)))),
            ..Fake::default()
        }),
        crate::paths::nanopi_home(),
        "alpha",
        "org/model",
    );
    let (tx, mut rx) = mpsc::channel(8);
    let out = p
        .stream_prefix_append(&Context::default(), "summarize", tx)
        .await
        .expect("the in-flight stream must not be cancelled by the switch-off");
    assert!(out.is_some(), "the append confirms its send");
    assert!(
        reached.load(std::sync::atomic::Ordering::SeqCst),
        "the flip must actually have run"
    );
    while rx.recv().await.is_some() {}
    // The already-sent request still settles normally.
    assert_eq!(snapshot(&home)["alpha/org/model"].complete_count(), 1);
    let store =
        crate::stats::tool_durations::Store::open(&crate::stats::db_path_in(&home)).unwrap();
    let rows = store.model_responses(None).unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].ok);
}

/// Milliseconds round-trip through the file unchanged.
#[test]
fn millisecond_format_round_trips() {
    let home = tempfile::tempdir().unwrap();
    record(
        home.path(),
        "alpha/model",
        Some(Duration::from_millis(4)),
        Duration::from_millis(10),
    )
    .unwrap();
    let text = fs::read_to_string(home.path().join(FILE)).unwrap();
    assert!(text.contains("complete_total_ms"), "{text}");
    let stats = snapshot(home.path());
    assert_eq!(stats["alpha/model"].mean_complete_ms(), Some(10.));
    assert_eq!(stats["alpha/model"].mean_visible_ms(), Some(4.));
}

/// Sub-millisecond samples saturate to 0 rather than inventing
/// precision the storage no longer has.
#[test]
fn sub_millisecond_samples_store_as_zero() {
    let home = tempfile::tempdir().unwrap();
    record(home.path(), "alpha/model", None, Duration::from_micros(400)).unwrap();
    let stats = snapshot(home.path());
    assert_eq!(stats["alpha/model"].complete_count(), 1);
    assert_eq!(stats["alpha/model"].mean_complete_ms(), Some(0.));
}

/// The wrapper writes one cross-session sample per finished request:
/// successes with their total, a failed request flagged as failed, an
/// unmeasured header/body time left empty. Latency stats stay
/// success-only.
#[tokio::test]
async fn wrapper_samples_success_and_failure_into_the_stats_store() {
    let home = tempfile::tempdir().unwrap();
    for fail in [false, true] {
        let p = wrap(
            Box::new(Fake {
                text: true,
                fail,
                ..Fake::default()
            }),
            Some(home.path().into()),
            "alpha",
            "org/model",
        );
        let (tx, mut rx) = mpsc::channel(8);
        assert_eq!(p.stream_turn(&Context::default(), tx).await.is_err(), fail);
        while rx.recv().await.is_some() {}
    }
    let store =
        crate::stats::tool_durations::Store::open(&crate::stats::db_path_in(home.path())).unwrap();
    let rows = store.model_responses(None).unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| (r.model.as_str(), r.ok))
            .collect::<Vec<_>>(),
        [("alpha/org/model", true), ("alpha/org/model", false)]
    );
    assert!(
        rows.iter()
            .all(|r| r.headers_ms.is_none() && r.body_ms.is_none() && r.retries == 0),
        "{rows:?}"
    );
    assert_eq!(
        snapshot(home.path())["alpha/org/model"].complete_count(),
        1,
        "latency.json stays success-only"
    );
    // Implicit endpoints are not sampled.
    let other = tempfile::tempdir().unwrap();
    let p = wrap(
        Box::new(Fake {
            text: true,
            fail: false,
            ..Fake::default()
        }),
        Some(other.path().into()),
        "@cli",
        "org/model",
    );
    let (tx, mut rx) = mpsc::channel(8);
    p.stream_turn(&Context::default(), tx).await.unwrap();
    while rx.recv().await.is_some() {}
    assert!(!crate::stats::db_path_in(other.path()).exists());
}

/// A corrupt or unknown-format file yields no stats instead of an
/// error, so the provider still serves requests.
#[test]
fn corrupt_file_reads_as_empty() {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join(FILE), "not json at all").unwrap();
    assert!(snapshot(home.path()).is_empty());
    fs::write(
        home.path().join(FILE),
        r#"{"future": {"seconds_total": 3}}"#,
    )
    .unwrap();
    assert!(
        snapshot(home.path()).is_empty()
            || snapshot(home.path())["future"].mean_complete_ms().is_none()
    );
}
