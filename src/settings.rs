//! Settings file loader — hooks configuration.
//!
//! v0.6+: hooks now primarily live in `config.toml` alongside CLI
//! defaults. `settings.toml` is still read for backward compatibility;
//! its hooks are appended to whatever `config.toml` declared.
//!
//! Load order for hooks (all are optional, hooks are cumulative):
//!   1. `~/.nanopi/config.toml`   [hooks.*] section        (new primary)
//!   2. `./.nanopi/config.toml`   [hooks.*] section        (new primary)
//!   3. `~/.nanopi/settings.toml` [[hooks.*]]              (legacy)
//!   4. `./.nanopi/settings.toml` [[hooks.*]]              (legacy)

use std::path::{Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;

use crate::agent::hook::{HookConfig, HookEvent};
use crate::agent::loop_::HooksConfig;

#[derive(Debug, Error)]
pub enum SettingsError {
    #[error("failed to read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse {path}: {source}")]
    Toml {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("invalid hook matcher: {0}")]
    Matcher(String),
}

/// Top-level settings.toml schema.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Settings {
    #[serde(default)]
    pub hooks: HooksSection,
}

/// `deny_unknown_fields` is what turns a retired hook key
/// (`pre_tool_use`, `post_tool_use`, `user_prompt_submit`,
/// `session_end`) into a parse error instead of a silently-ignored
/// no-op. Both `config.toml` (via `Config`) and `settings.toml` (via
/// `Settings`) deserialize into this same struct, so one attribute
/// covers both surfaces. Per v0.12.0 §2.3 there is deliberately no
/// alias to soften this — see `retired_hook_key_error` in
/// `crate::agent::hook` for the error-message rewrite that names the
/// replacement key.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HooksSection {
    #[serde(default)]
    pub tool_execution_start: Vec<HookConfig>,
    #[serde(default)]
    pub tool_execution_end: Vec<HookConfig>,
    #[serde(default)]
    pub input: Vec<HookConfig>,
    #[serde(default)]
    pub session_start: Vec<HookConfig>,
    #[serde(default)]
    pub session_shutdown: Vec<HookConfig>,
    /// NEW v0.11.0 lifecycle hooks (see docs/pi-vs-nanopi.md §4.3).
    #[serde(default)]
    pub before_agent_start: Vec<HookConfig>,
    #[serde(default)]
    pub turn_start: Vec<HookConfig>,
    #[serde(default)]
    pub turn_end: Vec<HookConfig>,
    #[serde(default)]
    pub message_end: Vec<HookConfig>,
    /// v0.11.0: compaction lifecycle hooks.
    #[serde(default)]
    pub session_before_compact: Vec<HookConfig>,
    #[serde(default)]
    pub session_compact: Vec<HookConfig>,
}

impl From<Settings> for HooksConfig {
    fn from(s: Settings) -> Self {
        HooksConfig {
            tool_execution_start: s.hooks.tool_execution_start,
            tool_execution_end: s.hooks.tool_execution_end,
            input: s.hooks.input,
            session_start: s.hooks.session_start,
            session_shutdown: s.hooks.session_shutdown,
            before_agent_start: s.hooks.before_agent_start,
            turn_start: s.hooks.turn_start,
            turn_end: s.hooks.turn_end,
            message_end: s.hooks.message_end,
            session_before_compact: s.hooks.session_before_compact,
            session_compact: s.hooks.session_compact,
        }
    }
}

impl HooksSection {
    /// Total number of hook entries across every event.
    pub fn len(&self) -> usize {
        self.tool_execution_start.len()
            + self.tool_execution_end.len()
            + self.input.len()
            + self.session_start.len()
            + self.session_shutdown.len()
            + self.before_agent_start.len()
            + self.turn_start.len()
            + self.turn_end.len()
            + self.message_end.len()
            + self.session_before_compact.len()
            + self.session_compact.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Append every event list of `s` to `hooks`. One place reads every
/// field, so a source can't silently miss one (the project settings.toml
/// branch once dropped the compaction hooks that way).
fn append_hooks(hooks: &mut HooksConfig, s: HooksSection) {
    hooks.tool_execution_start.extend(s.tool_execution_start);
    hooks.tool_execution_end.extend(s.tool_execution_end);
    hooks.input.extend(s.input);
    hooks.session_start.extend(s.session_start);
    hooks.session_shutdown.extend(s.session_shutdown);
    hooks.before_agent_start.extend(s.before_agent_start);
    hooks.turn_start.extend(s.turn_start);
    hooks.turn_end.extend(s.turn_end);
    hooks.message_end.extend(s.message_end);
    hooks
        .session_before_compact
        .extend(s.session_before_compact);
    hooks.session_compact.extend(s.session_compact);
}

/// The one line printed when project hooks are skipped.
pub fn ignored_project_message(n: usize) -> String {
    format!("ignored {n} project hook(s) (project not trusted; run with -a)")
}

/// Load hooks from config.toml (primary, v0.6+) and settings.toml
/// (legacy, backward-compat). Hooks are cumulative — all matching hooks
/// from all four sources fire in the order they were declared.
///
/// Hooks are shell commands, so the two PROJECT sources
/// (`./.nanopi/config.toml`, `./.nanopi/settings.toml`) only count when
/// `trusted` is true; otherwise they are dropped. Global hooks always
/// load. Use [`load_settings_report`] to learn how many were dropped.
pub fn load_settings(cwd: &Path, trusted: bool) -> Result<HooksConfig, SettingsError> {
    load_settings_report(cwd, trusted).map(|(h, _)| h)
}

/// [`load_settings`] plus the number of project hooks that were ignored
/// because the project is not trusted (always 0 when `trusted`).
pub fn load_settings_report(
    cwd: &Path,
    trusted: bool,
) -> Result<(HooksConfig, usize), SettingsError> {
    let mut hooks = HooksConfig::default();
    let mut ignored = 0;

    // v0.6+: hooks in config.toml come first. `cfg.hooks` is the global
    // layer only; the project layer is carried separately in
    // `cfg.project_hooks` (see `load_config_layers`).
    match crate::config::load_config(cwd) {
        Ok(cfg) => {
            append_hooks(&mut hooks, cfg.hooks);
            if trusted {
                append_hooks(&mut hooks, cfg.project_hooks);
            } else {
                ignored += cfg.project_hooks.len();
            }
        }
        Err(e) => {
            // config.toml parse errors surface as SettingsError so mode
            // code doesn't need a separate handler.
            return Err(SettingsError::Matcher(format!("config.toml: {e}")));
        }
    }

    // Legacy: settings.toml (global + local) hooks append.
    let global_path = crate::paths::global_settings_path();
    if let Some(p) = global_path {
        if p.exists() {
            append_hooks(&mut hooks, load_one(&p)?.hooks);
        }
    }

    let local_path = cwd.join(".nanopi").join("settings.toml");
    if local_path.exists() {
        let s = load_one(&local_path)?;
        if trusted {
            append_hooks(&mut hooks, s.hooks);
        } else {
            ignored += s.hooks.len();
        }
    }

    // Which files could the offending entry be in?
    //
    // Validation below runs on the MERGED vectors, so `#0` is an index
    // into the merge, not into any one file — and hooks are additive
    // across four locations. That was survivable while a matcher error
    // was a warning you could ignore; now that it refuses startup, "go
    // fix it" without saying where costs the user a hunt through four
    // paths, two of which they may not know exist. Naming the
    // candidates that are actually PRESENT is most of the value for
    // none of the per-entry provenance plumbing.
    let sources: Vec<String> = {
        let mut v = Vec::new();
        for p in [
            crate::paths::global_config_path(),
            crate::paths::global_settings_path(),
        ]
        .into_iter()
        .flatten()
        {
            if p.exists() {
                v.push(p.display().to_string());
            }
        }
        for rel in ["config.toml", "settings.toml"] {
            let p = cwd.join(".nanopi").join(rel);
            if p.exists() {
                v.push(p.display().to_string());
            }
        }
        v
    };
    let with_sources = |e: String| -> SettingsError {
        if sources.is_empty() {
            return SettingsError::Matcher(e);
        }
        SettingsError::Matcher(format!(
            "{e}\n  hook config is merged from: {}",
            sources.join(", ")
        ))
    };

    // Validate regex matchers up front; surface errors at startup.
    crate::agent::hook::validate_hooks(HookEvent::ToolExecutionStart, &hooks.tool_execution_start)
        .map_err(with_sources)?;
    crate::agent::hook::validate_hooks(HookEvent::ToolExecutionEnd, &hooks.tool_execution_end)
        .map_err(with_sources)?;
    crate::agent::hook::validate_hooks(HookEvent::Input, &hooks.input).map_err(with_sources)?;
    crate::agent::hook::validate_hooks(HookEvent::SessionStart, &hooks.session_start)
        .map_err(with_sources)?;
    crate::agent::hook::validate_hooks(HookEvent::SessionShutdown, &hooks.session_shutdown)
        .map_err(with_sources)?;
    crate::agent::hook::validate_hooks(HookEvent::BeforeAgentStart, &hooks.before_agent_start)
        .map_err(with_sources)?;
    crate::agent::hook::validate_hooks(HookEvent::TurnStart, &hooks.turn_start)
        .map_err(with_sources)?;
    crate::agent::hook::validate_hooks(HookEvent::TurnEnd, &hooks.turn_end)
        .map_err(with_sources)?;
    crate::agent::hook::validate_hooks(HookEvent::MessageEnd, &hooks.message_end)
        .map_err(with_sources)?;
    crate::agent::hook::validate_hooks(
        HookEvent::SessionBeforeCompact,
        &hooks.session_before_compact,
    )
    .map_err(with_sources)?;
    crate::agent::hook::validate_hooks(HookEvent::SessionCompact, &hooks.session_compact)
        .map_err(with_sources)?;

    Ok((hooks, ignored))
}

fn load_one(path: &Path) -> Result<Settings, SettingsError> {
    let text = std::fs::read_to_string(path).map_err(|e| SettingsError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    toml::from_str(&text).map_err(|e: toml::de::Error| {
        // See config.rs::load_one — same retired-key rewrite, applied
        // here for settings.toml (the legacy hooks surface).
        if let Some(msg) = crate::agent::hook::retired_hook_key_error(&e.to_string()) {
            return SettingsError::Toml {
                path: path.to_path_buf(),
                source: <toml::de::Error as serde::de::Error>::custom(msg),
            };
        }
        SettingsError::Toml {
            path: path.to_path_buf(),
            source: e,
        }
    })
}

#[cfg(test)]
mod tests;
