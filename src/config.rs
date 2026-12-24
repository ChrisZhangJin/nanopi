//! TOML config loader.
//!
//! Three layers, in priority order (highest wins):
//!   1. CLI flags (handled by clap, not this module)
//!   2. Project-local: `<cwd>/.nanopi/config.toml`
//!   3. Global: `~/.nanopi/config.toml`, or the active profile's
//!      `~/.nanopi/profiles/<name>/config.toml` (see `crate::profile`)
//!
//! Missing files → defaults. Invalid TOML → error with file path.
//! All fields optional; serde defaults fill them in.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::de::Error as _;
use serde::Deserialize;
use thiserror::Error;

use crate::account::ModelRef;
use crate::settings::HooksSection;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse TOML in {path}: {source}")]
    Toml {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Model id (used when --model is absent and OPENAI_MODEL is unset).
    pub model: Option<String>,

    /// Base URL (OpenAI-compatible provider root).
    pub base_url: Option<String>,

    /// Optional path to API key file (chmod 600). Recommended over
    /// inline `api_key` for anything committed to VCS.
    pub api_key_file: Option<PathBuf>,

    /// Inline api_key. Convenient for local dev; a stderr warning fires
    /// at load time so the user notices before committing.
    pub api_key: Option<String>,

    /// Which wire protocol to speak to `base_url`. Valid values are
    /// `"openai"` (default — most gateways: oneapi, newapi, litellm,
    /// OpenAI itself, DeepSeek, Groq via OpenAI-compat) and
    /// `"anthropic"` (talk to `/v1/messages` in Anthropic's native
    /// format — Anthropic direct, or a proxy that exposes the
    /// Anthropic API).
    ///
    /// Setting this explicitly is final: it overrides the vendor sniff,
    /// so `api_kind = "anthropic"` with a `/anthropic` base_url is
    /// honored even for a vendor whose primary transport is OpenAI.
    /// Leaving it unset lets the vendor choose from the base_url, which
    /// is the right default for dual-protocol gateways.
    ///
    /// Unrecognized values warn on stderr and are treated as unset. The
    /// `--api-kind` CLI flag overrides this per-invocation.
    pub api_kind: Option<String>,

    /// v0.9.3: explicit vendor id (e.g. "deepseek", "anthropic",
    /// "zai"). Overrides base_url/model sniff in
    /// `vendor::pick_vendor`. Unknown values fall through to sniff.
    #[serde(default)]
    pub provider: Option<String>,

    /// Escape hatch for the inline `<think>…</think>` splitter (see
    /// `provider::think_tags` for the position rule it applies). `None`
    /// (default) leaves it on — every OpenAI-wire vendor gets a LEADING
    /// `<think>` block reclassified as reasoning. `Some(true)` is a
    /// no-op. `Some(false)` forces it off entirely, so even a leading
    /// `<think>` renders as plain text.
    #[serde(default)]
    pub inline_think_tags: Option<bool>,

    #[serde(default)]
    pub trust: TrustConfig,

    /// v0.6+: hooks live in the same config.toml so users have one file
    /// to edit. Same shape as `~/.nanopi/settings.toml` (which is still
    /// loaded for backward compatibility — see `settings::load_settings`).
    #[serde(default)]
    pub hooks: HooksSection,

    /// v0.9: skill configuration. `disabled` hides named skills after
    /// discovery. Mirrors the intent of PI's package-manager
    /// enable/disable toggles.
    #[serde(default)]
    pub skills: SkillsConfig,

    /// v0.11.0: WASM plugin extensions. Each entry points at a `.wasm`
    /// file (or a directory of `.wasm` files); the wasmtime runtime
    /// loads them and any `register-tool` / `register-command` calls
    /// they make during init() flow into the agent's registry.
    ///
    /// Loading happens on `Agent::build_fresh` / `hydrate_resumed` —
    /// the binary stays `~4 MB` when no entries are present (wasmtime
    /// is feature-gated).
    #[serde(default)]
    pub extensions: Vec<ExtensionConfig>,

    /// v0.11.0: tool execution mode within a single turn.
    ///
    /// `"parallel"` (default) — all tool calls from one LLM response
    /// run concurrently via `tokio::join_all`. Matches Pi's default.
    ///
    /// `"sequential"` — tool calls run one at a time, in the order
    /// the LLM emitted them. Some scripts or stateful tools require
    /// this (e.g. `write` then `read` where the read must see the
    /// write's output).
    ///
    /// This field is the GLOBAL setting. Per-tool overrides live in
    /// `tool_exec_overrides` below, and a tool's own declaration
    /// (`Tool::execution_mode`) sits between the two: global mode
    /// picks the batching strategy, a `Sequential` tool in the batch
    /// forces serial regardless, and an override outranks the tool.
    ///
    /// `Option` so the global→project merge can tell "key absent" from
    /// "explicitly set to the default": with a plain `ToolExecMode` a
    /// project `tool_exec_mode = "parallel"` is indistinguishable from
    /// no key at all, and could never override a global `"sequential"`
    /// (issue #4). Read it through [`Config::tool_exec_mode`], which
    /// resolves an absent key to `ToolExecMode::default()` after the
    /// merge.
    #[serde(default)]
    pub tool_exec_mode: Option<ToolExecMode>,
    /// v0.12: per-tool overrides of the tool's own declared
    /// `executionMode`.
    ///
    /// ```toml
    /// [tool_exec_overrides]
    /// bash = "parallel"    # I know what my commands touch
    /// read = "sequential"  # belt and braces
    /// ```
    ///
    /// Outranks `Tool::execution_mode` in both directions. A key naming
    /// a tool that does not exist is a load-time error, not a silent
    /// no-op — the same rule retired hook keys and `allow_tools`
    /// entries follow, and for the same reason: a setting that appears
    /// to do something and does nothing is worse than one that is
    /// refused.
    #[serde(default)]
    pub tool_exec_overrides: std::collections::BTreeMap<String, crate::tool::ExecutionMode>,

    /// v0.12: how many trailing session entries to *visually* repaint
    /// into scrollback when resuming a session (`--continue`,
    /// `--session`, `--fork`, and the in-session `/resume`).
    ///
    /// This is a COSMETIC cap only — the full history is always loaded
    /// into the model's context by `Agent::load_session`. Without a cap,
    /// resuming a long session repaints every line one-by-one through
    /// the terminal, which floods the screen and stalls for seconds
    /// before the prompt appears.
    ///
    /// `None` (the default) means 40. `Some(0)` disables the transcript
    /// redraw entirely (only a summary line is shown).
    ///
    /// ```toml
    /// max_replay_entries = 40
    /// ```
    #[serde(default)]
    pub max_replay_entries: Option<usize>,

    /// Hard profile-only restrictions (qualified account/model or account/*).
    #[serde(default, deserialize_with = "qualified_disabled_models")]
    pub disabled_models: Vec<crate::account::ModelRef>,
    pub orchestrator: Option<OrchestratorSection>,
    pub workers: Option<WorkersSection>,
    pub budget: Option<BudgetSection>,
    pub verify: Option<VerifySection>,

    /// Recognize but never use account definitions in a config layer.
    #[serde(rename = "accounts", deserialize_with = "present")]
    #[doc(hidden)]
    pub misplaced_accounts: bool,

    /// Child-process agent limits (`[agent]` section), as written in
    /// the files: every key optional so the merge is field-level. Read
    /// the resolved limits through [`Config::agent_config`].
    #[serde(default)]
    pub agent: AgentSection,

    /// Session-file retention (`[session]` section), as written in the
    /// files: every key optional so the merge is field-level. Read the
    /// resolved policy through [`Config::session_config`].
    #[serde(default)]
    pub session: SessionSection,

    /// `[compaction]`: automatic compaction policy. Read the resolved
    /// switch through [`Config::auto_compact`].
    #[serde(default)]
    pub compaction: CompactionSection,

    /// `[watchdog]`: thresholds of the deterministic agent watchdog
    /// (design §3.2). Every key optional; field-level merge.
    #[serde(default)]
    pub watchdog: WatchdogSection,

    /// v0.13: feature flags still under evaluation (`[experimental]`
    /// section).
    #[serde(default)]
    pub experimental: ExperimentalConfig,

    /// Per-command sudo policy for the `bash` tool (`[sudo]` section).
    /// A project file can only make it stricter — see
    /// [`crate::sudo::SudoConfig::merge`].
    #[serde(default)]
    pub sudo: crate::sudo::SudoConfig,

    /// `[[watch]]`: background pollers that wake the session without
    /// spending tokens (design: docs/design/watch-sidecar.md). This is
    /// the GLOBAL layer only — every entry runs a shell command as the
    /// user, so it is never merged with the project layer; see
    /// [`Config::project_watch`].
    #[serde(default)]
    pub watch: Vec<WatchConfig>,

    /// `[[watch]]` entries found in the project's `.nanopi/config.toml`,
    /// taken out before the merge (same precedent as
    /// `workers.project_pool`). Whether they run is a trust decision
    /// the TUI makes (`project_trusted`); nothing here may start them.
    #[serde(skip)]
    pub project_watch: Vec<WatchConfig>,

    /// `[hooks.*]` found in the project's `.nanopi/config.toml`, taken
    /// out before the merge (same seam as `project_watch`). Hooks are
    /// shell commands, so `settings::load_settings` adds them only when
    /// the project is trusted; `hooks` above is the global layer only.
    #[serde(skip)]
    pub project_hooks: HooksSection,
}

/// One `[[watch]]` table, as written. Validated by [`validate_watch`] at
/// load time, so the accessors below can fall back to defaults without
/// ever hiding a bad value.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchConfig {
    /// `[a-z0-9_-]{1,32}`, unique, and not `all` (reserved for
    /// `/watch pause all`).
    pub name: String,
    /// Shell command (`-c`), polled every `interval`. See
    /// `crate::watch` for the stdout contract.
    pub command: String,
    /// Default 30s, min 5s, max 1h.
    #[serde(default)]
    pub interval: Option<String>,
    /// Default 10s, max 60s.
    #[serde(default)]
    pub timeout: Option<String>,
    /// Deprecated alias of `instructions` (same rules). Setting both is a
    /// config error.
    #[serde(default)]
    pub notify: Option<String>,
    /// Optional guidance line for the model, appended under the structured
    /// notice header; only `{count}`, `{new}`, `{name}` are substituted.
    /// Unset: a generic default line is used.
    #[serde(default)]
    pub instructions: Option<String>,
    /// Minimum gap between two notices (default 60s, `0s` = none).
    #[serde(default)]
    pub cooldown: Option<String>,
    /// Rolling one-hour cap on notices from this watch (default 20).
    #[serde(default)]
    pub max_notices_per_hour: Option<u32>,
    /// Default true.
    #[serde(default)]
    pub enabled: Option<bool>,
}

impl WatchConfig {
    pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(30);
    pub const MIN_INTERVAL: Duration = Duration::from_secs(5);
    pub const MAX_INTERVAL: Duration = Duration::from_secs(3600);
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
    pub const MAX_TIMEOUT: Duration = Duration::from_secs(60);
    pub const DEFAULT_COOLDOWN: Duration = Duration::from_secs(60);
    pub const MAX_COOLDOWN: Duration = Duration::from_secs(24 * 3600);
    pub const DEFAULT_MAX_NOTICES_PER_HOUR: u32 = 20;
    pub const MAX_NOTICES_PER_HOUR: u32 = 1000;
    pub const NAME_MAX: usize = 32;
    pub const NOTIFY_MAX_CHARS: usize = 500;

    /// The guidance template: `instructions`, else the legacy `notify`.
    pub fn guidance(&self) -> Option<&str> {
        self.instructions.as_deref().or(self.notify.as_deref())
    }

    pub fn interval(&self) -> Duration {
        parse_watch_duration(self.interval.as_deref()).unwrap_or(Self::DEFAULT_INTERVAL)
    }

    pub fn timeout(&self) -> Duration {
        parse_watch_duration(self.timeout.as_deref()).unwrap_or(Self::DEFAULT_TIMEOUT)
    }

    pub fn cooldown(&self) -> Duration {
        parse_watch_duration(self.cooldown.as_deref()).unwrap_or(Self::DEFAULT_COOLDOWN)
    }

    pub fn max_notices_per_hour(&self) -> u32 {
        self.max_notices_per_hour
            .unwrap_or(Self::DEFAULT_MAX_NOTICES_PER_HOUR)
    }

    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

/// `30s`/`5m`/`1h` through `loops::parse_duration`; `0`/`0s` is a valid
/// zero (only `cooldown` accepts it — callers range-check the rest).
fn parse_watch_duration(raw: Option<&str>) -> Result<Duration, String> {
    let Some(raw) = raw else {
        return Err("unset".into());
    };
    let word = raw.trim();
    if matches!(word, "0" | "0s") {
        return Ok(Duration::ZERO);
    }
    match crate::loops::parse_duration(word) {
        Ok(Some(d)) => Ok(d),
        Ok(None) => Err(format!("`{raw}` is not a duration (use e.g. 30s, 5m, 1h)")),
        Err(e) => Err(e),
    }
}

/// Load-time check of one layer's `[[watch]]` tables. `path` names the
/// file so the error points at what to edit. Cross-layer name clashes
/// are [`validate_watch_layers`].
pub fn validate_watch(watch: &[WatchConfig], path: &Path) -> Result<(), ConfigError> {
    let fail = |msg: String| ConfigError::Toml {
        path: path.to_owned(),
        source: toml::de::Error::custom(msg),
    };
    let mut seen = std::collections::HashSet::new();
    for (i, w) in watch.iter().enumerate() {
        let who = if w.name.is_empty() {
            format!("[[watch]] #{}", i + 1)
        } else {
            format!("[[watch]] `{}`", w.name)
        };
        if w.name.is_empty()
            || w.name.len() > WatchConfig::NAME_MAX
            || !w
                .name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        {
            return Err(fail(format!(
                "{who}: name must match [a-z0-9_-]{{1,{}}}",
                WatchConfig::NAME_MAX
            )));
        }
        if w.name == "all" {
            return Err(fail(format!(
                "{who}: `all` is reserved (`/watch pause all`); pick another name"
            )));
        }
        if !seen.insert(w.name.as_str()) {
            return Err(fail(format!("{who}: duplicate watch name")));
        }
        if w.command.trim().is_empty() {
            return Err(fail(format!("{who}: command must not be empty")));
        }
        let range = |key: &str,
                     raw: &Option<String>,
                     min: Duration,
                     max: Duration|
         -> Result<(), ConfigError> {
            if raw.is_none() {
                return Ok(());
            }
            let d = parse_watch_duration(raw.as_deref())
                .map_err(|e| fail(format!("{who}: {key}: {e}")))?;
            if d < min || d > max {
                return Err(fail(format!(
                    "{who}: {key} must be between {} and {}",
                    crate::loops::human(min),
                    crate::loops::human(max)
                )));
            }
            Ok(())
        };
        range(
            "interval",
            &w.interval,
            WatchConfig::MIN_INTERVAL,
            WatchConfig::MAX_INTERVAL,
        )?;
        range(
            "timeout",
            &w.timeout,
            Duration::from_secs(1),
            WatchConfig::MAX_TIMEOUT,
        )?;
        range(
            "cooldown",
            &w.cooldown,
            Duration::ZERO,
            WatchConfig::MAX_COOLDOWN,
        )?;
        if w.max_notices_per_hour
            .is_some_and(|n| n == 0 || n > WatchConfig::MAX_NOTICES_PER_HOUR)
        {
            return Err(fail(format!(
                "{who}: max_notices_per_hour must be between 1 and {} (use enabled = false to silence a watch)",
                WatchConfig::MAX_NOTICES_PER_HOUR
            )));
        }
        if w.notify.is_some() && w.instructions.is_some() {
            return Err(fail(format!(
                "{who}: use `instructions` (notify is its older name), not both"
            )));
        }
        let field = if w.instructions.is_some() {
            "instructions"
        } else {
            "notify"
        };
        if let Some(text) = w.guidance() {
            if text.trim().is_empty() {
                return Err(fail(format!(
                    "{who}: {field} must not be empty (omit it for the default)"
                )));
            }
            if text.chars().count() > WatchConfig::NOTIFY_MAX_CHARS {
                return Err(fail(format!(
                    "{who}: {field} is longer than {} characters",
                    WatchConfig::NOTIFY_MAX_CHARS
                )));
            }
            crate::watch::validate_template(text)
                .map_err(|e| fail(format!("{who}: {field}: {e}")))?;
        }
    }
    Ok(())
}

/// A project watch may not reuse a global watch's name: the TUI merges
/// the two lists when the project is trusted and names key the status
/// table and `/watch pause <name>`.
fn validate_watch_layers(
    global: &[WatchConfig],
    project: &[WatchConfig],
    project_path: &Path,
) -> Result<(), ConfigError> {
    match project
        .iter()
        .find(|p| global.iter().any(|g| g.name == p.name))
    {
        None => Ok(()),
        Some(p) => Err(ConfigError::Toml {
            path: project_path.to_owned(),
            source: toml::de::Error::custom(format!(
                "[[watch]] `{}`: a global watch already uses this name",
                p.name
            )),
        }),
    }
}

fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    serde::de::IgnoredAny::deserialize(deserializer).map(|_| true)
}

/// Worker selection policy for a profile. Without one, workers run on the
/// fixed `[workers] default` (or the orchestrator's own model).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkPreference {
    HighQuality,
    #[serde(alias = "fast")]
    Economy,
    Auto,
}

impl WorkPreference {
    pub fn label(self) -> &'static str {
        match self {
            Self::HighQuality => "High Quality",
            Self::Economy => "Economy",
            Self::Auto => "Auto",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::HighQuality => "high_quality",
            Self::Economy => "economy",
            Self::Auto => "auto",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct OrchestratorSection {
    pub model: Option<ModelRef>,
    pub preference: Option<WorkPreference>,
    pub thinking: Option<String>,
    /// `[orchestrator.routing]`: scoring weights and idle rotation per
    /// preference. Read it resolved through [`Config::routing_policy`].
    #[serde(deserialize_with = "routing_section")]
    pub routing: RoutingSection,
    /// Deprecated and ignored, whatever the value: selection is
    /// deterministic. Only the key's presence is kept, for
    /// [`warn_deprecated_once`].
    #[serde(deserialize_with = "present")]
    pub auto_explore: bool,
    /// Deprecated and ignored, like `auto_explore`.
    #[serde(deserialize_with = "present")]
    pub economy_explore: bool,
    /// Deprecated and ignored (was `"scored"` or `"random"`). Kept so old
    /// configs still load; [`warn_deprecated_once`] says so at startup.
    pub auto_strategy: Option<String>,
    /// Migration marker: keep the original top-level inputs live.
    pub legacy_compat: bool,
    // Removed settings fail the load instead of being silently ignored.
    #[serde(rename = "triage_model", deserialize_with = "removed_triage")]
    #[doc(hidden)]
    pub removed_triage_model: (),
    #[serde(rename = "judge_model", deserialize_with = "removed_triage")]
    #[doc(hidden)]
    pub removed_judge_model: (),
    #[serde(rename = "judger_model", deserialize_with = "removed_triage")]
    #[doc(hidden)]
    pub removed_judger_model: (),
}

/// Component weights of a worker's routing score. In TOML an array in
/// this order: `[success, cost, speed, tag, health]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RoutingWeights {
    pub success: f64,
    pub cost: f64,
    pub speed: f64,
    pub tag: f64,
    pub health: f64,
}

impl RoutingWeights {
    /// Allowed distance of the weights' sum from 1.
    const SUM_TOLERANCE: f64 = 1e-6;

    pub const fn from_array([success, cost, speed, tag, health]: [f64; 5]) -> Self {
        Self {
            success,
            cost,
            speed,
            tag,
            health,
        }
    }
}

/// Resolved routing settings of one preference.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RoutingMode {
    pub weights: RoutingWeights,
    /// Hours without a completed run before a model counts as idle.
    pub idle_hours: u64,
    /// Dispatches between two idle rotations.
    pub rotation_interval: u32,
}

/// Resolved `[orchestrator.routing]` (see [`Config::routing_policy`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RoutingPolicy {
    pub idle_rotation: bool,
    pub auto: RoutingMode,
    pub economy: RoutingMode,
    pub high_quality: RoutingMode,
}

impl Default for RoutingPolicy {
    fn default() -> Self {
        let mode = |weights, idle_hours, rotation_interval| RoutingMode {
            weights: RoutingWeights::from_array(weights),
            idle_hours,
            rotation_interval,
        };
        Self {
            idle_rotation: true,
            auto: mode([0.30, 0.10, 0.10, 0.25, 0.25], 24, 20),
            economy: mode([0.20, 0.40, 0.10, 0.10, 0.20], 24, 20),
            high_quality: mode([0.50, 0.05, 0.05, 0.20, 0.20], 48, 40),
        }
    }
}

impl RoutingPolicy {
    pub fn mode(&self, preference: WorkPreference) -> &RoutingMode {
        match preference {
            WorkPreference::Auto => &self.auto,
            WorkPreference::Economy => &self.economy,
            WorkPreference::HighQuality => &self.high_quality,
        }
    }
}

/// `[orchestrator.routing]` as written; an absent key keeps its default.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoutingSection {
    pub idle_rotation: Option<bool>,
    pub auto: RoutingModeSection,
    pub economy: RoutingModeSection,
    pub high_quality: RoutingModeSection,
}

/// One `[orchestrator.routing.<preference>]` table as written.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoutingModeSection {
    /// `[success, cost, speed, tag, health]`: all five, summing to 1.
    pub weights: Option<[f64; 5]>,
    pub idle_hours: Option<u64>,
    pub rotation_interval: Option<u32>,
}

impl RoutingModeSection {
    /// One year; also keeps the hours far from overflowing as milliseconds.
    const MAX_IDLE_HOURS: u64 = 8_760;

    fn validate(&self) -> Result<(), String> {
        if let Some(w) = &self.weights {
            if w.iter().any(|v| !v.is_finite() || *v < 0.0) {
                return Err("weights must be finite and not negative".into());
            }
            let sum: f64 = w.iter().sum();
            if (sum - 1.0).abs() > RoutingWeights::SUM_TOLERANCE {
                return Err(format!(
                    "weights [success, cost, speed, tag, health] must sum to 1 (got {sum})"
                ));
            }
        }
        if self
            .idle_hours
            .is_some_and(|h| !(1..=Self::MAX_IDLE_HOURS).contains(&h))
        {
            return Err(format!(
                "idle_hours must be between 1 and {}",
                Self::MAX_IDLE_HOURS
            ));
        }
        if self.rotation_interval == Some(0) {
            return Err("rotation_interval must be at least 1".into());
        }
        Ok(())
    }

    /// Fill absent keys from `d`; a table that fails validation (only
    /// possible for a config that skipped the loader) is `d` entirely.
    fn resolve(&self, d: RoutingMode) -> RoutingMode {
        if self.validate().is_err() {
            return d;
        }
        RoutingMode {
            weights: self.weights.map_or(d.weights, RoutingWeights::from_array),
            idle_hours: self.idle_hours.unwrap_or(d.idle_hours),
            rotation_interval: self.rotation_interval.unwrap_or(d.rotation_interval),
        }
    }
}

impl RoutingSection {
    fn validate(&self) -> Result<(), String> {
        for (name, mode) in [
            ("auto", &self.auto),
            ("economy", &self.economy),
            ("high_quality", &self.high_quality),
        ] {
            mode.validate()
                .map_err(|e| format!("[orchestrator.routing.{name}] {e}"))?;
        }
        Ok(())
    }

    pub fn resolve(&self) -> RoutingPolicy {
        let d = RoutingPolicy::default();
        RoutingPolicy {
            idle_rotation: self.idle_rotation.unwrap_or(d.idle_rotation),
            auto: self.auto.resolve(d.auto),
            economy: self.economy.resolve(d.economy),
            high_quality: self.high_quality.resolve(d.high_quality),
        }
    }
}

/// The `[orchestrator.routing]` table. The key once held a string; that
/// form still fails with its replacement instead of a type error.
fn routing_section<'de, D: serde::Deserializer<'de>>(d: D) -> Result<RoutingSection, D::Error> {
    // Quote the stale line back so the fix is a copy-paste deletion.
    let line = match toml::Value::deserialize(d) {
        Ok(table @ toml::Value::Table(_)) => {
            return table
                .try_into()
                .map_err(|e| serde::de::Error::custom(format!("[orchestrator.routing] {e}")))
        }
        Ok(toml::Value::String(v))
            if v.len() <= 40 && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') =>
        {
            format!("routing = \"{v}\"")
        }
        _ => "routing = ...".into(),
    };
    Err(serde::de::Error::custom(format!(
        "[orchestrator] routing was removed as a setting (it is now the [orchestrator.routing] table): delete the line `{line}` from [orchestrator]. Without a preference, workers already use the fixed [workers] default; for automatic selection set [orchestrator] preference = \"auto\", \"fast\" or \"high_quality\""
    )))
}

fn removed_triage<'de, D: serde::Deserializer<'de>>(_: D) -> Result<(), D::Error> {
    Err(serde::de::Error::custom(
        "[orchestrator] triage_model/judge_model was removed; delete the line. Auto now scores the eligible worker models locally",
    ))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct WorkersSection {
    /// Optional; unset means workers default to the orchestrator's current model.
    pub default: Option<ModelRef>,
    pub pool: Option<Vec<ModelRef>>,
    /// Exact qualified model IDs with a profile-specific classification.
    pub tiers: Option<BTreeMap<String, crate::models::Tier>>,
    /// Exact qualified model IDs → the hardest task (`easy` | `medium` |
    /// `hard`) the model takes. Unlisted models: frontier `hard`, else `medium`.
    pub max_difficulty: Option<BTreeMap<String, crate::agent::difficulty::Difficulty>>,
    pub fallback: Option<Vec<ModelRef>>,
    pub fallback_cross_account: Option<bool>,
    pub overrides: Option<BTreeMap<String, ModelRef>>,
    pub auto_worktree: Option<bool>,
    /// Minutes a finished worktree waits for a dirty main tree to become
    /// clean before it stays `pending` for `/agents merge` (default 10;
    /// 0 = do not wait).
    pub merge_wait_minutes: Option<u64>,
    /// Separate intersection predicate, preserving permissions when either
    /// layer uses account/*. Never authorize directly from `pool` alone.
    #[serde(skip)]
    pub project_pool: Option<Vec<ModelRef>>,
}

impl WorkersSection {
    pub fn fallback_cross_account(&self) -> bool {
        self.fallback_cross_account.unwrap_or(true)
    }

    /// Check the global whitelist (absent means unrestricted), then apply
    /// the optional, independently matched project restriction.
    pub fn allows_model(&self, account: &str, model: &str, default_account: &str) -> bool {
        let allows = |pool: &Option<Vec<ModelRef>>| {
            pool.as_ref()
                .is_none_or(|p| p.iter().any(|r| r.matches(account, model, default_account)))
        };
        allows(&self.pool) && allows(&self.project_pool)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct BudgetSection {
    pub max_tokens_per_run: Option<u64>,
    pub max_frontier_parallel: Option<usize>,
    pub per_model_tokens: Option<BTreeMap<String, u64>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct VerifySection {
    /// Legacy command, used for each stage without a specific override.
    pub command: Option<String>,
    /// Cheap check in a changed worktree before it merges.
    pub premerge_command: Option<String>,
    /// Integration check after a batch lands changes.
    pub postbatch_command: Option<String>,
    /// Upper bound for one verify run, in seconds (default 600).
    pub timeout_secs: Option<u64>,
}

/// Value of `[experimental] orchestrator` when the key is absent
/// everywhere. See [`ExperimentalConfig::orchestrator_enabled`].
pub const DEFAULT_ORCHESTRATOR: bool = true;

/// `[experimental]` config: feature flags not yet promoted to a
/// top-level, stable setting.
///
/// Fields are `Option` so the global→project merge can tell "unset"
/// from "explicitly set to the default value". With a plain `bool` and
/// a non-`false` default, a project file saying `orchestrator = true`
/// is indistinguishable from an empty section, so the section-level
/// merge would discard it and silently fall back to the global value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ExperimentalConfig {
    /// Enables orchestrator mode (ORC-01..ORC-06): a dispatch-only tool
    /// registry plus a coordinator system prompt that plans and
    /// delegates every concrete job to an agent instead of reading,
    /// editing, or running shell commands itself.
    ///
    /// TUI only — print mode (`nanopi -p`) ignores this flag entirely
    /// (D-01), so a scripted run keeps its full tool set. Default
    /// `true`: the interactive main flow is an orchestrator. Opt out
    /// with:
    ///
    /// ```toml
    /// [experimental]
    /// orchestrator = false
    /// ```
    ///
    /// `None` means the key was absent; read it through
    /// [`Self::orchestrator_enabled`] rather than unwrapping here, so
    /// the default lives in exactly one place.
    pub orchestrator: Option<bool>,
    /// ISSUE #5 experiment: compact a quiet TUI session after this many
    /// seconds without activity. Absent (default) or 0 = off.
    pub idle_compact_after_secs: Option<u64>,
}

impl ExperimentalConfig {
    /// Idle compaction delay; `None` when the experiment is off.
    pub fn idle_compact_after(&self) -> Option<std::time::Duration> {
        self.idle_compact_after_secs
            .filter(|&s| s > 0)
            .map(std::time::Duration::from_secs)
    }

    /// Whether orchestrator mode is on, resolving an absent key to
    /// [`DEFAULT_ORCHESTRATOR`].
    pub fn orchestrator_enabled(&self) -> bool {
        self.orchestrator.unwrap_or(DEFAULT_ORCHESTRATOR)
    }

    /// Whether the key was written out explicitly (either value), as
    /// opposed to falling back to the default. Lets a caller tell "the
    /// user asked for orchestrator mode" from "nobody said anything".
    pub fn orchestrator_is_explicit(&self) -> bool {
        self.orchestrator.is_some()
    }
}

/// `[agent]` as it appears in a config file: every key optional, so the
/// global→project merge can tell "absent" from "explicitly set to the
/// built-in default" and can fall through FIELD BY FIELD (a project that
/// sets only `max_turns` keeps the global `max_concurrency`). Resolve to
/// the effective limits with [`AgentSection::resolve`].
///
/// The TOML shape is identical to the resolved [`AgentConfig`]; only
/// the Rust type differs. Unknown keys are ignored as before.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct AgentSection {
    pub max_live: Option<usize>,
    pub max_concurrency: Option<usize>,
    pub max_turns: Option<u32>,
    pub token_budget: Option<u64>,
    pub timeout_secs: Option<u64>,
    pub archive_keep_days: Option<u64>,
}

impl AgentSection {
    /// Field-level merge: `b` (higher priority) wins wherever it set a
    /// key, otherwise `a` is kept.
    fn merge(a: Self, b: Self) -> Self {
        Self {
            max_live: b.max_live.or(a.max_live),
            max_concurrency: b.max_concurrency.or(a.max_concurrency),
            max_turns: b.max_turns.or(a.max_turns),
            token_budget: b.token_budget.or(a.token_budget),
            timeout_secs: b.timeout_secs.or(a.timeout_secs),
            archive_keep_days: b.archive_keep_days.or(a.archive_keep_days),
        }
    }

    /// Effective limits: absent keys take [`AgentConfig::default`].
    /// Call this after merging, never before.
    pub fn resolve(&self) -> AgentConfig {
        let d = AgentConfig::default();
        AgentConfig {
            max_live: self.max_live.unwrap_or(d.max_live),
            max_concurrency: self.max_concurrency.unwrap_or(d.max_concurrency),
            max_turns: self.max_turns.unwrap_or(d.max_turns),
            token_budget: self.token_budget.or(d.token_budget),
            timeout_secs: self.timeout_secs.unwrap_or(d.timeout_secs),
            archive_keep_days: self.archive_keep_days.unwrap_or(d.archive_keep_days),
        }
    }
}

/// Resolved `[agent]` limits: caps for orchestrator-spawned
/// `nanopi -p` children. Built from [`AgentSection`] after the config
/// layers are merged (see [`Config::agent_config`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentConfig {
    /// Max simultaneously tracked (non-terminal) children. Default 8.
    pub max_live: usize,
    /// Max children running at once; the rest queue. Default 4.
    pub max_concurrency: usize,
    /// Per-child turn limit. Default 200 (long tasks run to hundreds of
    /// tool calls).
    pub max_turns: u32,
    /// Optional per-child token budget, cumulative over every model call
    /// (each call counts its uncached input again). Default `None`:
    /// unlimited — children are bounded by `max_turns` / `timeout_secs`
    /// and by any account-level `[budget]` instead.
    pub token_budget: Option<u64>,
    /// Per-child wall-clock timeout in seconds. Default 10_800 (3 h).
    pub timeout_secs: u64,
    /// Auto-prune runs older than this many days at startup (slimmed to
    /// their core files, see `archive::auto_prune`). Default 2; 0 disables.
    pub archive_keep_days: u64,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_live: 8,
            max_concurrency: 4,
            max_turns: 200,
            token_budget: None,
            timeout_secs: 10_800,
            archive_keep_days: 2,
        }
    }
}

/// `[session]` as it appears in a config file: every key optional, so
/// the global→project merge falls through field by field exactly like
/// [`AgentSection`]. Resolve with [`SessionSection::resolve`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct SessionSection {
    pub keep_days: Option<u64>,
    pub max_total_mb: Option<u64>,
}

impl SessionSection {
    /// Field-level merge: `b` (higher priority) wins wherever it set a
    /// key, otherwise `a` is kept.
    fn merge(a: Self, b: Self) -> Self {
        Self {
            keep_days: b.keep_days.or(a.keep_days),
            max_total_mb: b.max_total_mb.or(a.max_total_mb),
        }
    }

    /// Effective policy: absent keys take [`SessionConfig::default`].
    /// Call this after merging, never before.
    pub fn resolve(&self) -> SessionConfig {
        let d = SessionConfig::default();
        SessionConfig {
            keep_days: self.keep_days.unwrap_or(d.keep_days),
            max_total_mb: self.max_total_mb.unwrap_or(d.max_total_mb),
        }
    }
}

/// `[compaction]` as written in a config file; every key optional and
/// merged field by field.
///
/// ```toml
/// [compaction]
/// auto_compact = false   # only threshold safety compaction and /compact
/// resume_min_tokens = 128000  # quit / resume / switch pass only above this
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct CompactionSection {
    /// Default on: quit / resume / model-switch eligibility checks (and idle
    /// compaction when `[experimental] idle_compact_after_secs` is set).
    /// Off: the original behavior — near-window safety compaction and
    /// manual `/compact` only.
    pub auto_compact: Option<bool>,
    /// Estimated context tokens below which a quit / resume / switch pass
    /// is skipped (`below-size`). Near-window safety compaction ignores
    /// it. Default [`DEFAULT_RESUME_MIN_TOKENS`].
    pub resume_min_tokens: Option<u64>,
}

/// Default `[compaction] resume_min_tokens`.
pub const DEFAULT_RESUME_MIN_TOKENS: u64 = 128_000;

impl CompactionSection {
    fn merge(a: Self, b: Self) -> Self {
        Self {
            auto_compact: b.auto_compact.or(a.auto_compact),
            resume_min_tokens: b.resume_min_tokens.or(a.resume_min_tokens),
        }
    }
}

/// `[watchdog]` as written in a config file: every key optional, merged
/// field by field. Resolve with [`WatchdogSection::resolve`]. Times are
/// seconds, counts are counts, `pct` is a whole percentage.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct WatchdogSection {
    /// Master switch. Default on: the watchdog costs local I/O only.
    pub enabled: Option<bool>,
    pub stream_silence_secs: Option<u64>,
    pub headers_slow_secs: Option<u64>,
    pub tool_overrun_min_secs: Option<u64>,
    pub tool_overrun_cold_bash_secs: Option<u64>,
    pub tool_overrun_cold_other_secs: Option<u64>,
    pub tool_silent_secs: Option<u64>,
    pub same_failing_calls: Option<u64>,
    pub edit_failures: Option<u64>,
    pub retry_storm_count: Option<u64>,
    pub retry_storm_wait_secs: Option<u64>,
    pub retry_storm_continuations: Option<u64>,
    pub heartbeat_lost_secs: Option<u64>,
    pub no_progress_secs: Option<u64>,
    /// `step_overdue`: one plan step running longer than this many minutes.
    pub step_max_minutes: Option<u64>,
    pub unknown_pct: Option<u64>,
    pub unknown_min_secs: Option<u64>,
    /// `no_edits`: tool calls of a task to change files with no file change;
    /// 0 disables.
    pub no_edit_calls: Option<u64>,
}

impl WatchdogSection {
    /// Field-level merge: `b` (higher priority) wins wherever it set a key.
    fn merge(a: Self, b: Self) -> Self {
        Self {
            enabled: b.enabled.or(a.enabled),
            stream_silence_secs: b.stream_silence_secs.or(a.stream_silence_secs),
            headers_slow_secs: b.headers_slow_secs.or(a.headers_slow_secs),
            tool_overrun_min_secs: b.tool_overrun_min_secs.or(a.tool_overrun_min_secs),
            tool_overrun_cold_bash_secs: b
                .tool_overrun_cold_bash_secs
                .or(a.tool_overrun_cold_bash_secs),
            tool_overrun_cold_other_secs: b
                .tool_overrun_cold_other_secs
                .or(a.tool_overrun_cold_other_secs),
            tool_silent_secs: b.tool_silent_secs.or(a.tool_silent_secs),
            same_failing_calls: b.same_failing_calls.or(a.same_failing_calls),
            edit_failures: b.edit_failures.or(a.edit_failures),
            retry_storm_count: b.retry_storm_count.or(a.retry_storm_count),
            retry_storm_wait_secs: b.retry_storm_wait_secs.or(a.retry_storm_wait_secs),
            retry_storm_continuations: b.retry_storm_continuations.or(a.retry_storm_continuations),
            heartbeat_lost_secs: b.heartbeat_lost_secs.or(a.heartbeat_lost_secs),
            no_progress_secs: b.no_progress_secs.or(a.no_progress_secs),
            step_max_minutes: b.step_max_minutes.or(a.step_max_minutes),
            unknown_pct: b.unknown_pct.or(a.unknown_pct),
            unknown_min_secs: b.unknown_min_secs.or(a.unknown_min_secs),
            no_edit_calls: b.no_edit_calls.or(a.no_edit_calls),
        }
    }

    /// Effective policy: absent keys keep the design defaults.
    pub fn resolve(&self) -> WatchdogConfig {
        let d = WatchdogConfig::default();
        let ms = |secs: Option<u64>, default: u64| secs.map_or(default, |s| s.saturating_mul(1000));
        WatchdogConfig {
            enabled: self.enabled.unwrap_or(d.enabled),
            stream_silence_ms: ms(self.stream_silence_secs, d.stream_silence_ms),
            headers_slow_ms: ms(self.headers_slow_secs, d.headers_slow_ms),
            tool_overrun_min_ms: ms(self.tool_overrun_min_secs, d.tool_overrun_min_ms),
            tool_overrun_cold_bash_ms: ms(
                self.tool_overrun_cold_bash_secs,
                d.tool_overrun_cold_bash_ms,
            ),
            tool_overrun_cold_other_ms: ms(
                self.tool_overrun_cold_other_secs,
                d.tool_overrun_cold_other_ms,
            ),
            tool_silent_ms: ms(self.tool_silent_secs, d.tool_silent_ms),
            same_failing_calls: self.same_failing_calls.unwrap_or(d.same_failing_calls),
            edit_failures: self.edit_failures.unwrap_or(d.edit_failures),
            retry_storm_count: self.retry_storm_count.unwrap_or(d.retry_storm_count),
            retry_storm_wait_ms: ms(self.retry_storm_wait_secs, d.retry_storm_wait_ms),
            retry_storm_continuations: self
                .retry_storm_continuations
                .unwrap_or(d.retry_storm_continuations),
            heartbeat_lost_ms: ms(self.heartbeat_lost_secs, d.heartbeat_lost_ms),
            no_progress_ms: ms(self.no_progress_secs, d.no_progress_ms),
            step_max_ms: self
                .step_max_minutes
                .map_or(d.step_max_ms, |m| m.saturating_mul(60_000)),
            unknown_pct: self.unknown_pct.unwrap_or(d.unknown_pct),
            unknown_min_ms: ms(self.unknown_min_secs, d.unknown_min_ms),
            no_edit_calls: self.no_edit_calls.unwrap_or(d.no_edit_calls),
        }
    }
}

/// Default `headers_slow` threshold: 3/4 of the provider header timeout, so
/// a slow `headers` wait is reported before the timeout ends the try.
pub fn headers_slow_default_ms() -> u64 {
    let cap = u64::try_from(crate::provider::HEADER_TIMEOUT.as_millis()).unwrap_or(u64::MAX);
    cap / 4 * 3
}

/// Resolved `[watchdog]` policy (design §3.2 defaults).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchdogConfig {
    pub enabled: bool,
    pub stream_silence_ms: u64,
    pub headers_slow_ms: u64,
    pub tool_overrun_min_ms: u64,
    pub tool_overrun_cold_bash_ms: u64,
    pub tool_overrun_cold_other_ms: u64,
    pub tool_silent_ms: u64,
    pub same_failing_calls: u64,
    pub edit_failures: u64,
    pub retry_storm_count: u64,
    pub retry_storm_wait_ms: u64,
    pub retry_storm_continuations: u64,
    pub heartbeat_lost_ms: u64,
    pub no_progress_ms: u64,
    /// `step_overdue` limit for one plan step (`step_max_minutes`).
    pub step_max_ms: u64,
    pub unknown_pct: u64,
    pub unknown_min_ms: u64,
    /// `no_edits` threshold in tool calls; 0 disables.
    pub no_edit_calls: u64,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            stream_silence_ms: 60_000,
            // Must sit below the adapters' per-try header timeout, or the
            // span is cut by the timeout before the rule can ever fire
            // (the design's 180 s was unreachable under a 60 s cap). Three
            // quarters of it: 45 s with the shipped 60 s timeout.
            headers_slow_ms: headers_slow_default_ms(),
            tool_overrun_min_ms: 120_000,
            tool_overrun_cold_bash_ms: 30 * 60_000,
            tool_overrun_cold_other_ms: 5 * 60_000,
            tool_silent_ms: 600_000,
            same_failing_calls: 3,
            edit_failures: 4,
            retry_storm_count: 5,
            retry_storm_wait_ms: 300_000,
            retry_storm_continuations: 2,
            // 180 s: a busy machine or a long synchronous step can delay the
            // 15 s heartbeat well past a minute without anything being wrong.
            heartbeat_lost_ms: 180_000,
            no_progress_ms: 900_000,
            // A plan step should fit in 30 minutes; longer means it was
            // not split finely enough.
            step_max_ms: 30 * 60_000,
            unknown_pct: 10,
            unknown_min_ms: 60_000,
            no_edit_calls: 40,
        }
    }
}

/// Resolved `[session]` retention policy for `~/.nanopi/sessions/`
/// (see `crate::session_gc`). Both rules skip protected sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionConfig {
    /// Delete session files not modified for this many days. Default
    /// 30; 0 disables the age rule.
    pub keep_days: u64,
    /// After the age rule, delete the oldest sessions until the
    /// directory totals at most this many MiB. Default 500; 0 disables
    /// the size cap.
    pub max_total_mb: u64,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            keep_days: 30,
            max_total_mb: 500,
        }
    }
}

/// Global tool execution mode. Deserialized from
/// `tool_exec_mode = "parallel" | "sequential"` in config.toml.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecMode {
    Parallel,
    Sequential,
}

impl Default for ToolExecMode {
    fn default() -> Self {
        Self::Parallel
    }
}

/// v0.11.0: one WASM extension declaration.
///
/// ```toml
/// [[extensions]]
/// path = "~/.nanopi/extensions/query_tool.wasm"
/// ```
///
/// `path` may also point at a directory; every `*.wasm` inside (one
/// level) is loaded as an extension. When `allow_network` /
/// `allow_fs` are true, the plugin's `host-http-get` / `host-fs-read`
/// calls are forwarded to the host's actual network / filesystem;
/// otherwise those host functions return an in-band `error: `-prefixed
/// string. In-band rather than a trap so a plugin can handle a denied
/// capability as an ordinary failure instead of dying.
/// `deny_unknown_fields` is what turns a typo'd grant
/// (`allow_stroe = true`, `allow_contxt = true`) into a parse error
/// instead of a silently-ignored no-op. The failure it prevents is
/// specific and bad: the user believes they granted a capability, the
/// plugin is refused every call, and nothing anywhere says why — the
/// config looks right because the misspelled key is simply not a key.
/// A grant is exactly the kind of setting that must not fail quietly.
///
/// This was a DELIBERATE DEFERRED DECISION from stage 1, not an
/// oversight: the stage-1 plan pinned the gap with a test whose doc
/// comment said flipping it had to be deliberate and visible. This is
/// that flip, and it supersedes that pin.
///
/// The cost is acknowledged rather than hidden: a config carrying a
/// stray key that loads today will now fail loudly, which is a
/// behaviour change for existing users. No `alias` softens it, same as
/// the retired hook keys in `settings.rs`. Every `[[extensions]]` key
/// appearing in `config.toml.example`, both READMEs,
/// `docs/v0.12-events.md`, `docs/v0.12-manual-test-plan.md` and
/// `docs/pi-vs-nanopi.md` was surveyed and is a real field. (Stage 2's
/// survey found exactly one undefined key anywhere, `allow_tools` in
/// `docs/plugin-capabilities.md` §2.5's stage-3 example; stage 3 made it
/// a real field, so the survey now has no exceptions.)
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExtensionConfig {
    /// `.wasm` file or directory of `.wasm` files. Supports `~/` and
    /// `$HOME/` expansion.
    pub path: PathBuf,
    /// If `path` is a directory, load at most this many files
    /// (default: 64). Cheap protection against a misconfigured glob.
    pub max_files: usize,
    /// Enable the `host-http-get` host function for this plugin.
    /// Default: `false` — most plugins can do their work without it.
    pub allow_network: bool,
    /// Enable the `host-fs-read` host function (read-only).
    /// Default: `false`.
    pub allow_fs: bool,

    /// v0.12: enable `host-store-get` / `host-store-set` — this
    /// plugin's own keyed store at
    /// `~/.nanopi/extensions/<stem>/store.json`. Default: `false`.
    ///
    /// Gated rather than free because state that survives a restart is
    /// a different capability from state in the instance's memory:
    /// combined with `allow_network = true` it is a durable profile of
    /// the user that can leave the machine, which is why that
    /// combination warns at plugin load
    /// (`docs/plugin-capabilities.md` §3).
    ///
    /// The plugin supplies KEYS, never paths — the host owns the
    /// mapping to a file — so this grants no filesystem reach that
    /// `allow_fs` would otherwise cover. Identity is the `.wasm` file
    /// stem, so two plugins with the same stem where either sets this
    /// are a load error rather than a silent shared store.
    pub allow_store: bool,

    /// v0.12: enable `host-set-context` — text this plugin declares is
    /// folded into the system prompt at turn assembly, under a header
    /// naming the plugin. Default: `false`.
    ///
    /// Gated because the plugin is writing text the MODEL READS AS
    /// INSTRUCTION. That is a different kind of capability from
    /// `allow_fs` or `allow_store`: those let a plugin learn things,
    /// this one lets it change what the agent believes. Combined with
    /// `allow_network = true` it lets a remote source shape the agent's
    /// behaviour, which is why that combination warns at plugin load
    /// (`docs/plugin-capabilities.md` §3).
    ///
    /// Bounded at 4 KiB per plugin, replace-not-append, and every
    /// change is announced in the user's scrollback — a contribution is
    /// invisible by nature, since the user never sees the system
    /// prompt.
    pub allow_context: bool,
    /// Built-in tools this plugin may invoke through `host-call-tool`
    /// (`docs/plugin-capabilities.md` §2.5). Empty — the default —
    /// denies every tool.
    ///
    /// PER TOOL, not per plugin, and that is the whole point. `bash` is
    /// arbitrary execution: it walks straight past `allow_fs`'s cwd
    /// confinement and past `url_allowlist`'s per-host approval, so a
    /// single `allow_tools = true` would make every other grant on the
    /// plugin decorative. `allow_tools = ["find", "read"]` expresses
    /// "may walk and read, may not write or exec", which no per-plugin
    /// flag can. Listing `bash` warns at plugin load.
    ///
    /// Empty denies everything rather than allowing everything, the
    /// same direction `url_allowlist` and `events` already take.
    ///
    /// A name here that is not a built-in (`bash`, `edit`, `find`,
    /// `grep`, `ls`, `read`, `write`) is a LOAD ERROR for that plugin,
    /// not a silent no-op — the same rule a retired hook key follows.
    /// A plugin's own tools are not addressable: `host-call-tool`
    /// reaches built-in tools only.
    pub allow_tools: Vec<String>,

    /// v0.12: enable `host-send-user-message` — this plugin may start or
    /// steer a turn with text of its own choosing
    /// (`docs/plugin-capabilities.md` §2.4). Default: `false`.
    ///
    /// **This is the only grant that spends the user's money.** Every
    /// other capability lets a plugin learn something, change what the
    /// agent believes, or run a tool the user could have run; this one
    /// makes the agent take a turn against a provider and bill for it.
    /// A plugin subscribed to `turn_start` that calls it without a guard
    /// is an unbounded loop with a price tag, which is why §2.4 mandates
    /// two loop-guard rules and why stage 4 added a third — a per-session
    /// cap on turns one plugin may cause
    /// (`plugin_send::MAX_PLUGIN_TURNS_PER_SESSION`).
    ///
    /// The text is ALWAYS echoed to the user verbatim, attributed to the
    /// plugin. There is no silent path: a message the host accepts is a
    /// message the user sees, and a message the host refuses is refused
    /// in band with a reason, never dropped (invariant 9).
    ///
    /// Off in headless (`nanopi -p`) regardless of this flag — the whole
    /// path is TUI-only, and the call is refused rather than no-op'd.
    pub allow_send_message: bool,

    /// Hosts `host-http-get` may reach. Empty denies every URL, so
    /// `allow_network = true` alone reaches nothing. Compared against
    /// the URL's parsed host, never a substring.
    ///
    /// Three spellings: `example.com` covers the host and its
    /// subdomains (and any port); `*.example.com` covers only the
    /// subdomains; `*` covers any `http`/`https` host, for plugins
    /// whose host set isn't knowable in advance. `*` is warned about
    /// at load — it leaves `allow_network` as the only gate. A star
    /// elsewhere (`api.*.com`) is refused, not widened.
    ///
    /// Effective only when `allow_network = true`.
    pub url_allowlist: Vec<String>,

    /// v0.12.0: lifecycle events this plugin is GRANTED, as PI's names
    /// (`tool_execution_start`, not `pre_tool_use` — see
    /// `docs/v0.12-events.md` §2.1). Absent or empty grants nothing.
    ///
    /// Delivery requires the event to be in BOTH this list and the
    /// plugin's own `list-events` — the config grants, the plugin only
    /// asks (§4.2). Validation of the names themselves happens at plugin
    /// load, not here (see `agent::hook::parse_event_grants`), so an
    /// unknown or retired name in this list is never a config-load error
    /// in the stock (non-wasm) binary.
    ///
    /// This grant is a LARGER capability jump than `allow_fs` or
    /// `allow_network`: a `tool_execution_start` subscriber sees every
    /// tool call's arguments, and an `input` subscriber sees every
    /// prompt the user types — previously a plugin saw only what the
    /// model chose to hand it as tool arguments. Combined with
    /// `allow_network = true` this is an exfiltration channel, which is
    /// why that combination warns at plugin load (§5.1).
    pub events: Vec<String>,
}

impl Default for ExtensionConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            max_files: 64,
            allow_network: false,
            allow_fs: false,
            allow_store: false,
            allow_context: false,
            allow_tools: Vec::new(),
            allow_send_message: false,
            url_allowlist: Vec::new(),
            events: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SkillsConfig {
    /// Names to hide even if discovered on disk.
    pub disabled: Vec<String>,
    /// Extra directories to scan for skills, in addition to
    /// `~/.nanopi/skills` and `<cwd>/.nanopi/skills`. Reserved for a
    /// future release — currently unused by the loader (callers pass
    /// dirs directly through `LoadSkillsOptions`).
    pub extra_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct TrustConfig {
    /// One of: `ask`, `always`, `never`. Default `ask`.
    pub default: Option<String>,
}

fn qualified_disabled_models<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<crate::account::ModelRef>, D::Error> {
    let refs = <Vec<crate::account::ModelRef> as serde::Deserialize>::deserialize(d)?;
    if refs.iter().any(|r| r.account().is_none()) {
        return Err(serde::de::Error::custom(
            "disabled_models requires account/model or account/*",
        ));
    }
    Ok(refs)
}

pub(crate) fn disabled_model(
    rules: &[crate::account::ModelRef],
    account: &str,
    model: &str,
) -> Option<String> {
    rules
        .iter()
        .find(|r| r.matches(account, model, ""))
        .map(|r| format!("disabled by profile rule {r}"))
}

impl Config {
    /// The configured named endpoint, unless the migration marker keeps the
    /// profile on the legacy connection settings.
    pub fn named_model(&self) -> Option<&ModelRef> {
        self.orchestrator
            .as_ref()
            .filter(|o| !o.legacy_compat)
            .and_then(|o| o.model.as_ref())
            .filter(|m| m.account().is_some())
    }

    pub fn work_preference(&self) -> Option<WorkPreference> {
        self.orchestrator.as_ref().and_then(|o| o.preference)
    }

    /// `[orchestrator.routing]` with defaults filled in (validated at load).
    pub fn routing_policy(&self) -> RoutingPolicy {
        self.orchestrator
            .as_ref()
            .map(|o| o.routing.resolve())
            .unwrap_or_default()
    }

    /// Effective global tool execution mode: the merged value, or
    /// `ToolExecMode::default()` (parallel) when no layer set it.
    pub fn tool_exec_mode(&self) -> ToolExecMode {
        self.tool_exec_mode.unwrap_or_default()
    }

    /// Effective `[agent]` limits after merging, defaults filled in.
    pub fn agent_config(&self) -> AgentConfig {
        self.agent.resolve()
    }

    /// Effective `[session]` retention policy after merging, defaults
    /// filled in.
    pub fn session_config(&self) -> SessionConfig {
        self.session.resolve()
    }

    /// Effective `[compaction] auto_compact` (default true).
    pub fn auto_compact(&self) -> bool {
        self.compaction.auto_compact.unwrap_or(true)
    }

    /// Effective `[compaction] resume_min_tokens` (default 128 000).
    pub fn resume_min_tokens(&self) -> u64 {
        self.compaction
            .resume_min_tokens
            .unwrap_or(DEFAULT_RESUME_MIN_TOKENS)
    }

    /// Effective `[watchdog]` policy after merging, defaults filled in.
    pub fn watchdog_config(&self) -> WatchdogConfig {
        self.watchdog.resolve()
    }
}

/// Load and merge configs from global + project-local. Missing files are
/// silently ignored (use defaults). Malformed TOML is a hard error.
///
/// The global layer is the active profile's file (see `crate::profile`),
/// which is `~/.nanopi/config.toml` unless a profile is selected.
pub fn load_config(cwd: &Path) -> Result<Config, ConfigError> {
    load_config_from(crate::paths::global_config_path().as_deref(), cwd)
}

/// True when `path` is `<nanopi home>/config.toml` (the default
/// profile), compared after resolving symlinks.
fn is_home_config(path: &Path) -> bool {
    let Some(home) = crate::paths::nanopi_home() else {
        return false;
    };
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(path) == canon(&home.join("config.toml"))
}

/// [`load_config`] with an explicit global file, so a profile can be
/// loaded (and validated) before it is made active.
pub fn load_config_from(global_path: Option<&Path>, cwd: &Path) -> Result<Config, ConfigError> {
    load_config_layers(global_path, Some(cwd.join(".nanopi/config.toml")))
}

/// Read the saved profile without applying project overrides.
pub(crate) fn load_profile_config(path: &Path) -> Result<Config, ConfigError> {
    load_config_layers(Some(path), None)
}

/// Warnings for keys that still parse but are ignored (design §12.5).
/// Worker selection is deterministic, so the old random-selection keys
/// load with any value and are dropped with a note.
pub fn deprecation_warnings(cfg: &Config) -> Vec<String> {
    let Some(o) = cfg.orchestrator.as_ref() else {
        return Vec::new();
    };
    [
        ("auto_strategy", o.auto_strategy.is_some()),
        ("auto_explore", o.auto_explore),
        ("economy_explore", o.economy_explore),
    ]
    .into_iter()
    .filter(|(_, set)| *set)
    .map(|(key, _)| {
        format!(
            "[orchestrator] {key} is deprecated and ignored; worker selection is \
             deterministic (weights: [orchestrator.routing])"
        )
    })
    .collect()
}

/// Print [`deprecation_warnings`] at most once per process — a startup
/// notice, never an error: the old value loads and changes nothing.
pub fn warn_deprecated_once(cfg: &Config) {
    static SHOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let warnings = deprecation_warnings(cfg);
    if warnings.is_empty() || SHOWN.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    for warning in warnings {
        crate::note!("nanopi: {warning}");
    }
}

fn load_config_layers(
    global_path: Option<&Path>,
    local_path: Option<PathBuf>,
) -> Result<Config, ConfigError> {
    let mut merged = Config::default();

    if let Some(path) = global_path {
        if path.exists() {
            merged = load_one(path)?;
            check_account_placement(&merged, path, false)?;
            validate_watch(&merged.watch, path)?;
        }
    }

    // Started in the home directory, the "project" file is
    // `~/.nanopi/config.toml` — the default profile's own file. Layering
    // it over another profile would silently undo the switch (the
    // default's model and endpoint win), so it only counts as a project
    // file when it is not nanopi's home config.
    if let Some(local_path) = local_path.filter(|p| p.exists() && !is_home_config(p)) {
        let mut local = load_one(&local_path)?;
        check_account_placement(&local, &local_path, true)?;
        let project_pool = local.workers.take().and_then(|w| w.pool);
        // Same seam as the pool: never merged, only carried to the TUI,
        // which runs it only when the project is trusted.
        let project_watch = std::mem::take(&mut local.watch);
        // Hooks too: a project's hook commands must not run unless the
        // project is trusted, so they never enter the merged `hooks`.
        let project_hooks = std::mem::take(&mut local.hooks);
        validate_watch(&project_watch, &local_path)?;
        validate_watch_layers(&merged.watch, &project_watch, &local_path)?;
        if merged.work_preference().is_some() && merged.workers.is_none() {
            merged.workers = Some(WorkersSection::default());
        }
        if let Some(workers) = &mut merged.workers {
            workers.project_pool = project_pool;
        }
        merged = merge(merged, local);
        merged.project_watch = project_watch;
        merged.project_hooks = project_hooks;
    }

    // The validators name the active profile's file; when loading some
    // other file (a profile about to be switched to), name that one.
    validate_tool_exec_overrides(&merged)
        .and_then(|()| validate_agent(&merged))
        .map_err(|e| match (e, global_path) {
            (ConfigError::Toml { source, .. }, Some(p)) => ConfigError::Toml {
                path: p.to_path_buf(),
                source,
            },
            (e, _) => e,
        })?;

    warn_deprecated_once(&merged);

    Ok(merged)
}

/// A dispatch may change cwd. Apply that project's restriction in addition
/// to (never instead of) the profile and the starting project's pool.
pub(crate) fn project_worker_pool(cwd: &Path) -> Result<Option<WorkersSection>, String> {
    let path = cwd.join(".nanopi/config.toml");
    if !path.exists() || is_home_config(&path) {
        return Ok(None);
    }
    let cfg = load_one(&path).map_err(|_| "Cannot read dispatch project's worker restrictions")?;
    check_account_placement(&cfg, &path, true)
        .map_err(|_| "Invalid dispatch project worker restrictions")?;
    Ok(cfg.workers)
}

fn check_account_placement(cfg: &Config, path: &Path, project: bool) -> Result<(), ConfigError> {
    if let Some(Err(e)) = cfg.orchestrator.as_ref().map(|o| o.routing.validate()) {
        return Err(ConfigError::Toml {
            path: path.to_owned(),
            source: toml::de::Error::custom(e),
        });
    }
    let error = if cfg
        .budget
        .as_ref()
        .is_some_and(|b| b.max_frontier_parallel == Some(0))
    {
        Some("budget.max_frontier_parallel must be positive")
    } else if cfg.misplaced_accounts {
        Some("account definitions belong in the global accounts.toml, not config.toml")
    } else if project && !cfg.disabled_models.is_empty() {
        Some("disabled_models belongs in the profile, not the project config")
    } else if project
        && (cfg.orchestrator.is_some()
            || cfg.budget.is_some()
            || cfg.verify.is_some()
            || cfg.workers.as_ref().is_some_and(|w| {
                w.default.is_some()
                    || w.fallback.is_some()
                    || w.tiers.is_some()
                    || w.max_difficulty.is_some()
                    || w.fallback_cross_account.is_some()
                    || w.overrides.is_some()
                    || w.auto_worktree.is_some()
                    || w.merge_wait_minutes.is_some()
            }))
    {
        Some("project config may only restrict routing via [workers] pool")
    } else {
        None
    };
    match error {
        None => Ok(()),
        Some(e) => Err(ConfigError::Toml {
            path: path.to_owned(),
            source: toml::de::Error::custom(e),
        }),
    }
}

/// A `[tool_exec_overrides]` key must name a real built-in tool.
///
/// Same rule as a retired hook key and an `allow_tools` entry naming a
/// tool that does not exist: refused at load, naming the valid set.
/// A misspelled `bahs = "sequential"` would otherwise parse clean and
/// change nothing, and the user would conclude that concurrent bash is
/// simply still broken.
///
/// Checked after the merge, not inside `load_one`, so a key set
/// globally and corrected locally is judged on the value that actually
/// takes effect.
///
/// Deliberately limited to BUILT-INS. Plugin tools are not known until
/// `[[extensions]]` load, which happens after this, and a plugin's own
/// `Tool::execution_mode` already governs it; accepting arbitrary names
/// here would trade this error for the silent no-op it exists to
/// prevent.
fn validate_tool_exec_overrides(cfg: &Config) -> Result<(), ConfigError> {
    let known = crate::tool::ToolRegistry::standard().names();
    let unknown: Vec<&str> = cfg
        .tool_exec_overrides
        .keys()
        .map(String::as_str)
        .filter(|k| !known.iter().any(|n| n == k))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let path = crate::paths::global_config_path().unwrap_or_else(|| PathBuf::from("config.toml"));
    Err(ConfigError::Toml {
        path,
        source: toml::de::Error::custom(format!(
            "[tool_exec_overrides] names {}, which {} not a built-in tool. \
             Valid names: {}. (Plugin tools are governed by their own \
             executionMode and cannot be overridden here.)",
            unknown
                .iter()
                .map(|u| format!("`{u}`"))
                .collect::<Vec<_>>()
                .join(", "),
            if unknown.len() == 1 { "is" } else { "are" },
            known.join(", ")
        )),
    })
}

/// `[agent]` caps of 0 would silently disable agents
/// (`max_live = 0` refuses every spawn, `timeout_secs = 0` times every
/// child out at once), so they are refused at load, naming the key (WR-06).
fn validate_agent(cfg: &Config) -> Result<(), ConfigError> {
    let s = &cfg.agent_config();
    let zero: Vec<&str> = [
        ("max_live", s.max_live == 0),
        ("max_concurrency", s.max_concurrency == 0),
        ("max_turns", s.max_turns == 0),
        ("token_budget", s.token_budget == Some(0)),
        ("timeout_secs", s.timeout_secs == 0),
    ]
    .into_iter()
    .filter_map(|(k, bad)| bad.then_some(k))
    .collect();
    if zero.is_empty() {
        return Ok(());
    }
    let path = crate::paths::global_config_path().unwrap_or_else(|| PathBuf::from("config.toml"));
    Err(ConfigError::Toml {
        path,
        source: toml::de::Error::custom(format!(
            "[agent] {} must be at least 1 (0 would disable agents)",
            zero.join(", ")
        )),
    })
}

fn load_one(path: &Path) -> Result<Config, ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|e| ConfigError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    toml::from_str::<Config>(&text).map_err(|e| {
        // A retired [[hooks.*]] key (§2.3) surfaces here as a plain
        // "unknown field" toml error. Rewrite it to name the
        // replacement key, keeping the file path so the user knows
        // which file to edit; any other parse error passes through
        // verbatim.
        if let Some(msg) = crate::agent::hook::retired_hook_key_error(&e.to_string()) {
            return ConfigError::Toml {
                path: path.to_path_buf(),
                source: toml::de::Error::custom(msg),
            };
        }
        ConfigError::Toml {
            path: path.to_path_buf(),
            source: e,
        }
    })
}

/// Deep-merge two Configs. `b` wins on field-level conflicts.
///
/// Both sides already have serde defaults applied, so a field present
/// only in `a` keeps its value. `Option<String>` semantics: `None` means
/// "unset" (don't overwrite `b`'s value), `Some` means "use this".
/// Hook vectors are concatenated (a first, then b) — hooks are policies,
/// not overrides.
fn merge(a: Config, b: Config) -> Config {
    let mut hooks = HooksSection {
        tool_execution_start: a.hooks.tool_execution_start,
        tool_execution_end: a.hooks.tool_execution_end,
        input: a.hooks.input,
        session_start: a.hooks.session_start,
        session_shutdown: a.hooks.session_shutdown,
        before_agent_start: a.hooks.before_agent_start,
        turn_start: a.hooks.turn_start,
        turn_end: a.hooks.turn_end,
        message_end: a.hooks.message_end,
        session_before_compact: a.hooks.session_before_compact,
        session_compact: a.hooks.session_compact,
    };
    hooks
        .tool_execution_start
        .extend(b.hooks.tool_execution_start);
    hooks.tool_execution_end.extend(b.hooks.tool_execution_end);
    hooks.input.extend(b.hooks.input);
    hooks.session_start.extend(b.hooks.session_start);
    hooks.session_shutdown.extend(b.hooks.session_shutdown);
    hooks.before_agent_start.extend(b.hooks.before_agent_start);
    hooks.turn_start.extend(b.hooks.turn_start);
    hooks.turn_end.extend(b.hooks.turn_end);
    hooks.message_end.extend(b.hooks.message_end);
    hooks
        .session_before_compact
        .extend(b.hooks.session_before_compact);
    hooks.session_compact.extend(b.hooks.session_compact);
    // skills: disabled + extra_dirs concatenate (both sides additive).
    let mut skills = SkillsConfig {
        disabled: a.skills.disabled,
        extra_dirs: a.skills.extra_dirs,
    };
    skills.disabled.extend(b.skills.disabled);
    skills.extra_dirs.extend(b.skills.extra_dirs);
    Config {
        model: b.model.or(a.model),
        base_url: b.base_url.or(a.base_url),
        api_key_file: b.api_key_file.or(a.api_key_file),
        api_key: b.api_key.or(a.api_key),
        api_kind: b.api_kind.or(a.api_kind),
        provider: b.provider.or(a.provider),
        inline_think_tags: b.inline_think_tags.or(a.inline_think_tags),
        trust: TrustConfig {
            default: b.trust.default.or(a.trust.default),
        },
        hooks,
        skills,
        // Extensions concatenate (both additive, never override).
        extensions: {
            let mut ext = a.extensions;
            ext.extend(b.extensions);
            ext
        },
        // Option per key: the project value wins whenever the key is
        // PRESENT, including when it equals the default (`parallel`).
        // A `!= default()` comparison cannot tell that apart from an
        // absent key and let a global `sequential` win (issue #4). The
        // default is applied after merging, in `Config::tool_exec_mode`.
        tool_exec_mode: b.tool_exec_mode.or(a.tool_exec_mode),
        // Per-tool overrides merge per KEY, project winning on a
        // collision. Not concatenated like `extensions`: one tool
        // cannot hold two modes at once, so "both additive" has no
        // meaning here — and not whole-table override either, which
        // would make a project setting one tool silently discard every
        // global setting for the others.
        tool_exec_overrides: {
            let mut m = a.tool_exec_overrides;
            m.extend(b.tool_exec_overrides);
            m
        },
        // Scalar Option: b (project) wins if set, else a (global).
        max_replay_entries: b.max_replay_entries.or(a.max_replay_entries),
        // Field-level, same reason as `tool_exec_mode` above: each key
        // is an `Option`, so a project key wins when present (even when
        // equal to the default) and an absent one falls through to the
        // global value instead of discarding the whole section.
        // Account and routing definitions are global-only. The loader
        // attaches the project pool as an intersection before merging.
        disabled_models: a.disabled_models,
        orchestrator: a.orchestrator,
        workers: a.workers,
        budget: a.budget,
        verify: a.verify,
        misplaced_accounts: false,
        agent: AgentSection::merge(a.agent, b.agent),
        // Same field-level merge as `[agent]`.
        session: SessionSection::merge(a.session, b.session),
        watchdog: WatchdogSection::merge(a.watchdog, b.watchdog),
        compaction: CompactionSection::merge(a.compaction, b.compaction),
        // Field-level, not section-level: an `Option` per key means a
        // project value wins whenever the key is PRESENT, including
        // when it happens to equal the built-in default. A
        // section-level `!= default()` comparison cannot express that
        // and silently drops `orchestrator = true` once `true` is the
        // default.
        experimental: ExperimentalConfig {
            orchestrator: b.experimental.orchestrator.or(a.experimental.orchestrator),
            idle_compact_after_secs: b
                .experimental
                .idle_compact_after_secs
                .or(a.experimental.idle_compact_after_secs),
        },
        // NOT project-wins like the rest: a project may only tighten.
        sudo: crate::sudo::SudoConfig::merge(a.sudo, b.sudo),
        // Global-only; the project layer's list was taken out before
        // the merge (see `load_config_layers`).
        watch: a.watch,
        project_watch: Vec::new(),
        project_hooks: HooksSection::default(),
    }
}

#[cfg(test)]
mod tests;
