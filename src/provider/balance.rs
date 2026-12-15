//! Per-account balance / quota status (design §7, decisions §12.3).
//!
//! * Endpoint providers (DeepSeek, Moonshot, SiliconFlow, OpenRouter,
//!   LiteLLM `/key/info`) are fetched with the account's own key and cached
//!   in `<NANOPI_HOME>/balance.json` for [`TTL_SECS`].
//! * `usage` accounts never touch the network: [`status_for`] computes them
//!   on the spot from `stats.db` (`usage_daily`), with a short busy timeout.
//! * Endpoint accounts that also set `limit_*` get both views combined:
//!   either one exhausted means exhausted, `low` is the stricter of the two,
//!   and the shown kind stays the money one.
//!
//! Error strings carry only an HTTP status or a fixed cause, never a URL or
//! a key.
use std::{collections::BTreeMap, fs, io, path::Path, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::account::{Account, AccountStore, BalanceConfig};
use crate::stats::outcome::UsageTotals;

const FILE: &str = "balance.json";
const LOCK: &str = ".balance.lock";
/// A cached endpoint result older than this is due for a refresh.
pub const TTL_SECS: u64 = 600;
/// A cached result older than this is shown as stale (design §7.3).
pub const STALE_SECS: u64 = 3600;
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BalanceKind {
    /// Prepaid balance; `total` only when the provider reports a cap.
    Money {
        currency: String,
        remaining: f64,
        total: Option<f64>,
    },
    /// Spend against an optional budget (LiteLLM, uncapped OpenRouter keys).
    Spend {
        currency: String,
        spent: f64,
        budget: Option<f64>,
    },
    /// Locally recorded usage in the current period against configured limits.
    Usage {
        tokens: u64,
        requests: u64,
        limit_tokens: Option<u64>,
        limit_requests: Option<u64>,
        period: String,
    },
    /// No successful fetch yet (only an error or a billing mark is known).
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BalanceStatus {
    pub account: String,
    pub kind: BalanceKind,
    /// Seconds since the epoch of the data in `kind`.
    pub fetched_at: u64,
    pub exhausted: bool,
    pub remaining_ratio: Option<f64>,
    pub low: bool,
    /// Last refresh failure (status code / fixed cause only).
    pub error: Option<String>,
    /// `fetched_at` is older than [`STALE_SECS`] (only set by [`status_for`]).
    #[serde(default)]
    pub stale: bool,
}

use crate::util::time::now_secs;

// ---------------------------------------------------------------- parsing

/// A number that may arrive as a JSON number or a numeric string.
fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|f: &f64| f.is_finite())
}

fn field(v: &Value, path: &[&str]) -> Result<f64, String> {
    let mut cur = v;
    for p in path {
        cur = &cur[*p];
    }
    num(cur).ok_or_else(|| format!("invalid response: missing {}", path.join(".")))
}

/// `GET /user/balance`: `balance_infos[].{currency,total_balance}`; the
/// first entry is used.
pub fn parse_deepseek(v: &Value) -> Result<BalanceKind, String> {
    let info = v["balance_infos"]
        .as_array()
        .and_then(|a| a.first())
        .ok_or("invalid response: no balance_infos")?;
    Ok(BalanceKind::Money {
        currency: info["currency"].as_str().unwrap_or("CNY").to_string(),
        remaining: field(info, &["total_balance"])?,
        total: None,
    })
}

/// `GET /v1/users/me/balance`: `data.available_balance` (yuan; the caller
/// switches the currency to USD for moonshot.ai).
pub fn parse_moonshot(v: &Value) -> Result<BalanceKind, String> {
    Ok(BalanceKind::Money {
        currency: "CNY".into(),
        remaining: field(v, &["data", "available_balance"])?,
        total: None,
    })
}

/// `GET /v1/user/info`: `data.totalBalance` (string), falling back to
/// `data.balance`.
pub fn parse_siliconflow(v: &Value) -> Result<BalanceKind, String> {
    let remaining =
        field(v, &["data", "totalBalance"]).or_else(|_| field(v, &["data", "balance"]))?;
    Ok(BalanceKind::Money {
        currency: "CNY".into(),
        remaining,
        total: None,
    })
}

/// `GET /api/v1/key`: a key with `limit` reports `limit_remaining` of
/// `limit`; an uncapped key only reports `usage` (spent, USD).
pub fn parse_openrouter(v: &Value) -> Result<BalanceKind, String> {
    let d = &v["data"];
    if !d.is_object() {
        return Err("invalid response: no data".into());
    }
    match num(&d["limit"]) {
        Some(limit) => Ok(BalanceKind::Money {
            currency: "USD".into(),
            remaining: num(&d["limit_remaining"])
                .unwrap_or(limit - num(&d["usage"]).unwrap_or(0.0)),
            total: Some(limit),
        }),
        None => Ok(BalanceKind::Spend {
            currency: "USD".into(),
            spent: field(d, &["usage"])?,
            budget: None,
        }),
    }
}

/// `GET /key/info`: `info.spend` against `info.max_budget` (null = no budget).
pub fn parse_litellm(v: &Value) -> Result<BalanceKind, String> {
    let info = &v["info"];
    Ok(BalanceKind::Spend {
        currency: "USD".into(),
        spent: field(info, &["spend"])?,
        budget: num(&info["max_budget"]),
    })
}

/// `GET /api/biz/account/query-customer-account-report` on open.bigmodel.cn
/// (a console endpoint that accepts the API key; not in the public docs):
/// `{success, data:{availableBalance, balance, ...}}`, CNY. This is the
/// pay-as-you-go balance only; a GLM Coding Plan quota is separate.
pub fn parse_zhipu(v: &Value) -> Result<BalanceKind, String> {
    if v["success"].as_bool() == Some(false) {
        return Err("invalid response: success=false".into());
    }
    let remaining =
        field(v, &["data", "availableBalance"]).or_else(|_| field(v, &["data", "balance"]))?;
    Ok(BalanceKind::Money {
        currency: "CNY".into(),
        remaining,
        total: None,
    })
}

// ---------------------------------------------------------------- status

fn status_from_kind(
    account: &str,
    kind: BalanceKind,
    fetched_at: u64,
    cfg: Option<&BalanceConfig>,
) -> BalanceStatus {
    let low_ratio = cfg.map_or(BalanceConfig::DEFAULT_LOW, |c| c.low());
    let low_amount = cfg.and_then(|c| c.low_amount);
    let (remaining, total) = match &kind {
        BalanceKind::Money {
            remaining, total, ..
        } => (Some(*remaining), *total),
        BalanceKind::Spend { spent, budget, .. } => (budget.map(|b| b - spent), *budget),
        _ => (None, None),
    };
    let remaining_ratio = match (remaining, total) {
        (Some(r), Some(t)) if t > 0.0 => Some((r / t).clamp(0.0, 1.0)),
        _ => None,
    };
    let exhausted = remaining.is_some_and(|r| r <= 0.0);
    let low = exhausted
        || remaining_ratio.is_some_and(|r| r < low_ratio)
        || matches!((remaining, low_amount), (Some(r), Some(a)) if r < a);
    BalanceStatus {
        account: account.into(),
        kind,
        fetched_at,
        exhausted,
        remaining_ratio,
        low,
        error: None,
        stale: false,
    }
}

/// Usage quota status for `totals` recorded since the period start. The
/// remaining ratio is the tighter of the token and request dimensions.
/// `account` is left empty for the caller to fill in.
pub fn usage_status(cfg: &BalanceConfig, totals: UsageTotals, now: u64) -> BalanceStatus {
    let tokens = totals.input.saturating_add(totals.output);
    let dims = [
        (tokens, cfg.limit_tokens),
        (totals.requests, cfg.limit_requests),
    ];
    let ratio = dims
        .iter()
        .filter_map(|&(used, limit)| {
            limit
                .filter(|&l| l > 0)
                .map(|l| (1.0 - used as f64 / l as f64).max(0.0))
        })
        .reduce(f64::min);
    let exhausted = dims
        .iter()
        .any(|&(used, limit)| limit.is_some_and(|l| used >= l));
    BalanceStatus {
        account: String::new(),
        kind: BalanceKind::Usage {
            tokens,
            requests: totals.requests,
            limit_tokens: cfg.limit_tokens,
            limit_requests: cfg.limit_requests,
            period: cfg.period().to_string(),
        },
        fetched_at: now,
        exhausted,
        remaining_ratio: ratio,
        low: exhausted || ratio.is_some_and(|r| r < cfg.low()),
        error: None,
        stale: false,
    }
}

/// First local calendar day (`YYYY-MM-DD`) of `period` containing `now`
/// (seconds): day = today, week = this Monday, month = the 1st,
/// total (or anything else) = `0000-01-01`.
pub fn period_start_day(period: &str, now: u64) -> String {
    use chrono::{Datelike, Duration as CDuration, TimeZone};
    let Some(t) = chrono::Local.timestamp_opt(now as i64, 0).single() else {
        return "0000-01-01".into();
    };
    let d = t.date_naive();
    let start = match period {
        "day" => d,
        "week" => d - CDuration::days(d.weekday().num_days_from_monday() as i64),
        "month" => d.with_day(1).unwrap_or(d),
        _ => return "0000-01-01".into(),
    };
    start.format("%Y-%m-%d").to_string()
}

fn usage_for(
    home: &Path,
    account: &str,
    cfg: &BalanceConfig,
    now: u64,
) -> Result<BalanceStatus, String> {
    let since = period_start_day(cfg.period(), now);
    let path = crate::stats::db_path_in(home);
    let totals = if path.exists() {
        crate::stats::tool_durations::Store::open_with_timeout(&path, Duration::from_millis(200))?
            .usage_since(account, &since)?
    } else {
        UsageTotals::default()
    };
    let mut s = usage_status(cfg, totals, now);
    s.account = account.into();
    Ok(s)
}

/// Fold a usage status into an endpoint status: either exhausted means
/// exhausted, the stricter ratio and `low` win, the money kind is kept.
fn combine(mut money: BalanceStatus, usage: &BalanceStatus) -> BalanceStatus {
    money.exhausted |= usage.exhausted;
    money.low |= usage.low;
    money.remaining_ratio = match (money.remaining_ratio, usage.remaining_ratio) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    if matches!(money.kind, BalanceKind::Unknown) {
        money.kind = usage.kind.clone();
    }
    money
}

// ---------------------------------------------------------------- cache

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Entry {
    /// Last successful result (already evaluated against the config).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status: Option<BalanceStatus>,
    /// Seconds of the last attempt (claimed before fetching).
    #[serde(default)]
    attempted_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// Billing failure seen since the last successful fetch.
    #[serde(default)]
    billing_exhausted: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Cache {
    #[serde(default)]
    accounts: BTreeMap<String, Entry>,
}

fn read(home: &Path) -> Cache {
    fs::read(home.join(FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Read-modify-write under the sidecar lock, published atomically.
fn update<T>(home: &Path, f: impl FnOnce(&mut Cache) -> T) -> io::Result<T> {
    fs::create_dir_all(home)?;
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let lock = opts.open(home.join(LOCK))?;
    lock.lock()?;
    let mut cache = read(home);
    let out = f(&mut cache);
    crate::migration::publish(&home.join(FILE), &serde_json::to_string(&cache)?, true)?;
    Ok(out)
}

fn load_account(home: &Path, account: &str) -> Option<Account> {
    AccountStore::load_in(home)
        .ok()?
        .accounts()
        .get(account)
        .cloned()
}

/// The account's balance status from the cache (endpoint providers) or
/// computed now from `stats.db` (`usage`). Never touches the network.
/// An account with no balance source gets the local usage view without
/// limits (this period's tokens/requests; never low or exhausted, so
/// routing is unaffected). `None` when the account is unknown or has
/// nothing cached yet.
pub fn status_for(home: &Path, account: &str) -> Option<BalanceStatus> {
    let acct = load_account(home, account)?;
    let now = now_secs();
    let Some(provider) = acct.balance_provider() else {
        return usage_for(home, account, &BalanceConfig::default(), now).ok();
    };
    let cfg = acct.balance.as_ref();
    let usage = cfg
        .filter(|c| c.limit_tokens.is_some() || c.limit_requests.is_some())
        .map(|c| usage_for(home, account, c, now));
    if provider == "usage" {
        return match usage? {
            Ok(s) => Some(s),
            Err(_) => None,
        };
    }
    let entry = read(home).accounts.remove(account);
    let mut status = match &entry {
        Some(Entry {
            status: Some(s), ..
        }) => {
            let mut s = s.clone();
            s.stale = now.saturating_sub(s.fetched_at) > STALE_SECS;
            s
        }
        Some(e) if e.error.is_some() || e.billing_exhausted => BalanceStatus {
            account: account.into(),
            kind: BalanceKind::Unknown,
            fetched_at: 0,
            exhausted: false,
            remaining_ratio: None,
            low: false,
            error: None,
            stale: true,
        },
        _ => match usage {
            Some(Ok(mut u)) => {
                u.error = Some("balance not fetched yet".into());
                return Some(u);
            }
            _ => return None,
        },
    };
    if let Some(e) = &entry {
        status.error = e.error.clone();
        if e.billing_exhausted {
            status.exhausted = true;
            status.low = true;
        }
    }
    if let Some(Ok(u)) = &usage {
        status = combine(status, u);
    }
    Some(status)
}

/// Mark the account exhausted (a Billing failure) until the next
/// successful fetch.
pub fn mark_exhausted(home: &Path, account: &str) {
    if let Err(e) = update(home, |c| {
        c.accounts
            .entry(account.into())
            .or_default()
            .billing_exhausted = true
    }) {
        crate::note!("nanopi: debug: balance mark {account}: {e}");
    }
}

/// Claim `account` for a refresh if its last attempt is older than the
/// TTL. The claim is the written `attempted_at`, so concurrent callers
/// (threads or processes) do not fetch the same account twice.
fn claim(home: &Path, account: &str, now: u64) -> bool {
    update(home, |c| {
        let e = c.accounts.entry(account.into()).or_default();
        if e.attempted_at != 0
            && now.saturating_sub(e.attempted_at) < TTL_SECS
            && e.attempted_at <= now
        {
            return false;
        }
        e.attempted_at = now;
        true
    })
    .unwrap_or(false)
}

fn record(home: &Path, account: &str, result: Result<BalanceStatus, String>) {
    let _ = update(home, |c| {
        let e = c.accounts.entry(account.into()).or_default();
        match result {
            Ok(s) => {
                e.status = Some(s);
                e.error = None;
                e.billing_exhausted = false;
            }
            Err(err) => e.error = Some(err),
        }
    });
}

// ---------------------------------------------------------------- fetch

/// Endpoint URL for `provider` from an inference `base_url`. A trailing
/// `/v1` (`/api/v1` for OpenRouter) is the inference root, not part of the
/// host prefix; any other path prefix (a gateway mounted under a path) is
/// kept.
pub fn endpoint_url(provider: &str, base_url: &str) -> Option<String> {
    let mut root = base_url.trim_end_matches('/');
    if provider == "zhipu" {
        // The console API sits at the host root, not under `/api/paas/v4`.
        let u = url::Url::parse(base_url).ok()?;
        return Some(format!(
            "{}://{}/api/biz/account/query-customer-account-report",
            u.scheme(),
            u.host_str()?
        ));
    }
    let suffixes: &[&str] = if provider == "openrouter" {
        &["/api/v1", "/v1"]
    } else {
        &["/v1"]
    };
    for s in suffixes {
        if let Some(r) = root.strip_suffix(s) {
            root = r;
            break;
        }
    }
    let path = match provider {
        "deepseek" => "/user/balance",
        "moonshot" => "/v1/users/me/balance",
        "siliconflow" => "/v1/user/info",
        "openrouter" => "/api/v1/key",
        "litellm" => "/key/info",
        _ => return None,
    };
    Some(format!("{root}{path}"))
}

fn parse(provider: &str, base_url: &str, v: &Value) -> Result<BalanceKind, String> {
    let mut kind = match provider {
        "deepseek" => parse_deepseek(v),
        "moonshot" => parse_moonshot(v),
        "siliconflow" => parse_siliconflow(v),
        "openrouter" => parse_openrouter(v),
        "zhipu" => parse_zhipu(v),
        "litellm" => parse_litellm(v),
        _ => Err("unsupported balance provider".into()),
    }?;
    // International hosts bill in USD.
    let host = url::Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default();
    let usd = (provider == "moonshot" && host.ends_with("moonshot.ai"))
        || (provider == "siliconflow" && host.ends_with("siliconflow.com"));
    if let (true, BalanceKind::Money { currency, .. }) = (usd, &mut kind) {
        *currency = "USD".into();
    }
    Ok(kind)
}

async fn fetch(provider: &str, base_url: &str, key: &str) -> Result<BalanceKind, String> {
    let url = endpoint_url(provider, base_url).ok_or("unsupported balance provider")?;
    let client = crate::net::client_builder()
        .timeout(FETCH_TIMEOUT)
        .build()
        .map_err(|_| "cannot build HTTP client".to_string())?;
    let resp = client.get(url).bearer_auth(key).send().await.map_err(|e| {
        if e.is_timeout() {
            "request timed out".to_string()
        } else if e.is_connect() {
            "connection failed".to_string()
        } else {
            "request failed".to_string()
        }
    })?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let v: Value = resp
        .json()
        .await
        .map_err(|_| "invalid response: not JSON".to_string())?;
    parse(provider, base_url, &v)
}

fn refresh_one(home: &Path, id: &str, acct: &Account, provider: &str) {
    let result = (|| {
        let key = acct
            .resolve_key(home, &|v: &str| std::env::var(v).ok())
            .map_err(|_| "key unavailable".to_string())?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "cannot start runtime".to_string())?;
        let kind = rt.block_on(fetch(provider, &acct.base_url, &key))?;
        Ok(status_from_kind(
            id,
            kind,
            now_secs(),
            acct.balance.as_ref(),
        ))
    })();
    record(home, id, result);
}

/// Accounts due for an endpoint refresh, each claimed in the cache.
fn claim_due(home: &Path, store: &AccountStore, now: u64) -> Vec<(String, Account, String)> {
    store
        .accounts()
        .iter()
        .filter_map(|(id, a)| {
            let p = a.balance_provider()?;
            (p != "usage" && endpoint_url(p, &a.base_url).is_some())
                .then(|| (id.clone(), a.clone(), p.to_string()))
        })
        .filter(|(id, _, _)| claim(home, id, now))
        .collect()
}

fn spawn_due(home: &Path, store: &AccountStore) -> Vec<std::thread::JoinHandle<()>> {
    claim_due(home, store, now_secs())
        .into_iter()
        .filter_map(|(id, acct, provider)| {
            let home = home.to_path_buf();
            std::thread::Builder::new()
                .name("balance-refresh".into())
                .spawn(move || refresh_one(&home, &id, &acct, &provider))
                .ok()
        })
        .collect()
}

/// Refresh every endpoint account whose cache is older than [`TTL_SECS`],
/// one detached thread per account. Never blocks; `usage` accounts are
/// skipped (computed in [`status_for`]).
/// A no-op in unit tests so UI and routing paths never reach the network.
pub fn refresh_in_background(home: &Path, store: &AccountStore) {
    if cfg!(test) {
        return;
    }
    drop(spawn_due(home, store));
}

/// Whether routing should skip `account`: exhausted per a fresh status, or
/// marked by a Billing failure. Stale data never hard-excludes.
pub fn exhausted_for_routing(home: &Path, account: &str) -> bool {
    status_for(home, account).is_some_and(|s| {
        s.exhausted
            && (!s.stale
                || read(home)
                    .accounts
                    .get(account)
                    .is_some_and(|e| e.billing_exhausted))
    })
}

/// Routing pressure in [0,1] from a status whose account's `low` threshold
/// is `low`: `1 − ratio/low` with a ratio, 0.5 when low without one, else 0.
pub fn low_pressure(s: &BalanceStatus, low: f64) -> f64 {
    if !s.low {
        return 0.0;
    }
    match s.remaining_ratio {
        Some(r) if low > 0.0 => (1.0 - r / low).clamp(0.0, 1.0),
        _ => 0.5,
    }
}

/// Low-balance pressure per account with a balance source (cache /
/// `stats.db` only; failures mean no entry).
pub fn pressures(home: &Path, store: &AccountStore) -> BTreeMap<String, f64> {
    store
        .accounts()
        .iter()
        .filter(|(_, a)| a.balance_provider().is_some())
        .filter_map(|(id, a)| {
            let low = a
                .balance
                .as_ref()
                .map_or(BalanceConfig::DEFAULT_LOW, BalanceConfig::low);
            let p = low_pressure(&status_for(home, id)?, low);
            (p > 0.0).then(|| (id.clone(), p))
        })
        .collect()
}

/// [`refresh_in_background`] at most once a minute per process.
pub fn refresh_throttled(home: &Path, store: &AccountStore) {
    use std::sync::Mutex;
    use std::time::Instant;
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    if cfg!(test) {
        return;
    }
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|at| at.elapsed() < Duration::from_secs(60)) {
        return;
    }
    *last = Some(Instant::now());
    drop(last);
    refresh_in_background(home, store);
}

// ---------------------------------------------------------------- display

fn money(currency: &str, v: f64) -> String {
    match currency.to_ascii_uppercase().as_str() {
        "CNY" | "RMB" => format!("\u{a5}{v:.2}"),
        "USD" => format!("${v:.2}"),
        c => format!("{v:.2} {c}"),
    }
}

fn count(n: u64) -> String {
    let f = n as f64;
    let (v, unit) = if n >= 1_000_000_000 {
        (f / 1e9, "B")
    } else if n >= 1_000_000 {
        (f / 1e6, "M")
    } else if n >= 1_000 {
        (f / 1e3, "k")
    } else {
        return n.to_string();
    };
    let s = format!("{v:.1}");
    format!("{}{unit}", s.strip_suffix(".0").unwrap_or(&s))
}

fn ago(secs: u64) -> String {
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

fn label_at(s: &BalanceStatus, stale: bool, now: u64) -> (String, ratatui::style::Color) {
    use ratatui::style::Color;
    let age = || ago(now.saturating_sub(s.fetched_at));
    let mut text = match &s.kind {
        BalanceKind::Money {
            currency,
            remaining,
            total: None,
        } => format!("{} \u{b7} {}", money(currency, *remaining), age()),
        BalanceKind::Money {
            currency,
            remaining,
            total: Some(t),
        } => {
            format!(
                "{} / {} left \u{b7} {}",
                money(currency, *remaining),
                money(currency, *t),
                age()
            )
        }
        BalanceKind::Spend {
            currency,
            spent,
            budget: Some(b),
        } => {
            format!(
                "{} / {} spent \u{b7} {}",
                money(currency, *spent),
                money(currency, *b),
                age()
            )
        }
        BalanceKind::Spend {
            currency,
            spent,
            budget: None,
        } => format!("{} spent \u{b7} {}", money(currency, *spent), age()),
        BalanceKind::Usage {
            tokens,
            requests,
            limit_tokens,
            limit_requests,
            period,
        } => {
            let mut parts = Vec::new();
            if let Some(l) = limit_tokens {
                parts.push(format!("{} / {} tokens", count(*tokens), count(*l)));
            }
            if let Some(l) = limit_requests {
                parts.push(format!("{} / {} requests", count(*requests), count(*l)));
            }
            let when = match period.as_str() {
                "day" => "today",
                "week" => "this week",
                "month" => "this month",
                _ => "in total",
            };
            if parts.is_empty() {
                // No limit configured: the default view of an account
                // without a balance API.
                format!(
                    "used {} tok \u{b7} {} req {when} (no balance API)",
                    count(*tokens),
                    count(*requests)
                )
            } else {
                format!("{} {when}", parts.join(" \u{b7} "))
            }
        }
        BalanceKind::Unknown => "balance unknown".into(),
    };
    if s.exhausted {
        text = format!("exhausted \u{b7} {text}");
    }
    if let Some(e) = &s.error {
        text.push_str(&format!(" \u{b7} {e}"));
    }
    if stale && !matches!(s.kind, BalanceKind::Unknown) {
        text.push_str(" (stale)");
    }
    let color = if s.exhausted {
        Color::Red
    } else if stale {
        Color::Gray
    } else if s.low {
        Color::Yellow
    } else {
        Color::DarkGray
    };
    (text, color)
}

/// Display text and colour for a status: exhausted red, low yellow, stale
/// grey, otherwise dark grey. CNY shows as `¥`, USD as `$`, others by code.
pub fn balance_label(s: &BalanceStatus, stale: bool) -> (String, ratatui::style::Color) {
    label_at(s, stale, now_secs())
}

/// Profile-editor labels for every account in `home`: the balance label
/// (local usage when the account has no balance source), or
/// `balance: pending` before the first result.
pub fn labels(home: &Path) -> BTreeMap<String, (String, ratatui::style::Color)> {
    use ratatui::style::Color;
    let Ok(store) = AccountStore::load_in(home) else {
        return BTreeMap::new();
    };
    store
        .accounts()
        .iter()
        .map(|(id, a)| {
            let label = status_for(home, id).map_or_else(
                || {
                    let text = if a.balance_provider().is_none() {
                        "balance: not configured"
                    } else {
                        "balance: pending"
                    };
                    (text.to_string(), Color::DarkGray)
                },
                |s| balance_label(&s, s.stale),
            );
            (id.clone(), label)
        })
        .collect()
}

#[cfg(test)]
mod tests;
