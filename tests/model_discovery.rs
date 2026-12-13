//! Discovery and account commands use only loopback mocks and dummy credentials.
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nanopi::account::{Account, AccountStore};
use nanopi::discovery::{self, Source};

struct Mock {
    origin: String,
    requests: Arc<Mutex<Vec<String>>>,
}

fn mock(responses: Vec<(u16, &'static str)>) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    std::thread::spawn(move || {
        for (status, body) in responses {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut input = BufReader::new(&mut stream);
            let mut head = String::new();
            loop {
                let mut line = String::new();
                if input.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                head.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            seen.lock().unwrap().push(head);
            write!(stream, "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    Mock { origin, requests }
}

fn account(server: &Mock, path: &str, vendor: &str) -> Account {
    Account {
        base_url: format!("{}{path}", server.origin),
        vendor: Some(vendor.into()),
        key: Some("dummy-test-key".into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn openai_list_deduplicates_and_caches_with_ttl() {
    let server = mock(vec![
        (
            200,
            r#"{"data":[{"id":"org/a","max_model_len":9000},{"id":"org/a","context_length":8000},{"id":"bad\u001b"},{"id":"dummy-test-key"}]}"#,
        ),
        (200, r#"{"data":[{"id":"second"}]}"#),
    ]);
    let home = tempfile::tempdir().unwrap();
    let mut cfg = account(&server, "/v1/", "openai");
    let first = discovery::refresh(home.path(), "work", &cfg, false).await;
    assert_eq!(first.source, Source::Api);
    assert_eq!(first.models.len(), 1);
    assert_eq!(first.models[0].id, "org/a");
    assert_eq!(first.context_window(&first.models[0]), Some(8000));
    let cache = home.path().join("cache/models/work.json");
    assert!(!std::fs::read_to_string(cache)
        .unwrap()
        .contains("dummy-test-key"));
    assert_eq!(
        discovery::refresh(home.path(), "work", &cfg, false)
            .await
            .source,
        Source::Cache
    );
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    cfg.discovery_ttl_hours = Some(0);
    assert!(discovery::snapshot(home.path(), "work", &cfg).stale);
    assert_eq!(
        discovery::refresh(home.path(), "work", &cfg, false)
            .await
            .models[0]
            .id,
        "second"
    );
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].starts_with("GET /v1/models HTTP/1.1"));
    assert!(requests[0].contains("authorization: Bearer dummy-test-key"));
    assert_eq!(
        discovery::model_ref("work", "org/a").unwrap().model(),
        "org/a"
    );
    cfg.base_url.push_str("other");
    assert_eq!(
        discovery::snapshot(home.path(), "work", &cfg).source,
        Source::Catalogue
    );
}

#[tokio::test]
async fn anthropic_models_paginate_with_headers_and_cursor() {
    let server = mock(vec![
        (
            200,
            r#"{"data":[{"id":"claude-a","display_name":"Model A"}],"has_more":true,"last_id":"a+b/1"}"#,
        ),
        (200, r#"{"data":[{"id":"claude-b"}],"has_more":false}"#),
    ]);
    let home = tempfile::tempdir().unwrap();
    let list = discovery::refresh(
        home.path(),
        "native",
        &account(&server, "/v1/", "anthropic"),
        true,
    )
    .await;
    assert_eq!(list.source, Source::Api);
    assert_eq!(list.models.len(), 2);
    assert_eq!(list.models[0].display_name.as_deref(), Some("Model A"));
    let requests = server.requests.lock().unwrap();
    assert!(requests[0].starts_with("GET /v1/models?limit=1000 HTTP/1.1"));
    assert!(requests[1].starts_with("GET /v1/models?limit=1000&after_id=a%2Bb%2F1 HTTP/1.1"));
    for req in requests.iter() {
        assert!(req.contains("x-api-key: dummy-test-key"));
        assert!(req.contains("anthropic-version: 2023-06-01"));
        assert!(!req.contains("authorization:"));
    }
}

#[tokio::test]
async fn dual_surface_and_ollama_fall_back_on_404() {
    let cases = [
        (
            "zai",
            "/api/anthropic",
            "/api/anthropic/v1/models?limit=1000",
            "/v1/models",
            r#"{"data":[{"id":"other-surface"}]}"#,
        ),
        (
            "ollama",
            "/v1",
            "/v1/models",
            "/api/tags",
            r#"{"models":[{"name":"other-surface"}]}"#,
        ),
    ];
    for (vendor, base, first, second, body) in cases {
        let server = mock(vec![(404, ""), (200, body)]);
        let home = tempfile::tempdir().unwrap();
        let list =
            discovery::refresh(home.path(), vendor, &account(&server, base, vendor), true).await;
        assert_eq!(list.source, Source::Api);
        assert_eq!(list.models[0].id, "other-surface");
        let requests = server.requests.lock().unwrap();
        assert!(requests[0].starts_with(&format!("GET {first} HTTP/1.1")));
        assert!(requests[1].starts_with(&format!("GET {second} HTTP/1.1")));
    }
}

#[tokio::test]
async fn catalogue_fallback_and_bad_json_preserve_previous_ids() {
    let server = mock(vec![
        (404, "dummy-test-key"),
        (200, r#"{"data":[{"id":"cached"}]}"#),
        (200, "not JSON dummy-test-key"),
    ]);
    let home = tempfile::tempdir().unwrap();
    let cfg = account(&server, "/v1", "openai");
    let fallback = discovery::refresh(home.path(), "work", &cfg, true).await;
    assert_eq!(fallback.source, Source::Catalogue);
    assert!(fallback.models.iter().any(|m| m.id == "gpt-5"));
    assert_eq!(fallback.diagnostic.as_deref(), Some("model list HTTP 404"));
    assert_eq!(
        discovery::refresh(home.path(), "work", &cfg, false)
            .await
            .source,
        Source::Catalogue
    );
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    assert_eq!(
        discovery::refresh(home.path(), "work", &cfg, true)
            .await
            .source,
        Source::Api
    );
    let failed = discovery::refresh(home.path(), "work", &cfg, true).await;
    assert_eq!(failed.source, Source::Cache);
    assert_eq!(failed.models[0].id, "cached");
    assert_eq!(
        failed.diagnostic.as_deref(),
        Some("invalid model-list JSON")
    );
}

fn cli(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_nanopi"))
        .current_dir(home)
        .env("NANOPI_HOME", home)
        .env_remove("NANOPI_AGENT_ID")
        .env_remove("NANOPI_PARENT_PID")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn cli_lists_refreshes_tests_and_removes_without_exposing_credentials() {
    let server = mock(vec![
        (200, r#"{"data":[{"id":"org/a"}]}"#),
        (401, "dummy-test-key"),
    ]);
    let home = tempfile::tempdir().unwrap();
    let cfg = account(&server, "/v1", "openai");
    std::fs::write(home.path().join("accounts.toml"), format!("# keep this comment\n[accounts.work]\nbase_url = {:?}\nvendor = 'openai'\nkey = 'dummy-test-key'\n", cfg.base_url)).unwrap();
    for (args, want, ok) in [
        (&["account"][..], "untested", true),
        (
            &["account", "show", "work"][..],
            "health is from recent real requests",
            true,
        ),
        (&["models", "work", "--refresh"][..], "org/a", true),
        (&["models", "work"][..], "cache", true),
        (&["account", "test", "work"][..], "HTTP 401", false),
        (&["account", "list"][..], "down", true),
        (
            &["account", "show", "work"][..],
            "Last discovery attempt failed",
            true,
        ),
        (&["account", "remove", "work"][..], "removed", true),
    ] {
        let output = cli(home.path(), args);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            output.status.success(),
            ok,
            "{args:?}: {stdout} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout.contains(want), "{args:?}: {stdout}");
        assert!(!stdout.contains("dummy-test-key"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("dummy-test-key"));
    }
    assert_eq!(server.requests.lock().unwrap().len(), 2);
    assert!(AccountStore::load_in(home.path())
        .unwrap()
        .accounts()
        .is_empty());
    assert!(home.path().join("accounts.toml.bak").exists());
    assert!(!home.path().join("cache/models/work.json").exists());
}

#[test]
fn account_only_wizard_probes_discovers_and_does_not_create_profile() {
    let server = mock(vec![
        (200, r#"{"data":[{"id":"org/a"}]}"#),
        (200, r#"{"data":[{"id":"org/a"}]}"#),
    ]);
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_nanopi"))
        .current_dir(home.path())
        .env("NANOPI_HOME", home.path())
        .args(["account", "add", "local"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    write!(
        child.stdin.take().unwrap(),
        "{}\n{}/v1\n\n",
        nanopi::wizard::PROVIDER_PRESETS.len(),
        server.origin
    )
    .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("model ["), "no model question: {stdout}");
    assert!(
        stdout.contains(&format!("Probing GET {}/v1/models …", server.origin)),
        "{stdout}"
    );
    assert!(stdout.contains("probe OK · 1 chat models"), "{stdout}");
    assert!(stdout.contains("1 models (api)"), "{stdout}");
    let store = AccountStore::load_in(home.path()).unwrap();
    let saved = &store.accounts()["local"];
    assert!(home.path().join(saved.key_file.as_ref().unwrap()).exists());
    assert!(!home.path().join("config.toml").exists());
    assert!(!home.path().join("profiles").exists());
    let requests = server.requests.lock().unwrap();
    assert!(requests[0].starts_with("GET /v1/models HTTP/1.1"));
    assert!(requests[1].starts_with("GET /v1/models HTTP/1.1"));
}
