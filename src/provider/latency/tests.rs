use super::*;

struct Fake {
    text: bool,
    fail: bool,
}

#[async_trait::async_trait]
impl Provider for Fake {
    fn id(&self) -> &'static str {
        "fake"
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
            Box::new(Fake { text, fail }),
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
            Box::new(Fake { text: true, fail }),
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
