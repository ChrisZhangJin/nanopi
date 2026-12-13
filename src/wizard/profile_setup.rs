use super::*;

/// What a profile already stores, as the TUI profile editor starts from it.
#[derive(Default)]
pub(crate) struct ProfileCurrent {
    pub model: Option<String>,
    pub pool: Option<Vec<String>>,
    pub preference: Option<WorkPreference>,
    pub disabled: Vec<String>,
}

pub(crate) struct ProfileAnswers {
    pub model: Option<String>,
    pub pool: Option<Vec<String>>,
    pub preference: WorkPreference,
    /// None keeps stored rules; Some(empty) clears them.
    pub disabled: Option<Vec<String>>,
}

pub(super) fn tier_rank(m: &crate::worker_routing::WorkerModel) -> u8 {
    use crate::models::{Tags, Tier};
    if crate::models::is_frontier(&m.model) {
        return 0;
    }
    match m.tags.tier {
        Some(Tier::Mid) => 1,
        Some(Tier::Small) => 2,
        _ if m.tags != Tags::EMPTY => 3,
        _ => 4,
    }
}

/// The setup catalogue: grouped by account (stable, as configured), best
/// tier first, then id; plus which rows are dated snapshots whose undated
/// alias is also listed (hidden unless asked for). Used by the TUI profile
/// editor.
pub(crate) fn ordered_catalogue(
    mut models: Vec<crate::worker_routing::WorkerModel>,
) -> (Vec<crate::worker_routing::WorkerModel>, Vec<bool>) {
    let order: Vec<String> = models.iter().fold(Vec::new(), |mut acc, m| {
        if !acc.contains(&m.account) {
            acc.push(m.account.clone());
        }
        acc
    });
    models.sort_by(|a, b| {
        let pos =
            |m: &crate::worker_routing::WorkerModel| order.iter().position(|x| *x == m.account);
        pos(a)
            .cmp(&pos(b))
            .then(tier_rank(a).cmp(&tier_rank(b)))
            .then_with(|| a.model.cmp(&b.model))
    });
    let hidden: Vec<bool> = models
        .iter()
        .map(|m| {
            crate::models::undated_alias(&m.model).is_some_and(|alias| {
                models
                    .iter()
                    .any(|o| o.account == m.account && o.model.eq_ignore_ascii_case(alias))
            })
        })
        .collect();
    (models, hidden)
}

/// Edit only the requested keys under the account/profile write lock.
pub(super) fn edit_routing_profile<T>(
    home: &Path,
    path: &Path,
    edit: impl FnOnce(&crate::config::Config, &mut toml_edit::DocumentMut) -> Result<T, String>,
) -> Result<T, String> {
    std::fs::create_dir_all(home).map_err(|_| "Cannot create the nanopi directory")?;
    let _lock =
        crate::migration::lock_accounts(home).map_err(|_| "Cannot lock the active profile")?;
    let original = match path.symlink_metadata() {
        Ok(m) if m.is_file() => {
            Some(std::fs::read_to_string(path).map_err(|_| "Cannot read active profile")?)
        }
        Ok(_) => return Err("Active profile must be a regular file, not a symlink".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return Err("Cannot inspect active profile".into()),
    };
    let text = original.as_deref().unwrap_or("");
    let cfg = toml::from_str(text).map_err(|_| "Invalid active profile TOML")?;
    let mut doc = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| "Invalid active profile TOML")?;
    let result = edit(&cfg, &mut doc)?;
    let updated = doc.to_string();
    if updated == text {
        return Ok(result);
    }
    toml::from_str::<crate::config::Config>(&updated)
        .map_err(|_| "Invalid routing configuration")?;
    if let Some(original) = original {
        crate::migration::backup_preserving_existing(path, &original)
            .map_err(|_| "Cannot back up active profile")?;
    }
    crate::migration::publish(path, &updated, true).map_err(|_| "Cannot save active profile")?;
    Ok(result)
}

pub(super) fn routing_table<'a>(
    doc: &'a mut toml_edit::DocumentMut,
    key: &str,
) -> Result<&'a mut dyn toml_edit::TableLike, String> {
    let entry = doc
        .entry(key)
        .or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
    entry
        .as_table_like_mut()
        .ok_or_else(|| format!("[{key}] must be a table"))
}

pub(super) fn set_routing_key(
    table: &mut dyn toml_edit::TableLike,
    key: &str,
    mut value: toml_edit::Item,
) {
    if let (Some(old), Some(new)) = (
        table.get(key).and_then(toml_edit::Item::as_value),
        value.as_value_mut(),
    ) {
        *new.decor_mut() = old.decor().clone();
    }
    table.insert(key, value);
}

pub(crate) fn save_profile_setup(
    home: &Path,
    path: &Path,
    a: &ProfileAnswers,
) -> Result<(), String> {
    use toml_edit::{value, Array};
    edit_routing_profile(home, path, |_, doc| {
        let orch = routing_table(doc, "orchestrator")?;
        if let Some(model) = &a.model {
            set_routing_key(orch, "model", value(model));
            orch.remove("legacy_compat");
        }
        set_routing_key(orch, "preference", value(a.preference.as_str()));
        if let Some(disabled) = &a.disabled {
            if disabled.is_empty() {
                doc.remove("disabled_models");
            } else {
                let rules = disabled.iter().map(String::as_str).collect::<Array>();
                // Top-level keys must precede tables in TOML.
                let mut item = value(rules);
                if let Some(old) = doc
                    .get("disabled_models")
                    .and_then(toml_edit::Item::as_value)
                {
                    if let Some(new) = item.as_value_mut() {
                        *new.decor_mut() = old.decor().clone();
                    }
                }
                doc.insert("disabled_models", item);
            }
        }
        if let Some(pool) = &a.pool {
            let workers = routing_table(doc, "workers")?;
            set_routing_key(
                workers,
                "pool",
                value(pool.iter().map(String::as_str).collect::<Array>()),
            );
        }
        Ok(())
    })
}
