//! Shared account and model command output (CLI and TUI).
use std::path::Path;

use crate::account::{AccountStore, KeySource};
use crate::config::Config;
use crate::discovery::{self, ModelList};

pub fn account_lines(home: &Path, store: &AccountStore) -> Vec<String> {
    if store.accounts().is_empty() {
        return vec!["No accounts configured.".into()];
    }
    store
        .accounts()
        .iter()
        .map(|(id, account)| {
            let list = discovery::snapshot(home, id, account);
            let url = url::Url::parse(&account.base_url).ok();
            let host = url.as_ref().and_then(|u| u.host_str()).unwrap_or("?");
            let host = match url.as_ref().and_then(|u| u.port()) {
                Some(p) => format!("{host}:{p}"),
                None => host.to_owned(),
            };
            let key = match account.source() {
                Ok(KeySource::File) => "file",
                Ok(KeySource::Env) => "env",
                Ok(KeySource::Keychain) => "keychain",
                Ok(KeySource::Plain) => "local inline",
                Err(_) => "unknown",
            };
            // Preserve the compact CLI status tokens for existing consumers.
            let status = if list.diagnostic.is_some() {
                "down"
            } else if list.fetched_at.is_none() {
                "untested"
            } else if list.stale {
                "stale"
            } else {
                "ok"
            };
            let last = list
                .fetched_at
                .and_then(|t| chrono::DateTime::from_timestamp(t.try_into().ok()?, 0))
                .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
                .unwrap_or_else(|| "never".into());
            format!(
                "{id} · {} · {host} · {key} · {status} · {last} · {} models ({})",
                discovery::resolve_vendor(account).id(),
                list.models.len(),
                list.source.as_str()
            )
        })
        .collect()
}

/// Display only the origin, never userinfo, path, query or fragment.
pub(crate) fn visible_origin(base_url: &str) -> String {
    url::Url::parse(base_url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some())
        .map_or_else(
            || "unknown".into(),
            |url| url.origin().ascii_serialization(),
        )
}

pub(crate) fn credential_source(account: &crate::account::Account) -> &'static str {
    match account.source() {
        Ok(KeySource::File) => "private key file",
        Ok(KeySource::Env) => "environment variable",
        Ok(KeySource::Keychain) => "macOS Keychain",
        Ok(KeySource::Plain) => "local inline key",
        Err(_) => "unknown",
    }
}

pub(crate) struct AccountStatus {
    pub id: String,
    pub active: bool,
    pub endpoint: String,
    pub protocol: String,
    pub vendor: &'static str,
    pub credentials: &'static str,
    pub models: String,
    pub discovery: String,
    pub discovery_failed: bool,
    pub health: Vec<String>,
}

pub(crate) fn account_statuses(
    home: &Path,
    store: &AccountStore,
    id: Option<&str>,
    active: Option<&str>,
) -> Result<Vec<AccountStatus>, String> {
    if let Some(id) = id {
        crate::account::validate_id(id)?;
        if !store.accounts().contains_key(id) {
            return Err(format!("unknown account `{id}`"));
        }
    }
    Ok(store
        .accounts()
        .iter()
        .filter(|(key, _)| id.is_none_or(|id| id == key.as_str()))
        .map(|(id, account)| {
            use crate::provider::{effective_kind, ApiKind};
            let list = discovery::snapshot(home, id, account);
            let adapter = discovery::resolve_vendor(account);
            let configured = ApiKind::from_config_opt(account.api_kind.as_deref());
            let protocol =
                match effective_kind(configured, Some(adapter.as_ref()), &account.base_url) {
                    ApiKind::Anthropic => "Anthropic Messages",
                    ApiKind::Openai => "OpenAI-compatible",
                };
            let chat = list.models.iter().filter(|m| m.is_chat()).count();
            let discovered = match list.source {
                discovery::Source::Cache => {
                    let time = list
                        .fetched_at
                        .and_then(|t| chrono::DateTime::from_timestamp(t.try_into().ok()?, 0))
                        .map_or_else(
                            || "unknown time".into(),
                            |t| t.format("%Y-%m-%d %H:%M UTC").to_string(),
                        );
                    format!(
                        "{} cache · {time}",
                        if list.stale { "Stale" } else { "Fresh" }
                    )
                }
                discovery::Source::Catalogue => "Built-in catalogue · no cached listing".into(),
                discovery::Source::Api => "Model-list API".into(),
            };
            AccountStatus {
                id: id.clone(),
                active: active == Some(id.as_str()),
                endpoint: visible_origin(&account.base_url),
                protocol: format!(
                    "{protocol} ({})",
                    if configured.is_some() {
                        "configured"
                    } else {
                        "inferred; may vary by model"
                    }
                ),
                vendor: match adapter.id() {
                    "fallback" => "Generic gateway (fallback adapter)",
                    id => id,
                },
                credentials: credential_source(account),
                models: format!("{chat} chat / {} total", list.models.len()),
                discovery: discovered,
                discovery_failed: list.diagnostic.is_some(),
                health: crate::provider::health::snapshot(home).account_lines(id),
            }
        })
        .collect())
}

pub fn account_show_lines(
    home: &Path,
    store: &AccountStore,
    id: &str,
) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for status in account_statuses(home, store, Some(id), None)? {
        out.extend([
            format!("Account: {}", status.id),
            format!("  Endpoint:    {}", status.endpoint),
            format!("  Protocol:    {}", status.protocol),
            format!("  Vendor:      {}", status.vendor),
            format!("  Credentials: {}", status.credentials),
            format!("  Models:      {}", status.models),
            format!("  Discovery:   {}", status.discovery),
        ]);
        if status.discovery_failed {
            out.push("  Last discovery attempt failed.".into());
        }
        out.extend(status.health.iter().map(|h| format!("  Health:      {h}")));
        out.push("  Discovery is an offline snapshot; health is from recent real requests.".into());
    }
    Ok(out)
}

pub fn model_lines(
    lists: &[ModelList],
    cfg: &Config,
    default_account: &str,
    active: (&str, &str),
    all: bool,
) -> Vec<String> {
    if lists.is_empty() {
        return vec!["No accounts configured.".into()];
    }
    let mut lines = Vec::new();
    for list in lists {
        let hidden = if all {
            0
        } else {
            list.models.iter().filter(|m| !m.is_chat()).count()
        };
        lines.push(format!(
            "{} · {} · {}{} · {} models{}",
            list.account,
            list.vendor,
            list.source.as_str(),
            if list.stale { " (stale)" } else { "" },
            list.models.len(),
            if hidden > 0 {
                format!(" ({hidden} non-chat hidden; --all to show)")
            } else {
                String::new()
            }
        ));
        if let Some(note) = &list.diagnostic {
            lines.push(format!("  {note}"));
        }
        for model in list.models.iter().filter(|m| all || m.is_chat()) {
            let metadata = list.metadata(model);
            let ctx = list
                .context_window(model)
                .map(crate::models::fmt_tokens)
                .unwrap_or_else(|| "?".into());
            let tier = crate::models::tier_label(&model.id);
            let cost = metadata
                .cost
                .map(|v| v.to_string())
                .unwrap_or_else(|| "?".into());
            let tags = metadata
                .tags
                .filter(|t| !t.is_empty())
                .map(|t| format!(" · {}", t.join(", ")))
                .unwrap_or_default();
            let pool = if cfg.workers.is_none() {
                active == (&*list.account, &*model.id)
            } else {
                cfg.workers
                    .as_ref()
                    .is_some_and(|w| w.allows_model(&list.account, &model.id, default_account))
            };
            let name = model
                .display_name
                .as_ref()
                .map(|s| format!(" ({s})"))
                .unwrap_or_default();
            let kind = model.kind();
            let kind = if kind == crate::models::ModelKind::Chat {
                String::new()
            } else {
                format!(" · {}", kind.as_str())
            };
            lines.push(format!(
                "  {}{name} · {ctx}ctx · {tier} · cost {cost}{tags}{kind}{}",
                model.id,
                if pool { " · pool" } else { "" }
            ));
        }
    }
    lines
}

/// Run the legacy-profile migration and return `(notes, errors)` as
/// user-facing lines. When there is nothing to report, the notes hold the
/// single "No legacy profiles to migrate." line. Callers choose where the
/// errors go (stdout for `account import`, stderr for `nanopi migrate`).
pub fn migrate_lines(home: &Path, dry_run: bool) -> (Vec<String>, Vec<String>) {
    let report = crate::migration::migrate_in(home, dry_run);
    let mut notes = report.notes;
    if notes.is_empty() && report.errors.is_empty() {
        notes.push("No legacy profiles to migrate.".into());
    }
    (notes, report.errors)
}

pub fn import_lines(home: &Path, dry_run: bool) -> (Vec<String>, bool) {
    let (mut lines, errors) = migrate_lines(home, dry_run);
    let ok = errors.is_empty();
    lines.extend(errors);
    (lines, ok)
}

pub fn test_line(list: &ModelList) -> String {
    let status = if list.source == discovery::Source::Api {
        "model-list endpoint OK"
    } else {
        "model-list endpoint unavailable"
    };
    let note = list
        .diagnostic
        .as_ref()
        .map(|s| format!(" · {s}"))
        .unwrap_or_default();
    format!(
        "{} · {status} · {} models ({}){note}",
        list.account,
        list.models.len(),
        list.source.as_str()
    )
}
