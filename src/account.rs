//! Global provider accounts. Loading the store does not resolve any keys or
//! contact any provider; only the selected endpoint resolves a credential.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::provider::{self, ApiKind};

pub const FILE_NAME: &str = "accounts.toml";
pub const CLI_ACCOUNT: &str = "@cli";
const OPENAI_URL: &str = "https://api.openai.com/v1";

pub fn validate_id(id: &str) -> Result<(), String> {
    crate::profile::validate_name(id)
        .map_err(|_| "invalid account id: use 1–64 characters from A-Z a-z 0-9 - _".into())
}

/// The model part is opaque (e.g. `router/org/model` → `router`, `org/model`).
/// A bare id inherits the caller's account. Legacy flat model fields and CLI
/// model flags are still raw provider ids, not parsed as references.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(try_from = "String")]
pub struct ModelRef {
    account: Option<String>,
    model: String,
}

impl ModelRef {
    pub fn account(&self) -> Option<&str> {
        self.account.as_deref()
    }
    pub fn model(&self) -> &str {
        &self.model
    }
    pub fn account_or<'a>(&'a self, default: &'a str) -> &'a str {
        self.account().unwrap_or(default)
    }

    /// Only an explicit `account/*` is a wildcard.
    pub fn is_wildcard(&self) -> bool {
        self.account.is_some() && self.model == "*"
    }

    pub fn matches(&self, account: &str, model: &str, default_account: &str) -> bool {
        self.account_or(default_account) == account && (self.is_wildcard() || self.model == model)
    }
}

impl FromStr for ModelRef {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let (account, model) = match s.split_once('/') {
            Some((id, model)) => {
                validate_id(id)?;
                (Some(id.to_owned()), model)
            }
            None => (None, s),
        };
        if model.is_empty()
            || model.chars().any(char::is_whitespace)
            || (model == "*" && account.is_none())
        {
            return Err("expected a model id or account/model".into());
        }
        Ok(Self {
            account,
            model: model.to_owned(),
        })
    }
}

impl TryFrom<String> for ModelRef {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        s.parse()
    }
}

impl fmt::Display for ModelRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(id) = &self.account {
            write!(f, "{id}/")?;
        }
        f.write_str(&self.model)
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AccountsFile {
    pub accounts: BTreeMap<String, Account>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeySource {
    File,
    Env,
    Keychain,
    Plain,
}

// Intentionally no Debug implementation: `key` can contain a credential.
#[derive(Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    pub base_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_source: Option<KeySource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_file: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keychain_service: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discovery: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discovery_ttl_hours: Option<u64>,
    /// Claude prompt-cache breakpoints: `None` = auto (on for `claude-*`
    /// models), `Some(b)` forces them on or off for every model of this
    /// account. See `provider::prompt_cache_enabled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache: Option<bool>,
    /// Balance / usage-quota source. See `provider::balance`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance: Option<BalanceConfig>,
    /// Global switch (every profile): `false` disables the account and all
    /// of its models. Unset = enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// `[accounts.<id>.models."<model>"]`: per-model global switch and
    /// token quota. See `crate::account_gate`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, ModelSettings>,
}

/// `[accounts.<id>.models."<model>"]`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSettings {
    /// Unset = enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Input + output tokens per `period`; unset or 0 = unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_limit: Option<u64>,
    /// day | week | month | total (default month).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period: Option<String>,
    /// Preference tags set in the `/account` panel (design §6.3): routing
    /// ranks this model first for tasks with one of these tags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Manual price overrides from the `/account` panel: USD per million
    /// input / output tokens (design §12.8). Set = routing and the panel
    /// show this price instead of the `models.json` / built-in one; unset
    /// = fall back to the catalogue. Cleared by `/account` (not by writing
    /// `0`), so an old `accounts.toml` without these keys parses as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_in: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_out: Option<f32>,
    /// Manual price of cached input tokens, USD per million; unset = the
    /// catalogue cache price (if any), else cached input costs `price_in`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_cache_in: Option<f32>,
    /// Hardest task difficulty worker routing may give this model (a
    /// ceiling: `hard` also takes easy/medium). Unset = `hard`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_difficulty: Option<crate::agent::difficulty::Difficulty>,
    /// Manual image-input override from the `/account` panel; unset =
    /// automatic (`agent::thinking::supports_vision`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision: Option<bool>,
}

impl ModelSettings {
    /// The account-level difficulty ceiling; unset = Hard.
    pub fn max_difficulty(&self) -> crate::agent::difficulty::Difficulty {
        self.max_difficulty
            .unwrap_or(crate::agent::difficulty::Difficulty::Hard)
    }
    pub fn is_enabled(&self) -> bool {
        self.enabled != Some(false)
    }
    /// 0 = unlimited.
    pub fn token_limit(&self) -> u64 {
        self.token_limit.unwrap_or(0)
    }
    pub fn period(&self) -> &str {
        self.period.as_deref().unwrap_or("month")
    }
    /// Every field at its default: the table carries no information.
    #[cfg(test)]
    pub fn is_default(&self) -> bool {
        self.is_enabled()
            && self.token_limit() == 0
            && self.period() == "month"
            && self.tags.is_empty()
            && self.price_in.is_none()
            && self.price_out.is_none()
            && self.price_cache_in.is_none()
            && self.max_difficulty() == crate::agent::difficulty::Difficulty::Hard
            && self.vision.is_none()
    }
    fn validate(&self) -> Result<(), String> {
        if !BALANCE_PERIODS.contains(&self.period()) {
            return Err("invalid period: expected day, week, month or total".into());
        }
        for (name, v) in [
            ("price_in", self.price_in),
            ("price_out", self.price_out),
            ("price_cache_in", self.price_cache_in),
        ] {
            if v.is_some_and(|p| !p.is_finite() || p < 0.0) {
                return Err(format!(
                    "invalid {name}: expected a price in USD per million tokens >= 0"
                ));
            }
        }
        Ok(())
    }
}

/// Balance providers with an official endpoint, plus `usage` (local
/// token/request accounting against configured limits).
pub const BALANCE_PROVIDERS: &[&str] = &[
    "deepseek",
    "moonshot",
    "siliconflow",
    "openrouter",
    "litellm",
    "zhipu",
    "usage",
];
pub const BALANCE_PERIODS: &[&str] = &["day", "week", "month", "total"];

/// `[accounts.<id>.balance]`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BalanceConfig {
    /// deepseek | moonshot | siliconflow | openrouter | litellm | zhipu | usage;
    /// unset = inferred from the base_url host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_requests: Option<u64>,
    /// day | week | month | total (default month).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period: Option<String>,
    /// Remaining fraction below which the account is "low" (default 0.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low: Option<f64>,
    /// Endpoint providers: an amount below this is "low".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low_amount: Option<f64>,
}

// `low`/`low_amount` are validated finite, so equality is reflexive.
impl Eq for BalanceConfig {}

impl BalanceConfig {
    pub const DEFAULT_LOW: f64 = 0.2;
    pub fn period(&self) -> &str {
        self.period.as_deref().unwrap_or("month")
    }
    pub fn low(&self) -> f64 {
        self.low.unwrap_or(Self::DEFAULT_LOW)
    }
    fn validate(&self) -> Result<(), String> {
        if let Some(p) = &self.provider {
            if !BALANCE_PROVIDERS.contains(&p.as_str()) {
                return Err(format!(
                    "invalid balance.provider: expected one of {}",
                    BALANCE_PROVIDERS.join(", ")
                ));
            }
        }
        if self.provider.as_deref() == Some("usage")
            && self.limit_tokens.is_none()
            && self.limit_requests.is_none()
        {
            return Err("balance.provider = \"usage\" needs limit_tokens or limit_requests".into());
        }
        if self.limit_tokens == Some(0) || self.limit_requests == Some(0) {
            return Err("balance limits must be positive".into());
        }
        if !BALANCE_PERIODS.contains(&self.period()) {
            return Err("invalid balance.period: expected day, week, month or total".into());
        }
        if self.low.is_some_and(|l| !(0.0..=1.0).contains(&l)) {
            return Err("balance.low must be between 0 and 1".into());
        }
        if self.low_amount.is_some_and(|a| !a.is_finite() || a < 0.0) {
            return Err("balance.low_amount must be a non-negative number".into());
        }
        Ok(())
    }
}

/// Balance provider implied by a base_url host, if it is a known vendor.
///
/// `zhipu` is deliberately NOT inferred from open.bigmodel.cn: its report
/// shows the pay-as-you-go balance only, which is 0 for a GLM Coding Plan
/// account, and an inferred 0 would mark that account exhausted and drop it
/// from routing. It is opt-in via `balance.provider = "zhipu"`.
pub fn infer_balance_provider(base_url: &str) -> Option<&'static str> {
    let host = url::Url::parse(base_url)
        .ok()?
        .host_str()?
        .to_ascii_lowercase();
    let host = host.as_str();
    if host.contains("deepseek.com") {
        Some("deepseek")
    } else if host.contains("moonshot.cn") || host.contains("moonshot.ai") {
        Some("moonshot")
    } else if host.contains("siliconflow") {
        Some("siliconflow")
    } else if host.contains("openrouter.ai") {
        Some("openrouter")
    } else {
        None
    }
}

impl Account {
    /// Globally enabled (`enabled` unset or `true`).
    pub fn is_enabled(&self) -> bool {
        self.enabled != Some(false)
    }

    /// Settings of `model`, if it has a `models` entry.
    pub fn model_settings(&self, model: &str) -> Option<&ModelSettings> {
        self.models.get(model)
    }

    /// The account is enabled and `model` is not disabled.
    pub fn model_enabled(&self, model: &str) -> bool {
        self.is_enabled() && self.models.get(model).is_none_or(ModelSettings::is_enabled)
    }

    /// The effective balance provider: explicit `balance.provider`, else
    /// inferred from the host. `None` = do not query this account.
    pub fn balance_provider(&self) -> Option<&str> {
        self.balance
            .as_ref()
            .and_then(|b| b.provider.as_deref())
            .or_else(|| infer_balance_provider(&self.base_url))
    }
}

/// `None` leaves `key` alone, `Some(None)` removes it, `Some(Some(v))`
/// sets it, keeping the old value's comments/whitespace.
fn set_toml_key(
    table: &mut dyn toml_edit::TableLike,
    key: &str,
    value: Option<Option<toml_edit::Value>>,
) {
    match value {
        None => {}
        Some(None) => {
            table.remove(key);
        }
        Some(Some(mut v)) => match table.get_mut(key).and_then(toml_edit::Item::as_value_mut) {
            Some(old) => {
                *v.decor_mut() = old.decor().clone();
                *old = v;
            }
            None => {
                table.insert(key, toml_edit::Item::Value(v));
            }
        },
    }
}

/// The `prompt_cache` override of the named account in `home`, if any.
/// Unknown/implicit accounts and unreadable files mean auto (`None`).
pub fn prompt_cache_override(home: Option<&Path>, account_id: &str) -> Option<bool> {
    let home = home?;
    if account_id.is_empty() || account_id.starts_with('@') {
        return None;
    }
    AccountStore::load_in(home)
        .ok()?
        .accounts()
        .get(account_id)?
        .prompt_cache
}

/// The manual `vision` override of `model` under the named account in
/// `home`, if any; same "auto" cases as [`prompt_cache_override`].
pub fn vision_override(home: Option<&Path>, account_id: &str, model: &str) -> Option<bool> {
    let home = home?;
    if account_id.is_empty() || account_id.starts_with('@') {
        return None;
    }
    AccountStore::load_in(home)
        .ok()?
        .accounts()
        .get(account_id)?
        .model_settings(model)?
        .vision
}

pub(crate) fn localhost(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

impl Account {
    pub(crate) fn validate(&self) -> Result<(), String> {
        let url = url::Url::parse(&self.base_url).map_err(|_| "invalid base_url")?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err("base_url must be an HTTP(S) URL without user information".into());
        }
        for (name, value) in [("api_kind", &self.api_kind), ("discovery", &self.discovery)] {
            if value.is_some() && ApiKind::from_config_opt(value.as_deref()).is_none() {
                return Err(format!("invalid {name}: expected openai or anthropic"));
            }
        }
        if self.max_concurrency == Some(0) {
            return Err("max_concurrency must be positive".into());
        }
        if let Some(b) = &self.balance {
            b.validate()?;
        }
        for (model, settings) in &self.models {
            if model.trim().is_empty() || model.chars().any(char::is_control) {
                return Err("invalid models key: expected a model id".into());
            }
            settings
                .validate()
                .map_err(|e| format!("models.\"{model}\": {e}"))?;
        }
        if self.key.is_some() && !localhost(&url) {
            return Err("inline key is only allowed for localhost accounts".into());
        }
        if let Some(p) = &self.key_file {
            if !p.starts_with("accounts")
                || p == Path::new("accounts")
                || p.components().any(|c| !matches!(c, Component::Normal(_)))
            {
                return Err("key_file must be relative to the nanopi home, under accounts/".into());
            }
        }
        if self
            .key_env
            .as_ref()
            .is_some_and(|v| v.is_empty() || v.contains(['=', '\0']))
        {
            return Err("invalid key_env variable name".into());
        }
        if self
            .keychain_service
            .as_ref()
            .is_some_and(|v| v.trim().is_empty() || v.contains('\0'))
        {
            return Err("invalid keychain_service".into());
        }
        self.source()?;
        Ok(())
    }

    pub fn source(&self) -> Result<KeySource, String> {
        let sources = [
            (KeySource::File, self.key_file.is_some()),
            (KeySource::Env, self.key_env.is_some()),
            (KeySource::Keychain, self.keychain_service.is_some()),
            (KeySource::Plain, self.key.is_some()),
        ];
        let mut sources = sources.into_iter().filter_map(|(s, set)| set.then_some(s));
        let source = sources
            .next()
            .ok_or("configure key_file, key_env, keychain_service or a localhost key")?;
        if sources.next().is_some() || self.key_source.is_some_and(|s| s != source) {
            return Err("configure exactly one credential matching key_source".into());
        }
        if source == KeySource::Keychain && self.key_source.is_none() {
            return Err("keychain_service requires key_source = \"keychain\"".into());
        }
        Ok(source)
    }

    pub(crate) fn resolve_key(
        &self,
        home: &Path,
        env: &impl Fn(&str) -> Option<String>,
    ) -> Result<String, String> {
        match self.source()? {
            KeySource::File => {
                let root = home
                    .canonicalize()
                    .map_err(|e| format!("cannot open nanopi home: {e}"))?
                    .join("accounts");
                let path = home
                    .join(self.key_file.as_ref().unwrap())
                    .canonicalize()
                    .map_err(|e| format!("cannot open key_file: {e}"))?;
                if !path.starts_with(root) {
                    return Err("key_file resolves outside accounts/".into());
                }
                // Check metadata before opening (a FIFO could block open).
                let meta = path
                    .metadata()
                    .map_err(|e| format!("cannot stat key_file: {e}"))?;
                if !meta.is_file() {
                    return Err("key_file must be a regular file".into());
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if meta.permissions().mode() & 0o777 != 0o600 {
                        return Err("key_file must have mode 0600".into());
                    }
                }
                let file =
                    std::fs::File::open(&path).map_err(|e| format!("cannot open key_file: {e}"))?;
                use std::io::Read;
                let mut key = String::new();
                file.take(64 * 1024 + 1)
                    .read_to_string(&mut key)
                    .map_err(|e| format!("cannot read key_file: {e}"))?;
                if key.len() > 64 * 1024 {
                    return Err("key_file is too large".into());
                }
                Ok(key.trim().to_owned())
            }
            KeySource::Env => {
                let var = self.key_env.as_deref().unwrap();
                env(var).ok_or_else(|| format!("credential variable {var} is unset"))
            }
            KeySource::Keychain => keychain(self.keychain_service.as_deref().unwrap()),
            KeySource::Plain => Ok(self.key.clone().unwrap()),
        }
    }
}

#[cfg(target_os = "macos")]
fn keychain(service: &str) -> Result<String, String> {
    // The password goes only into captured stdout, never argv/diagnostics.
    let result = std::process::Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-w"])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("cannot run macOS security: {e}"))?;
    if !result.status.success() {
        return Err("cannot read Keychain item (check service and access)".into());
    }
    String::from_utf8(result.stdout)
        .map(|s| s.trim_end_matches(['\n', '\r']).to_owned())
        .map_err(|_| "Keychain password is not valid UTF-8".into())
}

#[cfg(not(target_os = "macos"))]
fn keychain(_: &str) -> Result<String, String> {
    Err("key_source = \"keychain\" is only available on macOS".into())
}

pub(crate) enum CredentialEdit {
    Keep,
    NewFile(String),
    Env(String),
    Keychain(String),
}

pub(crate) struct AccountEdit {
    pub base_url: String,
    pub api_kind: Option<String>,
    pub vendor: Option<String>,
    pub credential: CredentialEdit,
}

impl AccountEdit {
    pub(crate) fn apply(&self, old: &Account) -> Result<Account, String> {
        let url = url::Url::parse(&self.base_url).map_err(|_| "invalid base_url")?;
        let old_url = url::Url::parse(&old.base_url).map_err(|_| "invalid saved endpoint")?;
        let changed_origin = url.origin() != old_url.origin();
        let reuses_source = match &self.credential {
            CredentialEdit::Keep => true,
            CredentialEdit::Env(name) => old.key_env.as_ref() == Some(name),
            CredentialEdit::Keychain(service) => old.keychain_service.as_ref() == Some(service),
            CredentialEdit::NewFile(_) => false,
        };
        if changed_origin && reuses_source {
            return Err(
                "a new endpoint origin requires a new key or a different credential locator".into(),
            );
        }
        if self.base_url != old.base_url && (url.query().is_some() || url.fragment().is_some()) {
            return Err("a new endpoint URL must not have a query or fragment".into());
        }
        let mut account = old.clone();
        account.base_url = self.base_url.clone();
        account.api_kind = self.api_kind.clone();
        account.vendor = self.vendor.clone();
        if !matches!(self.credential, CredentialEdit::Keep) {
            account.key = None;
            account.key_file = None;
            account.key_env = None;
            account.keychain_service = None;
            account.key_source = Some(match &self.credential {
                CredentialEdit::Keep => unreachable!(),
                CredentialEdit::NewFile(key) => {
                    if key.trim().is_empty()
                        || key.len() > 64 * 1024
                        || key.chars().any(char::is_control)
                    {
                        return Err(
                            "enter a nonempty key without control characters (maximum 64 KiB)"
                                .into(),
                        );
                    }
                    account.key_file = Some("accounts/new.key".into()); // replaced under the save lock
                    KeySource::File
                }
                CredentialEdit::Env(name) => {
                    if name.is_empty()
                        || !name.bytes().enumerate().all(|(i, c)| {
                            c.is_ascii_alphabetic() || c == b'_' || (i > 0 && c.is_ascii_digit())
                        })
                    {
                        return Err("invalid environment variable name".into());
                    }
                    account.key_env = Some(name.clone());
                    KeySource::Env
                }
                CredentialEdit::Keychain(service) => {
                    if service.chars().any(char::is_control) {
                        return Err("invalid Keychain service name".into());
                    }
                    account.keychain_service = Some(service.clone());
                    KeySource::Keychain
                }
            });
        }
        account.validate()?;
        Ok(account)
    }
}

#[derive(Clone, Default)]
pub struct AccountStore {
    home: PathBuf,
    file: AccountsFile,
}

impl AccountStore {
    pub fn load_in(home: &Path) -> Result<Self, String> {
        let path = home.join(FILE_NAME);
        let file = match std::fs::read_to_string(&path) {
            Ok(body) => Self::parse_file(&body).map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => AccountsFile::default(),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        Ok(Self {
            home: home.to_owned(),
            file,
        })
    }

    pub fn parse_file(body: &str) -> Result<AccountsFile, String> {
        let file: AccountsFile = toml::from_str(body).map_err(|e| {
            // TOML diagnostics echo source lines, which can contain keys.
            format!(
                "invalid accounts TOML/schema (byte offset {})",
                e.span().map_or(0, |r| r.start)
            )
        })?;
        for (id, account) in &file.accounts {
            validate_id(id)?;
            account
                .validate()
                .map_err(|e| format!("account `{id}`: {e}"))?;
        }
        Ok(file)
    }

    pub fn accounts(&self) -> &BTreeMap<String, Account> {
        &self.file.accounts
    }

    fn publish_key(path: &Path, key: &str) -> Result<(), String> {
        let dir = path.parent().ok_or("invalid key path")?;
        crate::profile::create_private_dir(dir).map_err(|_| "cannot create accounts directory")?;
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return Err("accounts/ must not be a symlink".into());
        }
        crate::migration::publish(path, key, false)
            .map_err(|_| "cannot save private key file".into())
    }

    /// Save a new wizard-created account, without creating or changing a profile.
    pub fn add_in(home: &Path, id: &str, mut account: Account, key: &str) -> Result<(), String> {
        validate_id(id)?;
        account.key_file = Some(format!("accounts/{id}.key").into());
        account.key_source = Some(KeySource::File);
        account.validate()?;
        Self::edit_in(home, |doc| {
            use toml_edit::{Item, Table, Value};
            if !doc.contains_key("accounts") {
                doc["accounts"] = Item::Table(Table::new());
            }
            let inline = doc["accounts"].is_inline_table();
            let accounts = doc["accounts"]
                .as_table_like_mut()
                .ok_or("invalid accounts table")?;
            if accounts.contains_key(id) {
                return Err("account already exists".into());
            }
            let dir = home.join("accounts");
            // A unique file avoids overwriting credentials retained after remove.
            let path = dir.join(format!("{id}-{}.key", crate::util::uuid::v7()));
            account.key_file = Some(Path::new("accounts").join(path.file_name().unwrap()));
            let entry = toml_edit::ser::to_document(&account)
                .map_err(|_| "cannot serialize account")?
                .into_table();
            let entry = if inline || accounts.is_dotted() {
                Item::Value(Value::InlineTable(entry.into_inline_table()))
            } else {
                Item::Table(entry)
            };
            accounts.insert(id, entry);
            Self::publish_key(&path, key)?;
            Ok(vec![path])
        })
    }

    /// Add several accounts at once (backup import), all or nothing, under
    /// the same lock as add/remove. `Some(key)` writes a fresh private key
    /// file for a file-sourced account; `None` keeps the definition's own
    /// locator (env, Keychain, a localhost inline key, or a `key_file`
    /// that the caller deliberately left for the user to fill in).
    /// An id that already exists is an error unless it is in `replace`
    /// (backup import with "overwrite"): those must exist and have their
    /// definition replaced. Old key files are retained, as with `remove_in`.
    pub(crate) fn import_replacing_in(
        home: &Path,
        entries: Vec<(String, Account, Option<String>)>,
        replace: &std::collections::BTreeSet<String>,
    ) -> Result<Vec<PathBuf>, String> {
        let mut written = Vec::new();
        Self::edit_in(home, |doc| {
            use toml_edit::{Item, Table, Value};
            if !doc.contains_key("accounts") {
                doc["accounts"] = Item::Table(Table::new());
            }
            let inline = doc["accounts"].is_inline_table();
            let accounts = doc["accounts"]
                .as_table_like_mut()
                .ok_or("invalid accounts table")?;
            let mut created = Vec::new();
            let result = (|| {
                for (id, mut account, key) in entries {
                    validate_id(&id)?;
                    let replacing = replace.contains(&id);
                    if accounts.contains_key(&id) != replacing {
                        return Err(if replacing {
                            format!("account `{id}` no longer exists")
                        } else {
                            format!("account `{id}` already exists")
                        });
                    }
                    let was_inline = accounts.get(&id).is_some_and(Item::is_inline_table);
                    if let Some(key) = &key {
                        let path = home
                            .join("accounts")
                            .join(format!("{id}-{}.key", crate::util::uuid::v7()));
                        account.key = None;
                        account.key_env = None;
                        account.keychain_service = None;
                        account.key_file =
                            Some(Path::new("accounts").join(path.file_name().unwrap()));
                        account.key_source = Some(KeySource::File);
                        account
                            .validate()
                            .map_err(|e| format!("account `{id}`: {e}"))?;
                        Self::publish_key(&path, key)?;
                        created.push(path);
                    } else {
                        account
                            .validate()
                            .map_err(|e| format!("account `{id}`: {e}"))?;
                    }
                    let entry = toml_edit::ser::to_document(&account)
                        .map_err(|_| "cannot serialize account")?
                        .into_table();
                    let entry = if inline || accounts.is_dotted() || was_inline {
                        Item::Value(Value::InlineTable(entry.into_inline_table()))
                    } else {
                        Item::Table(entry)
                    };
                    accounts.insert(&id, entry);
                }
                Ok(())
            })();
            if let Err(e) = result {
                for path in &created {
                    let _ = std::fs::remove_file(path);
                }
                return Err(e);
            }
            written = created.clone();
            Ok(created)
        })?;
        Ok(written)
    }

    /// Replace an existing definition under the same global lock as add/remove.
    /// The baseline prevents overwriting edits made while the wizard was open.
    pub(crate) fn update_in(
        home: &Path,
        id: &str,
        baseline: &Account,
        edit: AccountEdit,
    ) -> Result<bool, String> {
        validate_id(id)?;
        let mut account = edit.apply(baseline)?;
        let new_key = match edit.credential {
            CredentialEdit::NewFile(key) => Some(key),
            _ => None,
        };
        if new_key.is_none() && account == *baseline {
            return Ok(false);
        }
        Self::edit_in(home, |doc| {
            use toml_edit::{Item, Value};
            let locked = Self::parse_file(&doc.to_string())?;
            let current = locked.accounts.get(id).ok_or("unknown account")?;
            if current != baseline {
                return Err(
                    "account changed while the wizard was open; reopen it and retry".into(),
                );
            }
            let inline = doc["accounts"].is_inline_table();
            let accounts = doc["accounts"]
                .as_table_like_mut()
                .ok_or("invalid accounts table")?;
            let key_path = if new_key.is_some() {
                let relative =
                    Path::new("accounts").join(format!("{id}-{}.key", crate::util::uuid::v7()));
                account.key_file = Some(relative.clone());
                Some(home.join(relative))
            } else {
                None
            };
            account.validate()?;
            let entry = toml_edit::ser::to_document(&account)
                .map_err(|_| "cannot serialize account")?
                .into_table();
            let entry = if inline
                || accounts.is_dotted()
                || accounts.get(id).is_some_and(Item::is_inline_table)
            {
                Item::Value(Value::InlineTable(entry.into_inline_table()))
            } else {
                Item::Table(entry)
            };
            accounts.insert(id, entry);
            if let (Some(path), Some(key)) = (&key_path, &new_key) {
                Self::publish_key(path, key)?;
            }
            Ok(key_path.into_iter().collect())
        })?;
        // Endpoint, protocol, vendor and locators already scope discovery;
        // rotation uses a fresh file locator. Do not delete caches on errors.
        Ok(true)
    }

    /// Remove only the account definition. Key files and profile references
    /// are deliberately retained, so the operation is recoverable from backup.
    pub fn remove_in(home: &Path, id: &str) -> Result<(), String> {
        validate_id(id)?;
        Self::edit_in(home, |doc| {
            doc.get_mut("accounts")
                .and_then(|item| item.as_table_like_mut())
                .and_then(|table| table.remove(id))
                .ok_or("unknown account")?;
            if let Ok(path) = crate::discovery::cache_path(home, id) {
                let _ = std::fs::remove_file(path);
            }
            Ok(Vec::new())
        })
    }

    /// Globally enable or disable account `id` (every profile). `true`
    /// removes the key (the default); other keys and comments are kept.
    pub fn set_account_enabled(home: &Path, id: &str, enabled: bool) -> Result<(), String> {
        validate_id(id)?;
        Self::edit_in(home, |doc| {
            let account = doc
                .get_mut("accounts")
                .and_then(toml_edit::Item::as_table_like_mut)
                .and_then(|t| t.get_mut(id))
                .ok_or("unknown account")?
                .as_table_like_mut()
                .ok_or("invalid account table")?;
            set_toml_key(
                account,
                "enabled",
                Some((!enabled).then(|| toml_edit::Value::from(false))),
            );
            Ok(Vec::new())
        })
    }

    /// Change `[accounts.<id>.models."<model>"]`. `None` leaves a field
    /// unchanged; a default value (`enabled = true`, `token_limit = 0`,
    /// `period = "month"` or empty) removes its key, and a table left with
    /// only defaults is removed. Other keys and comments are kept.
    pub fn set_model_settings(
        home: &Path,
        id: &str,
        model: &str,
        enabled: Option<bool>,
        token_limit: Option<u64>,
        period: Option<String>,
    ) -> Result<(), String> {
        use toml_edit::{InlineTable, Item, Table, Value};
        validate_id(id)?;
        if model.trim().is_empty() || model.chars().any(char::is_control) {
            return Err("expected a model id".into());
        }
        let period = period.map(|p| p.trim().to_owned());
        if let Some(p) = period.as_deref().filter(|p| !p.is_empty()) {
            if !BALANCE_PERIODS.contains(&p) {
                return Err("invalid period: expected day, week, month or total".into());
            }
        }
        Self::edit_in(home, |doc| {
            let item = doc
                .get_mut("accounts")
                .and_then(Item::as_table_like_mut)
                .and_then(|t| t.get_mut(id))
                .ok_or("unknown account")?;
            let new_table = |inline: bool| {
                if inline {
                    Item::Value(Value::InlineTable(InlineTable::new()))
                } else {
                    Item::Table(Table::new())
                }
            };
            let inline = item.is_inline_table();
            let account = item.as_table_like_mut().ok_or("invalid account table")?;
            if !account.contains_key("models") {
                let mut models = new_table(inline);
                if let Item::Table(t) = &mut models {
                    t.set_implicit(true);
                }
                account.insert("models", models);
            }
            let models_item = account.get_mut("models").ok_or("invalid models table")?;
            let inline = models_item.is_inline_table();
            let models = models_item
                .as_table_like_mut()
                .ok_or("invalid models table")?;
            if !models.contains_key(model) {
                models.insert(model, new_table(inline));
            }
            let entry = models
                .get_mut(model)
                .and_then(Item::as_table_like_mut)
                .ok_or("invalid model table")?;
            set_toml_key(
                entry,
                "enabled",
                enabled.map(|e| (!e).then(|| Value::from(false))),
            );
            set_toml_key(
                entry,
                "token_limit",
                token_limit
                    .map(|n| (n > 0).then(|| Value::from(i64::try_from(n).unwrap_or(i64::MAX)))),
            );
            set_toml_key(
                entry,
                "period",
                period.map(|p| (!p.is_empty() && p != "month").then(|| Value::from(p))),
            );
            if entry.is_empty() {
                models.remove(model);
            }
            if models.is_empty() {
                account.remove("models");
            }
            Ok(Vec::new())
        })
    }

    /// Replace the preference tags of `[accounts.<id>.models."<model>"]`
    /// (design §6.3). Tags are normalised and deduplicated; an empty list
    /// removes the key (and a table left empty). Other keys are kept.
    pub fn set_model_tags(
        home: &Path,
        id: &str,
        model: &str,
        tags: &[String],
    ) -> Result<(), String> {
        use toml_edit::{Array, Item, Table, Value};
        validate_id(id)?;
        if model.trim().is_empty() || model.chars().any(char::is_control) {
            return Err("expected a model id".into());
        }
        let mut clean: Vec<String> = Vec::new();
        for t in tags
            .iter()
            .filter_map(|t| crate::agent::brief::normalize_tag(t))
        {
            if t.chars().count() > crate::agent::brief::TAG_CHARS {
                return Err(format!(
                    "tag `{t}` is longer than {} characters",
                    crate::agent::brief::TAG_CHARS
                ));
            }
            if !clean.contains(&t) {
                clean.push(t);
            }
        }
        Self::edit_in(home, |doc| {
            let account = doc
                .get_mut("accounts")
                .and_then(Item::as_table_like_mut)
                .and_then(|t| t.get_mut(id))
                .and_then(Item::as_table_like_mut)
                .ok_or("unknown account")?;
            if !account.contains_key("models") {
                if clean.is_empty() {
                    return Ok(Vec::new());
                }
                let mut t = Table::new();
                t.set_implicit(true);
                account.insert("models", Item::Table(t));
            }
            let models = account
                .get_mut("models")
                .and_then(Item::as_table_like_mut)
                .ok_or("invalid models table")?;
            if !models.contains_key(model) {
                if clean.is_empty() {
                    return Ok(Vec::new());
                }
                models.insert(model, Item::Table(Table::new()));
            }
            let entry = models
                .get_mut(model)
                .and_then(Item::as_table_like_mut)
                .ok_or("invalid model table")?;
            let value = (!clean.is_empty())
                .then(|| Value::Array(clean.iter().map(String::as_str).collect::<Array>()));
            set_toml_key(entry, "tags", Some(value));
            if entry.is_empty() {
                models.remove(model);
            }
            if models.is_empty() {
                account.remove("models");
            }
            Ok(Vec::new())
        })
    }

    /// Set the difficulty ceiling of `[accounts.<id>.models."<model>"]`.
    /// `Hard` is the default and removes the key (and a table left empty);
    /// `Medium`/`Easy` write `max_difficulty`. Other keys are kept.
    pub fn set_model_max_difficulty(
        home: &Path,
        id: &str,
        model: &str,
        max: crate::agent::difficulty::Difficulty,
    ) -> Result<(), String> {
        use crate::agent::difficulty::Difficulty;
        let value = (max != Difficulty::Hard).then(|| toml_edit::Value::from(max.as_str()));
        Self::set_model_key(home, id, model, "max_difficulty", value)
    }

    /// Set the manual `vision` override of
    /// `[accounts.<id>.models."<model>"]`; `None` removes it (automatic).
    pub fn set_model_vision(
        home: &Path,
        id: &str,
        model: &str,
        vision: Option<bool>,
    ) -> Result<(), String> {
        let value = vision.map(toml_edit::Value::from);
        Self::set_model_key(home, id, model, "vision", value)
    }

    /// Write (`Some`) or remove (`None`, dropping tables left empty) one
    /// key of a model table. Other keys are kept.
    fn set_model_key(
        home: &Path,
        id: &str,
        model: &str,
        key: &str,
        value: Option<toml_edit::Value>,
    ) -> Result<(), String> {
        use toml_edit::{Item, Table};
        validate_id(id)?;
        if model.trim().is_empty() || model.chars().any(char::is_control) {
            return Err("expected a model id".into());
        }
        let clear = value.is_none();
        Self::edit_in(home, |doc| {
            let account = doc
                .get_mut("accounts")
                .and_then(Item::as_table_like_mut)
                .and_then(|t| t.get_mut(id))
                .and_then(Item::as_table_like_mut)
                .ok_or("unknown account")?;
            if !account.contains_key("models") {
                if clear {
                    return Ok(Vec::new());
                }
                let mut t = Table::new();
                t.set_implicit(true);
                account.insert("models", Item::Table(t));
            }
            let models = account
                .get_mut("models")
                .and_then(Item::as_table_like_mut)
                .ok_or("invalid models table")?;
            if !models.contains_key(model) {
                if clear {
                    return Ok(Vec::new());
                }
                models.insert(model, Item::Table(Table::new()));
            }
            let entry = models
                .get_mut(model)
                .and_then(Item::as_table_like_mut)
                .ok_or("invalid model table")?;
            set_toml_key(entry, key, Some(value.clone()));
            if entry.is_empty() {
                models.remove(model);
            }
            if models.is_empty() {
                account.remove("models");
            }
            Ok(Vec::new())
        })
    }

    /// Set or clear the manual price of `[accounts.<id>.models."<model>"]`
    /// (design §12.8): `Some((in, out))` writes both keys (USD per million
    /// tokens), `None` removes them so the model falls back to the
    /// catalogue price. Other keys and comments are kept. Fails on a
    /// negative or non-finite price; a partial price (only one side) is
    /// stored as written — routing uses a price only when both sides exist.
    ///
    /// `None` also removes `price_cache_in`; `Some` leaves the manual
    /// cache price alone (see [`Self::set_model_prices`]).
    pub fn set_model_price(
        home: &Path,
        id: &str,
        model: &str,
        price: Option<(f32, f32)>,
    ) -> Result<(), String> {
        let cache = price.is_none().then_some(None);
        Self::write_model_prices(home, id, model, price, cache)
    }

    /// [`Self::set_model_price`] with the cached-input price: `Some((in,
    /// out, cache))` writes all three (`cache = None` removes
    /// `price_cache_in`), `None` clears all three.
    pub fn set_model_prices(
        home: &Path,
        id: &str,
        model: &str,
        price: Option<(f32, f32, Option<f32>)>,
    ) -> Result<(), String> {
        Self::write_model_prices(
            home,
            id,
            model,
            price.map(|(i, o, _)| (i, o)),
            Some(price.and_then(|(_, _, c)| c)),
        )
    }

    /// `cache`: `None` = leave `price_cache_in` untouched, `Some(v)` = set
    /// (or remove, for `Some(None)`) it.
    fn write_model_prices(
        home: &Path,
        id: &str,
        model: &str,
        price: Option<(f32, f32)>,
        cache: Option<Option<f32>>,
    ) -> Result<(), String> {
        use toml_edit::{Item, Table, Value};
        validate_id(id)?;
        if model.trim().is_empty() || model.chars().any(char::is_control) {
            return Err("expected a model id".into());
        }
        let bad = |v: f32| !v.is_finite() || v < 0.0;
        if price.is_some_and(|(pin, pout)| bad(pin) || bad(pout))
            || cache.flatten().is_some_and(bad)
        {
            return Err("invalid price: expected USD per million tokens >= 0".into());
        }
        let writes = price.is_some() || cache.flatten().is_some();
        Self::edit_in(home, |doc| {
            let account = doc
                .get_mut("accounts")
                .and_then(Item::as_table_like_mut)
                .and_then(|t| t.get_mut(id))
                .and_then(Item::as_table_like_mut)
                .ok_or("unknown account")?;
            if !account.contains_key("models") {
                if !writes {
                    return Ok(Vec::new());
                }
                let mut t = Table::new();
                t.set_implicit(true);
                account.insert("models", Item::Table(t));
            }
            let models = account
                .get_mut("models")
                .and_then(Item::as_table_like_mut)
                .ok_or("invalid models table")?;
            if !models.contains_key(model) {
                if !writes {
                    return Ok(Vec::new());
                }
                models.insert(model, Item::Table(Table::new()));
            }
            let entry = models
                .get_mut(model)
                .and_then(Item::as_table_like_mut)
                .ok_or("invalid model table")?;
            // A rounded f64 keeps the TOML readable (`2.5`, not `2.4999…`).
            let value = |v: f32| Value::from((f64::from(v) * 1000.0).round() / 1000.0);
            set_toml_key(entry, "price_in", Some(price.map(|(pin, _)| value(pin))));
            set_toml_key(entry, "price_out", Some(price.map(|(_, pout)| value(pout))));
            if let Some(c) = cache {
                set_toml_key(entry, "price_cache_in", Some(c.map(value)));
            }
            if entry.is_empty() {
                models.remove(model);
            }
            if models.is_empty() {
                account.remove("models");
            }
            Ok(Vec::new())
        })
    }

    fn edit_in(
        home: &Path,
        edit: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<Vec<PathBuf>, String>,
    ) -> Result<(), String> {
        crate::profile::create_private_dir(home).map_err(|_| "cannot create nanopi home")?;
        use crate::migration::EditFail;
        // Key files the edit wrote; removed again if the publish fails.
        let key_files = std::cell::RefCell::new(Vec::<PathBuf>::new());
        let result = crate::migration::edit_toml_locked(
            home,
            &home.join(FILE_NAME),
            crate::migration::EditPolicy {
                backup: true,
                skip_unchanged: false,
            },
            |step| {
                match step {
                    EditFail::Lock => "cannot lock accounts.toml",
                    EditFail::Inspect => "cannot inspect accounts.toml",
                    EditFail::NotRegular => "accounts.toml must be a regular file, not a symlink",
                    EditFail::Read(_) => "cannot read accounts.toml",
                    EditFail::Parse => "invalid accounts.toml",
                    EditFail::Backup => "cannot back up accounts.toml",
                    EditFail::Save => "cannot save accounts.toml",
                }
                .into()
            },
            |text, _| Self::parse_file(text).map(drop),
            |doc| {
                *key_files.borrow_mut() = edit(doc)?;
                Ok(())
            },
        );
        if result.is_err() {
            for path in key_files.into_inner() {
                let _ = std::fs::remove_file(path);
            }
        }
        result
    }

    /// Resolve an exact reference, never a pool pattern. Suitable for later
    /// worker launches *after* the caller applies routing/pool policy.
    pub fn resolve_model(
        &self,
        model: &ModelRef,
        default_account: &str,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<ResolvedEndpoint, String> {
        if model.is_wildcard() {
            return Err("expected an exact model, not account/*".into());
        }
        let id = model.account_or(default_account);
        self.resolve_named(id, model.model(), &env, StartupOverrides::default(), None)
    }

    fn resolve_named(
        &self,
        id: &str,
        model: &str,
        env: &impl Fn(&str) -> Option<String>,
        overrides: StartupOverrides,
        inline_think_tags: Option<bool>,
    ) -> Result<ResolvedEndpoint, String> {
        let account = self
            .accounts()
            .get(id)
            .ok_or_else(|| format!("unknown account `{id}`"))?;
        let changed_url = overrides
            .base_url
            .as_ref()
            .is_some_and(|u| u != &account.base_url);
        if changed_url && overrides.api_key.is_none() {
            return Err(
                "a base URL override for an account requires --api-key or OPENAI_API_KEY".into(),
            );
        }
        let overridden = overrides.any();
        let api_key = match overrides.api_key {
            Some(k) => k,
            None => account
                .resolve_key(&self.home, env)
                .map_err(|e| format!("account `{id}`: {e}"))?,
        };
        Ok(ResolvedEndpoint {
            account_id: if overridden {
                CLI_ACCOUNT.into()
            } else {
                id.into()
            },
            model: overrides.model.unwrap_or_else(|| model.to_owned()),
            base_url: overrides
                .base_url
                .unwrap_or_else(|| account.base_url.clone()),
            api_key,
            api_kind: overrides
                .api_kind
                .or_else(|| (!changed_url).then(|| account.api_kind.clone()).flatten()),
            provider: (!changed_url).then(|| account.vendor.clone()).flatten(),
            inline_think_tags,
            legacy_inline_key: false,
        })
    }

    /// Config resolution common to startup and `/profile use`. Pass no
    /// overrides for profile-first semantics. Top-level configs always use
    /// an implicit account, without imposing new credential restrictions.
    pub fn resolve_profile(
        &self,
        profile: &str,
        cfg: &Config,
        env: impl Fn(&str) -> Option<String>,
        overrides: StartupOverrides,
    ) -> Result<ResolvedEndpoint, String> {
        if let Some(model) = cfg.named_model() {
            if model.is_wildcard() {
                return Err("orchestrator.model cannot be a wildcard".into());
            }
            return self.resolve_named(
                model.account().unwrap(),
                model.model(),
                &env,
                overrides,
                cfg.inline_think_tags,
            );
        }
        if let Some(model) = cfg
            .orchestrator
            .as_ref()
            .filter(|o| !o.legacy_compat)
            .and_then(|o| o.model.as_ref())
        {
            let mut legacy = cfg.clone();
            legacy.model = Some(model.model().to_owned());
            return Self::resolve_legacy(profile, &legacy, env, overrides);
        }

        Self::resolve_legacy(profile, cfg, env, overrides)
    }

    pub(crate) fn resolve_legacy(
        profile: &str,
        cfg: &Config,
        env: impl Fn(&str) -> Option<String>,
        overrides: StartupOverrides,
    ) -> Result<ResolvedEndpoint, String> {
        let overridden = overrides.any();
        let model = overrides
            .model
            .or_else(|| cfg.model.clone())
            .or_else(|| env("OPENAI_MODEL"))
            .ok_or("the profile sets no `model` (and OPENAI_MODEL is unset)")?;
        let base_url = overrides
            .base_url
            .or_else(|| cfg.base_url.clone())
            .or_else(|| env("OPENAI_BASE_URL"))
            .unwrap_or_else(|| OPENAI_URL.into());
        let mut legacy_inline_key = false;
        let api_key = match (overrides.api_key, &cfg.api_key, &cfg.api_key_file) {
            (Some(k), _, _) => k,
            (None, Some(k), _) => {
                legacy_inline_key = true;
                k.clone()
            }
            (None, None, Some(p)) => {
                let path = crate::paths::expand_home(&p.to_string_lossy());
                std::fs::read_to_string(&path)
                    .map(|s| s.trim().to_owned())
                    .map_err(|e| format!("cannot read api_key_file {}: {e}", path.display()))?
            }
            _ => env("OPENAI_API_KEY").ok_or(
                "the profile sets no `api_key` / `api_key_file` (and OPENAI_API_KEY is unset)",
            )?,
        };
        Ok(ResolvedEndpoint {
            account_id: if overridden {
                CLI_ACCOUNT.into()
            } else {
                format!("@{profile}")
            },
            model,
            base_url,
            api_key,
            api_kind: overrides.api_kind.or_else(|| cfg.api_kind.clone()),
            provider: cfg.provider.clone(),
            inline_think_tags: cfg.inline_think_tags,
            legacy_inline_key,
        })
    }
}

#[derive(Clone, Default)]
pub struct StartupOverrides {
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api_kind: Option<String>,
}

impl StartupOverrides {
    fn any(&self) -> bool {
        self.model.is_some()
            || self.base_url.is_some()
            || self.api_key.is_some()
            || self.api_kind.is_some()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedEndpoint {
    pub account_id: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub api_kind: Option<String>,
    pub provider: Option<String>,
    pub inline_think_tags: Option<bool>,
    pub legacy_inline_key: bool,
}

impl fmt::Debug for ResolvedEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedEndpoint")
            .field("account_id", &self.account_id)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl ResolvedEndpoint {
    pub fn vendor(&self) -> Box<dyn crate::vendor::Vendor> {
        crate::vendor::pick_vendor(self.provider.as_deref(), Some(&self.base_url), &self.model)
    }

    pub fn effective_kind(&self) -> ApiKind {
        provider::effective_kind(
            ApiKind::from_config_opt(self.api_kind.as_deref()),
            Some(self.vendor().as_ref()),
            &self.base_url,
        )
    }
}

#[cfg(test)]
mod tests;
