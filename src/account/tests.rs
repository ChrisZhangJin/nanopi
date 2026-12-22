use super::*;

/// `prompt_cache` round-trips, defaults to auto, and is looked up by
/// account id; implicit `@…` and unknown accounts are auto.
#[test]
fn prompt_cache_parses_and_resolves_per_account() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join(FILE_NAME),
        "[accounts.off]\nbase_url = \"https://a.example/v1\"\nkey_env = \"A_KEY\"\nprompt_cache = false\n\
             [accounts.on]\nbase_url = \"https://b.example/v1\"\nkey_env = \"B_KEY\"\nprompt_cache = true\n\
             [accounts.auto]\nbase_url = \"https://c.example/v1\"\nkey_env = \"C_KEY\"\n",
    )
    .unwrap();
    let h = Some(home.path());
    assert_eq!(prompt_cache_override(h, "off"), Some(false));
    assert_eq!(prompt_cache_override(h, "on"), Some(true));
    assert_eq!(prompt_cache_override(h, "auto"), None);
    assert_eq!(prompt_cache_override(h, "missing"), None);
    assert_eq!(prompt_cache_override(h, "@default"), None);
    assert_eq!(prompt_cache_override(None, "on"), None);
    let auto = AccountStore::load_in(home.path()).unwrap().accounts()["auto"].clone();
    assert!(!toml::to_string(&auto).unwrap().contains("prompt_cache"));
}

fn no_env(_: &str) -> Option<String> {
    None
}

#[test]
fn balance_config_validates_and_infers_provider() {
    let acct = |extra: &str| {
        AccountStore::parse_file(&format!(
            "[accounts.a]\nbase_url = 'https://gw.example/v1'\nkey_env = 'K'\n[accounts.a.balance]\n{extra}"
        ))
    };
    let ok = acct("provider = 'usage'\nlimit_tokens = 5000\nperiod = 'week'\nlow = 0.1\n").unwrap();
    let b = ok.accounts["a"].balance.clone().unwrap();
    assert_eq!(
        (b.period(), b.low(), b.limit_tokens),
        ("week", 0.1, Some(5000))
    );
    assert_eq!(ok.accounts["a"].balance_provider(), Some("usage"));
    let d = acct("provider = 'litellm'\n").unwrap();
    let b = d.accounts["a"].balance.clone().unwrap();
    assert_eq!((b.period(), b.low()), ("month", 0.2));
    for bad in [
        "provider = 'tencentcloud'\n",
        "provider = 'usage'\n",
        "provider = 'usage'\nlimit_tokens = 0\n",
        "limit_requests = 0\n",
        "low = 1.5\n",
        "low = -0.1\n",
        "period = 'year'\n",
        "low_amount = -1.0\n",
        "bogus = 1\n",
    ] {
        assert!(acct(bad).is_err(), "{bad}");
    }
    for (url, p) in [
        ("https://api.deepseek.com", Some("deepseek")),
        ("https://api.moonshot.cn/v1", Some("moonshot")),
        ("https://api.moonshot.ai/v1", Some("moonshot")),
        ("https://api.siliconflow.cn/v1", Some("siliconflow")),
        ("https://openrouter.ai/api/v1", Some("openrouter")),
        // The office LiteLLM gateway is a bare IP: nothing in the host
        // identifies it, so it is never guessed (see the explicit-provider
        // case below and `office_litellm_config_example_parses`).
        ("http://10.0.3.112", None),
        ("https://open.bigmodel.cn/api/paas/v4", None),
        ("https://api-maas.teleai.com.cn/", None),
        ("https://tokenhub.tencentmaas.com", None),
        ("https://token-plan-cn.xiaomimimo.com/v1", None),
        ("https://gw.example/v1", None),
        ("https://api.openai.com/v1", None),
    ] {
        assert_eq!(infer_balance_provider(url), p, "{url}");
        let a = Account {
            base_url: url.into(),
            ..Default::default()
        };
        assert_eq!(a.balance_provider(), p);
    }
    // Explicit provider wins over inference; serialisation omits an absent section.
    let a = Account {
        base_url: "https://api.deepseek.com".into(),
        balance: Some(BalanceConfig {
            provider: Some("litellm".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(a.balance_provider(), Some("litellm"));
    assert!(!toml::to_string(&Account::default())
        .unwrap()
        .contains("balance"));
}

#[test]
fn references_split_once_and_bare_models_inherit() {
    let r: ModelRef = "gateway/org/model".parse().unwrap();
    assert_eq!((r.account(), r.model()), (Some("gateway"), "org/model"));
    assert_eq!(r.to_string(), "gateway/org/model");
    assert_eq!(
        "model".parse::<ModelRef>().unwrap().account_or("@default"),
        "@default"
    );
    for bad in [
        "",
        "/model",
        "a/",
        "a b/model",
        "@profile/model",
        "*",
        "a/my model",
    ] {
        assert!(bad.parse::<ModelRef>().is_err(), "{bad}");
    }
}

#[test]
fn validates_accounts_and_does_not_echo_inline_keys() {
    for base in [
        "https://localhost.example",
        "https://localhost@remote.example",
        "http://remote.example/localhost",
        "file:///localhost",
    ] {
        assert!(AccountStore::parse_file(&format!(
            "[accounts.a]\nbase_url = '{base}'\nkey = 'fixture'\n"
        ))
        .is_err());
    }
    for base in [
        "http://localhost:11434",
        "http://[::1]",
        "http://127.0.0.1",
        "http://0.0.0.0",
    ] {
        assert!(AccountStore::parse_file(&format!(
            "[accounts.a]\nbase_url = '{base}'\nkey = 'fixture'\n"
        ))
        .is_ok());
    }
    assert!(AccountStore::parse_file(
        "[accounts.'invalid/id']\nbase_url='http://localhost'\nkey='fixture'"
    )
    .is_err());
    for bad in [
        "key_file = '../outside'",
        "key_file = 'accounts/../outside'",
        "key_source='env'\nkey='fixture'",
        "key_env='X'\nkey='fixture'",
        "keychain_service='service'",
        "key_env='X'\nmax_concurrency=0",
    ] {
        assert!(
            AccountStore::parse_file(&format!("[accounts.a]\nbase_url='http://localhost'\n{bad}"))
                .is_err(),
            "{bad}"
        );
    }
    let error = AccountStore::parse_file(
        "[accounts.a]\nbase_url='http://localhost'\nkey = 'fixture' broken",
    )
    .err()
    .unwrap();
    assert!(!error.contains("fixture"));
}

#[test]
fn explicitly_named_model_does_not_take_project_endpoint_fields() {
    let h = tempfile::tempdir().unwrap();
    std::fs::write(h.path().join(FILE_NAME), "[accounts.gateway]\nbase_url='https://example.invalid/anthropic'\nvendor='xiaomi'\nkey_env='GATEWAY_TOKEN'").unwrap();
    let store = AccountStore::load_in(h.path()).unwrap();
    let cfg: Config = toml::from_str("base_url='http://localhost:1234'\napi_key='legacy-fixture'\n[orchestrator]\nmodel='gateway/org/model'").unwrap();
    let env = |var: &str| (var == "GATEWAY_TOKEN").then(|| "account-fixture".into());
    let ep = store
        .resolve_profile("work", &cfg, env, Default::default())
        .unwrap();
    assert_eq!(ep.account_id, "gateway");
    assert_eq!(ep.model, "org/model");
    assert_eq!(ep.vendor().id(), "xiaomi");
    assert_eq!(ep.effective_kind(), ApiKind::Anthropic);
    assert!(ep.api_key == "account-fixture");
    assert!(!format!("{ep:?}").contains("account-fixture"));
    assert!(store
        .resolve_model(&"gateway/*".parse().unwrap(), "gateway", env)
        .is_err());
    assert!(store
        .resolve_model(&"model".parse().unwrap(), "missing", env)
        .is_err());
    let overrides = StartupOverrides {
        model: Some("different/raw".into()),
        base_url: Some("https://override.invalid".into()),
        ..Default::default()
    };
    assert!(store
        .resolve_profile("work", &cfg, env, overrides.clone())
        .is_err());
    let ep = store
        .resolve_profile(
            "work",
            &cfg,
            no_env,
            StartupOverrides {
                api_key: Some("override-fixture".into()),
                api_kind: Some("openai".into()),
                ..overrides
            },
        )
        .unwrap();
    assert_eq!(ep.account_id, CLI_ACCOUNT);
    assert_eq!(ep.model, "different/raw");
    assert!(ep.provider.is_none());
    assert_eq!(ep.effective_kind(), ApiKind::Openai);
}

#[test]
fn legacy_and_cli_have_ephemeral_identity_and_unchanged_precedence() {
    let cfg: Config = toml::from_str("model='org/model'\napi_key='legacy-fixture'").unwrap();
    let store = AccountStore::default();
    let ep = store
        .resolve_profile("default", &cfg, no_env, Default::default())
        .unwrap();
    assert_eq!(ep.account_id, "@default");
    assert_eq!(ep.model, "org/model");
    assert_eq!(ep.base_url, OPENAI_URL);
    assert!(ep.legacy_inline_key);
    let ep = store
        .resolve_profile(
            "default",
            &cfg,
            no_env,
            StartupOverrides {
                model: Some("raw/cli".into()),
                api_key: Some("cli-fixture".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(ep.account_id, CLI_ACCOUNT);
    assert_eq!(ep.model, "raw/cli");
    assert!(ep.api_key == "cli-fixture");
    assert!(!ep.legacy_inline_key);
}

#[cfg(unix)]
#[test]
fn key_file_is_lazy_and_requires_private_permissions_and_containment() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let h = tempfile::tempdir().unwrap();
    std::fs::write(
        h.path().join(FILE_NAME),
        "[accounts.a]\nbase_url='http://localhost'\nkey_file='accounts/a.key'",
    )
    .unwrap();
    let store = AccountStore::load_in(h.path()).unwrap();
    let r: ModelRef = "a/model".parse().unwrap();
    assert!(store.resolve_model(&r, "a", no_env).is_err());
    std::fs::create_dir(h.path().join("accounts")).unwrap();
    let path = h.path().join("accounts/a.key");
    std::fs::write(&path, "file-fixture\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(store
        .resolve_model(&r, "a", no_env)
        .unwrap_err()
        .contains("0600"));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(store.resolve_model(&r, "a", no_env).unwrap().api_key == "file-fixture");
    let outside = h.path().join("outside");
    std::fs::rename(&path, &outside).unwrap();
    symlink(outside, path).unwrap();
    assert!(store
        .resolve_model(&r, "a", no_env)
        .unwrap_err()
        .contains("outside"));
}

#[test]
fn enabled_and_model_settings_parse_and_validate() {
    let base = "[accounts.a]\nbase_url = \"https://a.example/v1\"\nkey_env = \"A\"\n";
    let f = AccountStore::parse_file(&format!(
        "{base}enabled = false\n[accounts.a.models.\"glm-5.3-flash\"]\nenabled = false\ntoken_limit = 20000000\nperiod = \"week\"\n"
    )).unwrap();
    let a = &f.accounts["a"];
    assert!(!a.is_enabled() && !a.model_enabled("other"));
    let s = a.model_settings("glm-5.3-flash").unwrap();
    assert!(!s.is_enabled());
    assert_eq!((s.token_limit(), s.period()), (20_000_000, "week"));
    let d = AccountStore::parse_file(base).unwrap();
    assert!(d.accounts["a"].is_enabled() && d.accounts["a"].model_enabled("x"));
    assert!(ModelSettings::default().is_default() && ModelSettings::default().period() == "month");
    // token_limit = 0 means unlimited and is valid.
    assert!(
        AccountStore::parse_file(&format!("{base}[accounts.a.models.m]\ntoken_limit = 0\n"))
            .is_ok()
    );
    let bad =
        AccountStore::parse_file(&format!("{base}[accounts.a.models.m]\nperiod = \"year\"\n"))
            .err()
            .unwrap();
    assert!(bad.contains("period"), "{bad}");
    assert!(
        AccountStore::parse_file(&format!("{base}[accounts.a.models.m]\nbogus = 1\n")).is_err()
    );
    assert!(!toml::to_string(&Account::default())
        .unwrap()
        .contains("models"));
}

#[test]
fn set_account_enabled_edits_only_its_key() {
    let h = tempfile::tempdir().unwrap();
    let body = "# top comment\n[accounts.a]\nbase_url = \"https://a.example/v1\" # url note\nkey_env = \"A\"\n\n[accounts.b]\nbase_url = \"https://b.example/v1\"\nkey_env = \"B\"\n";
    std::fs::write(h.path().join(FILE_NAME), body).unwrap();
    AccountStore::set_account_enabled(h.path(), "a", false).unwrap();
    let text = std::fs::read_to_string(h.path().join(FILE_NAME)).unwrap();
    assert!(
        text.contains("# top comment")
            && text.contains("# url note")
            && text.contains("enabled = false"),
        "{text}"
    );
    let s = AccountStore::load_in(h.path()).unwrap();
    assert!(!s.accounts()["a"].is_enabled() && s.accounts()["b"].is_enabled());
    AccountStore::set_account_enabled(h.path(), "a", true).unwrap();
    assert_eq!(
        std::fs::read_to_string(h.path().join(FILE_NAME)).unwrap(),
        body
    );
    assert!(AccountStore::set_account_enabled(h.path(), "zz", false)
        .unwrap_err()
        .contains("unknown"));
    // Inline account tables work too.
    std::fs::write(
        h.path().join(FILE_NAME),
        "accounts = { c = { base_url = \"https://c.example\", key_env = \"C\" } }\n",
    )
    .unwrap();
    AccountStore::set_account_enabled(h.path(), "c", false).unwrap();
    assert!(!AccountStore::load_in(h.path()).unwrap().accounts()["c"].is_enabled());
}

#[test]
fn set_model_settings_edits_and_prunes_default_tables() {
    let h = tempfile::tempdir().unwrap();
    let body = "[accounts.glm]\nbase_url = \"https://g.example/v1\"\nkey_env = \"G\" # keep me\n";
    std::fs::write(h.path().join(FILE_NAME), body).unwrap();
    let m = "glm-5.3-flash";
    AccountStore::set_model_settings(
        h.path(),
        "glm",
        m,
        Some(false),
        Some(20_000_000),
        Some("week".into()),
    )
    .unwrap();
    let text = std::fs::read_to_string(h.path().join(FILE_NAME)).unwrap();
    assert!(
        text.contains("[accounts.glm.models.\"glm-5.3-flash\"]")
            && !text.contains("[accounts.glm.models]"),
        "{text}"
    );
    assert!(text.contains("# keep me"), "{text}");
    let s = AccountStore::load_in(h.path()).unwrap();
    let ms = s.accounts()["glm"].model_settings(m).unwrap().clone();
    assert_eq!(
        ms,
        ModelSettings {
            enabled: Some(false),
            token_limit: Some(20_000_000),
            period: Some("week".into()),
            tags: Vec::new(),
            price_in: None,
            price_out: None,
            price_cache_in: None,
            max_difficulty: None,
            vision: None,
        }
    );
    // None leaves fields alone; defaults remove keys.
    AccountStore::set_model_settings(h.path(), "glm", m, Some(true), None, None).unwrap();
    let s = AccountStore::load_in(h.path()).unwrap();
    let ms = s.accounts()["glm"].model_settings(m).unwrap().clone();
    assert_eq!(
        ms,
        ModelSettings {
            enabled: None,
            token_limit: Some(20_000_000),
            period: Some("week".into()),
            tags: Vec::new(),
            price_in: None,
            price_out: None,
            price_cache_in: None,
            max_difficulty: None,
            vision: None,
        }
    );
    // All defaults: the model table (and the empty models table) disappear.
    AccountStore::set_model_settings(h.path(), "glm", m, None, Some(0), Some("month".into()))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(h.path().join(FILE_NAME)).unwrap(),
        body
    );
    assert!(
        AccountStore::set_model_settings(h.path(), "glm", m, None, None, Some("year".into()))
            .is_err()
    );
    assert!(
        AccountStore::set_model_settings(h.path(), "nope", m, Some(false), None, None).is_err()
    );
    assert_eq!(
        std::fs::read_to_string(h.path().join(FILE_NAME)).unwrap(),
        body
    );
}

#[cfg(not(target_os = "macos"))]
#[test]
fn keychain_is_mac_only() {
    let h = tempfile::tempdir().unwrap();
    std::fs::write(h.path().join(FILE_NAME), "[accounts.a]\nbase_url='https://example.invalid'\nkey_source='keychain'\nkeychain_service='nanopi.a'").unwrap();
    let store = AccountStore::load_in(h.path()).unwrap();
    assert!(store
        .resolve_model(&"a/model".parse().unwrap(), "a", no_env)
        .unwrap_err()
        .contains("only available on macOS"));
}

/// Config example given to users whose gateway is a LiteLLM proxy on a
/// bare IP (e.g. the office gateway): host sniffing cannot tell, so the
/// provider is set explicitly and then resolves to `/key/info`.
#[test]
fn office_litellm_config_example_parses() {
    let d = AccountStore::parse_file(
        "[accounts.office]\nbase_url = 'http://10.0.3.112'\nkey_env = 'K'\n\
         [accounts.office.balance]\nprovider = 'litellm'\n",
    )
    .unwrap();
    let a = &d.accounts["office"];
    assert_eq!(infer_balance_provider(&a.base_url), None);
    assert_eq!(a.balance_provider(), Some("litellm"));
    assert_eq!(
        crate::provider::balance::endpoint_url("litellm", &a.base_url).as_deref(),
        Some("http://10.0.3.112/key/info")
    );
}

/// Design §12.8: `set_model_price` writes/clears `price_in`/`price_out`
/// on `[accounts.<id>.models."<model>"]`, keeping other keys; an old
/// `accounts.toml` without the keys parses unchanged.
#[test]
fn set_model_price_writes_clears_and_stays_back_compatible() {
    let h = tempfile::tempdir().unwrap();
    let body = "[accounts.glm]\nbase_url = \"https://g.example/v1\"\nkey_env = \"G\" # keep me\n";
    std::fs::write(h.path().join(FILE_NAME), body).unwrap();
    let m = "glm-5.3-flash";
    // A legacy file without price keys parses with them unset.
    let s = AccountStore::load_in(h.path()).unwrap();
    assert!(s.accounts()["glm"].model_settings(m).is_none());
    // Setting writes both keys and keeps comments.
    AccountStore::set_model_price(h.path(), "glm", m, Some((0.3, 1.2))).unwrap();
    let text = std::fs::read_to_string(h.path().join(FILE_NAME)).unwrap();
    assert!(
        text.contains("price_in = 0.3") && text.contains("price_out = 1.2"),
        "{text}"
    );
    assert!(text.contains("# keep me"), "{text}");
    let s = AccountStore::load_in(h.path()).unwrap();
    let ms = s.accounts()["glm"].model_settings(m).unwrap();
    assert_eq!(ms.price_in, Some(0.3));
    assert_eq!(ms.price_out, Some(1.2));
    // Clearing removes both keys; the price-only model table is pruned.
    AccountStore::set_model_price(h.path(), "glm", m, None).unwrap();
    assert_eq!(
        std::fs::read_to_string(h.path().join(FILE_NAME)).unwrap(),
        body
    );
    let s = AccountStore::load_in(h.path()).unwrap();
    assert!(s.accounts()["glm"].model_settings(m).is_none());
    // A rounded f64 keeps the TOML readable.
    AccountStore::set_model_price(h.path(), "glm", m, Some((2.5, 15.0))).unwrap();
    let text = std::fs::read_to_string(h.path().join(FILE_NAME)).unwrap();
    assert!(
        text.contains("price_in = 2.5") && text.contains("price_out = 15.0"),
        "{text}"
    );
    // Negative or non-finite prices are refused.
    assert!(AccountStore::set_model_price(h.path(), "glm", m, Some((-1.0, 1.0))).is_err());
    assert!(AccountStore::set_model_price(h.path(), "glm", m, Some((0.0, f32::NAN))).is_err());
    assert_eq!(
        std::fs::read_to_string(h.path().join(FILE_NAME)).unwrap(),
        text
    );
    // Unknown account is refused.
    assert!(AccountStore::set_model_price(h.path(), "nope", m, Some((1.0, 1.0))).is_err());
}

/// `set_model_prices` writes/clears `price_cache_in`; `set_model_price`
/// leaves it alone when setting and removes it when clearing.
#[test]
fn set_model_prices_writes_and_clears_the_cache_price() {
    let h = tempfile::tempdir().unwrap();
    let body = "[accounts.glm]\nbase_url = \"https://g.example/v1\"\nkey_env = \"G\"\n";
    std::fs::write(h.path().join(FILE_NAME), body).unwrap();
    let m = "glm-5";
    let get = || {
        AccountStore::load_in(h.path()).unwrap().accounts()["glm"]
            .model_settings(m)
            .cloned()
    };
    AccountStore::set_model_prices(h.path(), "glm", m, Some((1.0, 2.0, Some(0.25)))).unwrap();
    let ms = get().unwrap();
    assert_eq!(
        (ms.price_in, ms.price_out, ms.price_cache_in),
        (Some(1.0), Some(2.0), Some(0.25))
    );
    AccountStore::set_model_price(h.path(), "glm", m, Some((3.0, 4.0))).unwrap();
    assert_eq!(get().unwrap().price_cache_in, Some(0.25));
    AccountStore::set_model_prices(h.path(), "glm", m, Some((3.0, 4.0, None))).unwrap();
    assert_eq!(get().unwrap().price_cache_in, None);
    AccountStore::set_model_prices(h.path(), "glm", m, Some((3.0, 4.0, Some(0.5)))).unwrap();
    AccountStore::set_model_price(h.path(), "glm", m, None).unwrap();
    assert!(get().is_none(), "all price keys gone, empty table removed");
    assert!(
        AccountStore::set_model_prices(h.path(), "glm", m, Some((1.0, 1.0, Some(-1.0)))).is_err()
    );
}

/// `vision` is per account + model; absent (old files) means automatic, and
/// setting/clearing it keeps the model's other keys.
#[test]
fn vision_override_parses_saves_and_clears() {
    let dir = tempfile::tempdir().unwrap();
    let h = Some(dir.path());
    std::fs::write(
        dir.path().join("accounts.toml"),
        "[accounts.a]\nbase_url = \"https://a.example/v1\"\nkey_env = \"A_KEY\"\n\n\
         [accounts.a.models.\"glm-5.3-flash\"]\nenabled = false\n",
    )
    .unwrap();
    assert_eq!(vision_override(h, "a", "glm-5.3-flash"), None);
    for v in [true, false] {
        AccountStore::set_model_vision(dir.path(), "a", "glm-5.3-flash", Some(v)).unwrap();
        assert_eq!(vision_override(h, "a", "glm-5.3-flash"), Some(v));
    }
    assert_eq!(vision_override(h, "a", "other"), None);
    assert_eq!(vision_override(h, "@default", "glm-5.3-flash"), None);
    assert_eq!(vision_override(None, "a", "glm-5.3-flash"), None);
    AccountStore::set_model_vision(dir.path(), "a", "glm-5.3-flash", None).unwrap();
    let text = std::fs::read_to_string(dir.path().join("accounts.toml")).unwrap();
    assert!(!text.contains("vision"), "{text}");
    assert!(text.contains("enabled = false"), "{text}");
    // A table that only held the override disappears with it.
    AccountStore::set_model_vision(dir.path(), "a", "other", Some(true)).unwrap();
    AccountStore::set_model_vision(dir.path(), "a", "other", None).unwrap();
    let text = std::fs::read_to_string(dir.path().join("accounts.toml")).unwrap();
    assert!(!text.contains("other"), "{text}");
}
