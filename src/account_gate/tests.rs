use super::*;
use crate::account::ModelSettings;

fn account(enabled: Option<bool>, model: Option<ModelSettings>) -> Account {
    let mut a = Account {
        base_url: "https://a.example/v1".into(),
        key_env: Some("A".into()),
        enabled,
        ..Default::default()
    };
    if let Some(m) = model {
        a.models.insert("m".into(), m);
    }
    a
}

#[test]
fn gate_from_reports_disabled_and_quota() {
    assert_eq!(gate_from(&account(None, None), "m", 10), None);
    assert_eq!(gate_from(&account(Some(true), None), "m", 10), None);
    assert_eq!(
        gate_from(&account(Some(false), None), "m", 0).as_deref(),
        Some("account disabled")
    );
    let off = ModelSettings {
        enabled: Some(false),
        ..Default::default()
    };
    assert_eq!(
        gate_from(&account(None, Some(off.clone())), "m", 0).as_deref(),
        Some("model disabled")
    );
    assert_eq!(gate_from(&account(None, Some(off)), "other", 0), None);
    let quota = ModelSettings {
        token_limit: Some(100),
        ..Default::default()
    };
    assert_eq!(
        gate_from(&account(None, Some(quota.clone())), "m", 99),
        None
    );
    assert_eq!(
        gate_from(&account(None, Some(quota)), "m", 100).as_deref(),
        Some("token quota used (100 / 100 this month)")
    );
    let weekly = ModelSettings {
        token_limit: Some(5),
        period: Some("week".into()),
        ..Default::default()
    };
    assert_eq!(
        gate_from(&account(None, Some(weekly)), "m", 7).as_deref(),
        Some("token quota used (7 / 5 this week)")
    );
    // 0 = unlimited.
    let unlimited = ModelSettings {
        token_limit: Some(0),
        ..Default::default()
    };
    assert_eq!(
        gate_from(&account(None, Some(unlimited)), "m", u64::MAX),
        None
    );
    // Account disabled wins over a quota.
    let quota = ModelSettings {
        token_limit: Some(1),
        ..Default::default()
    };
    assert_eq!(
        gate_from(&account(Some(false), Some(quota)), "m", 5).as_deref(),
        Some("account disabled")
    );
}

#[test]
fn model_gate_reads_usage_from_stats_db() {
    let home = crate::TempNanopiHome::new();
    let h = home.path().to_owned();
    std::fs::write(
        h.join(crate::account::FILE_NAME),
        "[accounts.g]\nbase_url = \"https://g.example/v1\"\nkey_env = \"G\"\n\
             [accounts.g.models.q]\ntoken_limit = 100\nperiod = \"total\"\n\
             [accounts.g.models.off]\nenabled = false\n\
             [accounts.x]\nbase_url = \"https://x.example/v1\"\nkey_env = \"X\"\nenabled = false\n",
    )
    .unwrap();
    let store = AccountStore::load_in(&h).unwrap();
    assert_eq!(model_gate(&h, &store, "g", "q"), None, "no stats.db yet");
    assert_eq!(
        model_gate(&h, &store, "g", "off").as_deref(),
        Some("model disabled")
    );
    assert_eq!(
        model_gate(&h, &store, "x", "any").as_deref(),
        Some("account disabled")
    );
    assert_eq!(model_gate(&h, &store, "unknown", "any"), None);
    assert_eq!(model_gate(&h, &store, "g", "free"), None);
    // A fresh key (other model) is read from the database.
    let mut s = crate::stats::tool_durations::Store::open(&crate::stats::db_path_in(&h)).unwrap();
    s.add_usage("2026-01-01", "g", "q2", 80, 30, 1).unwrap();
    drop(s);
    std::fs::write(
        h.join(crate::account::FILE_NAME),
        "[accounts.g]\nbase_url = \"https://g.example/v1\"\nkey_env = \"G\"\n\
             [accounts.g.models.q2]\ntoken_limit = 100\nperiod = \"total\"\n",
    )
    .unwrap();
    let store = AccountStore::load_in(&h).unwrap();
    assert_eq!(
        model_gate(&h, &store, "g", "q2").as_deref(),
        Some("token quota used (110 / 100 in total)")
    );
    assert_eq!(
        model_gate_in(&h, "g", "q2").as_deref(),
        Some("token quota used (110 / 100 in total)")
    );
}
