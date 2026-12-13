//! Account-scoped model availability. A cache hit proves only that a list
//! endpoint returned an ID, not that the model is usable for agent work.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::account::{validate_id, Account, AccountStore, ModelRef};
use crate::models::{self, Tags};
use crate::provider::{self, ApiKind};
use crate::vendor::{pick_vendor, Vendor};

pub const DEFAULT_TTL_HOURS: u64 = 24;
const MAX_BODY: usize = 8 * 1024 * 1024;
const MAX_PAGES: usize = 32;
const MAX_MODELS: usize = 20_000;
const RETRY_SECONDS: u64 = 300;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListedModel {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    /// Provider-declared purpose (LiteLLM `mode`, Together `type`,
    /// OpenRouter `architecture.output_modalities`), when the listing
    /// carries one. Preferred over the name heuristic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<models::ModelKind>,
}

impl ListedModel {
    /// Provider metadata first, then [`models::capability`] by name. Some
    /// gateways label tts/audio/search models `chat`, so a name that is
    /// unmistakably non-chat overrides a provider `Chat`; a provider
    /// non-chat label always wins.
    pub fn kind(&self) -> models::ModelKind {
        use models::ModelKind as K;
        let by_name = || models::capability(&self.id);
        match self.kind {
            None => by_name(),
            Some(K::Chat) => match by_name() {
                k @ (K::Audio | K::Image | K::Video | K::ThreeD | K::Search) => k,
                _ => K::Chat,
            },
            Some(k) => k,
        }
    }

    pub fn is_chat(&self) -> bool {
        self.kind() == models::ModelKind::Chat
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Api,
    Cache,
    Catalogue,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Cache => "cache",
            Self::Catalogue => "catalogue",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModelList {
    pub account: String,
    pub vendor: String,
    pub source: Source,
    /// UTC Unix seconds of the last successful API listing, if any.
    pub fetched_at: Option<u64>,
    pub stale: bool,
    pub models: Vec<ListedModel>,
    /// Sanitized diagnostic; never contains URLs, headers or response bodies.
    pub diagnostic: Option<String>,
}

impl ModelList {
    /// Prefix-match catalogue metadata, including for gateway accounts serving
    /// multiple vendors. Exact upstream IDs remain separate from metadata.
    pub fn metadata(&self, model: &ListedModel) -> Tags {
        models::lookup(&model.id).map_or(Tags::EMPTY, |m| m.metadata)
    }

    /// Unannotated IDs should only enter automatic routing if explicitly
    /// selected by policy. This does not replace pool/project validation.
    pub fn is_annotated(&self, model: &ListedModel) -> bool {
        self.metadata(model) != Tags::EMPTY
    }

    pub fn context_window(&self, model: &ListedModel) -> Option<u32> {
        models::context_window(&model.id).or(model.context_window)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Cache {
    scope: u64,
    #[serde(default)]
    fetched_at: Option<u64>,
    last_attempt: u64,
    #[serde(default)]
    down: bool,
    #[serde(default)]
    ids: Vec<ListedModel>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn cache_path(home: &Path, id: &str) -> Result<PathBuf, String> {
    validate_id(id)?;
    Ok(home.join("cache/models").join(format!("{id}.json")))
}

fn scope(account: &Account) -> u64 {
    // Scope cached availability to the endpoint and credential *locator*.
    // Never hash or persist credential values. Ordinary rotation at the
    // same locator is picked up at the next TTL/manual refresh.
    let mut hasher = DefaultHasher::new();
    (
        1u8,
        &account.base_url,
        &account.vendor,
        &account.api_kind,
        &account.discovery,
        &account.key_env,
        &account.key_file,
        &account.keychain_service,
    )
        .hash(&mut hasher);
    hasher.finish()
}

fn read_cache(home: &Path, id: &str, account: &Account) -> Option<Cache> {
    use std::io::Read;
    let mut body = Vec::new();
    let path = cache_path(home, id).ok()?;
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    std::fs::File::open(path)
        .ok()?
        .take(MAX_BODY as u64 + 1)
        .read_to_end(&mut body)
        .ok()?;
    if body.len() > MAX_BODY {
        return None;
    }
    let cache: Cache = serde_json::from_slice(&body).ok()?;
    (cache.scope == scope(account)).then_some(cache)
}

fn write_cache(home: &Path, id: &str, cache: &Cache) -> std::io::Result<()> {
    let path = cache_path(home, id).map_err(std::io::Error::other)?;
    std::fs::create_dir_all(path.parent().unwrap())?;
    let body = serde_json::to_vec(cache)?;
    if body.len() > MAX_BODY {
        return Err(std::io::Error::other("model cache too large"));
    }
    crate::util::fsx::atomic_write_private(&path, &body)
}

fn fresh(cache: &Cache, account: &Account, at: u64) -> bool {
    let ttl = account
        .discovery_ttl_hours
        .unwrap_or(DEFAULT_TTL_HOURS)
        .saturating_mul(3600);
    cache.fetched_at.is_some_and(|t| t <= at && at - t < ttl)
}

pub(crate) fn resolve_vendor(account: &Account) -> Box<dyn Vendor> {
    let base = Url::parse(&account.base_url).ok();
    let infer_openai = base.as_ref().and_then(Url::host_str) == Some("api.openai.com");
    let vendor = account.vendor.as_deref().or(infer_openai.then_some("openai"));
    vendor.and_then(crate::vendor::named_vendor)
        .unwrap_or_else(|| pick_vendor(None, Some(&account.base_url), ""))
}

pub(crate) fn vendor_id(account: &Account) -> String {
    let resolved = resolve_vendor(account);
    if resolved.id() == "fallback" {
        account
            .vendor
            .as_deref()
            .unwrap_or(resolved.id())
            .to_owned()
    } else {
        resolved.id().to_owned()
    }
}

fn list_from_cache(id: &str, account: &Account, cache: Option<Cache>) -> ModelList {
    let vendor = vendor_id(account);
    let stale = cache
        .as_ref()
        .is_some_and(|c| c.fetched_at.is_some() && !fresh(c, account, now()));
    let diagnostic = cache
        .as_ref()
        .and_then(|c| c.down.then(|| "last model discovery failed".into()));
    let (source, fetched_at, models) = match cache {
        Some(c) if c.fetched_at.is_some() => (Source::Cache, c.fetched_at, c.ids),
        _ => (
            Source::Catalogue,
            None,
            models::models_for_vendor(&vendor)
                .into_iter()
                .map(|m| ListedModel {
                    id: m.id.to_owned(),
                    display_name: None,
                    context_window: Some(m.context_window),
                    kind: None,
                })
                .collect(),
        ),
    };
    ModelList {
        account: id.into(),
        vendor,
        source,
        fetched_at,
        stale,
        models,
        diagnostic,
    }
}

/// Read one account's last successful list (even if stale), or its catalogue
/// fallback, without resolving credentials or issuing network requests.
pub fn snapshot(home: &Path, id: &str, account: &Account) -> ModelList {
    list_from_cache(id, account, read_cache(home, id, account))
}

fn sanitized_text(value: Option<&Value>) -> Option<&str> {
    value?
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control))
}

fn parse_rows(
    body: &Value,
    collection: &str,
    id_key: &str,
) -> Result<Vec<ListedModel>, &'static str> {
    let rows = body
        .get(collection)
        .and_then(Value::as_array)
        .ok_or("invalid model-list shape")?;
    let models: Vec<_> = rows
        .iter()
        .filter_map(|entry| {
            let id = sanitized_text(entry.get(id_key))?;
            if id == "*" || id.chars().any(char::is_whitespace) {
                return None;
            }
            Some(ListedModel {
                id: id.to_owned(),
                display_name: sanitized_text(entry.get("display_name")).map(str::to_owned),
                context_window: ["context_length", "max_model_len"]
                    .iter()
                    .find_map(|field| {
                        u32::try_from(entry.get(field)?.as_u64()?)
                            .ok()
                            .filter(|v| *v > 0)
                    }),
                kind: listed_kind(entry),
            })
        })
        .collect();
    if models.is_empty() && !rows.is_empty() {
        return Err("no valid model IDs in response");
    }
    Ok(models)
}

/// Optional purpose metadata some OpenAI-compatible listings include.
fn listed_kind(entry: &Value) -> Option<models::ModelKind> {
    let mode = ["mode", "type"]
        .iter()
        .find_map(|k| sanitized_text(entry.get(*k)))
        .or_else(|| sanitized_text(entry.get("model_info").and_then(|i| i.get("mode"))));
    let outputs: Option<Vec<String>> = entry
        .get("architecture")
        .and_then(|a| a.get("output_modalities"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| sanitized_text(Some(v)).map(str::to_owned)).collect());
    models::ModelKind::from_metadata(mode, outputs.as_deref())
}

pub fn parse_models(_kind: ApiKind, body: &Value) -> Result<Vec<ListedModel>, &'static str> {
    parse_rows(body, "data", "id")
}

pub(crate) fn surface_url(base: &Url, suffix: &str) -> Result<Url, &'static str> {
    // Construct only a path on this origin. Never accept redirect targets
    // or a URL/cursor from a provider as the next request destination.
    if !suffix.starts_with('/') {
        return Err("invalid model-list path");
    }
    let mut url = base.clone();
    let path = base.path().trim_end_matches('/');
    let path = if suffix.starts_with("/v1/") {
        path.strip_suffix("/v1").unwrap_or(path)
    } else {
        path
    };
    url.set_path(&format!("{path}{suffix}"));
    url.set_fragment(None);
    Ok(url)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Surface {
    Standard(ApiKind),
    Ollama,
}

async fn fetch_surface(
    client: &reqwest::Client,
    vendor: &dyn Vendor,
    url: &Url,
    surface: Surface,
    key: &str,
) -> Result<Vec<ListedModel>, String> {
    let mut all = BTreeMap::new();
    let mut after = None::<String>;
    let mut cursors = BTreeSet::new();
    for _ in 0..MAX_PAGES {
        let mut request = client.get(url.clone());
        if surface == Surface::Standard(ApiKind::Anthropic) {
            request = request
                .header("x-api-key", key)
                .header("anthropic-version", "2023-06-01")
                .query(&[("limit", "1000")]);
            if let Some(cursor) = &after {
                request = request.query(&[("after_id", cursor)]);
            }
        } else if !key.is_empty() {
            request = request.bearer_auth(key);
        }
        let mut response = request
            .send()
            .await
            .map_err(|_| "model-list request failed")?;
        if !response.status().is_success() {
            return Err(format!("model list HTTP {}", response.status().as_u16()));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "cannot read model-list response")?
        {
            if bytes.len() + chunk.len() > MAX_BODY {
                return Err("model list too large".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        let json: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid model-list JSON")?;
        let page = match surface {
            Surface::Standard(kind) => vendor.parse_models(kind, &json)?,
            Surface::Ollama => parse_rows(&json, "models", "name")?,
        };
        for mut model in page {
            // A broken or malicious gateway may reflect request credentials.
            if !key.is_empty() && model.id.contains(key) {
                continue;
            }
            if !key.is_empty() && model.display_name.as_ref().is_some_and(|s| s.contains(key)) {
                model.display_name = None;
            }
            all.insert(model.id.clone(), model);
            if all.len() > MAX_MODELS {
                return Err("too many models in response".into());
            }
        }
        if surface != Surface::Standard(ApiKind::Anthropic) || json["has_more"] != true {
            return Ok(all.into_values().collect());
        }
        // Anthropic responses call the next cursor `last_id`; also support
        // gateways which echo it as `after_id`.
        let cursor = sanitized_text(json.get("last_id"))
            .or_else(|| sanitized_text(json.get("after_id")))
            .ok_or("missing Anthropic model-list cursor")?;
        if !cursors.insert(cursor.to_owned()) {
            return Err("repeated Anthropic model-list cursor".into());
        }
        after = Some(cursor.to_owned());
    }
    Err("too many model-list pages".into())
}

async fn fetch(account: &Account, key: &str) -> Result<Vec<ListedModel>, String> {
    let vendor = resolve_vendor(account);
    let base = Url::parse(&account.base_url).map_err(|_| "invalid model-list base URL")?;
    let kind = provider::effective_kind(
        ApiKind::from_config_opt(account.discovery.as_deref().or(account.api_kind.as_deref())),
        Some(vendor.as_ref()),
        &account.base_url,
    );
    let mut paths = Vec::new();
    if let Some(path) = vendor.list_models_path(kind) {
        paths.push((surface_url(&base, path)?, Surface::Standard(kind)));
    }
    if vendor.dual_surface() {
        let mut url = base.clone();
        url.set_path("/v1/models");
        url.set_fragment(None);
        let alternative = (url, Surface::Standard(ApiKind::Openai));
        if !paths.contains(&alternative) {
            paths.push(alternative);
        }
    }
    if account
        .vendor
        .as_deref()
        .is_some_and(|v| v.eq_ignore_ascii_case("ollama"))
        || base.port() == Some(11434)
    {
        let mut url = base.clone();
        url.set_path("/api/tags");
        url.set_fragment(None);
        paths.push((url, Surface::Ollama));
    }
    let client = crate::net::client_builder()
        .timeout(Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "cannot build model-list client")?;
    let mut errors = Vec::new();
    for (url, surface) in paths {
        match tokio::time::timeout(
            Duration::from_secs(12),
            fetch_surface(&client, vendor.as_ref(), &url, surface, key),
        )
        .await
        {
            Ok(Ok(models)) => return Ok(models),
            Ok(Err(e)) => errors.push(e),
            Err(_) => errors.push("model discovery timed out".into()),
        }
    }
    if errors.is_empty() {
        Err("vendor has no model-list endpoint".into())
    } else {
        Err(errors.join("; "))
    }
}

/// Refresh one account, falling back to stale cache or catalogue on failure.
/// `force` bypasses both TTL and the short background retry cooldown.
pub async fn refresh(home: &Path, id: &str, account: &Account, force: bool) -> ModelList {
    let mut cache = read_cache(home, id, account);
    let at = now();
    if !force
        && cache.as_ref().is_some_and(|c| {
            if c.down {
                c.last_attempt <= at && at - c.last_attempt < RETRY_SECONDS
            } else {
                fresh(c, account, at)
            }
        })
    {
        return list_from_cache(id, account, cache);
    }
    let result = match account.validate().and_then(|()| validate_id(id)) {
        Ok(()) => {
            let (credential_account, home) = (account.clone(), home.to_owned());
            match tokio::task::spawn_blocking(move || {
                credential_account.resolve_key(&home, &|k| std::env::var(k).ok())
            })
            .await
            {
                Ok(Ok(key)) => fetch(account, &key).await,
                _ => Err("cannot resolve account credentials".into()),
            }
        }
        Err(_) => Err("invalid account configuration".into()),
    };
    let was_success = result.is_ok();
    let record = cache.get_or_insert_with(|| Cache {
        scope: scope(account),
        fetched_at: None,
        last_attempt: at,
        down: false,
        ids: vec![],
    });
    record.last_attempt = now();
    record.down = !was_success;
    let mut diagnostic = match result {
        Ok(models) => {
            record.ids = models;
            record.fetched_at = Some(record.last_attempt);
            None
        }
        Err(e) => Some(e),
    };
    if write_cache(home, id, record).is_err() {
        diagnostic = Some(match diagnostic {
            Some(e) => format!("{e}; cannot write model cache"),
            None => "cannot write model cache".into(),
        });
    }
    let mut list = list_from_cache(id, account, cache);
    if was_success {
        list.source = Source::Api;
        list.stale = false;
    }
    list.diagnostic = diagnostic;
    list
}

/// Refresh selected or all accounts concurrently, with bounded fan-out.
pub async fn refresh_accounts(
    home: &Path,
    store: &AccountStore,
    id: Option<&str>,
    force: bool,
) -> Result<Vec<ModelList>, String> {
    if id.is_some_and(|id| !store.accounts().contains_key(id)) {
        return Err("unknown account".into());
    }
    let accounts: Vec<_> = store
        .accounts()
        .iter()
        .filter(|(name, _)| id.is_none_or(|id| *name == id))
        .map(|(id, account)| (id.clone(), account.clone()))
        .collect();
    let mut lists = stream::iter(accounts)
        .map(|(id, account)| async move { refresh(home, &id, &account, force).await })
        .buffer_unordered(4)
        .collect::<Vec<_>>()
        .await;
    lists.sort_by(|a, b| a.account.cmp(&b.account));
    Ok(lists)
}

/// Interactive startup does not wait for provider IO or load keys on its
/// main task. Automation uses explicit `models --refresh` instead.
pub fn spawn_refresh(home: PathBuf, store: AccountStore) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Ok(lists) = refresh_accounts(&home, &store, None, false).await {
            for list in lists {
                if let Some(note) = list
                    .diagnostic
                    .filter(|e| e != "last model discovery failed")
                {
                    crate::note!("nanopi: {} model discovery: {note}", list.account);
                }
            }
        }
    })
}

pub fn snapshots(
    home: &Path,
    store: &AccountStore,
    id: Option<&str>,
) -> Result<Vec<ModelList>, String> {
    if id.is_some_and(|id| !store.accounts().contains_key(id)) {
        return Err("unknown account".into());
    }
    Ok(store
        .accounts()
        .iter()
        .filter(|(name, _)| id.is_none_or(|id| *name == id))
        .map(|(id, account)| snapshot(home, id, account))
        .collect())
}

/// Exact qualified references for the picker; providers may return qualified
/// IDs themselves (e.g. `gateway/org/model`).
pub fn model_ref(account: &str, model: &str) -> Option<ModelRef> {
    format!("{account}/{model}")
        .parse::<ModelRef>()
        .ok()
        .filter(|r| !r.is_wildcard())
}

/// Test hook: record `ids` as a fresh API listing for account `id`.
#[cfg(test)]
pub(crate) fn seed_cache(home: &Path, id: &str, account: &Account, ids: &[&str]) {
    let cache = Cache {
        scope: scope(account),
        fetched_at: Some(now()),
        last_attempt: now(),
        down: false,
        ids: ids
            .iter()
            .map(|m| ListedModel { id: (*m).into(), display_name: None, context_window: None, kind: None })
            .collect(),
    };
    write_cache(home, id, &cache).unwrap();
}

#[cfg(test)]
mod kind_tests {
    use super::*;

    #[test]
    fn listing_metadata_is_parsed_and_preferred() {
        let body = serde_json::json!({"data": [
            {"id": "my-voice", "mode": "audio_speech"},
            {"id": "tts-but-chat", "model_info": {"mode": "chat"}},
            {"id": "my-house-llm", "model_info": {"mode": "chat"}},
            {"id": "ft:gpt-4o-mini:org::x", "mode": "chat"},
            {"id": "openai/gpt-5-search-api", "mode": "chat"},
            {"id": "openai/gpt-audio", "architecture": {"output_modalities": ["text", "audio"]}},
            {"id": "hy-vision-2.0-instruct", "mode": "image"},
            {"id": "or/pic", "architecture": {"output_modalities": ["image"]}},
            {"id": "claude-x", "type": "model"},
            {"id": "gpt-image-1"},
        ]});
        let rows = parse_models(ApiKind::Openai, &body).unwrap();
        let chat: Vec<_> = rows.iter().filter(|m| m.is_chat()).map(|m| m.id.as_str()).collect();
        // Name-level non-chat overrides a provider `chat`; Completion (`ft:`)
        // does not; provider non-chat beats a chat-looking name.
        assert_eq!(chat, ["my-house-llm", "ft:gpt-4o-mini:org::x", "claude-x"]);
        assert_eq!(rows[1].kind(), models::ModelKind::Audio);
        assert_eq!(rows[4].kind(), models::ModelKind::Search);
        assert_eq!(rows[6].kind(), models::ModelKind::Image);
        assert_eq!(rows[0].kind, Some(models::ModelKind::Audio));
        // Old caches without the field still deserialize.
        let old: ListedModel = serde_json::from_str(r#"{"id":"gpt-5"}"#).unwrap();
        assert_eq!(old.kind, None);
    }
}
