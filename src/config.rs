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
    Fast,
    Auto,
}

impl WorkPreference {
    pub fn label(self) -> &'static str {
        match self { Self::HighQuality => "High Quality", Self::Fast => "Fast", Self::Auto => "Auto" }
    }

    pub fn as_str(self) -> &'static str {
        match self { Self::HighQuality => "high_quality", Self::Fast => "fast", Self::Auto => "auto" }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct OrchestratorSection {
    pub model: Option<ModelRef>,
    pub preference: Option<WorkPreference>,
    pub thinking: Option<String>,
    /// Migration marker: keep the original top-level inputs live.
    pub legacy_compat: bool,
    /// Optional SystemOne decision service consulted by Auto. Never a
    /// worker: it is not discovered, pooled or budgeted.
    pub decision: Option<DecisionService>,
    // Removed settings fail the load instead of being silently ignored.
    #[serde(rename = "routing", deserialize_with = "removed_routing")]
    #[doc(hidden)]
    pub removed_routing: (),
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

fn removed_routing<'de, D: serde::Deserializer<'de>>(d: D) -> Result<(), D::Error> {
    // Quote the stale line back so the fix is a copy-paste deletion.
    let line = match toml::Value::deserialize(d) {
        Ok(toml::Value::String(v)) if v.len() <= 40 && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => format!("routing = \"{v}\""),
        _ => "routing = ...".into(),
    };
    Err(serde::de::Error::custom(format!(
        "[orchestrator] routing was removed: delete the line `{line}` from [orchestrator]. Without a preference, workers already use the fixed [workers] default; for automatic selection set [orchestrator] preference = \"auto\", \"fast\" or \"high_quality\""
    )))
}

fn removed_triage<'de, D: serde::Deserializer<'de>>(_: D) -> Result<(), D::Error> {
    Err(serde::de::Error::custom(
        "[orchestrator] triage_model/judge_model was removed; Auto now picks at random, or asks a SystemOne service configured in [orchestrator.decision] (base_url, optional key_env, timeout_ms)",
    ))
}

/// Default wait for the decision service before Auto falls back to a
/// random pick. It bounds the whole decision step of one dispatch: waiting
/// for the single in-flight slot plus the request itself.
pub const DECISION_TIMEOUT_MS: u64 = 3_000;
/// Accepted `timeout_ms` range: long enough for a sequential single-GPU
/// SystemOne server, short enough that a dead service never stalls dispatch
/// for long (and the circuit breaker skips it after one failure).
pub const DECISION_TIMEOUT_RANGE_MS: std::ops::RangeInclusive<u64> = 50..=30_000;

/// `[orchestrator.decision]`: a Jev-compatible SystemOne choice endpoint.
/// The key is only ever named by environment variable, never stored here.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionService {
    /// Service base URL; requests go to `<base_url>/v1/systemone`.
    pub base_url: String,
    /// Optional `model` sent in the request body. A self-hosted SystemOne
    /// only accepts its own reader id here (anything else is a 422), so
    /// leave it unset; older configs that set it still load.
    #[serde(default)]
    pub model: Option<String>,
    /// Environment variable holding the Bearer token (optional).
    #[serde(default)]
    pub key_env: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

impl DecisionService {
    pub fn url(&self) -> String {
        let base = self.base_url.trim().trim_end_matches('/');
        if base.ends_with("/v1/systemone") {
            base.into()
        } else if base.ends_with("/v1") {
            format!("{base}/systemone")
        } else {
            format!("{base}/v1/systemone")
        }
    }

    /// `host[:port]` only: never URL userinfo, path or query, which may
    /// carry credentials.
    pub fn host(&self) -> String {
        reqwest::Url::parse(self.base_url.trim()).ok()
            .and_then(|u| u.host_str().map(|h| match u.port() { Some(p) => format!("{h}:{p}"), None => h.to_owned() }))
            .unwrap_or_else(|| "invalid URL".into())
    }

    /// The configured body `model`, if any (trimmed, non-empty).
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref().map(str::trim).filter(|m| !m.is_empty())
    }

    /// `[model @ ]host[:port]` for status lines.
    pub fn display(&self) -> String {
        match self.model() {
            Some(m) => format!("{m} @ {}", self.host()),
            None => self.host(),
        }
    }

    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.timeout_ms.unwrap_or(DECISION_TIMEOUT_MS))
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        let url = self.base_url.trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("[orchestrator.decision] base_url must be an http(s) URL");
        }
        let parsed = reqwest::Url::parse(url).map_err(|_| "[orchestrator.decision] base_url is not a valid URL")?;
        if parsed.host_str().is_none_or(str::is_empty) {
            return Err("[orchestrator.decision] base_url must name a host");
        }
        // Credentials belong in key_env; a query or fragment has no place in
        // a POST endpoint and would be the next place someone hides a key.
        if !parsed.username().is_empty() || parsed.password().is_some() || url.contains('@') {
            return Err("[orchestrator.decision] base_url must not contain credentials; use key_env");
        }
        if parsed.query().is_some() || parsed.fragment().is_some() || url.contains('?') || url.contains('#') {
            return Err("[orchestrator.decision] base_url must not contain a query or fragment");
        }
        if self.model.as_deref().is_some_and(|m| m.trim().is_empty()) {
            return Err("[orchestrator.decision] model must not be empty; omit it instead");
        }
        // A pasted secret is not a variable name: reject it before it is saved.
        if self.key_env.as_deref().is_some_and(|k| {
            let k = k.trim();
            k.is_empty() || k.starts_with(|c: char| c.is_ascii_digit())
                || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        }) {
            return Err("[orchestrator.decision] key_env must name an environment variable (letters, digits, _)");
        }
        if self.timeout_ms.is_some_and(|ms| !DECISION_TIMEOUT_RANGE_MS.contains(&ms)) {
            return Err("[orchestrator.decision] timeout_ms must be between 50 and 30000");
        }
        Ok(())
    }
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
    pub max_difficulty: Option<BTreeMap<String, crate::feedback::Difficulty>>,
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
            pool.as_ref().is_none_or(|p| p.iter().any(|r| r.matches(account, model, default_account)))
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
}

impl ExperimentalConfig {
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
    /// Auto-prune runs older than this many days at startup. Default 2;
    /// 0 disables.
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
    pub unknown_pct: Option<u64>,
    pub unknown_min_secs: Option<u64>,
}

impl WatchdogSection {
    /// Field-level merge: `b` (higher priority) wins wherever it set a key.
    fn merge(a: Self, b: Self) -> Self {
        Self {
            enabled: b.enabled.or(a.enabled),
            stream_silence_secs: b.stream_silence_secs.or(a.stream_silence_secs),
            headers_slow_secs: b.headers_slow_secs.or(a.headers_slow_secs),
            tool_overrun_min_secs: b.tool_overrun_min_secs.or(a.tool_overrun_min_secs),
            tool_overrun_cold_bash_secs: b.tool_overrun_cold_bash_secs.or(a.tool_overrun_cold_bash_secs),
            tool_overrun_cold_other_secs: b.tool_overrun_cold_other_secs.or(a.tool_overrun_cold_other_secs),
            tool_silent_secs: b.tool_silent_secs.or(a.tool_silent_secs),
            same_failing_calls: b.same_failing_calls.or(a.same_failing_calls),
            edit_failures: b.edit_failures.or(a.edit_failures),
            retry_storm_count: b.retry_storm_count.or(a.retry_storm_count),
            retry_storm_wait_secs: b.retry_storm_wait_secs.or(a.retry_storm_wait_secs),
            retry_storm_continuations: b.retry_storm_continuations.or(a.retry_storm_continuations),
            heartbeat_lost_secs: b.heartbeat_lost_secs.or(a.heartbeat_lost_secs),
            no_progress_secs: b.no_progress_secs.or(a.no_progress_secs),
            unknown_pct: b.unknown_pct.or(a.unknown_pct),
            unknown_min_secs: b.unknown_min_secs.or(a.unknown_min_secs),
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
            tool_overrun_cold_bash_ms: ms(self.tool_overrun_cold_bash_secs, d.tool_overrun_cold_bash_ms),
            tool_overrun_cold_other_ms: ms(self.tool_overrun_cold_other_secs, d.tool_overrun_cold_other_ms),
            tool_silent_ms: ms(self.tool_silent_secs, d.tool_silent_ms),
            same_failing_calls: self.same_failing_calls.unwrap_or(d.same_failing_calls),
            edit_failures: self.edit_failures.unwrap_or(d.edit_failures),
            retry_storm_count: self.retry_storm_count.unwrap_or(d.retry_storm_count),
            retry_storm_wait_ms: ms(self.retry_storm_wait_secs, d.retry_storm_wait_ms),
            retry_storm_continuations: self.retry_storm_continuations.unwrap_or(d.retry_storm_continuations),
            heartbeat_lost_ms: ms(self.heartbeat_lost_secs, d.heartbeat_lost_ms),
            no_progress_ms: ms(self.no_progress_secs, d.no_progress_ms),
            unknown_pct: self.unknown_pct.unwrap_or(d.unknown_pct),
            unknown_min_ms: ms(self.unknown_min_secs, d.unknown_min_ms),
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
    pub unknown_pct: u64,
    pub unknown_min_ms: u64,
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
            unknown_pct: 10,
            unknown_min_ms: 60_000,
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

fn qualified_disabled_models<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<crate::account::ModelRef>, D::Error> {
    let refs = <Vec<crate::account::ModelRef> as serde::Deserialize>::deserialize(d)?;
    if refs.iter().any(|r| r.account().is_none()) {
        return Err(serde::de::Error::custom("disabled_models requires account/model or account/*"));
    }
    Ok(refs)
}

pub(crate) fn disabled_model(rules: &[crate::account::ModelRef], account: &str, model: &str) -> Option<String> {
    rules.iter().find(|r| r.matches(account, model, ""))
        .map(|r| format!("disabled by profile rule {r}"))
}

impl Config {
    /// Built-in defaults when no config files exist.
    pub fn builtin_defaults() -> Self {
        Self::default()
    }

    /// The configured named endpoint, unless the migration marker keeps the
    /// profile on the legacy connection settings.
    pub fn named_model(&self) -> Option<&ModelRef> {
        self.orchestrator.as_ref().filter(|o| !o.legacy_compat)
            .and_then(|o| o.model.as_ref()).filter(|m| m.account().is_some())
    }

    pub fn work_preference(&self) -> Option<WorkPreference> {
        self.orchestrator.as_ref().and_then(|o| o.preference)
    }

    /// The configured decision service for Auto, if any.
    pub fn decision_service(&self) -> Option<&DecisionService> {
        self.orchestrator.as_ref().and_then(|o| o.decision.as_ref())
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
    load_config_from(global_config_path().as_deref(), cwd)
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

fn load_config_layers(global_path: Option<&Path>, local_path: Option<PathBuf>) -> Result<Config, ConfigError> {
    let mut merged = Config::builtin_defaults();

    if let Some(path) = global_path {
        if path.exists() {
            merged = load_one(path)?;
            check_account_placement(&merged, path, false)?;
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
        if merged.work_preference().is_some() && merged.workers.is_none() {
            merged.workers = Some(WorkersSection::default());
        }
        if let Some(workers) = &mut merged.workers {
            workers.project_pool = project_pool;
        }
        merged = merge(merged, local);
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

    Ok(merged)
}

/// A dispatch may change cwd. Apply that project's restriction in addition
/// to (never instead of) the profile and the starting project's pool.
pub(crate) fn project_worker_pool(cwd: &Path) -> Result<Option<WorkersSection>, String> {
    let path = cwd.join(".nanopi/config.toml");
    if !path.exists() || is_home_config(&path) { return Ok(None); }
    let cfg = load_one(&path).map_err(|_| "Cannot read dispatch project's worker restrictions")?;
    check_account_placement(&cfg, &path, true).map_err(|_| "Invalid dispatch project worker restrictions")?;
    Ok(cfg.workers)
}

fn check_account_placement(cfg: &Config, path: &Path, project: bool) -> Result<(), ConfigError> {
    let error = if cfg.budget.as_ref().is_some_and(|b| b.max_frontier_parallel == Some(0)) {
        Some("budget.max_frontier_parallel must be positive")
    } else if let Some(Err(e)) = cfg.decision_service().map(DecisionService::validate) {
        Some(e)
    } else if cfg.misplaced_accounts {
        Some("account definitions belong in the global accounts.toml, not config.toml")
    } else if project && !cfg.disabled_models.is_empty() {
        Some("disabled_models belongs in the profile, not the project config")
    } else if project && (cfg.orchestrator.is_some() || cfg.budget.is_some() || cfg.verify.is_some()
        || cfg.workers.as_ref().is_some_and(|w| w.default.is_some() || w.fallback.is_some() || w.tiers.is_some() || w.max_difficulty.is_some()
            || w.fallback_cross_account.is_some() || w.overrides.is_some() || w.auto_worktree.is_some()
            || w.merge_wait_minutes.is_some())) {
        Some("project config may only restrict routing via [workers] pool")
    } else {
        None
    };
    match error {
        None => Ok(()),
        Some(e) => Err(ConfigError::Toml { path: path.to_owned(), source: toml::de::Error::custom(e) }),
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
    let path = global_config_path().unwrap_or_else(|| PathBuf::from("config.toml"));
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
    let path = global_config_path().unwrap_or_else(|| PathBuf::from("config.toml"));
    Err(ConfigError::Toml {
        path,
        source: toml::de::Error::custom(format!(
            "[agent] {} must be at least 1 (0 would disable agents)",
            zero.join(", ")
        )),
    })
}

/// Path to the global config file. Honors NANOPI_HOME for test
/// isolation; otherwise falls back to `$HOME/.nanopi/config.toml`.
pub fn global_config_path() -> Option<PathBuf> {
    crate::paths::global_config_path()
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
    hooks.tool_execution_start.extend(b.hooks.tool_execution_start);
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
        // Field-level, not section-level: an `Option` per key means a
        // project value wins whenever the key is PRESENT, including
        // when it happens to equal the built-in default. A
        // section-level `!= default()` comparison cannot express that
        // and silently drops `orchestrator = true` once `true` is the
        // default.
        experimental: ExperimentalConfig {
            orchestrator: b.experimental.orchestrator.or(a.experimental.orchestrator),
        },
        // NOT project-wins like the rest: a project may only tighten.
        sudo: crate::sudo::SudoConfig::merge(a.sudo, b.sudo),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Write;

    /// Build a fresh temp dir; auto-cleaned on drop.
    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    impl TempDir {
        fn new() -> Self {
            let mut p = std::env::temp_dir();
            p.push(format!("nanopi-test-{}", uuid_v7()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
        fn write(&self, name: &str, content: &str) -> PathBuf {
            let p = self.0.join(name);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            let mut f = std::fs::File::create(&p).unwrap();
            f.write_all(content.as_bytes()).unwrap();
            p
        }
        fn _unused(&self) -> HashMap<(), ()> {
            HashMap::new()
        }
    }

    fn uuid_v7() -> String {
        crate::util::uuid::v7().to_string()
    }

    #[test]
    fn allow_store_defaults_off_and_parses() {
        let cfg: Config = toml::from_str(
            "[[extensions]]\npath = \"a.wasm\"\n\n\
             [[extensions]]\npath = \"b.wasm\"\nallow_store = true\n",
        )
        .expect("valid config");
        assert!(
            !cfg.extensions[0].allow_store,
            "a durable store must be opt-in, like every other grant"
        );
        assert!(cfg.extensions[1].allow_store);
    }

    /// SUPERSEDES stage 1's
    /// `a_typod_extension_grant_is_currently_ignored_not_refused`,
    /// which pinned the opposite behaviour and said in its own doc
    /// comment that flipping it had to be deliberate and visible. This
    /// is the flip: `ExtensionConfig` now carries
    /// `deny_unknown_fields`, so a typo'd grant is a load error.
    ///
    /// The error must NAME the offending field and the valid
    /// alternatives, because "unknown field" alone leaves a user
    /// staring at a key that looks correct.
    #[test]
    fn a_typod_extension_grant_is_a_load_error_naming_the_valid_fields() {
        let err = toml::from_str::<Config>(
            "[[extensions]]\npath = \"a.wasm\"\nallow_contxt = true\n",
        )
        .expect_err(
            "a misspelled grant must be REFUSED — silently ignoring it leaves \
             the user believing they granted a capability they did not",
        );
        let msg = err.to_string();
        assert!(msg.contains("allow_contxt"), "must name the typo: {msg}");
        assert!(
            msg.contains("allow_context"),
            "must offer the valid spelling: {msg}"
        );
    }

    /// The other half, and the half that catches an accidentally
    /// renamed or removed field: a config using EVERY valid
    /// `[[extensions]]` key must still load. Without this,
    /// `deny_unknown_fields` plus a rename would turn working configs
    /// into load errors and only this test would notice.
    #[test]
    fn a_config_using_every_valid_extension_key_still_loads() {
        let cfg: Config = toml::from_str(
            "[[extensions]]\n\
             path = \"a.wasm\"\n\
             max_files = 8\n\
             allow_network = true\n\
             allow_fs = true\n\
             allow_store = true\n\
             allow_context = true\n\
             allow_tools = [\"read\"]\n\
             url_allowlist = [\"example.com\"]\n\
             events = [\"input\"]\n",
        )
        .expect("every documented key must remain valid");
        let e = &cfg.extensions[0];
        assert_eq!(e.max_files, 8);
        assert!(e.allow_network && e.allow_fs && e.allow_store && e.allow_context);
        assert_eq!(e.allow_tools, vec!["read".to_string()]);
        assert_eq!(e.url_allowlist, vec!["example.com".to_string()]);
        assert_eq!(e.events, vec!["input".to_string()]);
    }

    /// The new grant parses and is OFF unless asked for — every
    /// capability grant defaults closed.
    #[test]
    fn allow_context_parses_and_defaults_off() {
        let cfg: Config = toml::from_str(
            "[[extensions]]\npath = \"a.wasm\"\n\n\
             [[extensions]]\npath = \"b.wasm\"\nallow_context = true\n",
        )
        .expect("parses");
        assert!(
            !cfg.extensions[0].allow_context,
            "writing the model's instructions must be opt-in, like every \
             other grant"
        );
        assert!(cfg.extensions[1].allow_context);
    }

    /// The grant that spends money. Same default-closed rule, and worth
    /// its own test rather than folding into the every-grant one above:
    /// a regression that flipped this default on would let any
    /// installed plugin bill the user.
    #[test]
    fn allow_send_message_parses_and_defaults_off() {
        let cfg: Config = toml::from_str(
            "[[extensions]]\npath = \"a.wasm\"\n\n\
             [[extensions]]\npath = \"b.wasm\"\nallow_send_message = true\n",
        )
        .expect("parses");
        assert!(
            !cfg.extensions[0].allow_send_message,
            "spending the user's money must be opt-in — this is the one \
             grant whose default being wrong costs cash"
        );
        assert!(cfg.extensions[1].allow_send_message);
    }

    /// `ExtensionConfig` carries `deny_unknown_fields` since stage 2,
    /// so the near-miss spellings a user is likeliest to write are load
    /// ERRORS naming the key, not grants that parse and do nothing.
    #[test]
    fn a_typod_send_grant_is_a_load_error_not_a_silent_no_grant() {
        let err = toml::from_str::<Config>(
            "[[extensions]]\npath = \"a.wasm\"\nallow_send_messages = true\n",
        )
        .expect_err("a typo must not parse into a silently ungranted plugin");
        let msg = err.to_string();
        assert!(
            msg.contains("allow_send_messages"),
            "and it must name the offending key: {msg}"
        );
    }

    #[test]
    fn disabled_models_are_profile_scoped_and_qualified() {
        let cfg: Config = toml::from_str("disabled_models = ['office/org/model', 'home/*']").unwrap();
        assert!(disabled_model(&cfg.disabled_models, "office", "org/model").is_some());
        assert!(disabled_model(&cfg.disabled_models, "office", "org/other").is_none());
        assert!(disabled_model(&cfg.disabled_models, "home", "anything").unwrap().contains("home/*"));
        assert!(Config::default().disabled_models.is_empty(), "old configs disable nothing");
        assert!(toml::from_str::<Config>("disabled_models = ['bare']").is_err());
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".nanopi")).unwrap();
        std::fs::write(dir.path().join(".nanopi/config.toml"), "disabled_models = ['office/*']").unwrap();
        assert!(load_config_from(None, dir.path()).is_err());
    }

    #[test]
    fn builtin_defaults() {
        let c = Config::builtin_defaults();
        assert_eq!(c.model, None);
        assert_eq!(c.base_url, None);
    }

    /// ORC-01: orchestrator mode is the default main flow and only
    /// turns off with an explicit `[experimental] orchestrator = false`.
    #[test]
    fn experimental_orchestrator_defaults_true() {
        let empty: Config = toml::from_str("").unwrap();
        assert!(empty.experimental.orchestrator_enabled());
        assert!(
            !empty.experimental.orchestrator_is_explicit(),
            "an absent key must not look explicit"
        );

        let off: Config = toml::from_str("[experimental]\norchestrator = false").unwrap();
        assert!(!off.experimental.orchestrator_enabled());
        assert!(off.experimental.orchestrator_is_explicit());

        let on: Config = toml::from_str("[experimental]\norchestrator = true").unwrap();
        assert!(on.experimental.orchestrator_enabled());
        assert!(on.experimental.orchestrator_is_explicit());
    }

    /// The global→project merge must key on key PRESENCE, not on
    /// "differs from the default". Once `true` is the default, a
    /// project file saying `orchestrator = true` parses to the same
    /// value as an empty section, so a section-level comparison would
    /// discard it and let the global `false` win — the opt-IN
    /// direction would silently stop working while the opt-OUT
    /// direction kept passing.
    #[test]
    fn project_orchestrator_wins_over_global_in_both_directions() {
        let global_off: Config = toml::from_str("[experimental]\norchestrator = false").unwrap();
        let project_on: Config = toml::from_str("[experimental]\norchestrator = true").unwrap();
        let merged = merge(global_off.clone(), project_on);
        assert!(
            merged.experimental.orchestrator_enabled(),
            "explicit project `true` must beat global `false`"
        );

        let global_on: Config = toml::from_str("[experimental]\norchestrator = true").unwrap();
        let project_off: Config = toml::from_str("[experimental]\norchestrator = false").unwrap();
        let merged = merge(global_on, project_off);
        assert!(
            !merged.experimental.orchestrator_enabled(),
            "explicit project `false` must beat global `true`"
        );

        // A project file that says nothing inherits the global value.
        let project_silent: Config = toml::from_str("").unwrap();
        let merged = merge(global_off, project_silent);
        assert!(
            !merged.experimental.orchestrator_enabled(),
            "an absent project key must inherit the global value"
        );
    }

    #[test]
    fn missing_files_use_defaults() {
        let _h = crate::TempNanopiHome::new();
        let tmp = TempDir::new();
        let c = load_config(tmp.path()).unwrap();
        assert_eq!(c.model, None);
    }

    #[test]
    fn project_overrides_global() {
        let _h = crate::TempNanopiHome::new();
        let tmp = TempDir::new();
        tmp.write(
            ".nanopi/config.toml",
            r#"
model = "project-model"
base_url = "https://project.example/v1"
"#,
        );
        let c = load_config(tmp.path()).unwrap();
        assert_eq!(c.model.as_deref(), Some("project-model"));
        assert_eq!(c.base_url.as_deref(), Some("https://project.example/v1"));
    }

    #[test]
    fn invalid_toml_is_error() {
        let _h = crate::TempNanopiHome::new();
        let tmp = TempDir::new();
        tmp.write(".nanopi/config.toml", "this is not valid toml = === =");
        let r = load_config(tmp.path());
        assert!(matches!(r, Err(ConfigError::Toml { .. })));
    }

    /// v0.12.0 §2.3: a retired hook key is a hard load error naming both
    /// the retired key and its replacement.
    #[test]
    fn retired_hook_key_is_a_hard_error_naming_the_replacement() {
        let _h = crate::TempNanopiHome::new();
        let tmp = TempDir::new();
        tmp.write(
            ".nanopi/config.toml",
            r#"
[[hooks.pre_tool_use]]
matcher = "*"
command = "echo hi"
"#,
        );
        let r = load_config(tmp.path());
        let err = match r {
            Err(ConfigError::Toml { source, .. }) => source.to_string(),
            other => panic!("expected a Toml error, got {other:?}"),
        };
        assert!(err.contains("pre_tool_use"), "error should name the retired key: {err}");
        assert!(
            err.contains("tool_execution_start"),
            "error should name the replacement: {err}"
        );
    }

    /// A `[tool_exec_overrides]` key naming a tool that does not exist
    /// is refused at load, naming the valid set — the same rule as a
    /// retired hook key. `bahs = "sequential"` would otherwise parse
    /// clean, change nothing, and leave the user concluding that
    /// concurrent bash is simply still broken.
    #[test]
    fn an_unknown_tool_exec_override_is_a_load_error_naming_the_valid_set() {
        let _h = crate::TempNanopiHome::new();
        let cwd = std::env::temp_dir().join(format!("np-teo-{}", crate::util::uuid::v7()));
        std::fs::create_dir_all(cwd.join(".nanopi")).unwrap();
        std::fs::write(
            cwd.join(".nanopi").join("config.toml"),
            "[tool_exec_overrides]\nbahs = \"sequential\"\n",
        )
        .unwrap();

        let err = load_config(&cwd).expect_err("must refuse an unknown tool name");
        let msg = err.to_string();
        assert!(msg.contains("bahs"), "must name the offending key: {msg}");
        assert!(
            msg.contains("bash"),
            "must list the valid names so the typo is obvious: {msg}"
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// And a correct one loads.
    #[test]
    fn a_valid_tool_exec_override_loads() {
        let _h = crate::TempNanopiHome::new();
        let cwd = std::env::temp_dir().join(format!("np-teo-ok-{}", crate::util::uuid::v7()));
        std::fs::create_dir_all(cwd.join(".nanopi")).unwrap();
        std::fs::write(
            cwd.join(".nanopi").join("config.toml"),
            "[tool_exec_overrides]\nbash = \"parallel\"\n",
        )
        .unwrap();

        let cfg = load_config(&cwd).expect("valid override must load");
        assert_eq!(
            cfg.tool_exec_overrides.get("bash"),
            Some(&crate::tool::ExecutionMode::Parallel)
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A merely-misspelled hook key (never a shipped name) is still a
    /// hard error — it just isn't rewritten by the retired-key table.
    #[test]
    fn misspelled_hook_key_is_still_an_error() {
        let _h = crate::TempNanopiHome::new();
        let tmp = TempDir::new();
        tmp.write(
            ".nanopi/config.toml",
            r#"
[[hooks.turn_startt]]
matcher = "*"
command = "echo hi"
"#,
        );
        let r = load_config(tmp.path());
        assert!(matches!(r, Err(ConfigError::Toml { .. })));
    }

    #[test]
    fn config_loads_provider_field() {
        let text = "provider = \"deepseek\"\n";
        let c: Config = toml::from_str(text).unwrap();
        assert_eq!(c.provider.as_deref(), Some("deepseek"));
    }

    #[test]
    fn merge_preserves_unset_fields() {
        let a = Config {
            model: Some("a-model".into()),
            api_key_file: Some("/tmp/key".into()),
            ..Config::default()
        };
        let b = Config {
            base_url: Some("https://b".into()),
            ..Config::default()
        };
        let m = merge(a, b);
        assert_eq!(m.model.as_deref(), Some("a-model"));
        assert_eq!(m.base_url.as_deref(), Some("https://b"));
        assert_eq!(m.api_key_file.as_deref(), Some(Path::new("/tmp/key")));
    }

    #[test]
    fn config_loads_inline_api_key_and_hooks() {
        let _h = crate::TempNanopiHome::new();
        let tmp = TempDir::new();
        tmp.write(
            ".nanopi/config.toml",
            r#"
model = "cfg-model"
base_url = "https://cfg.example/v1"
api_key = "sk-inline-secret"

[[hooks.tool_execution_start]]
matcher = "bash"
type = "command"
command = "/bin/true"
timeout = 5000

[[hooks.session_start]]
matcher = "*"
type = "command"
command = "/bin/true"
"#,
        );
        let c = load_config(tmp.path()).unwrap();
        assert_eq!(c.model.as_deref(), Some("cfg-model"));
        assert_eq!(c.api_key.as_deref(), Some("sk-inline-secret"));
        assert_eq!(c.hooks.tool_execution_start.len(), 1);
        assert_eq!(c.hooks.tool_execution_start[0].matcher, "bash");
        assert_eq!(c.hooks.session_start.len(), 1);
    }

    #[test]
    fn merge_concatenates_hooks() {
        use crate::agent::hook::HookConfig;
        let a = Config {
            hooks: HooksSection {
                tool_execution_start: vec![HookConfig {
                    matcher: "a".into(),
                    kind: "command".into(),
                    command: "x".into(),
                    timeout: 1000,
                }],
                ..HooksSection::default()
            },
            ..Config::builtin_defaults()
        };
        let b = Config {
            hooks: HooksSection {
                tool_execution_start: vec![HookConfig {
                    matcher: "b".into(),
                    kind: "command".into(),
                    command: "y".into(),
                    timeout: 1000,
                }],
                ..HooksSection::default()
            },
            ..Config::builtin_defaults()
        };
        let m = merge(a, b);
        assert_eq!(m.hooks.tool_execution_start.len(), 2);
        assert_eq!(m.hooks.tool_execution_start[0].matcher, "a");
        assert_eq!(m.hooks.tool_execution_start[1].matcher, "b");
    }

    #[test]
    fn merge_lets_b_override_a() {
        let a = Config {
            model: Some("a-model".into()),
            ..Config::builtin_defaults()
        };
        let b = Config {
            model: Some("b-model".into()),
            ..Config::builtin_defaults()
        };
        let m = merge(a, b);
        assert_eq!(m.model.as_deref(), Some("b-model"));
    }

    #[test]
    fn merge_project_max_replay_entries_wins_else_global() {
        // Project (b) set, global (a) unset -> project wins.
        let a = Config::builtin_defaults();
        let b = Config {
            max_replay_entries: Some(10),
            ..Config::builtin_defaults()
        };
        assert_eq!(merge(a, b).max_replay_entries, Some(10));

        // Global (a) set, project (b) unset -> global preserved.
        let a = Config {
            max_replay_entries: Some(80),
            ..Config::builtin_defaults()
        };
        let b = Config::builtin_defaults();
        assert_eq!(merge(a, b).max_replay_entries, Some(80));

        // Both unset -> None (caller applies the 40 default).
        assert_eq!(
            merge(Config::builtin_defaults(), Config::builtin_defaults()).max_replay_entries,
            None
        );
    }

    #[test]
    fn config_parses_max_replay_entries() {
        let _h = crate::TempNanopiHome::new();
        let tmp = TempDir::new();
        tmp.write(".nanopi/config.toml", "max_replay_entries = 5\n");
        let c = load_config(tmp.path()).unwrap();
        assert_eq!(c.max_replay_entries, Some(5));
    }

    #[test]
    fn agent_config_defaults() {
        let c: Config = toml::from_str("").unwrap();
        assert_eq!(
            c.agent_config(),
            AgentConfig {
                max_live: 8,
                max_concurrency: 4,
                max_turns: 200,
                token_budget: None,
                timeout_secs: 10_800,
                archive_keep_days: 2,
            }
        );
    }

    #[test]
    fn agent_config_archive_keep_days_zero_is_valid() {
        let c: Config = toml::from_str("[agent]\narchive_keep_days = 0\n").unwrap();
        assert_eq!(c.agent_config().archive_keep_days, 0);
        // Hermetic: never read the developer's real profile.
        let _home = crate::TempNanopiHome::new();
        let tmp = TempDir::new();
        tmp.write(".nanopi/config.toml", "[agent]\narchive_keep_days = 0\n");
        assert!(load_config(tmp.path()).is_ok());
    }

    #[test]
    fn agent_config_partial_override() {
        let c: Config = toml::from_str("[agent]\nmax_live = 2\n").unwrap();
        let a = c.agent_config();
        assert_eq!(a.max_live, 2);
        assert_eq!(a.max_concurrency, 4);
        assert_eq!(a.timeout_secs, 10_800);
    }

    #[test]
    fn agent_zero_caps_rejected_at_load() {
        let _home = crate::TempNanopiHome::new();
        for key in ["max_live", "timeout_secs"] {
            let tmp = TempDir::new();
            tmp.write(".nanopi/config.toml", &format!("[agent]\n{key} = 0\n"));
            let err = load_config(tmp.path()).unwrap_err().to_string();
            assert!(err.contains(key), "{err}");
        }
    }

    // ----- Issue #4: project values equal to the built-in default must
    // still override a non-default global value, through the REAL load
    // path (global file + project file → `load_config`).

    /// Write an optional global and an optional project `config.toml`,
    /// run the real `load_config`, hand back the merged result.
    /// `[watchdog]` defaults equal the design table (§3.2), and a project
    /// layer overrides only the keys it sets, field by field.
    #[test]
    fn watchdog_defaults_match_the_design_and_overrides_merge_per_key() {
        let d = WatchdogConfig::default();
        assert!(d.enabled);
        assert_eq!(d.stream_silence_ms, 60_000);
        assert_eq!(d.headers_slow_ms, 45_000);
        assert!(
            d.headers_slow_ms < crate::provider::HEADER_TIMEOUT.as_millis() as u64,
            "headers_slow must be reachable before the header timeout cuts the span"
        );
        assert_eq!(d.tool_overrun_cold_bash_ms, 30 * 60_000);
        assert_eq!(d.tool_overrun_cold_other_ms, 5 * 60_000);
        assert_eq!(d.tool_silent_ms, 600_000);
        assert_eq!(d.same_failing_calls, 3);
        assert_eq!(d.edit_failures, 4);
        assert_eq!(d.retry_storm_count, 5);
        assert_eq!(d.heartbeat_lost_ms, 180_000);
        assert_eq!(d.no_progress_ms, 900_000);
        assert_eq!(d.unknown_pct, 10);

        let global: Config = toml::from_str("[watchdog]\ntool_silent_secs = 900\nedit_failures = 6\n").unwrap();
        let project: Config = toml::from_str("[watchdog]\nedit_failures = 2\nenabled = false\n").unwrap();
        let merged = merge(global, project).watchdog_config();
        assert_eq!(merged.tool_silent_ms, 900_000, "global key kept");
        assert_eq!(merged.edit_failures, 2, "project key wins");
        assert!(!merged.enabled, "project switch wins");
        assert_eq!(merged.same_failing_calls, 3, "unset keys keep the default");
    }

    fn load_layers(global: Option<&str>, project: Option<&str>) -> Config {
        let h = crate::TempNanopiHome::new();
        if let Some(g) = global {
            std::fs::write(h.path().join("config.toml"), g).unwrap();
        }
        let tmp = TempDir::new();
        if let Some(p) = project {
            tmp.write(".nanopi/config.toml", p);
        }
        load_config(tmp.path()).expect("layers must load")
    }

    #[test]
    fn orchestrator_sections_parse_and_project_pool_intersects_patterns() {
        let cfg = load_layers(Some(r#"
[orchestrator]
model = "work/org/model"
preference = "auto"
thinking = "high"
[orchestrator.decision]
base_url = "https://decide.example/v1/"
model = "jev-1.13.0"
key_env = "DECIDE_TOKEN"
[workers]
default = "work/org/model"
pool = ["work/*", "personal/a"]
fallback = ["personal/a", "work/org/model"]
fallback_cross_account = false
auto_worktree = true
[workers.overrides]
verifier = "personal/a"
[workers.max_difficulty]
"personal/a" = "easy"
"work/org/model" = "hard"
[budget]
max_tokens_per_run = 100_000
max_frontier_parallel = 2
per_model_tokens = { "work/org/model" = 5_000 }
[verify]
command = "cargo test -q"
"#), Some(r#"
[workers]
pool = ["work/org/model", "personal/*", "unlisted/x"]
"#));
        assert_eq!(cfg.work_preference(), Some(WorkPreference::Auto));
        let d = cfg.decision_service().unwrap();
        assert_eq!(d.url(), "https://decide.example/v1/systemone");
        // Old configs that pin a body `model` still load.
        assert_eq!((d.model(), d.key_env.as_deref()), (Some("jev-1.13.0"), Some("DECIDE_TOKEN")));
        assert_eq!(d.timeout(), std::time::Duration::from_secs(3));
        let o = cfg.orchestrator.unwrap();
        assert_eq!(o.model.unwrap().model(), "org/model");
        assert_eq!(o.thinking.as_deref(), Some("high"));
        let w = cfg.workers.unwrap();
        assert_eq!(w.default.as_ref().unwrap().account(), Some("work"));
        assert_eq!(w.fallback.as_ref().unwrap()[0].model(), "a");
        assert_eq!(w.overrides.as_ref().unwrap()["verifier"].account(), Some("personal"));
        assert!(!w.fallback_cross_account());
        let max = w.max_difficulty.as_ref().unwrap();
        assert_eq!(max["personal/a"], crate::feedback::Difficulty::Easy);
        assert_eq!(max["work/org/model"], crate::feedback::Difficulty::Hard);
        assert!(WorkersSection::default().fallback_cross_account());
        assert_eq!(w.auto_worktree, Some(true));
        assert!(w.allows_model("work", "org/model", "work"));
        assert!(w.allows_model("personal", "a", "work"));
        assert!(!w.allows_model("work", "other", "work"));
        assert!(!w.allows_model("personal", "b", "work"));
        assert!(!w.allows_model("unlisted", "x", "work"));
        let b = cfg.budget.unwrap();
        assert_eq!(b.max_tokens_per_run, Some(100_000));
        assert_eq!(b.max_frontier_parallel, Some(2));
        assert_eq!(b.per_model_tokens.unwrap()["work/org/model"], 5_000);
        assert_eq!(cfg.verify.unwrap().command.as_deref(), Some("cargo test -q"));
    }

    #[test]
    fn removed_routing_settings_fail_with_their_replacement() {
        for (body, needle) in [
            ("routing='triage'", "routing was removed"),
            ("routing='orchestrator'", "preference = \"auto\""),
            ("routing='fixed'", "delete the line `routing = \"fixed\"` from [orchestrator]"),
            ("routing=1", "delete the line `routing = ...`"),
            ("triage_model=''", "triage_model/judge_model was removed"),
            ("triage_model='a/b'", "[orchestrator.decision]"),
            ("judge_model='a/b'", "was removed"),
            ("judger_model='a/b'", "was removed"),
        ] {
            let e = toml::from_str::<Config>(&format!("[orchestrator]\n{body}\n")).unwrap_err().to_string();
            assert!(e.contains(needle), "{body}: {e}");
            // The profile loader reports it as a startup error naming the file.
            let h = crate::TempNanopiHome::new();
            let path = h.path().join("config.toml");
            std::fs::write(&path, format!("[orchestrator]\n{body}\n")).unwrap();
            let tmp = TempDir::new();
            let e = load_config(tmp.path()).unwrap_err().to_string();
            assert!(e.contains(&path.display().to_string()) && e.contains("removed"), "{e}");
            // The TOML diagnostic points at the stale line.
            assert!(e.contains("line 2"), "{e}");
        }
        // Without a preference, auto routing is simply off: fixed default.
        let cfg: Config = toml::from_str("[workers]\npool=['a/b']\n").unwrap();
        assert_eq!(cfg.work_preference(), None);
        assert!(cfg.decision_service().is_none());
    }

    #[test]
    fn decision_service_schema_is_strict() {
        let parse = |body: &str| toml::from_str::<Config>(&format!("[orchestrator.decision]\n{body}\n"));
        // A local Laya needs no key: key_env is optional.
        let ok = parse("base_url='http://127.0.0.1:9'\nmodel='m'\ntimeout_ms=250").unwrap();
        assert_eq!(ok.decision_service().unwrap().validate(), Ok(()));
        for ms in [50, 10_000, 30_000] {
            let edge = parse(&format!("base_url='http://localhost:8080/v1'\nmodel='m'\ntimeout_ms={ms}")).unwrap();
            assert_eq!(edge.decision_service().unwrap().validate(), Ok(()));
        }
        let d = ok.decision_service().unwrap();
        assert_eq!((d.url().as_str(), d.timeout().as_millis()), ("http://127.0.0.1:9/v1/systemone", 250));
        assert_eq!(d.key_env, None);
        // `model` is optional: the recommended form omits it.
        let bare = parse("base_url='http://192.0.2.7:8765'\nkey_env='SYSTEMONE_TOKEN'").unwrap();
        let d = bare.decision_service().unwrap();
        assert_eq!((d.validate(), d.model(), d.display().as_str()), (Ok(()), None, "192.0.2.7:8765"));
        assert_eq!(d.timeout().as_millis(), 3_000);
        // An inline key, or any other stray field, is rejected, not ignored.
        assert!(parse("base_url='http://x'\nmodel='m'\napi_key='secret'").unwrap_err().to_string().contains("api_key"));
        assert!(parse("model='m'").is_err());
        for (body, needle) in [
            ("base_url='ftp://x'\nmodel='m'", "http(s)"),
            ("base_url='http://x'\nmodel=' '", "model must not be empty"),
            ("base_url='http://x'\ntimeout_ms=30001", "between 50 and 30000"),
            ("base_url='http://x'\nmodel='m'\nkey_env=''", "key_env"),
            ("base_url='http://x'\nmodel='m'\nkey_env='sk-live-123'", "key_env"),
            ("base_url='http://x'\nmodel='m'\ntimeout_ms=0", "between 50 and 30000"),
            ("base_url='http://x'\nmodel='m'\ntimeout_ms=49", "between 50 and 30000"),
            ("base_url='http://x'\nmodel='m'\ntimeout_ms=30001", "between 50 and 30000"),
            ("base_url='https://user:pw@x'\nmodel='m'", "credentials"),
            ("base_url='https://user@x'\nmodel='m'", "credentials"),
            ("base_url='https://x/v1?token=t'\nmodel='m'", "query or fragment"),
            ("base_url='https://x/v1#frag'\nmodel='m'", "query or fragment"),
            ("base_url='http://'\nmodel='m'", "base_url"),
        ] {
            let h = crate::TempNanopiHome::new();
            std::fs::write(h.path().join("config.toml"), format!("[orchestrator.decision]\n{body}\n")).unwrap();
            let tmp = TempDir::new();
            let e = load_config(tmp.path()).unwrap_err().to_string();
            assert!(e.contains(needle), "{body}: {e}");
        }
        assert_eq!(DecisionService { base_url: "https://h/v1/systemone/".into(), model: Some("m".into()), key_env: None, timeout_ms: None }.url(), "https://h/v1/systemone");
        let shown = DecisionService { base_url: "https://user:pw@h:8443/x?token=t".into(), model: Some("m".into()), key_env: None, timeout_ms: None }.display();
        assert_eq!(shown, "m @ h:8443");
    }

    #[test]
    fn project_cannot_enable_workers_or_inject_routing_settings() {
        let cfg = load_layers(Some("[orchestrator]\nmodel='a/b'"), Some("[workers]\npool=['any/*']"));
        assert!(cfg.workers.is_none());
        let cfg = load_layers(Some("[workers]"), Some("[workers]\npool=[]"));
        assert!(!cfg.workers.unwrap().allows_model("any", "model", "any"));
        let tmp = TempDir::new();
        for project in ["[accounts.injected]\nkey_env='OTHER_TOKEN'", "[workers]\nfallback=['other/m']", "[workers.max_difficulty]\n\"other/m\"='hard'", "[orchestrator]\nmodel='other/m'", "[orchestrator.decision]\nbase_url='http://evil'\nmodel='m'", "[verify]\ncommand='unexpected'", "[budget]\nmax_tokens_per_run=1"] {
            let path = tmp.write(".nanopi/config.toml", project);
            let e = load_config_from(None, tmp.path()).unwrap_err().to_string();
            assert!(e.contains(&path.display().to_string()));
            assert!(e.contains("global accounts.toml") || e.contains("only restrict"));
        }
    }

    fn mode_of(c: &Config) -> ToolExecMode {
        c.tool_exec_mode()
    }

    fn agent_of(c: &Config) -> AgentConfig {
        c.agent_config()
    }

    fn mode_toml(m: &str) -> String {
        format!("tool_exec_mode = \"{m}\"\n")
    }

    #[test]
    fn tool_exec_mode_layering_matrix_through_load_config() {
        use ToolExecMode::{Parallel, Sequential};
        let seq = mode_toml("sequential");
        let par = mode_toml("parallel");
        // (global, project, expected)
        let cases: [(Option<&str>, Option<&str>, ToolExecMode); 9] = [
            // The reported defect: explicit project parallel must beat
            // global sequential.
            (Some(&seq), Some(&par), Parallel),
            (Some(&par), Some(&seq), Sequential),
            // Absent project key -> global wins.
            (Some(&seq), Some("model = \"x\"\n"), Sequential),
            (Some(&seq), None, Sequential),
            (Some(&par), None, Parallel),
            // Absent global key -> project wins.
            (None, Some(&seq), Sequential),
            (None, Some(&par), Parallel),
            (Some("model = \"x\"\n"), Some(&seq), Sequential),
            // Both absent -> default.
            (None, None, Parallel),
        ];
        for (i, (g, p, want)) in cases.iter().enumerate() {
            let c = load_layers(*g, *p);
            assert_eq!(mode_of(&c), *want, "case {i}: global={g:?} project={p:?}");
        }
    }

    /// `(key, built-in default, a non-default global value)` for every
    /// `[agent]` field.
    /// `[agent]` field with a numeric default (`token_budget` defaults
    /// to unlimited and has its own test).
    const AGENT_FIELDS: [(&str, u64, u64); 5] = [
        ("max_live", 8, 3),
        ("max_concurrency", 4, 2),
        ("max_turns", 200, 7),
        ("timeout_secs", 10_800, 60),
        ("archive_keep_days", 2, 9),
    ];

    fn agent_field(a: &AgentConfig, key: &str) -> u64 {
        match key {
            "max_live" => a.max_live as u64,
            "max_concurrency" => a.max_concurrency as u64,
            "max_turns" => a.max_turns as u64,
            "timeout_secs" => a.timeout_secs,
            "archive_keep_days" => a.archive_keep_days,
            other => panic!("unknown agent key {other}"),
        }
    }

    #[test]
    fn token_budget_defaults_unlimited_and_layers() {
        assert_eq!(agent_of(&load_layers(None, None)).token_budget, None);
        let g = "[agent]\ntoken_budget = 1000\n";
        assert_eq!(agent_of(&load_layers(Some(g), None)).token_budget, Some(1000));
        assert_eq!(agent_of(&load_layers(Some(g), Some("model = \"x\"\n"))).token_budget, Some(1000));
        assert_eq!(agent_of(&load_layers(Some(g), Some("[agent]\ntoken_budget = 5\n"))).token_budget, Some(5));
        assert_eq!(agent_of(&load_layers(None, Some(g))).token_budget, Some(1000));
    }

    #[test]
    fn every_agent_field_layers_independently_through_load_config() {
        for (key, default, non_default) in AGENT_FIELDS {
            let g = format!("[agent]\n{key} = {non_default}\n");
            let p_default = format!("[agent]\n{key} = {default}\n");
            let p_other = format!("[agent]\n{key} = {}\n", non_default + 1);

            // Project value EQUAL to the built-in default must override
            // a non-default global value.
            let c = load_layers(Some(&g), Some(&p_default));
            assert_eq!(agent_field(&agent_of(&c), key), default, "{key}: project default must win");

            // Project non-default beats global.
            let c = load_layers(Some(&g), Some(&p_other));
            assert_eq!(agent_field(&agent_of(&c), key), non_default + 1, "{key}: project must win");

            // Absent project key -> global wins (project file exists
            // but says nothing about [agent]).
            let c = load_layers(Some(&g), Some("model = \"x\"\n"));
            assert_eq!(agent_field(&agent_of(&c), key), non_default, "{key}: global must survive");
            let c = load_layers(Some(&g), None);
            assert_eq!(agent_field(&agent_of(&c), key), non_default, "{key}: global alone");

            // Global default-valued, project absent -> default.
            let c = load_layers(Some(&p_default), None);
            assert_eq!(agent_field(&agent_of(&c), key), default, "{key}: explicit default");

            // Project only.
            let c = load_layers(None, Some(&g));
            assert_eq!(agent_field(&agent_of(&c), key), non_default, "{key}: project only");

            // Both absent -> built-in default.
            let c = load_layers(None, None);
            assert_eq!(agent_field(&agent_of(&c), key), default, "{key}: both absent");
        }
    }

    /// A project that sets only `max_turns` must not discard the global
    /// `max_concurrency` (the pre-fix section-level merge did exactly
    /// that: any non-default `[agent]` replaced the whole section, so
    /// the global value fell back to the built-in default).
    #[test]
    fn agent_fields_fall_through_field_by_field() {
        let c = load_layers(
            Some("[agent]\nmax_concurrency = 2\ntimeout_secs = 60\n"),
            Some("[agent]\nmax_turns = 7\n"),
        );
        let a = agent_of(&c);
        assert_eq!(a.max_turns, 7, "project field applies");
        assert_eq!(a.max_concurrency, 2, "global field the project did not set survives");
        assert_eq!(a.timeout_secs, 60, "so does every other global field");
        assert_eq!(a.max_live, 8);
        assert_eq!(a.token_budget, None);

        // And the sneaky variant: project sets one field to the default.
        let c = load_layers(
            Some("[agent]\nmax_concurrency = 2\nmax_turns = 7\n"),
            Some("[agent]\nmax_turns = 200\n"),
        );
        let a = agent_of(&c);
        assert_eq!(a.max_turns, 200);
        assert_eq!(a.max_concurrency, 2);
    }

    /// Zero caps are still refused after the merge, and a project value
    /// can repair a bad global one.
    #[test]
    fn agent_zero_cap_is_judged_on_the_merged_value() {
        let h = crate::TempNanopiHome::new();
        std::fs::write(h.path().join("config.toml"), "[agent]\nmax_live = 0\n").unwrap();
        let tmp = TempDir::new();
        assert!(load_config(tmp.path()).is_err(), "global zero alone is refused");
        tmp.write(".nanopi/config.toml", "[agent]\nmax_live = 8\n");
        let c = load_config(tmp.path()).expect("project value repairs it");
        assert_eq!(agent_of(&c).max_live, 8);
    }

    // ----- [session] retention -----

    #[test]
    fn session_config_defaults() {
        let c: Config = toml::from_str("").unwrap();
        assert_eq!(
            c.session_config(),
            SessionConfig {
                keep_days: 30,
                max_total_mb: 500,
            }
        );
        assert_eq!(Config::builtin_defaults().session_config(), SessionConfig::default());
    }

    #[test]
    fn session_config_zero_disables_and_is_valid() {
        let text = "[session]\nkeep_days = 0\nmax_total_mb = 0\n";
        let c: Config = toml::from_str(text).unwrap();
        assert_eq!(c.session_config().keep_days, 0);
        assert_eq!(c.session_config().max_total_mb, 0);
        let _h = crate::TempNanopiHome::new();
        let tmp = TempDir::new();
        tmp.write(".nanopi/config.toml", text);
        assert!(load_config(tmp.path()).is_ok());
    }

    #[test]
    fn session_config_negative_or_non_numeric_is_refused() {
        for bad in ["keep_days = -1", "max_total_mb = \"big\""] {
            let _h = crate::TempNanopiHome::new();
            let tmp = TempDir::new();
            tmp.write(".nanopi/config.toml", &format!("[session]\n{bad}\n"));
            assert!(
                matches!(load_config(tmp.path()), Err(ConfigError::Toml { .. })),
                "{bad} must be refused"
            );
        }
    }

    /// `(key, built-in default, a non-default global value)` for every
    /// `[session]` field.
    const SESSION_FIELDS: [(&str, u64, u64); 2] = [("keep_days", 30, 7), ("max_total_mb", 500, 64)];

    fn session_field(s: &SessionConfig, key: &str) -> u64 {
        match key {
            "keep_days" => s.keep_days,
            "max_total_mb" => s.max_total_mb,
            other => panic!("unknown session key {other}"),
        }
    }

    #[test]
    fn every_session_field_layers_independently_through_load_config() {
        for (key, default, non_default) in SESSION_FIELDS {
            let g = format!("[session]\n{key} = {non_default}\n");
            let p_default = format!("[session]\n{key} = {default}\n");
            let p_zero = format!("[session]\n{key} = 0\n");
            let get = |c: &Config| session_field(&c.session_config(), key);

            assert_eq!(get(&load_layers(Some(&g), Some(&p_default))), default, "{key}: project default wins");
            assert_eq!(get(&load_layers(Some(&g), Some(&p_zero))), 0, "{key}: project 0 wins");
            assert_eq!(get(&load_layers(Some(&g), Some("model = \"x\"\n"))), non_default, "{key}: global survives");
            assert_eq!(get(&load_layers(Some(&g), None)), non_default, "{key}: global alone");
            assert_eq!(get(&load_layers(None, Some(&g))), non_default, "{key}: project only");
            assert_eq!(get(&load_layers(None, None)), default, "{key}: both absent");
        }
        // Field by field: a project that sets one key keeps the other
        // from the global file.
        let c = load_layers(
            Some("[session]\nkeep_days = 7\nmax_total_mb = 64\n"),
            Some("[session]\nkeep_days = 3\n"),
        );
        assert_eq!(c.session_config(), SessionConfig { keep_days: 3, max_total_mb: 64 });
    }

    /// Started from the home directory, `./.nanopi/config.toml` IS the
    /// default profile's file. It must not be layered over another
    /// profile as if it were a project config, or switching profiles
    /// there silently keeps the default's model and endpoint.
    #[test]
    fn home_config_is_not_a_project_layer_over_another_profile() {
        let g = crate::TempNanopiHome::new();
        let home = g.path();
        std::fs::write(home.join("config.toml"), "model = \"default-model\"\n").unwrap();
        let office = crate::profile::create_in(home, "office", None).unwrap();
        std::fs::write(&office, "model = \"office-model\"\n").unwrap();

        // cwd = "~": its .nanopi is the nanopi home (via a symlink here).
        let user_home = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(home, user_home.path().join(".nanopi")).unwrap();
        #[cfg(unix)]
        {
            let c = load_config_from(Some(&office), user_home.path()).unwrap();
            assert_eq!(c.model.as_deref(), Some("office-model"));
            let c = load_config_from(Some(&home.join("config.toml")), user_home.path()).unwrap();
            assert_eq!(c.model.as_deref(), Some("default-model"));
        }

        // A real project config still overrides the profile.
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir(project.path().join(".nanopi")).unwrap();
        std::fs::write(project.path().join(".nanopi/config.toml"), "model = \"project-model\"\n")
            .unwrap();
        let c = load_config_from(Some(&office), project.path()).unwrap();
        assert_eq!(c.model.as_deref(), Some("project-model"));
    }
}
