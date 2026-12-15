use super::*;
use serde_json::json;

fn st(kind: BalanceKind, fetched_at: u64) -> BalanceStatus {
    BalanceStatus {
        account: "a".into(),
        kind,
        fetched_at,
        exhausted: false,
        remaining_ratio: None,
        low: false,
        error: None,
        stale: false,
    }
}

#[test]
fn labels_money_spend_usage_exhausted_stale() {
    use ratatui::style::Color;
    let now = 10_000;
    let m = st(
        BalanceKind::Money {
            currency: "CNY".into(),
            remaining: 104.2,
            total: None,
        },
        now - 600,
    );
    assert_eq!(
        label_at(&m, false, now),
        ("\u{a5}104.20 \u{b7} 10m ago".into(), Color::DarkGray)
    );
    let mut sp = st(
        BalanceKind::Spend {
            currency: "USD".into(),
            spent: 12.4,
            budget: Some(50.0),
        },
        now,
    );
    sp.low = true;
    assert_eq!(
        label_at(&sp, false, now),
        (
            "$12.40 / $50.00 spent \u{b7} just now".into(),
            Color::Yellow
        )
    );
    let eur = st(
        BalanceKind::Money {
            currency: "EUR".into(),
            remaining: 3.0,
            total: Some(10.0),
        },
        now,
    );
    assert_eq!(
        label_at(&eur, false, now).0,
        "3.00 EUR / 10.00 EUR left \u{b7} just now"
    );
    let u = st(
        BalanceKind::Usage {
            tokens: 12_300_000,
            requests: 7,
            limit_tokens: Some(50_000_000),
            limit_requests: None,
            period: "month".into(),
        },
        now,
    );
    assert_eq!(label_at(&u, false, now).0, "12.3M / 50M tokens this month");
    let mut ex = m.clone();
    ex.exhausted = true;
    ex.low = true;
    assert_eq!(
        label_at(&ex, false, now),
        (
            "exhausted \u{b7} \u{a5}104.20 \u{b7} 10m ago".into(),
            Color::Red
        )
    );
    let mut old = m.clone();
    old.low = true;
    old.error = Some("HTTP 503".into());
    assert_eq!(
        label_at(&old, true, now + 7200),
        (
            "\u{a5}104.20 \u{b7} 2h ago \u{b7} HTTP 503 (stale)".into(),
            Color::Gray
        )
    );
}

#[test]
fn low_pressure_and_routing_exhaustion() {
    let mut s = st(BalanceKind::Unknown, 0);
    assert_eq!(low_pressure(&s, 0.2), 0.0);
    s.low = true;
    assert_eq!(low_pressure(&s, 0.2), 0.5);
    s.remaining_ratio = Some(0.05);
    assert!((low_pressure(&s, 0.2) - 0.75).abs() < 1e-9);

    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    write_accounts(h, "[accounts.ds]\nbase_url = 'https://api.deepseek.com'\nkey_env = 'NANOPI_TEST_BALANCE_KEY_UNSET'\n");
    assert!(!exhausted_for_routing(h, "ds"));
    // Exhausted but stale: not a hard exclusion.
    let old = status_from_kind(
        "ds",
        BalanceKind::Money {
            currency: "CNY".into(),
            remaining: 0.0,
            total: None,
        },
        now_secs() - STALE_SECS - 5,
        None,
    );
    record(h, "ds", Ok(old));
    assert!(!exhausted_for_routing(h, "ds"));
    // A Billing mark excludes even on stale data.
    mark_exhausted(h, "ds");
    assert!(exhausted_for_routing(h, "ds"));
    let fresh = status_from_kind(
        "ds",
        BalanceKind::Money {
            currency: "CNY".into(),
            remaining: 0.0,
            total: None,
        },
        now_secs(),
        None,
    );
    record(h, "ds", Ok(fresh));
    assert!(exhausted_for_routing(h, "ds"));
    let store = AccountStore::load_in(h).unwrap();
    // Exhausted without a known total: low, no ratio, half pressure.
    assert_eq!(pressures(h, &store).get("ds"), Some(&0.5));
}

#[test]
fn parses_deepseek() {
    let v = json!({"is_available": true, "balance_infos": [
        {"currency": "CNY", "total_balance": "110.00", "granted_balance": "10.00", "topped_up_balance": "100.00"}]});
    assert_eq!(
        parse_deepseek(&v).unwrap(),
        BalanceKind::Money {
            currency: "CNY".into(),
            remaining: 110.0,
            total: None
        }
    );
    assert!(parse_deepseek(&json!({"is_available": false, "balance_infos": []})).is_err());
}

#[test]
fn parses_moonshot() {
    let v = json!({"code": 0, "data": {"available_balance": 49.58894, "voucher_balance": 46.58893, "cash_balance": 3.00001}, "status": true});
    assert_eq!(
        parse_moonshot(&v).unwrap(),
        BalanceKind::Money {
            currency: "CNY".into(),
            remaining: 49.58894,
            total: None
        }
    );
    assert!(parse_moonshot(&json!({"data": {}})).is_err());
    let ai = parse("moonshot", "https://api.moonshot.ai/v1", &v).unwrap();
    assert!(matches!(ai, BalanceKind::Money { ref currency, .. } if currency == "USD"));
}

#[test]
fn parses_siliconflow() {
    let v = json!({"code": 20000, "status": true, "data": {"balance": "0.88", "chargeBalance": "88.00", "totalBalance": "88.88", "status": "normal"}});
    assert_eq!(
        parse_siliconflow(&v).unwrap(),
        BalanceKind::Money {
            currency: "CNY".into(),
            remaining: 88.88,
            total: None
        }
    );
}

#[test]
fn parses_openrouter() {
    let capped = json!({"data": {"label": "k", "limit": 100, "limit_remaining": 74.5, "usage": 25.5, "limit_reset": null}});
    assert_eq!(
        parse_openrouter(&capped).unwrap(),
        BalanceKind::Money {
            currency: "USD".into(),
            remaining: 74.5,
            total: Some(100.0)
        }
    );
    let open =
        json!({"data": {"label": "k", "limit": null, "limit_remaining": null, "usage": 3.25}});
    assert_eq!(
        parse_openrouter(&open).unwrap(),
        BalanceKind::Spend {
            currency: "USD".into(),
            spent: 3.25,
            budget: None
        }
    );
    assert!(parse_openrouter(&json!({"error": "x"})).is_err());
}

#[test]
fn parses_litellm() {
    let v = json!({"key": "hashed", "info": {"spend": 12.5, "max_budget": 50.0, "budget_duration": "30d"}});
    assert_eq!(
        parse_litellm(&v).unwrap(),
        BalanceKind::Spend {
            currency: "USD".into(),
            spent: 12.5,
            budget: Some(50.0)
        }
    );
    let s = status_from_kind("gw", parse_litellm(&v).unwrap(), 1, None);
    assert_eq!(s.remaining_ratio, Some(0.75));
    assert!(!s.low && !s.exhausted);
    let nob = json!({"info": {"spend": "3", "max_budget": null}});
    let s = status_from_kind("gw", parse_litellm(&nob).unwrap(), 1, None);
    assert_eq!(
        (s.remaining_ratio, s.low, s.exhausted),
        (None, false, false)
    );
    let over = json!({"info": {"spend": 60, "max_budget": 50}});
    assert!(status_from_kind("gw", parse_litellm(&over).unwrap(), 1, None).exhausted);
}

#[test]
fn parses_zhipu() {
    // Redacted sample of the console report (amounts replaced).
    let v = json!({"code": 200, "msg": "操作成功", "success": true, "data": {
        "balance": 12.5, "rechargeAmount": 20.0, "giveAmount": 0.0, "totalSpendAmount": 7.5,
        "todaySpendAmount": null, "availableBalance": 12.5, "frozenBalance": 0.0,
        "creditBalance": null, "availableCreditBalance": null, "creditStatus": "NOT_OPEN",
        "modelSpendAmountList": null, "isKA": false}});
    assert_eq!(
        parse_zhipu(&v).unwrap(),
        BalanceKind::Money {
            currency: "CNY".into(),
            remaining: 12.5,
            total: None
        }
    );
    let zero = json!({"success": true, "data": {"availableBalance": 0.0, "balance": 0.0}});
    assert!(status_from_kind("glm", parse_zhipu(&zero).unwrap(), 1, None).exhausted);
    assert!(parse_zhipu(&json!({"success": false, "code": 401})).is_err());
    assert!(parse_zhipu(&json!({"success": true, "data": {}})).is_err());
    assert_eq!(
        endpoint_url("zhipu", "https://open.bigmodel.cn/api/paas/v4").as_deref(),
        Some("https://open.bigmodel.cn/api/biz/account/query-customer-account-report")
    );
    assert_eq!(
        parse("zhipu", "https://open.bigmodel.cn/api/paas/v4", &v).unwrap(),
        parse_zhipu(&v).unwrap()
    );
}

#[test]
fn money_low_and_exhausted() {
    let cfg = BalanceConfig {
        low_amount: Some(10.0),
        ..Default::default()
    };
    let m = |r: f64, t: Option<f64>| BalanceKind::Money {
        currency: "CNY".into(),
        remaining: r,
        total: t,
    };
    let s = status_from_kind("a", m(5.0, None), 1, Some(&cfg));
    assert_eq!((s.remaining_ratio, s.low, s.exhausted), (None, true, false));
    assert!(!status_from_kind("a", m(50.0, None), 1, Some(&cfg)).low);
    assert!(status_from_kind("a", m(15.0, Some(100.0)), 1, None).low);
    assert!(status_from_kind("a", m(0.0, None), 1, None).exhausted);
    assert!(status_from_kind("a", m(-1.0, None), 1, None).exhausted);
}

#[test]
fn endpoint_urls_join_base_with_or_without_v1() {
    let u = |p, b| endpoint_url(p, b).unwrap();
    assert_eq!(
        u("deepseek", "https://api.deepseek.com"),
        "https://api.deepseek.com/user/balance"
    );
    assert_eq!(
        u("deepseek", "https://api.deepseek.com/v1/"),
        "https://api.deepseek.com/user/balance"
    );
    assert_eq!(
        u("moonshot", "https://api.moonshot.cn/v1"),
        "https://api.moonshot.cn/v1/users/me/balance"
    );
    assert_eq!(
        u("moonshot", "https://api.moonshot.cn"),
        "https://api.moonshot.cn/v1/users/me/balance"
    );
    assert_eq!(
        u("siliconflow", "https://api.siliconflow.cn/v1"),
        "https://api.siliconflow.cn/v1/user/info"
    );
    assert_eq!(
        u("openrouter", "https://openrouter.ai/api/v1"),
        "https://openrouter.ai/api/v1/key"
    );
    assert_eq!(
        u("openrouter", "https://openrouter.ai"),
        "https://openrouter.ai/api/v1/key"
    );
    assert_eq!(
        u("litellm", "https://gw.example/v1"),
        "https://gw.example/key/info"
    );
    assert_eq!(
        u("litellm", "https://gw.example/llm/"),
        "https://gw.example/llm/key/info"
    );
    assert_eq!(endpoint_url("usage", "https://gw.example"), None);
}

#[test]
fn usage_takes_the_tighter_dimension() {
    let cfg = BalanceConfig {
        limit_tokens: Some(1000),
        limit_requests: Some(10),
        ..Default::default()
    };
    let s = usage_status(
        &cfg,
        UsageTotals {
            input: 100,
            output: 100,
            requests: 5,
        },
        7,
    );
    assert_eq!(s.remaining_ratio, Some(0.5));
    assert!(!s.low && !s.exhausted);
    assert!(
        matches!(s.kind, BalanceKind::Usage { tokens: 200, requests: 5, ref period, .. } if period == "month")
    );
    let s = usage_status(
        &cfg,
        UsageTotals {
            input: 900,
            output: 50,
            requests: 1,
        },
        7,
    );
    assert!(s.low && !s.exhausted);
    let s = usage_status(
        &cfg,
        UsageTotals {
            input: 0,
            output: 0,
            requests: 10,
        },
        7,
    );
    assert_eq!((s.remaining_ratio, s.exhausted), (Some(0.0), true));
    let only_req = BalanceConfig {
        limit_requests: Some(4),
        ..Default::default()
    };
    let s = usage_status(
        &only_req,
        UsageTotals {
            input: 1 << 40,
            output: 0,
            requests: 1,
        },
        7,
    );
    assert_eq!((s.remaining_ratio, s.exhausted), (Some(0.75), false));
}

#[test]
fn period_start_follows_local_calendar() {
    use chrono::TimeZone;
    // Thursday 2026-12-10 12:00 local.
    let now = chrono::Local
        .with_ymd_and_hms(2026, 12, 10, 12, 0, 0)
        .single()
        .unwrap()
        .timestamp() as u64;
    assert_eq!(period_start_day("day", now), "2026-12-10");
    assert_eq!(period_start_day("week", now), "2026-12-07");
    assert_eq!(period_start_day("month", now), "2026-12-01");
    assert_eq!(period_start_day("total", now), "0000-01-01");
    let monday = chrono::Local
        .with_ymd_and_hms(2026, 12, 7, 0, 30, 0)
        .single()
        .unwrap()
        .timestamp() as u64;
    assert_eq!(period_start_day("week", monday), "2026-12-07");
    // Matches the day key the usage table is written with.
    assert_eq!(
        period_start_day("day", now),
        crate::stats::outcome::local_day(now as i64 * 1000)
    );
}

fn write_accounts(home: &Path, body: &str) {
    fs::write(home.join(crate::account::FILE_NAME), body).unwrap();
}

#[test]
fn usage_accounts_are_computed_from_stats() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    write_accounts(
        h,
        "[accounts.z]\nbase_url = 'https://z.example/v1'\nkey_env = 'Z_KEY_UNSET'\n\
            [accounts.z.balance]\nprovider = 'usage'\nlimit_requests = 4\nperiod = 'day'\n\
            [accounts.plain]\nbase_url = 'https://p.example/v1'\nkey_env = 'P'\n",
    );
    let s = status_for(h, "z").unwrap();
    assert_eq!((s.remaining_ratio, s.exhausted), (Some(1.0), false));
    let today = crate::stats::outcome::local_day(now_secs() as i64 * 1000);
    let mut store =
        crate::stats::tool_durations::Store::open(&crate::stats::db_path_in(h)).unwrap();
    store.add_usage(&today, "z", "m", 10, 5, 3).unwrap();
    let s = status_for(h, "z").unwrap();
    assert_eq!(
        (s.account.as_str(), s.remaining_ratio, s.low),
        ("z", Some(0.25), false)
    );
    store.add_usage(&today, "z", "m", 1, 1, 1).unwrap();
    assert!(status_for(h, "z").unwrap().exhausted);
    // No balance section and an unknown host: nothing to refresh, but the
    // local usage view (no limits) is shown; see
    // `accounts_without_a_balance_api_show_local_usage`.
    assert!(status_for(h, "plain").is_some());
    let accounts = AccountStore::load_in(h).unwrap();
    assert!(claim_due(h, &accounts, now_secs()).is_empty());
}

#[test]
fn cache_claims_records_and_marks_exhausted_without_network() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    // Key env unset: the refresh fails before any request is made.
    write_accounts(h, "[accounts.ds]\nbase_url = 'https://api.deepseek.com'\nkey_env = 'NANOPI_TEST_BALANCE_KEY_UNSET'\n\
            [accounts.gw]\nbase_url = 'https://gw.example/v1'\nkey_env = 'NANOPI_TEST_BALANCE_KEY_UNSET'\n\
            [accounts.gw.balance]\nprovider = 'litellm'\nlimit_tokens = 100\n");
    assert!(status_for(h, "ds").is_none());
    let store = AccountStore::load_in(h).unwrap();
    for t in spawn_due(h, &store) {
        t.join().unwrap();
    }
    // Claimed: a second call within the TTL starts nothing.
    assert!(spawn_due(h, &store).is_empty());
    let s = status_for(h, "ds").unwrap();
    assert_eq!(
        (s.kind.clone(), s.error.as_deref(), s.exhausted),
        (BalanceKind::Unknown, Some("key unavailable"), false)
    );

    // A successful fetch result is cached and served.
    let ok = status_from_kind(
        "ds",
        BalanceKind::Money {
            currency: "CNY".into(),
            remaining: 42.0,
            total: None,
        },
        now_secs(),
        None,
    );
    record(h, "ds", Ok(ok));
    let s = status_for(h, "ds").unwrap();
    assert_eq!((s.error, s.exhausted, s.stale), (None, false, false));
    // Billing marks it exhausted until the next success.
    mark_exhausted(h, "ds");
    assert!(status_for(h, "ds").unwrap().exhausted);
    let ok = status_from_kind(
        "ds",
        BalanceKind::Money {
            currency: "CNY".into(),
            remaining: 41.0,
            total: None,
        },
        now_secs(),
        None,
    );
    record(h, "ds", Ok(ok));
    assert!(!status_for(h, "ds").unwrap().exhausted);
    // A failed refresh keeps the last good value, with the error.
    record(h, "ds", Err("HTTP 503".into()));
    let s = status_for(h, "ds").unwrap();
    assert_eq!(
        (s.error.as_deref(), &s.kind),
        (
            Some("HTTP 503"),
            &BalanceKind::Money {
                currency: "CNY".into(),
                remaining: 41.0,
                total: None
            }
        )
    );

    // Endpoint + limits: usage exhaustion wins over a healthy budget.
    let gw = status_from_kind(
        "gw",
        BalanceKind::Spend {
            currency: "USD".into(),
            spent: 1.0,
            budget: Some(100.0),
        },
        now_secs(),
        None,
    );
    record(h, "gw", Ok(gw));
    let today = crate::stats::outcome::local_day(now_secs() as i64 * 1000);
    crate::stats::tool_durations::Store::open(&crate::stats::db_path_in(h))
        .unwrap()
        .add_usage(&today, "gw", "m", 60, 40, 1)
        .unwrap();
    let s = status_for(h, "gw").unwrap();
    assert!(s.exhausted && s.low);
    assert!(matches!(s.kind, BalanceKind::Spend { .. }));
    assert_eq!(s.remaining_ratio, Some(0.0));

    // Stale after an hour.
    let old = status_from_kind(
        "ds",
        BalanceKind::Money {
            currency: "CNY".into(),
            remaining: 1.0,
            total: None,
        },
        now_secs() - STALE_SECS - 5,
        None,
    );
    record(h, "ds", Ok(old));
    assert!(status_for(h, "ds").unwrap().stale);
    // The cache file is private and never holds a key or URL.
    let body = fs::read_to_string(h.join(FILE)).unwrap();
    assert!(!body.contains("deepseek.com") && !body.contains("gw.example"));
}

#[test]
fn accounts_without_a_balance_api_show_local_usage() {
    let home = crate::TempNanopiHome::new();
    let h = home.path();
    write_accounts(
        h,
        "[accounts.mimo]\nbase_url = 'https://token-plan-cn.xiaomimimo.com/v1'\nkey_env = 'K1'\n\
         [accounts.tc]\nbase_url = 'https://tokenhub.tencentmaas.com'\nkey_env = 'K2'\n\
         [accounts.mine]\nbase_url = 'https://tokenhub.example'\nkey_env = 'K3'\n\
         [accounts.mine.balance]\nprovider = 'usage'\nlimit_requests = 2\n",
    );
    let accounts = AccountStore::load_in(h).unwrap();
    assert!(accounts.accounts()["mimo"].balance_provider().is_none());
    let today = crate::stats::outcome::local_day(now_secs() as i64 * 1000);
    let mut store =
        crate::stats::tool_durations::Store::open(&crate::stats::db_path_in(h)).unwrap();
    store
        .add_usage(&today, "mimo", "m", 1_000_000, 200_000, 340)
        .unwrap();
    // Far past any limit-less account: still not low, not exhausted.
    let s = status_for(h, "mimo").unwrap();
    assert_eq!(s.account, "mimo");
    assert!(
        !s.exhausted && !s.low && s.remaining_ratio.is_none(),
        "{s:?}"
    );
    assert!(matches!(
        s.kind,
        BalanceKind::Usage { tokens: 1_200_000, requests: 340, limit_tokens: None, limit_requests: None, ref period } if period == "month"
    ));
    let (text, _) = balance_label(&s, false);
    assert_eq!(
        text,
        "used 1.2M tok \u{b7} 340 req this month (no balance API)"
    );
    let l = labels(h);
    assert_eq!(l["mimo"].0, text);
    assert!(l["tc"].0.contains("used 0 tok"), "{:?}", l["tc"]);
    // Routing is unaffected: no pressure, never excluded, nothing fetched.
    assert!(!exhausted_for_routing(h, "mimo"));
    assert!(pressures(h, &accounts).is_empty());
    assert!(claim_due(h, &accounts, now_secs()).is_empty());
    mark_exhausted(h, "mimo");
    assert!(!exhausted_for_routing(h, "mimo"));
    // An explicit provider still wins: limits are enforced as before.
    store.add_usage(&today, "mine", "m", 1, 1, 2).unwrap();
    assert!(status_for(h, "mine").unwrap().exhausted);
    assert!(exhausted_for_routing(h, "mine"));
}
