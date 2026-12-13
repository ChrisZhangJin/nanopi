use super::*;

fn account_editor_home() -> (tempfile::TempDir, String) {
    let home = tempfile::tempdir().unwrap();
    let original = r#"[accounts.office]
base_url = "https://office.example.invalid/v1?private-query=hidden#private-fragment"
api_kind = "openai"
key_env = "OLD_ENV_NAME"
max_concurrency = 4
discovery = "anthropic"
discovery_ttl_hours = 3
"#
    .to_string();
    std::fs::write(home.path().join(crate::account::FILE_NAME), &original).unwrap();
    (home, original)
}

#[test]
fn account_editor_keep_and_cancel_write_nothing_and_hide_original_url_components() {
    let (home, original) = account_editor_home();
    for confirm in ["n", "y"] {
        let mut editor = AccountEditor::open(home.path(), "office").unwrap();
        assert!(editor.masked());
        assert!(editor.prompt().contains("https://office.example.invalid"));
        assert!(
            !editor.prompt().contains("private-query")
                && !editor.prompt().contains("private-fragment")
        );
        for _ in 0..4 {
            assert!(matches!(editor.answer("").unwrap(), AccountEditReply::Ask));
        }
        let reply = editor.answer(confirm).unwrap();
        assert!(matches!(
            (confirm, reply),
            ("n", AccountEditReply::Cancel) | ("y", AccountEditReply::Saved(false))
        ));
        assert_eq!(
            std::fs::read_to_string(home.path().join(crate::account::FILE_NAME)).unwrap(),
            original
        );
        assert_eq!(
            std::fs::read_dir(home.path()).unwrap().count(),
            1,
            "no backup, lock or key was created"
        );
    }
}

#[test]
fn account_editor_requires_new_credentials_at_new_origin_and_rotates_without_probe() {
    use crate::{account::AccountStore, discovery};
    let (home, original) = account_editor_home();
    let store = AccountStore::load_in(home.path()).unwrap();
    let old = &store.accounts()["office"];
    discovery::seed_cache(home.path(), "office", old, &["gpt-5.4"]);
    let mut editor = AccountEditor::open(home.path(), "office").unwrap();
    assert!(editor
        .answer("https://secret-user:secret-pass@new.example.invalid/v1")
        .is_err());
    assert!(editor
        .answer("https://new.example.invalid/v1?key=example")
        .is_err());
    for answer in ["https://new.example.invalid/v2", "anthropic", "fallback"] {
        editor.answer(answer).unwrap();
    }
    assert!(editor.answer("").is_err());
    editor.answer("env").unwrap();
    assert!(editor.masked());
    assert!(editor.answer("OLD_ENV_NAME").is_err());
    drop(editor);
    assert_eq!(
        std::fs::read_to_string(home.path().join(crate::account::FILE_NAME)).unwrap(),
        original
    );
    let mut editor = AccountEditor::open(home.path(), "office").unwrap();
    for answer in [
        "https://new.example.invalid/v2",
        "anthropic",
        "fallback",
        "file",
    ] {
        editor.answer(answer).unwrap();
    }
    assert!(editor.masked());
    let fixture_key = "fake-rotated-key-for-test-only";
    editor.answer(fixture_key).unwrap();
    assert!(!editor.prompt().contains(fixture_key));
    assert!(editor.prompt().contains("https://new.example.invalid"));
    assert!(matches!(
        editor.answer("y").unwrap(),
        AccountEditReply::Saved(true)
    ));
    let saved = AccountStore::load_in(home.path()).unwrap();
    let account = &saved.accounts()["office"];
    assert_eq!(account.base_url, "https://new.example.invalid/v2");
    assert_eq!(account.api_kind.as_deref(), Some("anthropic"));
    assert_eq!(account.vendor.as_deref(), Some("fallback"));
    assert_eq!(account.max_concurrency, old.max_concurrency);
    assert_eq!(account.discovery, old.discovery);
    assert_eq!(account.discovery_ttl_hours, old.discovery_ttl_hours);
    assert_eq!(
        account.resolve_key(home.path(), &|_| None).unwrap(),
        fixture_key
    );
    assert_eq!(
        discovery::snapshot(home.path(), "office", account).source,
        discovery::Source::Catalogue
    );
    let text = std::fs::read_to_string(home.path().join(crate::account::FILE_NAME)).unwrap();
    assert!(!text.contains(fixture_key) && !text.contains("OLD_ENV_NAME"));
    let backup = home.path().join("accounts.toml.bak");
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            backup.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn account_editor_rejects_concurrent_edits_before_writing_a_new_key() {
    let (home, original) = account_editor_home();
    let mut editor = AccountEditor::open(home.path(), "office").unwrap();
    for answer in ["", "", "", "file", "fake-key"] {
        editor.answer(answer).unwrap();
    }
    let path = home.path().join(crate::account::FILE_NAME);
    let changed = original.replace("max_concurrency = 4", "max_concurrency = 5");
    std::fs::write(&path, &changed).unwrap();
    assert!(editor
        .answer("y")
        .err()
        .unwrap()
        .contains("changed while the wizard was open"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), changed);
    assert!(!home.path().join("accounts").exists());
}

fn ask(r: &Reply) -> &str {
    match &r.next {
        Next::Ask(p) => p,
        other => panic!("expected a question, got {other:?}"),
    }
}

#[test]
fn account_flow_suggests_preset_slug_and_exposes_the_id() {
    let (mut f, r) = Flow::start_account(vec![]);
    assert_eq!(ask(&r), "Choice [1]: ");
    assert_eq!(f.account_id(), None);
    let r = f.answer("2");
    assert_eq!(ask(&r), "account id [deepseek]: ");
    assert!(!f.asking_secret());
    let r = f.answer("");
    assert_eq!(ask(&r), "api key: ", "accounts never ask a model");
    assert_eq!(f.account_id(), Some("deepseek"));
    assert_eq!(f.answer("sk-1").next, Next::Probe);
    assert_eq!(f.answers().model, "");
    assert_eq!(f.answers().base_url, "https://api.deepseek.com/v1");
    for (i, slug) in [
        (1, "openai"),
        (3, "anthropic"),
        (4, "gemini"),
        (5, "kimi"),
        (6, "glm"),
        (7, "minimax"),
        (8, "qwen"),
    ] {
        let (mut f, _) = Flow::start_account(vec![]);
        assert_eq!(
            ask(&f.answer(&i.to_string())),
            format!("account id [{slug}]: ")
        );
    }
}

#[test]
fn glm_flow_shows_default_endpoint_and_current_flagship() {
    let (mut f, _) = Flow::start_account(vec![]);
    let r = f.answer("6");
    assert!(
        r.lines
            .iter()
            .any(|line| line == "default endpoint: https://open.bigmodel.cn/api/paas/v4"),
        "{r:?}"
    );
    assert_eq!(
        ask(&f.answer("")),
        "api key: ",
        "accounts never ask a model"
    );
    let (mut f, _) = Flow::start(WizardDraft::default());
    assert_eq!(ask(&f.answer("6")), "model [glm-5.4]: ");
    assert_eq!(f.answer("glm-5-4").next, Next::Ask("api key: ".into()));
    let r = f.probe_failed("HTTP 400");
    assert!(
        r.lines
            .iter()
            .any(|line| line.contains("GLM model IDs use dots, e.g. glm-5.4")),
        "{r:?}"
    );
}

#[test]
fn account_flow_suffixes_taken_ids() {
    let (mut f, _) = Flow::start_account(vec!["kimi".into(), "kimi-2".into()]);
    assert_eq!(ask(&f.answer("5")), "account id [kimi-3]: ");
    f.answer("");
    assert_eq!(f.account_id(), Some("kimi-3"));
    assert_eq!(unique_id("glm", &[]), "glm");
    assert_eq!(unique_id("glm", &["glm".into()]), "glm-2");
}

#[test]
fn account_flow_reasks_invalid_or_taken_ids() {
    let (mut f, _) = Flow::start_account(vec!["work".into()]);
    f.answer("1");
    let r = f.answer("bad id!");
    assert!(r.lines[0].contains("invalid account id"), "{r:?}");
    assert_eq!(ask(&r), "account id [openai]: ");
    let r = f.answer("work");
    assert!(r.lines[0].contains("already exists"), "{r:?}");
    assert_eq!(ask(&r), "account id [openai]: ");
    assert_eq!(f.account_id(), None);
    let r = f.answer("office");
    assert_eq!(ask(&r), "api key: ");
    assert_eq!(f.account_id(), Some("office"));
}

#[test]
fn account_flow_custom_derives_id_from_host_and_edit_keeps_it() {
    let custom = PROVIDER_PRESETS.len().to_string();
    let (mut f, _) = Flow::start_account(vec!["ollama".into()]);
    f.answer(&custom);
    f.answer("http://localhost:11434/v1");
    assert_eq!(ask(&f.answer("")), "account id [ollama-2]: ");
    assert_eq!(
        f.answer("").next,
        Next::Probe,
        "no model; localhost needs no key"
    );
    f.probe_failed("down");
    assert_eq!(ask(&f.answer("e")), "Choice [1]: ");
    f.answer(&custom);
    assert_eq!(ask(&f.answer("")), "api_kind [openai/anthropic] [openai]: ");
    assert_eq!(
        ask(&f.answer("")),
        "account id [ollama-2]: ",
        "edit offers the previous id"
    );
    assert_eq!(f.answer("").next, Next::Probe);
    assert_eq!(f.account_id(), Some("ollama-2"));
    assert_eq!(f.answers().base_url, "http://localhost:11434/v1");

    for (url, slug) in [
        ("http://127.0.0.1:8080/v1", "local"),
        ("http://localhost:1234", "local"),
        ("https://gateway.example/v1", "gateway"),
        ("https://api.foo.com/v1", "foo"),
        ("https://llm.my_corp.internal/v1", "my_corp"),
        ("https://openrouter.ai/api/v1", "openrouter"),
        ("http://10.0.0.5:8000/v1", "custom"),
        ("not a url", "custom"),
    ] {
        assert_eq!(custom_slug(url), slug, "{url}");
        assert!(crate::account::validate_id(&custom_slug(url)).is_ok());
    }
    assert_eq!(sanitize_id("My Host.Name!"), "my-host-name");
}

#[test]
fn profile_flow_never_asks_an_account_id() {
    let (mut f, _) = Flow::start(WizardDraft::default());
    assert_eq!(ask(&f.answer("2")), "model [deepseek-chat]: ");
    let (mut f, _) = Flow::start(WizardDraft::default());
    f.answer(&PROVIDER_PRESETS.len().to_string());
    f.answer("https://gateway.example/v1");
    assert_eq!(ask(&f.answer("")), "model: ");
    assert_eq!(f.account_id(), None);
}

#[test]
fn start_account_flow_validates_a_given_id_and_lists_existing_ones() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join(crate::account::FILE_NAME),
        "[accounts.openai]\nbase_url = \"https://api.openai.com/v1\"\napi_kind = \"openai\"\nkey_env = \"X\"\n").unwrap();
    assert!(start_account_flow(home.path(), Some("openai"))
        .unwrap_err()
        .contains("already exists"));
    assert!(start_account_flow(home.path(), Some("bad id")).is_err());
    let (mut f, _) = start_account_flow(home.path(), Some("fresh")).unwrap();
    assert_eq!(
        ask(&f.answer("1")),
        "api key: ",
        "a given id skips the id and model questions"
    );
    assert_eq!(f.answer("sk-1").next, Next::Probe);
    assert_eq!(f.answers().base_url, "https://api.openai.com/v1");
    let (mut f, _) = start_account_flow(home.path(), None).unwrap();
    assert_eq!(ask(&f.answer("1")), "account id [openai-2]: ");
}

#[test]
fn account_flow_never_asks_a_model_and_can_save_after_a_failed_probe() {
    let custom = PROVIDER_PRESETS.len().to_string();
    let mut prompts = Vec::new();
    let (mut f, r) = Flow::start_account(vec![]);
    prompts.push(ask(&r).to_string());
    for input in [custom.as_str(), "https://gw.example/v1", "anthropic", "gw"] {
        let r = f.answer(input);
        prompts.push(ask(&r).to_string());
    }
    assert!(prompts.iter().all(|p| !p.contains("model")), "{prompts:?}");
    assert_eq!(prompts.last().unwrap(), "api key: ");
    assert_eq!(f.answer("k-1").next, Next::Probe);
    let a = f.answers();
    assert_eq!(
        (a.base_url.as_str(), a.api_kind.as_str(), a.model.as_str()),
        ("https://gw.example/v1", "anthropic", "")
    );
    let report = ProbeReport::failed(
        "https://gw.example/v1/models".into(),
        Some(405),
        Some("no".into()),
        status_hint(405),
    );
    let r = f.account_probe_failed(&report);
    assert_eq!(
        r.lines,
        [
            "probe failed: HTTP 405",
            "response: no",
            "hint: the service does not allow listing models; choose `s` to save without the probe"
        ]
    );
    assert_eq!(ask(&r), "retry / edit / save anyway / abort? [r/e/s/a]: ");
    assert_eq!(f.answer("s").next, Next::SaveUnprobed);
    // Profiles have no "save anyway".
    let (mut f, _) = Flow::start(WizardDraft::default());
    f.answer("1");
    f.answer("");
    f.answer("k");
    f.probe_failed("x");
    assert_eq!(f.answer("s").next, Next::Abort);
}

#[test]
fn probe_account_url_follows_discovery_rules() {
    for (base, kind, want) in [
        (
            "https://api.example.com/v1",
            "openai",
            "https://api.example.com/v1/models",
        ),
        (
            "https://api.example.com/v1/",
            "openai",
            "https://api.example.com/v1/models",
        ),
        (
            "https://api.example.com",
            "openai",
            "https://api.example.com/models",
        ),
        (
            "https://open.bigmodel.cn/api/paas/v4",
            "openai",
            "https://open.bigmodel.cn/api/paas/v4/models",
        ),
        (
            "https://api.example.com/v1",
            "anthropic",
            "https://api.example.com/v1/models",
        ),
        (
            "https://api.example.com",
            "anthropic",
            "https://api.example.com/v1/models",
        ),
        (
            "https://gw.example:8443/anthropic",
            "anthropic",
            "https://gw.example:8443/anthropic/v1/models",
        ),
        (
            "https://api.example.com/v1?key=SECRET#frag",
            "openai",
            "https://api.example.com/v1/models",
        ),
    ] {
        let url = probe_account_url(base, kind).unwrap();
        assert_eq!(display_url(&url), want, "{base} {kind}");
        assert_eq!(url.query(), None);
    }
    assert!(probe_account_url("https://u:p@api.example.com/v1", "openai").is_err());
    assert!(probe_account_url("ftp://api.example.com", "openai").is_err());
    assert!(probe_account_url("nope", "openai").is_err());
}

#[test]
fn redact_detail_hides_keys_tokens_and_queries() {
    let key = "my-secret-key-123";
    let body = format!("bad key {key} or sk-abcDEF012 at https://u:pw@h.example/v1/x?token=T0P&x=1 \u{1b}[31mBearer ABCDEFGHIJKLMNOPQRSTUVWXYZ0123\n done");
    let d = redact_detail(&body, key);
    for leak in [key, "sk-abc", "T0P", "pw@", "ABCDEFGHIJ", "\u{1b}", "\n"] {
        assert!(!d.contains(leak), "{leak} in {d}");
    }
    assert!(
        d.contains("bad key ***")
            && d.contains("https://***@h.example/v1/x?***")
            && d.contains("done"),
        "{d}"
    );
    assert_eq!(
        redact_detail(
            r#"{"error":{"message":"Invalid API key sk-zzz","type":"auth"}}"#,
            "k"
        ),
        "Invalid API key ***"
    );
    assert_eq!(redact_detail(r#"{"message":"Not Found"}"#, ""), "Not Found");
    let long = "word ".repeat(200);
    let d = redact_detail(&long, "");
    assert_eq!(d.chars().count(), DETAIL_CHARS + 1);
    assert!(d.ends_with('…'));
}

#[test]
fn status_hints_name_the_likely_cause() {
    for (s, needle) in [
        (401, "API key"),
        (403, "API key"),
        (404, "/v1"),
        (405, "`s`"),
        (429, "rate limited"),
        (500, "server error"),
        (503, "server error"),
    ] {
        assert!(status_hint(s).unwrap().contains(needle), "{s}");
    }
    assert_eq!(status_hint(418), None);
    let r = ProbeReport::failed(
        String::new(),
        None,
        Some("connection failed".into()),
        Some("check the host".into()),
    );
    assert_eq!(
        r.failure_lines(),
        ["probe failed: connection failed", "hint: check the host"]
    );
}

/// Answers every connection with `status` and `body`; returns the base
/// URL and the request heads seen.
async fn mock(
    status: u16,
    body: &'static str,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let mut req = Vec::new();
                let mut buf = [0u8; 2048];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                log.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&req).into_owned());
                let resp = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });
    (base, seen)
}

fn local_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap()
}

#[tokio::test]
async fn probe_account_counts_chat_models_and_explains_failures() {
    let (base, seen) = mock(
        200,
        r#"{"data":[{"id":"gpt-4o"},{"id":"text-embedding-3-small"},{"id":"o3"}]}"#,
    )
    .await;
    let r = probe_account_with(
        &local_client(),
        &format!("{base}/v1"),
        "openai",
        "sk-local-1",
    )
    .await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.url, format!("{base}/v1/models"));
    assert_eq!(r.chat_models, Some(2));
    assert_eq!(r.ok_line(), "probe OK · 2 chat models");
    let head = seen.lock().unwrap()[0].to_ascii_lowercase();
    assert!(
        head.starts_with("get /v1/models ") && head.contains("authorization: bearer sk-local-1"),
        "{head}"
    );

    let (base, seen) = mock(200, r#"{"data":[{"id":"claude-x"}],"has_more":false}"#).await;
    let r = probe_account_with(&local_client(), &base, "anthropic", "ak-1").await;
    assert_eq!(r.chat_models, Some(1), "{r:?}");
    let head = seen.lock().unwrap()[0].to_ascii_lowercase();
    assert!(
        head.starts_with("get /v1/models ")
            && head.contains("x-api-key: ak-1")
            && head.contains("anthropic-version: 2023-06-01"),
        "{head}"
    );

    let (base, _) = mock(401, r#"{"error":{"message":"Incorrect API key provided: sk-local-1. See https://x.example/k?a=b"}}"#).await;
    let r = probe_account_with(
        &local_client(),
        &format!("{base}/v1"),
        "openai",
        "sk-local-1",
    )
    .await;
    assert_eq!((r.ok, r.status), (false, Some(401)));
    let lines = r.failure_lines();
    assert_eq!(lines[0], "probe failed: HTTP 401");
    assert!(
        lines[1].starts_with("response: Incorrect API key provided: ***")
            && !lines[1].contains("a=b"),
        "{lines:?}"
    );
    assert!(lines[2].contains("API key"), "{lines:?}");

    let (base, _) = mock(404, "<html>nope</html>").await;
    let r = probe_account_with(&local_client(), &format!("{base}/v1/v1"), "openai", "k").await;
    assert_eq!(
        r.failure_lines()[2],
        format!("hint: {}", status_hint(404).unwrap())
    );

    let (base, _) = mock(200, "not json").await;
    let r = probe_account_with(&local_client(), &base, "openai", "k").await;
    assert!(!r.ok && r.detail.unwrap().starts_with("not a model list"));

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let r = probe_account_with(
        &local_client(),
        &format!("http://127.0.0.1:{port}/v1"),
        "openai",
        "k",
    )
    .await;
    assert_eq!(
        (r.ok, r.status, r.detail.as_deref()),
        (false, None, Some("connection failed"))
    );
    assert!(r.hint.unwrap().contains("host, port"));
}

#[test]
fn flow_preset_path_asks_model_then_key_then_probes() {
    let (mut f, r) = Flow::start(WizardDraft::default());
    assert!(r.lines.iter().any(|l| l.contains("1) OpenAI")));
    assert_eq!(ask(&r), "Choice [1]: ");
    assert!(f.answer("99").lines[0].contains("invalid"));
    let r = f.answer("2");
    assert_eq!(ask(&r), "model [deepseek-chat]: ");
    let r = f.answer("");
    assert_eq!(ask(&r), "api key: ");
    assert!(f.asking_secret());
    assert!(f.answer("").lines[0].contains("required"));
    assert_eq!(f.answer("sk-1").next, Next::Probe);
    assert_eq!(
        f.answers(),
        Answers {
            base_url: "https://api.deepseek.com/v1".into(),
            api_kind: "openai".into(),
            model: "deepseek-chat".into(),
            api_key: "sk-1".into(),
        }
    );
}

#[test]
fn flow_custom_localhost_skips_the_key_and_uses_draft_defaults() {
    let draft = WizardDraft {
        base_url: Some("http://localhost:8080/v1".into()),
        api_kind: None,
        model: Some("qwen".into()),
        api_key: None,
    };
    let (mut f, _) = Flow::start(draft);
    let r = f.answer(&PROVIDER_PRESETS.len().to_string());
    assert!(r
        .lines
        .iter()
        .any(|l| l.contains("Ollama") && l.contains("http://localhost:11434/v1")));
    assert_eq!(ask(&r), "base_url [http://localhost:8080/v1]: ");
    let r = f.answer("");
    assert_eq!(ask(&r), "api_kind [openai/anthropic] [openai]: ");
    assert!(f.answer("grpc").lines[0].contains("must be"));
    let r = f.answer("");
    assert_eq!(ask(&r), "model [qwen]: ");
    assert_eq!(f.answer("").next, Next::Probe, "localhost needs no key");
    let a = f.answers();
    assert_eq!((a.model.as_str(), a.api_key.as_str()), ("qwen", ""));
}

#[test]
fn flow_probe_failure_offers_retry_edit_abort() {
    let (mut f, _) = Flow::start(WizardDraft::default());
    f.answer("1");
    f.answer("my-model");
    f.answer("sk-x");
    let r = f.probe_failed("HTTP 401");
    assert!(r.lines[0].contains("HTTP 401"));
    assert_eq!(f.answer("r").next, Next::Probe);
    f.probe_failed("again");
    let r = f.answer("e");
    assert_eq!(ask(&r), "Choice [1]: ", "edit starts over");
    f.answer("1");
    let r = f.answer("");
    assert_eq!(ask(&r), "api key [•••• saved, Enter to reuse]: ");
    assert!(!ask(&r).contains("sk-x"), "a saved key is never displayed");
    let r = f.answer("");
    assert_eq!(
        r.next,
        Next::Probe,
        "the key typed before is now the default"
    );
    assert_eq!(f.answers().api_key, "sk-x");
    f.probe_failed("x");
    assert_eq!(f.answer("a").next, Next::Abort);
}

#[test]
fn finish_writes_config_and_key_into_the_profile_folder() {
    let home = tempfile::tempdir().unwrap();
    let dir = crate::profile::prepare_dir_in(home.path(), "office").unwrap();
    let t = WizardTarget::for_profile(home.path(), "office");
    assert_eq!(t.cfg_path, dir.join("config.toml"));
    assert_eq!(t.key_path, dir.join("api_key"));
    let a = Answers {
        base_url: "https://gw.example/v1".into(),
        api_kind: "openai".into(),
        model: "office-model".into(),
        api_key: "sk-office".into(),
    };
    std::fs::write(&t.draft_path, "x").unwrap();
    finish(&t, &a).unwrap();
    assert!(!t.draft_path.exists(), "draft removed on success");
    assert_eq!(std::fs::read_to_string(&t.key_path).unwrap(), "sk-office");
    let cfg = crate::config::load_config_from(Some(&t.cfg_path), home.path()).unwrap();
    assert_eq!(cfg.model.as_deref(), Some("office-model"));
    let ep = crate::profile::resolve_endpoint(&cfg, |_| None).unwrap();
    assert_eq!(
        ep.api_key, "sk-office",
        "the profile's own key file is used"
    );
    assert_eq!(
        crate::profile::list_in(home.path()),
        vec!["default", "office"]
    );
    // default keeps its historical locations.
    let d = WizardTarget::for_profile(home.path(), crate::profile::DEFAULT);
    assert_eq!(d.cfg_path, home.path().join("config.toml"));
    assert_eq!(d.key_path, home.path().join("api_key"));
}

#[test]
fn clean_input_strips_one_pair_of_quotes() {
    assert_eq!(clean_input("  \"sk-1\" \n"), "sk-1");
    assert_eq!(clean_input("'a'"), "a");
    assert_eq!(clean_input("\"a"), "\"a");
}

#[test]
fn presets_end_with_custom() {
    assert_eq!(PROVIDER_PRESETS.len(), 9);
    assert!(PROVIDER_PRESETS.last().unwrap().is_custom);
    // Non-Custom entries have non-empty fields and valid api_kind.
    for p in &PROVIDER_PRESETS[..PROVIDER_PRESETS.len() - 1] {
        assert!(!p.is_custom, "{} should not be custom", p.label);
        assert!(!p.base_url.is_empty(), "{} has empty base_url", p.label);
        assert!(!p.default_model.is_empty(), "{} has empty model", p.label);
        assert!(
            p.api_kind == "openai" || p.api_kind == "anthropic",
            "{} has bad api_kind {}",
            p.label,
            p.api_kind
        );
    }
}

#[test]
fn preset_order_matches_spec() {
    let labels: Vec<&str> = PROVIDER_PRESETS.iter().map(|p| p.label).collect();
    assert_eq!(labels[0], "OpenAI");
    assert_eq!(labels[1], "DeepSeek");
    assert_eq!(labels[2], "Anthropic");
    assert_eq!(labels[3], "Gemini");
    assert!(labels[4].starts_with("Kimi"));
    assert!(labels[5].starts_with("GLM"));
    assert_eq!(labels[6], "MiniMax");
    assert!(labels[7].starts_with("Qwen"));
    assert_eq!(labels[8], "Custom");
    assert!(!labels
        .iter()
        .any(|l| l.contains("Ollama") || l.contains("gateway")));
}

/// Each preset's endpoint resolves to the vendor whose quirks it needs.
#[test]
fn preset_base_urls_sniff_to_the_expected_vendor() {
    let vendor = |label: &str| {
        let p = PROVIDER_PRESETS
            .iter()
            .find(|p| p.label.starts_with(label))
            .unwrap();
        crate::vendor::pick_vendor(None, Some(p.base_url), p.default_model).id()
    };
    assert_eq!(vendor("GLM"), "zai");
    assert_eq!(vendor("MiniMax"), "minimax");
    assert_eq!(vendor("Qwen"), "qwen");
    assert_eq!(vendor("DeepSeek"), "deepseek");
    assert_eq!(vendor("Anthropic"), "anthropic");
}

#[test]
fn local_ollama_is_recognized_by_port() {
    assert!(is_local_ollama("http://localhost:11434/v1"));
    assert!(is_local_ollama("http://127.0.0.1:11434"));
    assert!(!is_local_ollama("http://localhost:8080/v1"));
    assert!(!is_local_ollama("https://example.com:11434/v1"));
}

#[test]
fn is_localhost_recognizes_local_forms() {
    assert!(is_localhost("http://localhost:11434/v1"));
    assert!(is_localhost("http://127.0.0.1:8080"));
    assert!(is_localhost("http://0.0.0.0:1234/v1"));
    assert!(!is_localhost("https://api.openai.com/v1"));
    assert!(!is_localhost("https://api.deepseek.com/v1"));
}

#[cfg(unix)]
#[test]
fn write_key_file_sets_mode_0600() {
    use std::os::unix::fs::PermissionsExt;
    let mut path = std::env::temp_dir();
    path.push(format!("nanopi-wizard-key-{}", crate::util::uuid::v7()));
    write_key_file(&path, "sk-xxxx").unwrap();
    let meta = std::fs::metadata(&path).unwrap();
    let mode = meta.permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "expected 0600, got {:o}", mode);
    let contents = std::fs::read_to_string(&path).unwrap();
    assert_eq!(contents, "sk-xxxx");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn write_config_toml_round_trips_through_loader() {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "nanopi-wizard-cfg-{}.toml",
        crate::util::uuid::v7()
    ));
    write_config_toml(
        &path,
        "gpt-4o-mini",
        "https://api.openai.com/v1",
        "openai",
        Some("/home/u/.nanopi/api_key"),
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("# generated by `nanopi init`"));
    let cfg: crate::config::Config = toml::from_str(&text).unwrap();
    assert_eq!(cfg.model.as_deref(), Some("gpt-4o-mini"));
    assert_eq!(cfg.base_url.as_deref(), Some("https://api.openai.com/v1"));
    assert_eq!(cfg.api_kind.as_deref(), Some("openai"));
    assert_eq!(
        cfg.api_key_file.as_deref(),
        Some(std::path::Path::new("/home/u/.nanopi/api_key"))
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn write_config_toml_round_trips_a_windows_path() {
    // Regression: the wizard used to emit the literal
    // "~/.nanopi/api_key", which the reader couldn't expand on
    // Windows (no $HOME) — every first run died with os error 3.
    // Now it emits the absolute path, so backslashes must survive
    // TOML escaping intact.
    let mut path = std::env::temp_dir();
    path.push(format!(
        "nanopi-wizard-cfg-win-{}.toml",
        crate::util::uuid::v7()
    ));
    let key = r"C:\Users\dell\.nanopi\api_key";
    write_config_toml(
        &path,
        "gpt-4o-mini",
        "https://api.openai.com/v1",
        "openai",
        Some(key),
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(r"C:\\Users\\dell"), "unescaped: {text}");
    let cfg: crate::config::Config = toml::from_str(&text).unwrap();
    assert_eq!(cfg.api_key_file.as_deref(), Some(std::path::Path::new(key)));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn write_config_toml_localhost_still_emits_api_key_file() {
    // Regression: wizard used to omit api_key_file for localhost,
    // which broke the next `nanopi` launch with "no api_key" error.
    // Now it always points at the (possibly empty) key file.
    let mut path = std::env::temp_dir();
    path.push(format!(
        "nanopi-wizard-cfg-ollama-{}.toml",
        crate::util::uuid::v7()
    ));
    write_config_toml(
        &path,
        "llama3.2",
        "http://localhost:11434/v1",
        "openai",
        Some("/home/u/.nanopi/api_key"),
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("api_key_file"), "got: {text}");
    let cfg: crate::config::Config = toml::from_str(&text).unwrap();
    assert_eq!(cfg.model.as_deref(), Some("llama3.2"));
    assert_eq!(
        cfg.api_key_file.as_deref(),
        Some(std::path::Path::new("/home/u/.nanopi/api_key"))
    );
    let _ = std::fs::remove_file(&path);
}
