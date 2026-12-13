//! Global account/model switches and per-model token quotas
//! (`[accounts.<id>]` `enabled`, `[accounts.<id>.models."<m>"]`). A gated
//! model is never given worker tasks, in any profile.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::account::{Account, AccountStore};

/// How long a usage read is reused in this process.
const CACHE_TTL: Duration = Duration::from_secs(30);
/// `stats.db` busy timeout: a locked database counts as no usage.
const DB_TIMEOUT: Duration = Duration::from_millis(200);

fn period_phrase(period: &str) -> &'static str {
    match period {
        "day" => "today",
        "week" => "this week",
        "total" => "in total",
        _ => "this month",
    }
}

/// Whether the account or the model is switched off globally.
pub fn disabled_reason(account: &Account, model: &str) -> Option<String> {
    if !account.is_enabled() {
        Some("account disabled".into())
    } else if !account.model_enabled(model) {
        Some("model disabled".into())
    } else {
        None
    }
}

/// The gate of `model` given `used_tokens` (input + output) in its quota
/// period: `account disabled`, `model disabled`, `token quota used (X / Y
/// this month)`, or `None` when it may take work.
pub fn gate_from(account: &Account, model: &str, used_tokens: u64) -> Option<String> {
    disabled_reason(account, model).or_else(|| {
        let s = account.model_settings(model)?;
        let limit = s.token_limit();
        (limit > 0 && used_tokens >= limit)
            .then(|| format!("token quota used ({used_tokens} / {limit} {})", period_phrase(s.period())))
    })
}

/// Tokens recorded for `account`/`model` since the period start; read
/// failures mean no usage. Cached per process for [`CACHE_TTL`].
fn used_tokens(home: &Path, account: &str, model: &str, period: &str) -> u64 {
    type Key = (PathBuf, String, String, String);
    static CACHE: Mutex<Option<HashMap<Key, (Instant, u64)>>> = Mutex::new(None);
    if cfg!(test) && crate::paths::base_override().is_none() {
        return 0;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let since = crate::provider::balance::period_start_day(period, now);
    let key = (home.to_owned(), account.to_owned(), model.to_owned(), since.clone());
    if let Some((at, n)) = CACHE.lock().ok().and_then(|c| c.as_ref()?.get(&key).copied()) {
        if at.elapsed() < CACHE_TTL {
            return n;
        }
    }
    let path = crate::stats::db_path_in(home);
    let used = if path.exists() {
        crate::stats::tool_durations::Store::open_with_timeout(&path, DB_TIMEOUT)
            .and_then(|s| s.usage_since_model(account, model, &since))
            .map_or(0, |t| t.input.saturating_add(t.output))
    } else {
        0
    };
    if let Ok(mut c) = CACHE.lock() {
        c.get_or_insert_with(HashMap::new).insert(key, (Instant::now(), used));
    }
    used
}

/// Why `account`/`model` may not take work now, or `None`. Unknown and
/// implicit (`@…`) accounts are never gated.
pub fn model_gate(home: &Path, store: &AccountStore, account: &str, model: &str) -> Option<String> {
    let a = store.accounts().get(account)?;
    if let Some(reason) = disabled_reason(a, model) {
        return Some(reason);
    }
    let s = a.model_settings(model)?;
    if s.token_limit() == 0 {
        return None;
    }
    gate_from(a, model, used_tokens(home, account, model, s.period()))
}

/// [`model_gate`] loading the store from `home`; an unreadable store gates nothing.
pub fn model_gate_in(home: &Path, account: &str, model: &str) -> Option<String> {
    model_gate(home, &AccountStore::load_in(home).ok()?, account, model)
}

/// Only the global switches (no quota): a hold that waiting never resolves.
pub fn disabled_in(home: &Path, account: &str, model: &str) -> Option<String> {
    disabled_reason(AccountStore::load_in(home).ok()?.accounts().get(account)?, model)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::ModelSettings;

    fn account(enabled: Option<bool>, model: Option<ModelSettings>) -> Account {
        let mut a = Account { base_url: "https://a.example/v1".into(), key_env: Some("A".into()), enabled, ..Default::default() };
        if let Some(m) = model {
            a.models.insert("m".into(), m);
        }
        a
    }

    #[test]
    fn gate_from_reports_disabled_and_quota() {
        assert_eq!(gate_from(&account(None, None), "m", 10), None);
        assert_eq!(gate_from(&account(Some(true), None), "m", 10), None);
        assert_eq!(gate_from(&account(Some(false), None), "m", 0).as_deref(), Some("account disabled"));
        let off = ModelSettings { enabled: Some(false), ..Default::default() };
        assert_eq!(gate_from(&account(None, Some(off.clone())), "m", 0).as_deref(), Some("model disabled"));
        assert_eq!(gate_from(&account(None, Some(off)), "other", 0), None);
        let quota = ModelSettings { token_limit: Some(100), ..Default::default() };
        assert_eq!(gate_from(&account(None, Some(quota.clone())), "m", 99), None);
        assert_eq!(
            gate_from(&account(None, Some(quota)), "m", 100).as_deref(),
            Some("token quota used (100 / 100 this month)")
        );
        let weekly = ModelSettings { token_limit: Some(5), period: Some("week".into()), ..Default::default() };
        assert_eq!(gate_from(&account(None, Some(weekly)), "m", 7).as_deref(), Some("token quota used (7 / 5 this week)"));
        // 0 = unlimited.
        let unlimited = ModelSettings { token_limit: Some(0), ..Default::default() };
        assert_eq!(gate_from(&account(None, Some(unlimited)), "m", u64::MAX), None);
        // Account disabled wins over a quota.
        let quota = ModelSettings { token_limit: Some(1), ..Default::default() };
        assert_eq!(gate_from(&account(Some(false), Some(quota)), "m", 5).as_deref(), Some("account disabled"));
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
        assert_eq!(model_gate(&h, &store, "g", "off").as_deref(), Some("model disabled"));
        assert_eq!(model_gate(&h, &store, "x", "any").as_deref(), Some("account disabled"));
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
        assert_eq!(model_gate(&h, &store, "g", "q2").as_deref(), Some("token quota used (110 / 100 in total)"));
        assert_eq!(model_gate_in(&h, "g", "q2").as_deref(), Some("token quota used (110 / 100 in total)"));
    }
}
