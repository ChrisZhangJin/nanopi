//! Interaction settings loader/saver (spec §2.1 / §5.2).
//!
//! Shares the file `~/.nanopi/settings.toml` with the legacy hooks
//! loader in `crate::settings`. Both loaders use `#[serde(default)]`,
//! so a single TOML document with `[hooks]` + our new interaction
//! keys coexists cleanly. `save` uses `toml_edit` to preserve
//! comments, key order, and unknown sections on rewrite.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::agent::permission::TrustLevel;
use crate::agent::thinking::ThinkingLevel;
use crate::keys::{ActionId, KeyBindings, KeySpec};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct SettingsFile {
    pub thinking_level: Option<ThinkingLevel>,
    pub hide_thinking: Option<bool>,
    /// Rotating usage tips in the thinking strip. None = default = on.
    pub show_tips: Option<bool>,
    /// "auto" | "en" | "zh"; None = auto. A String, not an enum, so a
    /// typo (`"cn"`) behaves as auto instead of failing the whole file.
    pub tips_lang: Option<String>,
    pub auto_compact: Option<bool>,
    pub default_project_trust: Option<TrustLevelSer>,
    /// Quitting while agents / scheduled tasks / jobs are in flight:
    /// "ask" | "keep" | "stop"; None or anything else = ask. A String for
    /// the same typo tolerance as `tips_lang`. Off unix "keep" is treated
    /// as ask (agents cannot be detached there).
    pub on_quit_with_work: Option<String>,
    #[serde(default)]
    pub keybindings: HashMap<ActionId, KeySpec>,
    // No `deny_unknown_fields`: retired keys (e.g. the old `[feedback]`
    // table) are ignored on load and left untouched by `save`.
}

/// Serializable proxy for `TrustLevel` (which lacks serde derives —
/// don't want to churn permission.rs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrustLevelSer {
    Ask,
    Trusted,
    Distrusted,
}

impl From<TrustLevel> for TrustLevelSer {
    fn from(t: TrustLevel) -> Self {
        match t {
            TrustLevel::Ask => TrustLevelSer::Ask,
            TrustLevel::Trusted => TrustLevelSer::Trusted,
            TrustLevel::Distrusted => TrustLevelSer::Distrusted,
        }
    }
}
impl From<TrustLevelSer> for TrustLevel {
    fn from(s: TrustLevelSer) -> Self {
        match s {
            TrustLevelSer::Ask => TrustLevel::Ask,
            TrustLevelSer::Trusted => TrustLevel::Trusted,
            TrustLevelSer::Distrusted => TrustLevel::Distrusted,
        }
    }
}

pub fn settings_path() -> Option<PathBuf> {
    crate::paths::global_settings_path()
}

pub fn load() -> SettingsFile {
    let Some(path) = settings_path() else {
        return SettingsFile::default();
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return SettingsFile::default();
        }
        Err(e) => {
            crate::note!(
                "nanopi: settings.toml unreadable ({}): {}; using defaults",
                path.display(),
                e
            );
            return SettingsFile::default();
        }
    };
    match toml::from_str::<SettingsFile>(&text) {
        Ok(f) => f,
        Err(e) => {
            crate::note!(
                "nanopi: settings.toml parse error ({}): {}; using defaults",
                path.display(),
                e
            );
            SettingsFile::default()
        }
    }
}

pub fn save(f: &SettingsFile) -> std::io::Result<()> {
    let Some(path) = settings_path() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "cannot resolve NANOPI_HOME",
        ));
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Round-trip through `toml_edit` so existing comments / [hooks] /
    // key order in the file are preserved.
    let mut doc = match std::fs::read_to_string(&path) {
        Ok(t) => t
            .parse::<toml_edit::DocumentMut>()
            .unwrap_or_else(|_| toml_edit::DocumentMut::new()),
        Err(_) => toml_edit::DocumentMut::new(),
    };

    fn set_string_opt(doc: &mut toml_edit::DocumentMut, key: &str, val: Option<String>) {
        match val {
            Some(v) => {
                doc[key] = toml_edit::value(v);
            }
            None => {
                doc.remove(key);
            }
        }
    }
    fn set_bool_opt(doc: &mut toml_edit::DocumentMut, key: &str, val: Option<bool>) {
        match val {
            Some(v) => {
                doc[key] = toml_edit::value(v);
            }
            None => {
                doc.remove(key);
            }
        }
    }

    set_string_opt(
        &mut doc,
        "thinking_level",
        f.thinking_level.map(|l| l.to_string()),
    );
    set_bool_opt(&mut doc, "hide_thinking", f.hide_thinking);
    set_bool_opt(&mut doc, "show_tips", f.show_tips);
    set_string_opt(&mut doc, "tips_lang", f.tips_lang.clone());
    set_bool_opt(&mut doc, "auto_compact", f.auto_compact);
    set_string_opt(&mut doc, "on_quit_with_work", f.on_quit_with_work.clone());
    set_string_opt(
        &mut doc,
        "default_project_trust",
        f.default_project_trust.map(|t| match t {
            TrustLevelSer::Ask => "ask".to_string(),
            TrustLevelSer::Trusted => "trusted".to_string(),
            TrustLevelSer::Distrusted => "distrusted".to_string(),
        }),
    );

    // Keybindings — write only if we have any; write as `[keybindings]` table.
    if f.keybindings.is_empty() {
        doc.remove("keybindings");
    } else {
        let mut tbl = toml_edit::Table::new();
        // Sort keys for stable diffs.
        let mut entries: Vec<_> = f.keybindings.iter().collect();
        entries.sort_by_key(|(a, _)| format!("{:?}", a));
        for (action, spec) in entries {
            let key = action_toml_key(*action);
            tbl.insert(key, toml_edit::value(spec.to_string()));
        }
        doc["keybindings"] = toml_edit::Item::Table(tbl);
    }

    std::fs::write(&path, doc.to_string())
}

fn action_toml_key(a: ActionId) -> &'static str {
    match a {
        ActionId::ThinkingCycle => "thinking_cycle",
        ActionId::ToolCancel => "tool_cancel",
        ActionId::ExpandLastTool => "expand_last_tool",
        ActionId::ToggleAgentsStrip => "toggle_agents_strip",
        ActionId::NewlineInInput => "newline_in_input",
        ActionId::OpenSlashPalette => "open_slash_palette",
        ActionId::OpenSettings => "open_settings",
        ActionId::FocusSwitch => "focus_switch",
        ActionId::ForceInsertQueued => "force_insert_queued",
        ActionId::ToggleThinkPane => "toggle_think_pane",
        ActionId::ToggleToolsPane => "toggle_tools_pane",
    }
}

/// Build a `KeyBindings` starting from defaults, overlaying any
/// user-provided entries.
pub fn bindings_from(file: &SettingsFile) -> KeyBindings {
    if file.keybindings.is_empty() {
        return KeyBindings::default();
    }
    KeyBindings::from_overrides(file.keybindings.clone())
}

#[cfg(test)]
mod tests;
