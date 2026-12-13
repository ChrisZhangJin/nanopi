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
#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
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
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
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
}

impl ModelSettings {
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
        self.is_enabled() && self.token_limit() == 0 && self.period() == "month"
    }
    fn validate(&self) -> Result<(), String> {
        if !BALANCE_PERIODS.contains(&self.period()) {
            return Err("invalid period: expected day, week, month or total".into());
        }
        Ok(())
    }
}

/// Balance providers with an official endpoint, plus `usage` (local
/// token/request accounting against configured limits).
pub const BALANCE_PROVIDERS: &[&str] =
    &["deepseek", "moonshot", "siliconflow", "openrouter", "litellm", "usage"];
pub const BALANCE_PERIODS: &[&str] = &["day", "week", "month", "total"];

/// `[accounts.<id>.balance]`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BalanceConfig {
    /// deepseek | moonshot | siliconflow | openrouter | litellm | usage;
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
                return Err(format!("invalid balance.provider: expected one of {}", BALANCE_PROVIDERS.join(", ")));
            }
        }
        if self.provider.as_deref() == Some("usage") && self.limit_tokens.is_none() && self.limit_requests.is_none() {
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
pub fn infer_balance_provider(base_url: &str) -> Option<&'static str> {
    let host = url::Url::parse(base_url).ok()?.host_str()?.to_ascii_lowercase();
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
fn set_toml_key(table: &mut dyn toml_edit::TableLike, key: &str, value: Option<Option<toml_edit::Value>>) {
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
    AccountStore::load_in(home).ok()?.accounts().get(account_id)?.prompt_cache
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
            settings.validate().map_err(|e| format!("models.\"{model}\": {e}"))?;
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
            return Err("a new endpoint origin requires a new key or a different credential locator".into());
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
                    if key.trim().is_empty() || key.len() > 64 * 1024 || key.chars().any(char::is_control) {
                        return Err("enter a nonempty key without control characters (maximum 64 KiB)".into());
                    }
                    account.key_file = Some("accounts/new.key".into()); // replaced under the save lock
                    KeySource::File
                }
                CredentialEdit::Env(name) => {
                    if name.is_empty() || !name.bytes().enumerate().all(|(i, c)| c.is_ascii_alphabetic() || c == b'_' || (i > 0 && c.is_ascii_digit())) {
                        return Err("invalid environment variable name".into());
                    }
                    account.key_env = Some(name.clone());
                    KeySource::Env
                }
                CredentialEdit::Keychain(service) => {
                    if service.chars().any(char::is_control) { return Err("invalid Keychain service name".into()); }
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
        crate::migration::publish(path, key, false).map_err(|_| "cannot save private key file".into())
    }

    /// Save a new wizard-created account, without creating or changing a profile.
    pub fn add_in(home: &Path, id: &str, mut account: Account, key: &str) -> Result<(), String> {
        validate_id(id)?;
        account.key_file = Some(format!("accounts/{id}.key").into());
        account.key_source = Some(KeySource::File);
        account.validate()?;
        Self::edit_in(home, |doc| {
            use toml_edit::{Item, Table, Value};
            if !doc.contains_key("accounts") { doc["accounts"] = Item::Table(Table::new()); }
            let inline = doc["accounts"].is_inline_table();
            let accounts = doc["accounts"].as_table_like_mut().ok_or("invalid accounts table")?;
            if accounts.contains_key(id) { return Err("account already exists".into()); }
            let dir = home.join("accounts");
            // A unique file avoids overwriting credentials retained after remove.
            let path = dir.join(format!("{id}-{}.key", crate::util::uuid::v7()));
            account.key_file = Some(Path::new("accounts").join(path.file_name().unwrap()));
            let entry = toml_edit::ser::to_document(&account).map_err(|_| "cannot serialize account")?.into_table();
            let entry = if inline || accounts.is_dotted() {
                Item::Value(Value::InlineTable(entry.into_inline_table()))
            } else { Item::Table(entry) };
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
            if !doc.contains_key("accounts") { doc["accounts"] = Item::Table(Table::new()); }
            let inline = doc["accounts"].is_inline_table();
            let accounts = doc["accounts"].as_table_like_mut().ok_or("invalid accounts table")?;
            let mut created = Vec::new();
            let result = (|| {
                for (id, mut account, key) in entries {
                    validate_id(&id)?;
                    let replacing = replace.contains(&id);
                    if accounts.contains_key(&id) != replacing {
                        return Err(if replacing { format!("account `{id}` no longer exists") } else { format!("account `{id}` already exists") });
                    }
                    let was_inline = accounts.get(&id).is_some_and(Item::is_inline_table);
                    if let Some(key) = &key {
                        let path = home.join("accounts").join(format!("{id}-{}.key", crate::util::uuid::v7()));
                        account.key = None;
                        account.key_env = None;
                        account.keychain_service = None;
                        account.key_file = Some(Path::new("accounts").join(path.file_name().unwrap()));
                        account.key_source = Some(KeySource::File);
                        account.validate().map_err(|e| format!("account `{id}`: {e}"))?;
                        Self::publish_key(&path, key)?;
                        created.push(path);
                    } else {
                        account.validate().map_err(|e| format!("account `{id}`: {e}"))?;
                    }
                    let entry = toml_edit::ser::to_document(&account).map_err(|_| "cannot serialize account")?.into_table();
                    let entry = if inline || accounts.is_dotted() || was_inline {
                        Item::Value(Value::InlineTable(entry.into_inline_table()))
                    } else { Item::Table(entry) };
                    accounts.insert(&id, entry);
                }
                Ok(())
            })();
            if let Err(e) = result {
                for path in &created { let _ = std::fs::remove_file(path); }
                return Err(e);
            }
            written = created.clone();
            Ok(created)
        })?;
        Ok(written)
    }

    /// Replace an existing definition under the same global lock as add/remove.
    /// The baseline prevents overwriting edits made while the wizard was open.
    pub(crate) fn update_in(home: &Path, id: &str, baseline: &Account, edit: AccountEdit) -> Result<bool, String> {
        validate_id(id)?;
        let mut account = edit.apply(baseline)?;
        let new_key = match edit.credential { CredentialEdit::NewFile(key) => Some(key), _ => None };
        if new_key.is_none() && account == *baseline { return Ok(false); }
        Self::edit_in(home, |doc| {
            use toml_edit::{Item, Value};
            let locked = Self::parse_file(&doc.to_string())?;
            let current = locked.accounts.get(id).ok_or("unknown account")?;
            if current != baseline { return Err("account changed while the wizard was open; reopen it and retry".into()); }
            let inline = doc["accounts"].is_inline_table();
            let accounts = doc["accounts"].as_table_like_mut().ok_or("invalid accounts table")?;
            let key_path = if new_key.is_some() {
                let relative = Path::new("accounts").join(format!("{id}-{}.key", crate::util::uuid::v7()));
                account.key_file = Some(relative.clone());
                Some(home.join(relative))
            } else { None };
            account.validate()?;
            let entry = toml_edit::ser::to_document(&account).map_err(|_| "cannot serialize account")?.into_table();
            let entry = if inline || accounts.is_dotted() || accounts.get(id).is_some_and(Item::is_inline_table) {
                Item::Value(Value::InlineTable(entry.into_inline_table()))
            } else { Item::Table(entry) };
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
            doc.get_mut("accounts").and_then(|item| item.as_table_like_mut())
                .and_then(|table| table.remove(id)).ok_or("unknown account")?;
            if let Ok(path) = crate::discovery::cache_path(home, id) { let _ = std::fs::remove_file(path); }
            Ok(Vec::new())
        })
    }

    /// Globally enable or disable account `id` (every profile). `true`
    /// removes the key (the default); other keys and comments are kept.
    pub fn set_account_enabled(home: &Path, id: &str, enabled: bool) -> Result<(), String> {
        validate_id(id)?;
        Self::edit_in(home, |doc| {
            let account = doc.get_mut("accounts").and_then(toml_edit::Item::as_table_like_mut)
                .and_then(|t| t.get_mut(id)).ok_or("unknown account")?
                .as_table_like_mut().ok_or("invalid account table")?;
            set_toml_key(account, "enabled", Some((!enabled).then(|| toml_edit::Value::from(false))));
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
            let item = doc.get_mut("accounts").and_then(Item::as_table_like_mut)
                .and_then(|t| t.get_mut(id)).ok_or("unknown account")?;
            let new_table = |inline: bool| if inline {
                Item::Value(Value::InlineTable(InlineTable::new()))
            } else {
                Item::Table(Table::new())
            };
            let inline = item.is_inline_table();
            let account = item.as_table_like_mut().ok_or("invalid account table")?;
            if !account.contains_key("models") {
                let mut models = new_table(inline);
                if let Item::Table(t) = &mut models { t.set_implicit(true); }
                account.insert("models", models);
            }
            let models_item = account.get_mut("models").ok_or("invalid models table")?;
            let inline = models_item.is_inline_table();
            let models = models_item.as_table_like_mut().ok_or("invalid models table")?;
            if !models.contains_key(model) {
                models.insert(model, new_table(inline));
            }
            let entry = models.get_mut(model).and_then(Item::as_table_like_mut).ok_or("invalid model table")?;
            set_toml_key(entry, "enabled", enabled.map(|e| (!e).then(|| Value::from(false))));
            set_toml_key(entry, "token_limit", token_limit.map(|n| {
                (n > 0).then(|| Value::from(i64::try_from(n).unwrap_or(i64::MAX)))
            }));
            set_toml_key(entry, "period", period.map(|p| (!p.is_empty() && p != "month").then(|| Value::from(p))));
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
        let _lock = crate::migration::lock_accounts(home).map_err(|_| "cannot lock accounts.toml")?;
        let path = home.join(FILE_NAME);
        let original = match path.symlink_metadata() {
            Ok(meta) if meta.is_file() => Some(std::fs::read_to_string(&path).map_err(|_| "cannot read accounts.toml")?),
            Ok(_) => return Err("accounts.toml must be a regular file, not a symlink".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return Err("cannot inspect accounts.toml".into()),
        };
        let body = original.as_deref().unwrap_or("");
        Self::parse_file(body)?;
        let mut doc = body.parse::<toml_edit::DocumentMut>().map_err(|_| "invalid accounts.toml")?;
        let key_paths = edit(&mut doc)?;
        let result = (|| {
            let text = doc.to_string();
            Self::parse_file(&text)?;
            if let Some(body) = original {
                crate::migration::backup_preserving_existing(&path, &body).map_err(|_| "cannot back up accounts.toml")?;
            }
            crate::migration::publish(&path, &text, true).map_err(|_| "cannot save accounts.toml".into())
        })();
        if result.is_err() {
            for path in key_paths { let _ = std::fs::remove_file(path); }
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
mod tests {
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
        assert_eq!((b.period(), b.low(), b.limit_tokens), ("week", 0.1, Some(5000)));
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
            ("https://gw.example/v1", None),
            ("https://api.openai.com/v1", None),
        ] {
            assert_eq!(infer_balance_provider(url), p, "{url}");
            let a = Account { base_url: url.into(), ..Default::default() };
            assert_eq!(a.balance_provider(), p);
        }
        // Explicit provider wins over inference; serialisation omits an absent section.
        let a = Account {
            base_url: "https://api.deepseek.com".into(),
            balance: Some(BalanceConfig { provider: Some("litellm".into()), ..Default::default() }),
            ..Default::default()
        };
        assert_eq!(a.balance_provider(), Some("litellm"));
        assert!(!toml::to_string(&Account::default()).unwrap().contains("balance"));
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
                AccountStore::parse_file(&format!(
                    "[accounts.a]\nbase_url='http://localhost'\n{bad}"
                ))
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
        assert!(AccountStore::parse_file(&format!("{base}[accounts.a.models.m]\ntoken_limit = 0\n")).is_ok());
        let bad = AccountStore::parse_file(&format!("{base}[accounts.a.models.m]\nperiod = \"year\"\n")).err().unwrap();
        assert!(bad.contains("period"), "{bad}");
        assert!(AccountStore::parse_file(&format!("{base}[accounts.a.models.m]\nbogus = 1\n")).is_err());
        assert!(!toml::to_string(&Account::default()).unwrap().contains("models"));
    }

    #[test]
    fn set_account_enabled_edits_only_its_key() {
        let h = tempfile::tempdir().unwrap();
        let body = "# top comment\n[accounts.a]\nbase_url = \"https://a.example/v1\" # url note\nkey_env = \"A\"\n\n[accounts.b]\nbase_url = \"https://b.example/v1\"\nkey_env = \"B\"\n";
        std::fs::write(h.path().join(FILE_NAME), body).unwrap();
        AccountStore::set_account_enabled(h.path(), "a", false).unwrap();
        let text = std::fs::read_to_string(h.path().join(FILE_NAME)).unwrap();
        assert!(text.contains("# top comment") && text.contains("# url note") && text.contains("enabled = false"), "{text}");
        let s = AccountStore::load_in(h.path()).unwrap();
        assert!(!s.accounts()["a"].is_enabled() && s.accounts()["b"].is_enabled());
        AccountStore::set_account_enabled(h.path(), "a", true).unwrap();
        assert_eq!(std::fs::read_to_string(h.path().join(FILE_NAME)).unwrap(), body);
        assert!(AccountStore::set_account_enabled(h.path(), "zz", false).unwrap_err().contains("unknown"));
        // Inline account tables work too.
        std::fs::write(h.path().join(FILE_NAME), "accounts = { c = { base_url = \"https://c.example\", key_env = \"C\" } }\n").unwrap();
        AccountStore::set_account_enabled(h.path(), "c", false).unwrap();
        assert!(!AccountStore::load_in(h.path()).unwrap().accounts()["c"].is_enabled());
    }

    #[test]
    fn set_model_settings_edits_and_prunes_default_tables() {
        let h = tempfile::tempdir().unwrap();
        let body = "[accounts.glm]\nbase_url = \"https://g.example/v1\"\nkey_env = \"G\" # keep me\n";
        std::fs::write(h.path().join(FILE_NAME), body).unwrap();
        let m = "glm-5.3-flash";
        AccountStore::set_model_settings(h.path(), "glm", m, Some(false), Some(20_000_000), Some("week".into())).unwrap();
        let text = std::fs::read_to_string(h.path().join(FILE_NAME)).unwrap();
        assert!(text.contains("[accounts.glm.models.\"glm-5.3-flash\"]") && !text.contains("[accounts.glm.models]"), "{text}");
        assert!(text.contains("# keep me"), "{text}");
        let s = AccountStore::load_in(h.path()).unwrap();
        let ms = s.accounts()["glm"].model_settings(m).unwrap().clone();
        assert_eq!(ms, ModelSettings { enabled: Some(false), token_limit: Some(20_000_000), period: Some("week".into()) });
        // None leaves fields alone; defaults remove keys.
        AccountStore::set_model_settings(h.path(), "glm", m, Some(true), None, None).unwrap();
        let s = AccountStore::load_in(h.path()).unwrap();
        let ms = s.accounts()["glm"].model_settings(m).unwrap().clone();
        assert_eq!(ms, ModelSettings { enabled: None, token_limit: Some(20_000_000), period: Some("week".into()) });
        // All defaults: the model table (and the empty models table) disappear.
        AccountStore::set_model_settings(h.path(), "glm", m, None, Some(0), Some("month".into())).unwrap();
        assert_eq!(std::fs::read_to_string(h.path().join(FILE_NAME)).unwrap(), body);
        assert!(AccountStore::set_model_settings(h.path(), "glm", m, None, None, Some("year".into())).is_err());
        assert!(AccountStore::set_model_settings(h.path(), "nope", m, Some(false), None, None).is_err());
        assert_eq!(std::fs::read_to_string(h.path().join(FILE_NAME)).unwrap(), body);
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
}
