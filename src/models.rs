//! Model catalogue: which models exist, who serves them, and how big
//! their context window is.
//!
//! Cache-hit rate is computed from the provider's `Usage`.

/// Curated current flagship IDs and explicitly supported gateway aliases.
/// Exact and case-sensitive: catalogue or gateway tier metadata is not an
/// authority here, and suffixes (including snapshots) do not inherit the label.
pub(crate) fn is_frontier(model: &str) -> bool {
    matches!(model,
        "claude-opus-5-5" | "anthropic/claude-opus-5-5"
        | "gpt-5.6" | "openai/gpt-5.6" | "gpt-5.6-sol" | "openai/gpt-5.6-sol"
        | "deepseek-v4-pro" | "deepseek/deepseek-v4-pro"
        | "glm-5.4" | "zai/glm-5.4" | "z-ai/glm-5.4"
        | "MiniMax-M3" | "minimax/MiniMax-M3"
        | "qwen3.8-max" | "qwen/qwen3.8-max"
    )
}

pub(crate) fn tier_label(model: &str) -> &'static str {
    if is_frontier(model) { "Frontier" } else { "Non-frontier" }
}

/// `complete_ms` is the measured mean completion time in milliseconds
/// (`provider::latency`'s `mean_complete_ms`); the display is always
/// `avg complete N ms`.
pub(crate) fn picker_metrics(model: &str, tags: Tags, complete_ms: Option<f64>) -> String {
    let latency = match (complete_ms, tags.speed) {
        (Some(ms), _) => format!("avg complete {ms:.0} ms"),
        (None, Some(speed)) => format!("catalogue speed {speed}/5"),
        _ => "Unknown latency".into(),
    };
    format!("{} · {latency}", tier_label(model))
}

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
///
/// Exact/longest-prefix match on the whole id first. Gateways (LiteLLM,
/// OpenRouter, Vertex, Bedrock) prefix upstream ids with a route such as
/// `anthropic/` or `openai/high/1024-x-1024/`, so on a miss retry on the
/// segment after the last `/`, with Bedrock-style `anthropic.` vendor
/// prefixes removed. The full id is always tried first, so a catalogue
/// entry that itself contains `/` keeps winning.
pub fn lookup(model_id: &str) -> Option<&'static ModelInfo> {
    let find = |id: &str| {
        let id_lc = id.to_ascii_lowercase();
        catalogue()
            .iter()
            .find(|m| id_lc.starts_with(&m.id.to_ascii_lowercase()))
    };
    find(model_id).or_else(|| {
        let last = model_id.rsplit('/').next().unwrap_or(model_id);
        let bare = strip_vendor_dot(last);
        (bare != model_id && !bare.is_empty()).then(|| find(bare)).flatten()
    })
}

/// Bedrock-style `anthropic.claude-…` / `us.anthropic.claude-…` → `claude-…`.
fn strip_vendor_dot(id: &str) -> &str {
    const VENDORS: &[&str] = &["anthropic.", "meta.", "amazon.", "mistral.", "cohere.", "ai21.", "deepseek.", "qwen.", "openai."];
    let lc = id.to_ascii_lowercase();
    for region in ["", "us.", "eu.", "apac.", "global.", "jp.", "au."] {
        for v in VENDORS {
            let prefix = format!("{region}{v}");
            if lc.starts_with(&prefix) && lc.len() > prefix.len() {
                return &id[prefix.len()..];
            }
        }
    }
    id
}

/// What a model id is for. Only [`ModelKind::Chat`] models can drive an
/// agent; the rest (speech, images, embeddings, …) are listed by gateways
/// alongside chat models but would fail or misbehave as orchestrator or
/// worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelKind {
    Chat,
    Embedding,
    Audio,
    Image,
    Video,
    /// 3D asset generation (meshes, textures, rigging, UVs).
    #[serde(rename = "3d")]
    ThreeD,
    /// Search-only / deep-research endpoints that cannot drive tool turns.
    Search,
    Moderation,
    Realtime,
    Completion,
    Other,
}

impl ModelKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Embedding => "embedding",
            Self::Audio => "audio",
            Self::Image => "image",
            Self::Video => "video",
            Self::ThreeD => "3d",
            Self::Search => "search",
            Self::Moderation => "moderation",
            Self::Realtime => "realtime",
            Self::Completion => "completion",
            Self::Other => "other",
        }
    }

    /// Map provider-supplied `/models` metadata to a kind: LiteLLM's
    /// `mode`, Together's `type`, OpenRouter's `architecture.output_modalities`.
    /// Unknown values (e.g. Anthropic's `type: "model"`) give `None` so the
    /// name heuristic decides.
    pub fn from_metadata(mode: Option<&str>, output_modalities: Option<&[String]>) -> Option<Self> {
        let from_mode = mode.and_then(|m| {
            Some(match m.to_ascii_lowercase().as_str() {
                "chat" | "responses" | "language" | "code" | "llm" | "text-generation" => Self::Chat,
                "completion" | "completions" => Self::Completion,
                "embedding" | "embeddings" => Self::Embedding,
                "rerank" | "reranker" => Self::Other,
                "image_generation" | "image_edit" | "image" | "images" => Self::Image,
                "video_generation" | "video" => Self::Video,
                "3d" | "3d_generation" | "three_d" => Self::ThreeD,
                "search" => Self::Search,
                "audio_transcription" | "audio_speech" | "audio" | "transcription" | "tts" | "speech" | "stt" => Self::Audio,
                "moderation" | "moderations" => Self::Moderation,
                "realtime" => Self::Realtime,
                _ => return None,
            })
        });
        from_mode.or_else(|| {
            let out = output_modalities?;
            let has = |k: &str| out.iter().any(|o| o.eq_ignore_ascii_case(k));
            if has("text") { Some(Self::Chat) }
            else if has("image") { Some(Self::Image) }
            else if has("audio") { Some(Self::Audio) }
            else if has("video") { Some(Self::Video) }
            else if has("embeddings") || has("embedding") { Some(Self::Embedding) }
            else { None }
        })
    }
}

/// Classify a model id by name. Conservative: anything not recognised as
/// a special-purpose model is [`ModelKind::Chat`], so new LLMs are never
/// hidden. Matches case-insensitively on the last path segment, plus the
/// full id for gateway routes such as `openai/high/1024-x-1024/…`.
pub fn capability(model_id: &str) -> ModelKind {
    let full = model_id.to_ascii_lowercase();
    let seg = full.rsplit('/').next().unwrap_or(&full);
    let tokens: Vec<&str> = seg.split(|c: char| !c.is_ascii_alphanumeric()).filter(|t| !t.is_empty()).collect();
    let tok = |t: &str| tokens.contains(&t);
    let tok_prefix = |p: &str| tokens.iter().any(|t| t.starts_with(p));
    let tok_suffix = |s: &str| tokens.iter().any(|t| t.ends_with(s));
    let has = |s: &str| seg.contains(s);
    // Gateway size/quality routes: `…/1024-x-1024/…`.
    let sized = full.split('/').any(|part| {
        let mut it = part.split("-x-");
        matches!((it.next(), it.next(), it.next()), (Some(a), Some(b), None)
            if !a.is_empty() && !b.is_empty() && a.bytes().all(|c| c.is_ascii_digit()) && b.bytes().all(|c| c.is_ascii_digit()))
    });
    if seg.starts_with("ft:") || full.contains("/ft:") || seg.starts_with("babbage") || seg.starts_with("davinci")
        || seg.starts_with("text-davinci") || seg.starts_with("text-curie") || seg.starts_with("text-ada") || seg.starts_with("text-babbage")
        || has("gpt-3.5-turbo-instruct") {
        return ModelKind::Completion;
    }
    if has("embedding") || tok_prefix("embed") || tok("rerank") || tok_prefix("reranker") {
        return ModelKind::Embedding;
    }
    if has("moderation") {
        return ModelKind::Moderation;
    }
    // `indextts-2`, `funasr`: speech brands glued onto tts/asr.
    if tok("tts") || tok("asr") || tok("stt") || tok("speech") || tok_prefix("whisper") || tok_prefix("transcribe")
        || has("transcription") || tok_suffix("tts") || tok_suffix("asr") || tok_prefix("voiceclone")
        || tok_prefix("voicedesign") || seg.starts_with("gpt-audio") || has("-audio-preview") {
        return ModelKind::Audio;
    }
    if tok("realtime") || tok("live") || has("native-audio") {
        return ModelKind::Realtime;
    }
    if sized || tok("image") || tok("images") || seg.starts_with("dall-e") || tok_prefix("imagen") || tok("flux")
        || has("stable-diffusion") || tok("sdxl") || tok("midjourney") || tok_prefix("hidream") {
        return ModelKind::Image;
    }
    // `hy-3d-3.0` splits into `hy`,`3d`,`3`,`0`; `hi3d-2.1`, `hunyuan3d-2`.
    if tok("3d") || tok_prefix("hi3d") || tok_prefix("hunyuan3d") {
        return ModelKind::ThreeD;
    }
    // `video` (standalone, or glued like `Video2`) means generation unless the
    // name also says `vision`: those are video-understanding chat models.
    if tok("sora") || tok("veo") || (tok_prefix("video") && !has("vision")) {
        return ModelKind::Video;
    }
    if has("search-preview") || has("search-api") || seg.starts_with("o3-deep-research")
        || seg.starts_with("o4-mini-deep-research") {
        return ModelKind::Search;
    }
    if seg == "container" || has("computer-use") {
        return ModelKind::Other;
    }
    ModelKind::Chat
}

/// Whether `model_id` can drive an agent turn, judged by name only.
#[cfg(test)]
pub fn is_chat_model(model_id: &str) -> bool {
    capability(model_id) == ModelKind::Chat
}

/// The undated alias of a dated snapshot id: `claude-opus-4-6-20260205`
/// → `claude-opus-4-6`, `gpt-4.1-2025-04-14` → `gpt-4.1`. `None` if the
/// id carries no trailing date.
pub fn undated_alias(model_id: &str) -> Option<&str> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    let year_ok = |y: &str| y.len() == 4 && digits(y) && (y.starts_with("19") || y.starts_with("20"));
    let b = model_id.as_bytes();
    let n = b.len();
    // -YYYYMMDD
    if n > 9 && b[n - 9] == b'-' {
        let d = &model_id[n - 8..];
        if digits(d) && year_ok(&d[..4]) {
            return Some(&model_id[..n - 9]);
        }
    }
    // -YYYY-MM-DD
    if n > 11 && b[n - 11] == b'-' && b[n - 6] == b'-' && b[n - 3] == b'-' {
        let (y, m, d) = (&model_id[n - 10..n - 6], &model_id[n - 5..n - 3], &model_id[n - 2..]);
        if year_ok(y) && digits(m) && digits(d) {
            return Some(&model_id[..n - 11]);
        }
    }
    None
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
        id: "glm-5.4",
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

    /// Every non-chat id from the LiteLLM `office` account report, and the
    /// chat families that must never be hidden.
    pub(crate) const NON_CHAT: &[&str] = &[
        "tts-1", "tts-1-hd", "gpt-4o-mini-tts", "speech-2.8-hd", "minimax-speech-2.8-hd", "minimax/speech-02-turbo",
        "qwen3-tts-flash", "whisper-1", "gpt-4o-transcribe", "gpt-4o-mini-transcribe", "gpt-4o-transcribe-diarize",
        "Qwen/Qwen3-ASR-1.7B", "gpt-live-transcribe", "gpt-image-1", "gpt-image-1-mini", "gpt-image-1.5",
        "chatgpt-image-latest", "dall-e-2", "dall-e-3", "sora-2", "sora-2-pro", "gemini-2.5-flash-image",
        "gemini-3-pro-image-preview", "openai/high/1024-x-1024/gpt-image-1", "openai/standard/1536-x-1024/dall-e-3",
        "openai/low/1024-x-1536/gpt-image-1-mini", "text-embedding-3-small", "text-embedding-3-large",
        "text-embedding-ada-002", "gemini-embedding-001", "omni-moderation-latest", "omni-moderation-2024-09-26",
        "text-moderation-latest", "gpt-realtime", "gpt-realtime-mini", "gpt-realtime-2025-08-28",
        "gpt-4o-realtime-preview", "gpt-4o-mini-realtime-preview-2024-12-17", "gpt-audio", "gpt-audio-mini",
        "gpt-4o-audio-preview", "gpt-4o-mini-audio-preview-2024-12-17", "gpt-live-1", "gpt-live-mini",
        "babbage-002", "davinci-002", "ft:gpt-4o-mini:org::abc123", "gpt-3.5-turbo-instruct",
        "gpt-3.5-turbo-instruct-0914", "container", "computer-use-preview", "computer-use-preview-2025-03-11",
        "gpt-4o-search-preview", "gpt-4o-mini-search-preview-2025-03-11", "gpt-5-search-api",
        "gpt-5-search-api-2025-10-14", "o3-deep-research", "o3-deep-research-2025-06-26", "o4-mini-deep-research",
        "o4-mini-deep-research-2025-06-26", "veo-3.0-generate-001", "imagen-4.0-generate-001",
        // Real cache misses: 3D, image, video, speech, gateway-labelled chat.
        "hy-3d-3.0", "hy-3d-polygen-mesh-3.0", "hy-3d-texture", "hy-3d-rigging", "hy-3d-uv", "hi3d-2.1",
        "hy-image-v3.5-preview", "hidream-image-o1-1.5", "hidream-image-o1-1.5-edit", "hy-video-v1.5",
        "Xing-Video2.1", "hy-asr-3.0", "mimo-v2.5-asr", "mimo-v2.5-tts", "mimo-v2.5-tts-voiceclone",
        "mimo-v2.5-tts-voicedesign", "indextts-2", "gemini-2.5-pro-preview-tts", "openai/gpt-audio",
        "openai/gpt-audio-mini-2025-10-06", "openai/gpt-4o-audio-preview-2024-12-17",
        "openai/gpt-4o-mini-search-preview", "openai/gpt-5-search-api", "openai/o3-deep-research",
        "openai/o4-mini-deep-research-2025-06-26",
    ];
    pub(crate) const CHAT: &[&str] = &[
        "claude-opus-4-6", "claude-sonnet-4-5", "claude-haiku-4-5-20251001", "anthropic/claude-sonnet-4-5",
        "gpt-5", "gpt-5.4", "gpt-5-mini", "gpt-5.3-codex", "gpt-5.2-chat-latest", "openai/gpt-5", "gpt-4.1",
        "gpt-4.1-mini", "gpt-4.1-2025-04-14", "gpt-4o", "gpt-4o-mini", "gpt-4o-2024-11-20", "o3", "o3-pro",
        "o4-mini", "o1", "gemini-2.5-pro", "gemini-2.5-flash", "gemini-3-pro-preview", "gemini-3.1-pro",
        "gemini-3-flash", "gemini/gemini-3.5-flash", "gemini-4-carbon", "qwen3-max", "qwen3-coder-plus",
        "Qwen/Qwen3-235B-A22B", "qwen3-omni-flash", "deepseek-v4-pro", "deepseek-chat", "deepseek-reasoner",
        "glm-5", "glm-4.6v", "mimo-v2.5-pro", "MiniMax-M3", "minimax-m2.7", "minimax/minimax-m2",
        "kimi-k2", "kimi-k2-thinking", "moonshotai/kimi-k2-instruct", "llama-4-maverick",
        "meta-llama/Llama-3.3-70B-Instruct", "vertex_ai/claude-opus-4-5", "bedrock/anthropic.claude-sonnet-4-5",
        "qwen-deep-research", "grok-4", "mistral-large-latest", "codestral-latest",
        "some-brand-new-llm-9000",
        // Multimodal chat models that must stay selectable.
        "hunyuan-t1-vision-20250916", "hy-vision-2.0-instruct", "xing-vl2.0", "deepseek/deepseek-v4-flash-vision-exp",
        "hunyuan-turbos-vision-video-20250728", "glm-5.3-flash", "claude-opus-5-5", "mimo-v2.6-flash", "hy4-flash",
    ];

    #[test]
    fn capability_table() {
        for id in NON_CHAT {
            assert_ne!(capability(id), ModelKind::Chat, "{id} should be hidden");
        }
        for id in CHAT {
            assert_eq!(capability(id), ModelKind::Chat, "{id} must stay selectable");
        }
        assert_eq!(capability("tts-1"), ModelKind::Audio);
        assert_eq!(capability("whisper-1"), ModelKind::Audio);
        assert_eq!(capability("Qwen/Qwen3-ASR-1.7B"), ModelKind::Audio);
        assert_eq!(capability("openai/high/1024-x-1024/gpt-image-1"), ModelKind::Image);
        assert_eq!(capability("sora-2"), ModelKind::Video);
        assert_eq!(capability("text-embedding-3-small"), ModelKind::Embedding);
        assert_eq!(capability("omni-moderation-latest"), ModelKind::Moderation);
        assert_eq!(capability("gpt-realtime"), ModelKind::Realtime);
        assert_eq!(capability("davinci-002"), ModelKind::Completion);
        assert_eq!(capability("container"), ModelKind::Other);
        assert_eq!(capability("hy-3d-3.0"), ModelKind::ThreeD);
        assert_eq!(capability("hi3d-2.1"), ModelKind::ThreeD);
        assert_eq!(capability("hidream-image-o1-1.5-edit"), ModelKind::Image);
        assert_eq!(capability("Xing-Video2.1"), ModelKind::Video);
        assert_eq!(capability("hy-video-v1.5"), ModelKind::Video);
        assert_eq!(capability("indextts-2"), ModelKind::Audio);
        assert_eq!(capability("mimo-v2.5-tts-voicedesign"), ModelKind::Audio);
        assert_eq!(capability("openai/gpt-audio"), ModelKind::Audio);
        assert_eq!(capability("openai/gpt-4o-audio-preview-2024-12-17"), ModelKind::Audio);
        assert_eq!(capability("openai/gpt-5-search-api"), ModelKind::Search);
        assert_eq!(capability("openai/o3-deep-research"), ModelKind::Search);
        assert_eq!(ModelKind::ThreeD.as_str(), "3d");
        assert_eq!(serde_json::to_string(&ModelKind::ThreeD).unwrap(), "\"3d\"");
        assert_eq!(ModelKind::from_metadata(Some("search"), None), Some(ModelKind::Search));
    }

    #[test]
    fn metadata_kind_overrides_name() {
        assert_eq!(ModelKind::from_metadata(Some("audio_speech"), None), Some(ModelKind::Audio));
        assert_eq!(ModelKind::from_metadata(Some("chat"), None), Some(ModelKind::Chat));
        assert_eq!(ModelKind::from_metadata(Some("image_generation"), None), Some(ModelKind::Image));
        assert_eq!(ModelKind::from_metadata(Some("model"), None), None);
        let out = vec!["image".to_string()];
        assert_eq!(ModelKind::from_metadata(None, Some(&out)), Some(ModelKind::Image));
        let out = vec!["text".to_string(), "image".to_string()];
        assert_eq!(ModelKind::from_metadata(None, Some(&out)), Some(ModelKind::Chat));
    }

    #[test]
    fn lookup_strips_gateway_prefixes() {
        let id = |m: &str| lookup(m).map(|i| i.id);
        assert_eq!(id("anthropic/claude-sonnet-4-5"), Some("claude-sonnet-4-5"));
        assert_eq!(id("openai/gpt-5"), Some("gpt-5"));
        assert_eq!(id("openai/gpt-5.4"), Some("gpt-5.4"));
        assert_eq!(id("vertex_ai/claude-opus-4-5"), Some("claude-opus-4-5"));
        assert_eq!(id("bedrock/anthropic.claude-sonnet-4-5-20250929-v1:0"), Some("claude-sonnet-4-5-20250929"));
        assert_eq!(id("bedrock/us.anthropic.claude-haiku-4-5"), Some("claude-haiku-4-5"));
        assert_eq!(context_window("anthropic/claude-opus-4-7"), context_window("claude-opus-4-7"));
        assert_ne!(lookup("anthropic/claude-sonnet-4-5").unwrap().metadata, Tags::EMPTY);
        // Existing semantics untouched.
        assert_eq!(id("claude-opus-4-7-20260101"), Some("claude-opus-4-7"));
        assert_eq!(id("org/no-such-model"), None);
        assert_eq!(id("no-such-model"), None);
    }

    #[test]
    fn dated_alias() {
        assert_eq!(undated_alias("claude-opus-4-6-20260205"), Some("claude-opus-4-6"));
        assert_eq!(undated_alias("gpt-4.1-2025-04-14"), Some("gpt-4.1"));
        assert_eq!(undated_alias("gpt-4.1"), None);
        assert_eq!(undated_alias("qwen3-235b-a22b"), None);
        assert_eq!(undated_alias("gpt-3.5-turbo-0125"), None);
    }

    /// The brief's sample of the `office` account: how many survive.
    #[test]
    fn office_sample_survivors() {
        let kept = NON_CHAT.iter().chain(CHAT).filter(|id| is_chat_model(id)).count();
        assert_eq!(kept, CHAT.len());
    }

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

#[cfg(test)]
mod frontier_tests {
    use super::*;

    #[test]
    fn frontier_is_exact_and_picker_only_shows_tier_and_latency() {
        for id in ["claude-opus-5-5", "anthropic/claude-opus-5-5", "openai/gpt-5.6-sol", "deepseek-v4-pro",
            "z-ai/glm-5.4", "MiniMax-M3", "qwen/qwen3.8-max"] {
            assert_eq!(picker_metrics(id, Tags::EMPTY, Some(42.0)), "Frontier · avg complete 42 ms");
        }
        for id in ["gpt-5.4", "gpt-5.5-pro", "claude-opus-4-8", "gpt-5.6-luna", "gpt-5.6-terra",
            "openai/gpt-5.6-mini", "deepseek-v4-flash", "MiniMax-M3.1-Flash", "org/gpt-5.6",
            "gpt-5.6-2026-11-30", "GPT-5.6", "brand-new-gateway-model"] {
            assert_eq!(picker_metrics(id, FRONTIER, None), "Non-frontier · catalogue speed 2/5");
        }
        assert_eq!(picker_metrics("unknown", Tags::EMPTY, None), "Non-frontier · Unknown latency");
    }
}
