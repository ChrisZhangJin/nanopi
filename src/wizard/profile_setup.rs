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
    edit: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<T, String>,
) -> Result<T, String> {
    use crate::migration::{Checked, EditFail};
    std::fs::create_dir_all(home).map_err(|_| "Cannot create the nanopi directory")?;
    crate::migration::edit_toml_locked(
        home,
        path,
        crate::migration::EditPolicy {
            backup: true,
            skip_unchanged: true,
        },
        |step| {
            match step {
                EditFail::Lock => "Cannot lock the active profile",
                EditFail::Inspect => "Cannot inspect active profile",
                EditFail::NotRegular => "Active profile must be a regular file, not a symlink",
                EditFail::Read(_) => "Cannot read active profile",
                EditFail::Parse => "Invalid active profile TOML",
                EditFail::Backup => "Cannot back up active profile",
                EditFail::Save => "Cannot save active profile",
            }
            .into()
        },
        |text, which| match which {
            Checked::Original => toml::from_str::<crate::config::Config>(text)
                .map(drop)
                .map_err(|_| "Invalid active profile TOML".into()),
            Checked::Edited => toml::from_str::<crate::config::Config>(text)
                .map(drop)
                .map_err(|_| "Invalid routing configuration".into()),
        },
        edit,
    )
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
    preserve_decor(table.get(key), &mut value);
    table.insert(key, value);
}

/// Carry the old value's comments/whitespace over to its replacement.
fn preserve_decor(old: Option<&toml_edit::Item>, new: &mut toml_edit::Item) {
    if let (Some(old), Some(new)) = (old.and_then(toml_edit::Item::as_value), new.as_value_mut()) {
        *new.decor_mut() = old.decor().clone();
    }
}

pub(crate) fn save_profile_setup(
    home: &Path,
    path: &Path,
    a: &ProfileAnswers,
) -> Result<(), String> {
    use toml_edit::{value, Array};
    edit_routing_profile(home, path, |doc| {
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
                preserve_decor(doc.get("disabled_models"), &mut item);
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
