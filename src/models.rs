//! Model catalogue: which models exist, who serves them, and how big
//! their context window is.
//!
//! Deliberately NOT a pricing table. nanopi used to carry per-model USD
//! rates so the status bar could show a running cost; that data went
//! stale, had to be hand-maintained, and — worse — was what the `/model`
//! picker enumerated, so any model nobody had priced was unselectable.
//! MiniMax was invisible in `/model` for exactly that reason.
//!
//! Cache-hit rate needs nothing from here: it is computed from the
//! `Usage` the provider returns (see `status_line::tokens_summary`).

/// Routing metadata. Relative scores are not prices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier { Small, Mid, Frontier }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, bound(deserialize = "T: serde::Deserialize<'de> + Default"))]
pub struct ModelTags<T> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<Tier>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vision: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<T>,
}

pub type Tags = ModelTags<&'static [&'static str]>;

impl Tags {
    pub const EMPTY: Self = Self {
        tier: None, cost: None, speed: None, vision: None, tools: None,
        reasoning: None, max_output: None, tags: None,
    };
}

/// One model: its id, the vendor that serves it, and its context window
/// in tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelInfo {
    pub id: &'static str,
    pub vendor: &'static str,
    pub context_window: u32,
    pub metadata: Tags,
}

/// Context window for a model id, or `None` if we don't know it.
///
/// Prefix match, so `claude-opus-4-7-20260101` resolves via
/// `claude-opus-4-7`. `MODELS` is ordered longest-id-first, which makes
/// first-match-wins equivalent to longest-prefix-wins.
///
/// Comparison is case-insensitive: vendors occasionally surface ids in
/// a different casing than the catalogue spells (e.g. `minimax-M3` vs
/// the canonical `MiniMax-M3`), and a hard miss meant the status bar
/// silently fell back to "?/128k" -- the window was known, the lookup
/// just disagreed. `MODELS` ids themselves stay mixed-case; only the
/// comparison folds case.
pub fn context_window(model_id: &str) -> Option<u32> {
    lookup(model_id).map(|m| m.context_window)
}

/// Which vendor serves a model id, or `None` if we don't know it.
///
/// Same case-insensitive longest-prefix semantics as [`context_window`] —
/// both call the same private [`lookup`] so they can never disagree.
pub fn model_vendor(model_id: &str) -> Option<&'static str> {
    lookup(model_id).map(|m| m.vendor)
}

/// Shared lookup backing both [`context_window`] and [`model_vendor`].
pub fn lookup(model_id: &str) -> Option<&'static ModelInfo> {
    let id_lc = model_id.to_ascii_lowercase();
    catalogue()
        .iter()
        .find(|m| id_lc.starts_with(&m.id.to_ascii_lowercase()))
}

/// The catalogue in force: whatever [`install`] was given, else the
/// compiled-in table.
///
/// Everything that reads model data goes through here, so a user's
/// `models.json` reaches every consumer — status bar, auto-compaction,
/// `/model` picker, agent validation — without any of them knowing the
/// catalogue is no longer purely static.
pub fn catalogue() -> &'static [ModelInfo] {
    CATALOGUE.get().copied().unwrap_or(BUILTIN_MODELS)
}

/// Install a merged catalogue for the rest of the process. Called once
/// at startup; later calls are ignored.
///
/// Takes `&'static` because [`ModelInfo`] holds `&'static str` and two
/// call sites depend on that lifetime (notably `tool::agent`'s
/// `Vec<&str>` collected out of a temporary `Vec<ModelInfo>`). Callers
/// get there by leaking once — bounded, and the catalogue must outlive
/// everything anyway.
///
/// Returns whether it took effect, so a second call is a visible no-op
/// rather than a silent one.
pub fn install(models: &'static [ModelInfo]) -> bool {
    CATALOGUE.set(models).is_ok()
}

/// The compiled-in table, ignoring any installed catalogue. The base
/// `model_catalogue` merges a user's `models.json` over.
pub fn builtin() -> &'static [ModelInfo] {
    BUILTIN_MODELS
}

static CATALOGUE: std::sync::OnceLock<&'static [ModelInfo]> = std::sync::OnceLock::new();

/// Every model we know `vendor` serves, sorted by id.
///
/// Drives the `/model` picker. Scoping to the active vendor mirrors PI's
/// "Only showing models from configured providers" — offering models the
/// current API key cannot reach only produces confusing 401s.
pub fn models_for_vendor(vendor: &str) -> Vec<ModelInfo> {
    let mut v: Vec<ModelInfo> = catalogue()
        .iter()
        .copied()
        .filter(|m| m.vendor == vendor)
        .collect();
    v.sort_by_key(|m| m.id);
    v
}

/// Format a token count: 1234 -> "1.2k", 1_234_567 -> "1.2M".
pub fn fmt_tokens(n: u32) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Model catalogue: id, vendor, context window.
///
/// Generated once from <https://models.dev/api.json> (the same source
/// PI's `generate-models.ts` uses), filtered to the vendors nanopi ships
/// and to models that support tool calls — nanopi is an agent, a model
/// that can't call tools is not usable here.
///
/// Ordered LONGEST ID FIRST. `context_window` prefix-matches so that
/// date-suffixed variants (`claude-opus-4-7-20260101`) resolve, and
/// first-match-wins would otherwise let `gpt-5` shadow `gpt-5.4`.
///
/// Regenerate with `scripts/gen-models.py`; the markers below delimit
/// what it rewrites. It unions rather than replaces, so an entry here
/// is never dropped by a refresh.
const FRONTIER: Tags = Tags {
    tier: Some(Tier::Frontier), cost: Some(5), speed: Some(2), vision: Some(true),
    tools: Some(true), reasoning: Some(true),
    tags: Some(&["refactor", "architecture", "debug-hard"]), ..Tags::EMPTY
};
const BALANCED: Tags = Tags {
    tier: Some(Tier::Mid), cost: Some(3), speed: Some(3),
    tools: Some(true), reasoning: Some(true), tags: Some(&["edit", "debug"]), ..Tags::EMPTY
};
const FAST: Tags = Tags {
    tier: Some(Tier::Small), cost: Some(1), speed: Some(5),
    tools: Some(true), tags: Some(&["search", "tests"]), ..Tags::EMPTY
};
const BULK: Tags = Tags {
    tier: Some(Tier::Mid), cost: Some(1), speed: Some(4), tools: Some(true),
    tags: Some(&["bulk-edit", "tests"]), ..Tags::EMPTY
};

const BUILTIN_MODELS: &[ModelInfo] = &[
    // BEGIN GENERATED MODELS
    ModelInfo {
        id: "qwen3-coder-480b-a35b-instruct",
        vendor: "qwen",
        context_window: 262144,
        metadata: BULK,
    },
    ModelInfo {
        id: "deepseek-v4-flash-vision-exp",
        vendor: "deepseek",
        context_window: 1048576,
        metadata: BULK,
    },
    ModelInfo {
        id: "qwen3-coder-30b-a3b-instruct",
        vendor: "qwen",
        context_window: 262144,
        metadata: BULK,
    },
    ModelInfo {
        id: "qwen3-next-80b-a3b-instruct",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3-next-80b-a3b-thinking",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "claude-sonnet-4-5-20250929",
        vendor: "anthropic",
        context_window: 200000,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "qwen2-5-coder-32b-instruct",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "claude-haiku-4-5-20251001",
        vendor: "anthropic",
        context_window: 200000,
        metadata: FAST,
    },
    ModelInfo {
        id: "qwen2-5-coder-7b-instruct",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen2-5-math-72b-instruct",
        vendor: "qwen",
        context_window: 4096,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3-omni-flash-realtime",
        vendor: "qwen",
        context_window: 65536,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "claude-opus-4-5-20251101",
        vendor: "anthropic",
        context_window: 200000,
        metadata: FRONTIER,
    },
    ModelInfo {
        id: "gpt-daybreak-blue-latest",
        vendor: "openai",
        context_window: 1050000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "mimo-v2.5-pro-ultraspeed",
        vendor: "xiaomi",
        context_window: 1048576,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "mimo-v2.6-pro-ultraspeed",
        vendor: "xiaomi",
        context_window: 1048576,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen-omni-turbo-realtime",
        vendor: "qwen",
        context_window: 32768,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen2-5-math-7b-instruct",
        vendor: "qwen",
        context_window: 4096,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-daybreak-red-latest",
        vendor: "openai",
        context_window: 400000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen2-5-vl-72b-instruct",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "MiniMax-M2.5-highspeed",
        vendor: "minimax",
        context_window: 204800,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "MiniMax-M2.7-highspeed",
        vendor: "minimax",
        context_window: 204800,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "qwen-plus-character-ja",
        vendor: "qwen",
        context_window: 8192,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen2-5-vl-7b-instruct",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen2-5-14b-instruct",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen2-5-32b-instruct",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen2-5-72b-instruct",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-5.2-chat-latest",
        vendor: "openai",
        context_window: 128000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-5.3-chat-latest",
        vendor: "openai",
        context_window: 128000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-5.3-codex-spark",
        vendor: "openai",
        context_window: 128000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen-plus-character",
        vendor: "qwen",
        context_window: 32768,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen2-5-7b-instruct",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3.6-max-preview",
        vendor: "qwen",
        context_window: 262144,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "MiniMax-M3.1-Flash",
        vendor: "minimax",
        context_window: 1000000,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "qwen-deep-research",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3-vl-235b-a22b",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3.8-omni-flash",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "claude-sonnet-4-5",
        vendor: "anthropic",
        context_window: 200000,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "claude-sonnet-4-6",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "claude-sonnet-5-5",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "deepseek-v4-flash",
        vendor: "deepseek",
        context_window: 1048576,
        metadata: BULK,
    },
    ModelInfo {
        id: "gpt-4o-2024-05-13",
        vendor: "openai",
        context_window: 128000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-4o-2024-08-06",
        vendor: "openai",
        context_window: 128000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-4o-2024-11-20",
        vendor: "openai",
        context_window: 128000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3-coder-flash",
        vendor: "qwen",
        context_window: 1000000,
        metadata: BULK,
    },
    ModelInfo {
        id: "qwen3.5-122b-a10b",
        vendor: "qwen",
        context_window: 262144,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3.5-397b-a17b",
        vendor: "qwen",
        context_window: 262144,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "claude-fable-5-1",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "claude-haiku-4-5",
        vendor: "anthropic",
        context_window: 200000,
        metadata: FAST,
    },
    ModelInfo {
        id: "claude-haiku-5-5",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: FAST,
    },
    ModelInfo {
        id: "gpt-realtime-2.1",
        vendor: "openai",
        context_window: 128000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3-coder-plus",
        vendor: "qwen",
        context_window: 1048576,
        metadata: BULK,
    },
    ModelInfo {
        id: "qwen3-omni-flash",
        vendor: "qwen",
        context_window: 65536,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3-vl-30b-a3b",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "claude-opus-4-5",
        vendor: "anthropic",
        context_window: 200000,
        metadata: FRONTIER,
    },
    ModelInfo {
        id: "claude-opus-4-6",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: FRONTIER,
    },
    ModelInfo {
        id: "claude-opus-4-7",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: FRONTIER,
    },
    ModelInfo {
        id: "claude-opus-4-8",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: FRONTIER,
    },
    ModelInfo {
        id: "claude-opus-5-5",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: FRONTIER,
    },
    ModelInfo {
        id: "claude-sonnet-5",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "deepseek-v4-pro",
        vendor: "deepseek",
        context_window: 1048576,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "mimo-v2.6-flash",
        vendor: "xiaomi",
        context_window: 1048576,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen-math-turbo",
        vendor: "qwen",
        context_window: 4096,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen-omni-turbo",
        vendor: "qwen",
        context_window: 32768,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen2-5-omni-7b",
        vendor: "qwen",
        context_window: 32768,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3-235b-a22b",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3.5-35b-a3b",
        vendor: "qwen",
        context_window: 262144,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3.6-35b-a3b",
        vendor: "qwen",
        context_window: 262144,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "claude-fable-5",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "deepseek-flash",
        vendor: "deepseek",
        context_window: 1048576,
        metadata: BULK,
    },
    ModelInfo {
        id: "glm-4.6v-flash",
        vendor: "zai",
        context_window: 128000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "glm-4.7-flashx",
        vendor: "zai",
        context_window: 200000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "glm-5.3-flashx",
        vendor: "zai",
        context_window: 1000000,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "qwen-doc-turbo",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen-math-plus",
        vendor: "qwen",
        context_window: 4096,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "claude-opus-5",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: FRONTIER,
    },
    ModelInfo {
        id: "glm-4.5-flash",
        vendor: "zai",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "glm-4.7-flash",
        vendor: "zai",
        context_window: 200000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "glm-5.3-flash",
        vendor: "zai",
        context_window: 1000000,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "gpt-5.3-codex",
        vendor: "openai",
        context_window: 400000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-5.6-terra",
        vendor: "openai",
        context_window: 1050000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-6.1-terra",
        vendor: "openai",
        context_window: 1050000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "mimo-v2-flash",
        vendor: "xiaomi",
        context_window: 262144,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "mimo-v2.5-pro",
        vendor: "xiaomi",
        context_window: 1048576,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "mimo-v2.6-pro",
        vendor: "xiaomi",
        context_window: 1048576,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3-vl-plus",
        vendor: "qwen",
        context_window: 262144,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3.5-flash",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3.6-flash",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3.7-flash",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3.8-flash",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "MiniMax-M2.1",
        vendor: "minimax",
        context_window: 204800,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "MiniMax-M2.5",
        vendor: "minimax",
        context_window: 204800,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "MiniMax-M2.7",
        vendor: "minimax",
        context_window: 204800,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "glm-5v-turbo",
        vendor: "zai",
        context_window: 200000,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "gpt-4.1-mini",
        vendor: "openai",
        context_window: 1047576,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-4.1-nano",
        vendor: "openai",
        context_window: 1047576,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-5.4-mini",
        vendor: "openai",
        context_window: 400000,
        metadata: FAST,
    },
    ModelInfo {
        id: "gpt-5.4-nano",
        vendor: "openai",
        context_window: 400000,
        metadata: FAST,
    },
    ModelInfo {
        id: "gpt-5.6-luna",
        vendor: "openai",
        context_window: 1050000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "mimo-v2-omni",
        vendor: "xiaomi",
        context_window: 262144,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen-vl-plus",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3.5-plus",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3.6-plus",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3.7-plus",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "glm-4.5-air",
        vendor: "zai",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "glm-5-turbo",
        vendor: "zai",
        context_window: 200000,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "gpt-4-turbo",
        vendor: "openai",
        context_window: 128000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-4o-mini",
        vendor: "openai",
        context_window: 128000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-5.2-pro",
        vendor: "openai",
        context_window: 400000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-5.4-pro",
        vendor: "openai",
        context_window: 1050000,
        metadata: FRONTIER,
    },
    ModelInfo {
        id: "gpt-5.5-pro",
        vendor: "openai",
        context_window: 1050000,
        metadata: FRONTIER,
    },
    ModelInfo {
        id: "gpt-5.6-sol",
        vendor: "openai",
        context_window: 1050000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-6-astra",
        vendor: "openai",
        context_window: 1050000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-6.1-sol",
        vendor: "openai",
        context_window: 1050000,
        metadata: FRONTIER,
    },
    ModelInfo {
        id: "mimo-v2-pro",
        vendor: "xiaomi",
        context_window: 1048576,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen-vl-max",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3.5-27b",
        vendor: "qwen",
        context_window: 262144,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3.6-27b",
        vendor: "qwen",
        context_window: 262144,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3.7-max",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3.8-max",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "MiniMax-M2",
        vendor: "minimax",
        context_window: 204800,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "MiniMax-M3",
        vendor: "minimax",
        context_window: 1000000,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "gpt-5-mini",
        vendor: "openai",
        context_window: 400000,
        metadata: FAST,
    },
    ModelInfo {
        id: "gpt-5-nano",
        vendor: "openai",
        context_window: 400000,
        metadata: FAST,
    },
    ModelInfo {
        id: "gpt-6-luna",
        vendor: "openai",
        context_window: 1050000,
        metadata: FAST,
    },
    ModelInfo {
        id: "qwen-flash",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen-turbo",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-5-pro",
        vendor: "openai",
        context_window: 400000,
        metadata: FRONTIER,
    },
    ModelInfo {
        id: "gpt-6-sol",
        vendor: "openai",
        context_window: 1050000,
        metadata: FRONTIER,
    },
    ModelInfo {
        id: "mimo-v2.5",
        vendor: "xiaomi",
        context_window: 1048576,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen-long",
        vendor: "qwen",
        context_window: 10000000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen-plus",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3-14b",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3-32b",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3-max",
        vendor: "qwen",
        context_window: 262144,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "glm-4.5v",
        vendor: "zai",
        context_window: 64000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "glm-4.6v",
        vendor: "zai",
        context_window: 128000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen-max",
        vendor: "qwen",
        context_window: 32768,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwen3-8b",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwq-plus",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "glm-4.5",
        vendor: "zai",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "glm-4.6",
        vendor: "zai",
        context_window: 204800,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "glm-4.7",
        vendor: "zai",
        context_window: 204800,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "glm-5.1",
        vendor: "zai",
        context_window: 200000,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "glm-5.2",
        vendor: "zai",
        context_window: 1000000,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "glm-5.3",
        vendor: "zai",
        context_window: 1000000,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "gpt-4.1",
        vendor: "openai",
        context_window: 1047576,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-5.1",
        vendor: "openai",
        context_window: 400000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-5.2",
        vendor: "openai",
        context_window: 400000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-5.4",
        vendor: "openai",
        context_window: 1050000,
        metadata: FRONTIER,
    },
    ModelInfo {
        id: "gpt-5.5",
        vendor: "openai",
        context_window: 1050000,
        metadata: FRONTIER,
    },
    ModelInfo {
        id: "gpt-5.6",
        vendor: "openai",
        context_window: 1050000,
        metadata: FRONTIER,
    },
    ModelInfo {
        id: "o3-mini",
        vendor: "openai",
        context_window: 200000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "o4-mini",
        vendor: "openai",
        context_window: 200000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qvq-max",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "qwq-32b",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-4o",
        vendor: "openai",
        context_window: 128000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "o1-pro",
        vendor: "openai",
        context_window: 200000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "o3-pro",
        vendor: "openai",
        context_window: 200000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "glm-5",
        vendor: "zai",
        context_window: 204800,
        metadata: BALANCED,
    },
    ModelInfo {
        id: "gpt-4",
        vendor: "openai",
        context_window: 8192,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "gpt-5",
        vendor: "openai",
        context_window: 400000,
        metadata: FRONTIER,
    },
    ModelInfo {
        id: "o1",
        vendor: "openai",
        context_window: 200000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "o3",
        vendor: "openai",
        context_window: 200000,
        metadata: Tags::EMPTY,
    },
    // END GENERATED MODELS
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_window_exact_and_prefix() {
        assert_eq!(context_window("MiniMax-M2.7"), Some(204_800));
        assert_eq!(context_window("claude-opus-4-7"), Some(1_000_000));
        // Date-suffixed variant resolves through the base id.
        assert_eq!(context_window("claude-opus-4-7-20260101"), Some(1_000_000));
        assert_eq!(context_window("no-such-model"), None);
        assert_eq!(context_window("mimo-v2.6-flash"), Some(1_048_576));
        assert_eq!(context_window("claude-opus-5-5"), Some(1_000_000));
        assert_eq!(context_window("MiniMax-M2"), Some(204_800));
    }

    /// Longest-first ordering is load-bearing: with `gpt-5` earlier in
    /// the slice, `gpt-5.4` would match it and report the wrong window.
    #[test]
    fn longer_ids_win_over_shorter_prefixes() {
        assert_ne!(context_window("gpt-5"), context_window("gpt-5.4"));
        assert_eq!(context_window("gpt-5"), Some(400_000));
        assert_eq!(context_window("gpt-5.4"), Some(1_050_000));
        for pair in BUILTIN_MODELS.windows(2) {
            assert!(
                pair[0].id.len() >= pair[1].id.len(),
                "MODELS must stay longest-first: {:?} before {:?}",
                pair[0].id,
                pair[1].id
            );
        }
    }

    /// The regression this table exists for: MiniMax must be offered
    /// when the MiniMax vendor is active.
    #[test]
    fn every_shipped_vendor_has_models() {
        for v in [
            "anthropic",
            "openai",
            "deepseek",
            "minimax",
            "qwen",
            "xiaomi",
            "zai",
        ] {
            let models = models_for_vendor(v);
            assert!(!models.is_empty(), "vendor {v} has no models");
            assert!(models.iter().all(|m| m.vendor == v));
        }
        let mm = models_for_vendor("minimax");
        assert!(mm.iter().any(|m| m.id == "MiniMax-M2.7"), "{mm:?}");
        assert!(mm.iter().any(|m| m.id == "MiniMax-M3"), "{mm:?}");
        // `fallback` is a real vendor id with no catalogue — must not panic.
        assert!(models_for_vendor("fallback").is_empty());
    }

    /// Vendors sometimes surface the same model id with a different
    /// case (`minimax-M3` vs the catalogue's `MiniMax-M3`). The status
    /// bar must still resolve the window, not fall through to the
    /// 128k unknown-model default.
    #[test]
    fn context_window_is_case_insensitive() {
        assert_eq!(context_window("minimax-M3"), Some(1_000_000));
        assert_eq!(context_window("MINIMAX-M3"), Some(1_000_000));
        assert_eq!(context_window("minimax-m3"), Some(1_000_000));
    }

    #[test]
    fn model_vendor_prefix_and_case_insensitive() {
        assert_eq!(model_vendor("claude-opus-4-7-20260101"), Some("anthropic"));
        assert_eq!(model_vendor("DEEPSEEK-v4-pro"), Some("deepseek"));
        assert_eq!(model_vendor("no-such-model"), None);
    }

    #[test]
    fn model_vendor_and_context_window_agree() {
        for m in BUILTIN_MODELS {
            assert_eq!(context_window(m.id), Some(m.context_window));
            assert_eq!(model_vendor(m.id), Some(m.vendor));
        }
    }

    /// Windows corrected against models.dev during the 2026-10 refresh.
    ///
    /// `claude-sonnet-4-5` is the one that mattered: it was recorded as
    /// 1,000,000 (the flagged beta tier) when the default is 200,000,
    /// so `should_auto_compact` compared against a window five times
    /// the real one and compaction fired far too late — the turn could
    /// overflow instead.
    #[test]
    fn corrected_windows_from_the_2026_10_refresh() {
        assert_eq!(context_window("claude-sonnet-4-5"), Some(200_000));
        assert_eq!(context_window("claude-sonnet-4-5-20250929"), Some(200_000));
        for id in ["deepseek-v4-pro", "deepseek-v4-flash", "deepseek-flash"] {
            assert_eq!(context_window(id), Some(1_048_576), "{id}");
        }
    }

    /// Models added by that refresh. Cheap guard against a future
    /// regeneration quietly dropping them.
    #[test]
    fn models_added_by_the_2026_10_refresh_resolve() {
        assert_eq!(context_window("claude-haiku-5-5"), Some(1_000_000));
        assert_eq!(context_window("gpt-6.1-terra"), Some(1_050_000));
        assert_eq!(context_window("MiniMax-M3.1-Flash"), Some(1_000_000));
        assert_eq!(model_vendor("claude-haiku-5-5"), Some("anthropic"));
        assert_eq!(model_vendor("gpt-6.1-terra"), Some("openai"));
        assert_eq!(model_vendor("MiniMax-M3.1-Flash"), Some("minimax"));
    }

    /// `model_vendor` must agree with `vendor::pick_vendor`'s own
    /// model-id prefix sniff, or `validate_model` starts reporting
    /// bogus cross-vendor errors. A regeneration that imported, say,
    /// Alibaba's re-listing of `deepseek-*` under vendor `qwen` would
    /// break exactly this — and a longer foreign id sorts AHEAD of a
    /// shorter native one, so it would shadow the real entry.
    #[test]
    fn catalogue_vendors_agree_with_the_vendor_prefix_sniff() {
        let expected: &[(&str, &str)] = &[
            ("claude-", "anthropic"),
            ("deepseek", "deepseek"),
            ("glm-", "zai"),
            ("mimo", "xiaomi"),
        ];
        for m in BUILTIN_MODELS {
            let id_lc = m.id.to_ascii_lowercase();
            for (prefix, vendor) in expected {
                if id_lc.starts_with(prefix) {
                    assert_eq!(
                        m.vendor, *vendor,
                        "`{}` starts with `{prefix}` but is filed under `{}`",
                        m.id, m.vendor
                    );
                }
            }
            assert!(
                !m.id.contains('/'),
                "`{}` is an aggregator-namespaced id, not a vendor-native one",
                m.id
            );
        }
    }

    #[test]
    fn fmt_tokens_scales() {
        assert_eq!(fmt_tokens(999), "999");
        assert_eq!(fmt_tokens(1_234), "1.2k");
        assert_eq!(fmt_tokens(1_234_567), "1.2M");
    }
}

#[cfg(test)]
mod picker_integration {
    use super::*;

    /// End-to-end of the reported bug: with the MiniMax vendor active,
    /// the ids the `/model` picker offers must include MiniMax models
    /// and must NOT include other vendors' models.
    #[test]
    fn minimax_vendor_offers_minimax_models() {
        let v = crate::vendor::pick_vendor(Some("minimax"), None, "MiniMax-M2.7");
        assert_eq!(v.id(), "minimax");
        let ids: Vec<&str> = models_for_vendor(v.id()).iter().map(|m| m.id).collect();
        assert!(ids.contains(&"MiniMax-M2.7"), "{ids:?}");
        assert!(ids.contains(&"MiniMax-M3"), "{ids:?}");
        assert!(!ids.iter().any(|i| i.starts_with("claude-")), "{ids:?}");
        assert!(!ids.iter().any(|i| i.starts_with("gpt-")), "{ids:?}");
    }

    /// Sniffing by base_url alone (no explicit provider) must also land
    /// on MiniMax — that is how a config with only base_url behaves.
    #[test]
    fn minimax_sniffed_from_base_url() {
        let v = crate::vendor::pick_vendor(None, Some("https://api.minimax.chat/anthropic"), "x");
        assert_eq!(v.id(), "minimax");
        assert!(!models_for_vendor(v.id()).is_empty());
    }

    /// Context window now resolves for MiniMax, so the status bar's
    /// context-% actually renders instead of showing "?%".
    #[test]
    fn minimax_context_window_known() {
        assert_eq!(context_window("MiniMax-M2.7"), Some(204_800));
        assert_eq!(context_window("MiniMax-M3"), Some(1_000_000));
    }
}
