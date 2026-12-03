//! Shared account and model command output (CLI and TUI).
use std::path::Path;

use crate::account::{AccountStore, KeySource};
use crate::config::{Config, RoutingMode};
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
                Ok(KeySource::File) => "file".into(),
                Ok(KeySource::Env) => format!("env:{}", account.key_env.as_deref().unwrap_or("?")),
                Ok(KeySource::Keychain) => "keychain".into(),
                Ok(KeySource::Plain) => "local inline".into(),
                Err(_) => "unknown".into(),
            };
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
                list.vendor,
                list.models.len(),
                list.source.as_str()
            )
        })
        .collect()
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
        let hidden = if all { 0 } else { list.models.iter().filter(|m| !m.is_chat()).count() };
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
            let tier = match metadata.tier {
                Some(crate::models::Tier::Small) => "small",
                Some(crate::models::Tier::Mid) => "mid",
                Some(crate::models::Tier::Frontier) => "frontier",
                None => "unlabelled",
            };
            let cost = metadata
                .cost
                .map(|v| v.to_string())
                .unwrap_or_else(|| "?".into());
            let tags = metadata
                .tags
                .filter(|t| !t.is_empty())
                .map(|t| format!(" · {}", t.join(", ")))
                .unwrap_or_default();
            let pool = if cfg.routing_mode() == RoutingMode::Fixed {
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

pub fn import_lines(home: &Path, dry_run: bool) -> (Vec<String>, bool) {
    let report = crate::migration::migrate_in(home, dry_run);
    let ok = report.errors.is_empty();
    let mut lines = report.notes;
    lines.extend(report.errors);
    if lines.is_empty() {
        lines.push("No legacy profiles to migrate.".into());
    }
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
