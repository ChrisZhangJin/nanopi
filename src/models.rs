//! Model catalogue: which models exist, who serves them, and how big
//! their context window is.
//!
//! Cache-hit rate is computed from the provider's `Usage`.

/// Curated current flagship IDs and explicitly supported gateway aliases.
/// Exact and case-sensitive: catalogue or gateway tier metadata is not an
/// authority here, and suffixes (including snapshots) do not inherit the label.
pub(crate) fn is_frontier(model: &str) -> bool {
    matches!(
        model,
        "claude-opus-5-5"
            | "anthropic/claude-opus-5-5"
            | "gpt-5.6"
            | "openai/gpt-5.6"
            | "gpt-5.6-sol"
            | "openai/gpt-5.6-sol"
            | "deepseek-v4-pro"
            | "deepseek/deepseek-v4-pro"
            | "glm-5.4"
            | "zai/glm-5.4"
            | "z-ai/glm-5.4"
            | "MiniMax-M3"
            | "minimax/MiniMax-M3"
            | "qwen3.8-max"
            | "qwen/qwen3.8-max"
    )
}

pub(crate) fn tier_label(model: &str) -> &'static str {
    if is_frontier(model) {
        "Frontier"
    } else {
        "Non-frontier"
    }
}

/// `complete_ms` is the measured mean completion time in milliseconds
/// (`provider::latency`'s `mean_complete_ms`); the display is always
/// `avg complete N ms`.
pub(crate) fn picker_metrics(model: &str, tags: Tags, complete_ms: Option<f64>) -> String {
    format!(
        "{} · {}",
        tier_label(model),
        latency_label(tags, complete_ms)
    )
}

/// The latency part of [`picker_metrics`], without the frontier label.
pub(crate) fn latency_label(tags: Tags, complete_ms: Option<f64>) -> String {
    match (complete_ms, tags.speed) {
        (Some(ms), _) => format!("avg complete {ms:.0} ms"),
        (None, Some(speed)) => format!("catalogue speed {speed}/5"),
        _ => "Unknown latency".into(),
    }
}

/// Routing metadata. Relative scores are not prices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    Small,
    Mid,
    Frontier,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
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
    /// Reference list price, USD per million input tokens (CNY prices are
    /// converted at a fixed 7.2). Absent when unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_in: Option<f32>,
    /// Reference list price, USD per million output tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_out: Option<f32>,
    /// Reference list price of cached input tokens (cache hits), USD per
    /// million. Absent when unknown: cached input is then charged at
    /// `price_in`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_cache_in: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<T>,
}

pub type Tags = ModelTags<&'static [&'static str]>;

impl Tags {
    pub const EMPTY: Self = Self {
        tier: None,
        cost: None,
        speed: None,
        vision: None,
        tools: None,
        reasoning: None,
        max_output: None,
        price_in: None,
        price_out: None,
        price_cache_in: None,
        tags: None,
    };
}

/// One model: its id, the vendor that serves it, and its context window
/// in tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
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
        (bare != model_id && !bare.is_empty())
            .then(|| find(bare))
            .flatten()
    })
}

/// Bedrock-style `anthropic.claude-…` / `us.anthropic.claude-…` → `claude-…`.
fn strip_vendor_dot(id: &str) -> &str {
    const VENDORS: &[&str] = &[
        "anthropic.",
        "meta.",
        "amazon.",
        "mistral.",
        "cohere.",
        "ai21.",
        "deepseek.",
        "qwen.",
        "openai.",
    ];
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
                "chat" | "responses" | "language" | "code" | "llm" | "text-generation" => {
                    Self::Chat
                }
                "completion" | "completions" => Self::Completion,
                "embedding" | "embeddings" => Self::Embedding,
                "rerank" | "reranker" => Self::Other,
                "image_generation" | "image_edit" | "image" | "images" => Self::Image,
                "video_generation" | "video" => Self::Video,
                "3d" | "3d_generation" | "three_d" => Self::ThreeD,
                "search" => Self::Search,
                "audio_transcription"
                | "audio_speech"
                | "audio"
                | "transcription"
                | "tts"
                | "speech"
                | "stt" => Self::Audio,
                "moderation" | "moderations" => Self::Moderation,
                "realtime" => Self::Realtime,
                _ => return None,
            })
        });
        from_mode.or_else(|| {
            let out = output_modalities?;
            let has = |k: &str| out.iter().any(|o| o.eq_ignore_ascii_case(k));
            if has("text") {
                Some(Self::Chat)
            } else if has("image") {
                Some(Self::Image)
            } else if has("audio") {
                Some(Self::Audio)
            } else if has("video") {
                Some(Self::Video)
            } else if has("embeddings") || has("embedding") {
                Some(Self::Embedding)
            } else {
                None
            }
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
    let tokens: Vec<&str> = seg
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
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
    if seg.starts_with("ft:")
        || full.contains("/ft:")
        || seg.starts_with("babbage")
        || seg.starts_with("davinci")
        || seg.starts_with("text-davinci")
        || seg.starts_with("text-curie")
        || seg.starts_with("text-ada")
        || seg.starts_with("text-babbage")
        || has("gpt-3.5-turbo-instruct")
    {
        return ModelKind::Completion;
    }
    if has("embedding") || tok_prefix("embed") || tok("rerank") || tok_prefix("reranker") {
        return ModelKind::Embedding;
    }
    if has("moderation") {
        return ModelKind::Moderation;
    }
    // `indextts-2`, `funasr`: speech brands glued onto tts/asr.
    if tok("tts")
        || tok("asr")
        || tok("stt")
        || tok("speech")
        || tok_prefix("whisper")
        || tok_prefix("transcribe")
        || has("transcription")
        || tok_suffix("tts")
        || tok_suffix("asr")
        || tok_prefix("voiceclone")
        || tok_prefix("voicedesign")
        || seg.starts_with("gpt-audio")
        || has("-audio-preview")
    {
        return ModelKind::Audio;
    }
    if tok("realtime") || tok("live") || has("native-audio") {
        return ModelKind::Realtime;
    }
    if sized
        || tok("image")
        || tok("images")
        || seg.starts_with("dall-e")
        || tok_prefix("imagen")
        || tok("flux")
        || has("stable-diffusion")
        || tok("sdxl")
        || tok("midjourney")
        || tok_prefix("hidream")
    {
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
    if has("search-preview")
        || has("search-api")
        || seg.starts_with("o3-deep-research")
        || seg.starts_with("o4-mini-deep-research")
    {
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
    let year_ok =
        |y: &str| y.len() == 4 && digits(y) && (y.starts_with("19") || y.starts_with("20"));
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
        let (y, m, d) = (
            &model_id[n - 10..n - 6],
            &model_id[n - 5..n - 3],
            &model_id[n - 2..],
        );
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
    crate::util::text::fmt_tokens(f64::from(n))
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
    tier: Some(Tier::Frontier),
    cost: Some(5),
    speed: Some(2),
    vision: Some(true),
    tools: Some(true),
    reasoning: Some(true),
    tags: Some(&["refactor", "architecture", "debug-hard"]),
    ..Tags::EMPTY
};
const BALANCED: Tags = Tags {
    tier: Some(Tier::Mid),
    cost: Some(3),
    speed: Some(3),
    tools: Some(true),
    reasoning: Some(true),
    tags: Some(&["edit", "debug"]),
    ..Tags::EMPTY
};
const FAST: Tags = Tags {
    tier: Some(Tier::Small),
    cost: Some(1),
    speed: Some(5),
    tools: Some(true),
    tags: Some(&["search", "tests"]),
    ..Tags::EMPTY
};
const BULK: Tags = Tags {
    tier: Some(Tier::Mid),
    cost: Some(1),
    speed: Some(4),
    tools: Some(true),
    tags: Some(&["bulk-edit", "tests"]),
    ..Tags::EMPTY
};

// TeleAI (China Telecom Xing MaaS). Capability tags only where the
// product pages (www.teleai.com.cn/product/Xing4-1-Preview, Xing4_29B)
// state them: tool calling for both chat models, deep thinking for 4.1.
const XING_AGENT: Tags = Tags {
    tools: Some(true),
    reasoning: Some(true),
    ..Tags::EMPTY
};
const XING_TOOLS: Tags = Tags {
    tools: Some(true),
    ..Tags::EMPTY
};
// Tool calling confirmed by real worker runs (tool calls in worker
// transcripts / submitted steps), nothing else asserted.
const TOOLS: Tags = Tags {
    tools: Some(true),
    ..Tags::EMPTY
};

const BUILTIN_MODELS: &[ModelInfo] = &[
    // BEGIN GENERATED MODELS
    ModelInfo {
        id: "qwen3-coder-480b-a35b-instruct",
        vendor: "qwen",
        context_window: 262144,
        metadata: Tags {
            price_in: Some(0.3),
            price_out: Some(1.0),
            ..BULK
        },
    },
    ModelInfo {
        id: "deepseek-v4-flash-vision-exp",
        vendor: "deepseek",
        context_window: 1048576,
        metadata: Tags {
            price_in: Some(0.3),
            price_out: Some(1.2),
            ..BULK
        },
    },
    ModelInfo {
        id: "qwen3-coder-30b-a3b-instruct",
        vendor: "qwen",
        context_window: 262144,
        metadata: Tags {
            price_in: Some(0.15),
            price_out: Some(0.6),
            ..BULK
        },
    },
    ModelInfo {
        id: "qwen3-next-80b-a3b-instruct",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags {
            price_in: Some(0.09),
            price_out: Some(1.1),
            ..Tags::EMPTY
        },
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
        metadata: Tags {
            price_in: Some(3.0),
            price_out: Some(15.0),
            ..BALANCED
        },
    },
    ModelInfo {
        id: "qwen2-5-coder-32b-instruct",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags {
            price_in: Some(0.66),
            price_out: Some(1.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "claude-haiku-4-5-20251001",
        vendor: "anthropic",
        context_window: 200000,
        metadata: Tags {
            price_in: Some(1.0),
            price_out: Some(5.0),
            ..FAST
        },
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
        metadata: Tags {
            price_in: Some(0.3056),
            price_out: Some(1.1528),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "claude-opus-4-5-20251101",
        vendor: "anthropic",
        context_window: 200000,
        metadata: Tags {
            price_in: Some(5.0),
            price_out: Some(25.0),
            ..FRONTIER
        },
    },
    ModelInfo {
        id: "deepseek-v4.1-flash-1214",
        vendor: "deepseek",
        context_window: 1024000,
        metadata: Tags {
            price_in: Some(0.034),
            price_out: Some(0.6),
            price_cache_in: Some(0.0165),
            ..TOOLS
        },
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
        metadata: Tags {
            price_in: Some(4.35),
            price_out: Some(8.7),
            ..Tags::EMPTY
        },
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
        metadata: Tags {
            price_in: Some(0.8),
            price_out: Some(1.0),
            ..Tags::EMPTY
        },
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
        metadata: Tags {
            price_in: Some(0.5097),
            price_out: Some(1.4271),
            ..Tags::EMPTY
        },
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
        metadata: Tags {
            price_in: Some(0.36),
            price_out: Some(0.4),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "deepseek-v4.1-flash",
        vendor: "deepseek",
        context_window: 1024000,
        metadata: TOOLS,
    },
    ModelInfo {
        id: "gpt-5.2-chat-latest",
        vendor: "openai",
        context_window: 128000,
        metadata: Tags {
            price_in: Some(1.75),
            price_out: Some(14.0),
            ..Tags::EMPTY
        },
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
        metadata: Tags {
            price_in: Some(0.1111),
            price_out: Some(0.2778),
            ..Tags::EMPTY
        },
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
        metadata: Tags {
            price_in: Some(0.15),
            price_out: Some(0.6),
            ..BALANCED
        },
    },
    ModelInfo {
        id: "qwen-deep-research",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(7.5),
            price_out: Some(22.6389),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3-vl-235b-a22b",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags {
            price_in: Some(0.2),
            price_out: Some(0.88),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3.8-omni-flash",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(0.1111),
            price_out: Some(0.375),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "xing4.0-29b-intent",
        vendor: "teleai",
        context_window: 256000,
        metadata: Tags::EMPTY,
    },
    ModelInfo {
        id: "claude-sonnet-4-5",
        vendor: "anthropic",
        context_window: 200000,
        metadata: Tags {
            price_in: Some(3.0),
            price_out: Some(15.0),
            ..BALANCED
        },
    },
    ModelInfo {
        id: "claude-sonnet-4-6",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(3.0),
            price_out: Some(15.0),
            ..BALANCED
        },
    },
    ModelInfo {
        id: "claude-sonnet-5-5",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(2.0),
            price_out: Some(10.0),
            ..BALANCED
        },
    },
    ModelInfo {
        id: "deepseek-v4-flash",
        vendor: "deepseek",
        context_window: 1048576,
        metadata: Tags {
            price_in: Some(0.3),
            price_out: Some(1.2),
            ..BULK
        },
    },
    ModelInfo {
        id: "gpt-4o-2024-05-13",
        vendor: "openai",
        context_window: 128000,
        metadata: Tags {
            price_in: Some(5.0),
            price_out: Some(15.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "gpt-4o-2024-08-06",
        vendor: "openai",
        context_window: 128000,
        metadata: Tags {
            price_in: Some(2.5),
            price_out: Some(10.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "gpt-4o-2024-11-20",
        vendor: "openai",
        context_window: 128000,
        metadata: Tags {
            price_in: Some(2.5),
            price_out: Some(10.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3-coder-flash",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(0.1389),
            price_out: Some(0.5556),
            ..BULK
        },
    },
    ModelInfo {
        id: "qwen3.5-122b-a10b",
        vendor: "qwen",
        context_window: 262144,
        metadata: Tags {
            price_in: Some(0.1111),
            price_out: Some(0.8889),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3.5-397b-a17b",
        vendor: "qwen",
        context_window: 262144,
        metadata: Tags {
            price_in: Some(0.1667),
            price_out: Some(1.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "claude-fable-5-1",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(10.0),
            price_out: Some(50.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "claude-haiku-4-5",
        vendor: "anthropic",
        context_window: 200000,
        metadata: Tags {
            price_in: Some(1.0),
            price_out: Some(5.0),
            ..FAST
        },
    },
    ModelInfo {
        id: "claude-haiku-5-5",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(0.1),
            price_out: Some(0.5),
            ..FAST
        },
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
        metadata: Tags {
            price_in: Some(0.25),
            price_out: Some(0.9583),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3-vl-30b-a3b",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags {
            price_in: Some(0.15),
            price_out: Some(0.6),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "claude-opus-4-5",
        vendor: "anthropic",
        context_window: 200000,
        metadata: Tags {
            price_in: Some(5.0),
            price_out: Some(25.0),
            ..FRONTIER
        },
    },
    ModelInfo {
        id: "claude-opus-4-6",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(5.0),
            price_out: Some(25.0),
            ..FRONTIER
        },
    },
    ModelInfo {
        id: "claude-opus-4-7",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(5.0),
            price_out: Some(25.0),
            ..FRONTIER
        },
    },
    ModelInfo {
        id: "claude-opus-4-8",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(5.0),
            price_out: Some(25.0),
            ..FRONTIER
        },
    },
    ModelInfo {
        id: "claude-opus-5-5",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(4.0),
            price_out: Some(20.0),
            ..FRONTIER
        },
    },
    ModelInfo {
        id: "claude-sonnet-5",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(2.0),
            price_out: Some(10.0),
            ..BALANCED
        },
    },
    ModelInfo {
        id: "deepseek-v4-pro",
        vendor: "deepseek",
        context_window: 1048576,
        metadata: Tags {
            price_in: Some(1.32),
            price_out: Some(3.96),
            ..BALANCED
        },
    },
    ModelInfo {
        id: "mimo-v2.6-flash",
        vendor: "xiaomi",
        context_window: 1048576,
        metadata: Tags {
            price_in: Some(0.14),
            price_out: Some(0.28),
            ..TOOLS
        },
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
        metadata: Tags {
            price_in: Some(0.09),
            price_out: Some(0.55),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3.5-35b-a3b",
        vendor: "qwen",
        context_window: 262144,
        metadata: Tags {
            price_in: Some(0.0556),
            price_out: Some(0.4444),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3.6-35b-a3b",
        vendor: "qwen",
        context_window: 262144,
        metadata: Tags {
            price_in: Some(0.25),
            price_out: Some(1.5),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "xing4.0-29b-a4b",
        vendor: "teleai",
        context_window: 512000,
        metadata: XING_TOOLS,
    },
    ModelInfo {
        id: "xing4.1-preview",
        vendor: "teleai",
        context_window: 1000000,
        metadata: XING_AGENT,
    },
    ModelInfo {
        id: "claude-fable-5",
        vendor: "anthropic",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(10.0),
            price_out: Some(50.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "deepseek-flash",
        vendor: "deepseek",
        context_window: 1048576,
        metadata: Tags {
            price_in: Some(0.3),
            price_out: Some(1.2),
            ..BULK
        },
    },
    ModelInfo {
        id: "glm-4.6v-flash",
        vendor: "zai",
        context_window: 128000,
        metadata: Tags {
            price_in: Some(0.0),
            price_out: Some(0.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "glm-4.7-flashx",
        vendor: "zai",
        context_window: 200000,
        metadata: Tags {
            price_in: Some(0.07),
            price_out: Some(0.4),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "glm-5.3-flashx",
        vendor: "zai",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(0.37),
            price_out: Some(1.25),
            ..BALANCED
        },
    },
    ModelInfo {
        id: "qwen-doc-turbo",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags {
            price_in: Some(0.0833),
            price_out: Some(0.1389),
            ..Tags::EMPTY
        },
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
        metadata: Tags {
            price_in: Some(5.0),
            price_out: Some(25.0),
            ..FRONTIER
        },
    },
    ModelInfo {
        id: "glm-4.5-flash",
        vendor: "zai",
        context_window: 131072,
        metadata: Tags {
            price_in: Some(0.0),
            price_out: Some(0.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "glm-4.7-flash",
        vendor: "zai",
        context_window: 200000,
        metadata: Tags {
            price_in: Some(0.0),
            price_out: Some(0.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "glm-5.3-flash",
        vendor: "zai",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(0.15),
            price_out: Some(0.5),
            ..BALANCED
        },
    },
    ModelInfo {
        id: "gpt-5.3-codex",
        vendor: "openai",
        context_window: 400000,
        metadata: Tags {
            price_in: Some(1.75),
            price_out: Some(14.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "gpt-5.6-terra",
        vendor: "openai",
        context_window: 1050000,
        metadata: Tags {
            price_in: Some(2.0),
            price_out: Some(12.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "gpt-6.1-terra",
        vendor: "openai",
        context_window: 1050000,
        metadata: Tags {
            price_in: Some(1.0),
            price_out: Some(5.0),
            ..Tags::EMPTY
        },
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
        metadata: Tags {
            price_in: Some(0.435),
            price_out: Some(0.87),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3-vl-plus",
        vendor: "qwen",
        context_window: 262144,
        metadata: Tags {
            price_in: Some(0.1389),
            price_out: Some(1.3889),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3.5-flash",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(0.0278),
            price_out: Some(0.2778),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3.6-flash",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(0.1667),
            price_out: Some(1.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3.7-flash",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(0.0278),
            price_out: Some(0.1111),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3.8-flash",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(0.1111),
            price_out: Some(0.375),
            ..Tags::EMPTY
        },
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
        metadata: Tags {
            price_in: Some(0.3),
            price_out: Some(1.2),
            ..BALANCED
        },
    },
    ModelInfo {
        id: "MiniMax-M2.7",
        vendor: "minimax",
        context_window: 204800,
        metadata: Tags {
            price_in: Some(0.6),
            price_out: Some(1.8),
            ..BALANCED
        },
    },
    ModelInfo {
        id: "glm-5v-turbo",
        vendor: "zai",
        context_window: 200000,
        metadata: Tags {
            price_in: Some(1.2),
            price_out: Some(4.0),
            ..BALANCED
        },
    },
    ModelInfo {
        id: "gpt-4.1-mini",
        vendor: "openai",
        context_window: 1047576,
        metadata: Tags {
            price_in: Some(0.4),
            price_out: Some(1.6),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "gpt-4.1-nano",
        vendor: "openai",
        context_window: 1047576,
        metadata: Tags {
            price_in: Some(0.1),
            price_out: Some(0.4),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "gpt-5.4-mini",
        vendor: "openai",
        context_window: 400000,
        metadata: Tags {
            price_in: Some(0.75),
            price_out: Some(4.5),
            ..FAST
        },
    },
    ModelInfo {
        id: "gpt-5.4-nano",
        vendor: "openai",
        context_window: 400000,
        metadata: Tags {
            price_in: Some(0.2),
            price_out: Some(1.25),
            ..FAST
        },
    },
    ModelInfo {
        id: "gpt-5.6-luna",
        vendor: "openai",
        context_window: 1050000,
        metadata: Tags {
            price_in: Some(0.2),
            price_out: Some(1.2),
            ..Tags::EMPTY
        },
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
        metadata: Tags {
            price_in: Some(0.1111),
            price_out: Some(0.6667),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3.6-plus",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(0.2778),
            price_out: Some(1.6667),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3.7-plus",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(0.2778),
            price_out: Some(1.1111),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "glm-4.5-air",
        vendor: "zai",
        context_window: 131072,
        metadata: Tags {
            price_in: Some(0.2),
            price_out: Some(1.1),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "glm-5-turbo",
        vendor: "zai",
        context_window: 200000,
        metadata: Tags {
            price_in: Some(1.2),
            price_out: Some(4.0),
            ..BALANCED
        },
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
        metadata: Tags {
            price_in: Some(0.15),
            price_out: Some(0.6),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "gpt-5.2-pro",
        vendor: "openai",
        context_window: 400000,
        metadata: Tags {
            price_in: Some(21.0),
            price_out: Some(168.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "gpt-5.4-pro",
        vendor: "openai",
        context_window: 1050000,
        metadata: Tags {
            price_in: Some(30.0),
            price_out: Some(180.0),
            ..FRONTIER
        },
    },
    ModelInfo {
        id: "gpt-5.5-pro",
        vendor: "openai",
        context_window: 1050000,
        metadata: Tags {
            price_in: Some(30.0),
            price_out: Some(180.0),
            ..FRONTIER
        },
    },
    ModelInfo {
        id: "gpt-5.6-sol",
        vendor: "openai",
        context_window: 1050000,
        metadata: Tags {
            price_in: Some(5.0),
            price_out: Some(30.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "gpt-6-astra",
        vendor: "openai",
        context_window: 1050000,
        metadata: Tags {
            price_in: Some(10.0),
            price_out: Some(50.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "gpt-6.1-sol",
        vendor: "openai",
        context_window: 1050000,
        metadata: Tags {
            price_in: Some(2.0),
            price_out: Some(10.0),
            ..FRONTIER
        },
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
        metadata: Tags {
            price_in: Some(0.0833),
            price_out: Some(0.6667),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3.6-27b",
        vendor: "qwen",
        context_window: 262144,
        metadata: Tags {
            price_in: Some(0.4167),
            price_out: Some(2.5),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3.7-max",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(1.6667),
            price_out: Some(5.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3.8-max",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(1.6667),
            price_out: Some(5.0),
            ..Tags::EMPTY
        },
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
        metadata: Tags {
            price_in: Some(0.3),
            price_out: Some(1.2),
            ..BALANCED
        },
    },
    ModelInfo {
        id: "gpt-5-mini",
        vendor: "openai",
        context_window: 400000,
        metadata: Tags {
            price_in: Some(0.25),
            price_out: Some(2.0),
            ..FAST
        },
    },
    ModelInfo {
        id: "gpt-5-nano",
        vendor: "openai",
        context_window: 400000,
        metadata: Tags {
            price_in: Some(0.05),
            price_out: Some(0.4),
            ..FAST
        },
    },
    ModelInfo {
        id: "gpt-6-luna",
        vendor: "openai",
        context_window: 1050000,
        metadata: Tags {
            price_in: Some(0.1),
            price_out: Some(0.5),
            ..FAST
        },
    },
    ModelInfo {
        id: "qwen-flash",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(0.0208),
            price_out: Some(0.2083),
            ..Tags::EMPTY
        },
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
        metadata: Tags {
            price_in: Some(2.0),
            price_out: Some(10.0),
            ..FRONTIER
        },
    },
    ModelInfo {
        id: "hy4-flash",
        vendor: "tencent",
        context_window: 1024000,
        metadata: Tags {
            price_in: Some(0.07),
            price_out: Some(0.28),
            price_cache_in: Some(0.003),
            ..TOOLS
        },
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
        metadata: Tags {
            price_in: Some(0.0694),
            price_out: Some(0.2778),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen-plus",
        vendor: "qwen",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(0.1111),
            price_out: Some(0.2778),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3-14b",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags {
            price_in: Some(0.12),
            price_out: Some(0.24),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen3-32b",
        vendor: "qwen",
        context_window: 131072,
        metadata: Tags {
            price_in: Some(0.08),
            price_out: Some(0.28),
            ..Tags::EMPTY
        },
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
        metadata: Tags {
            price_in: Some(0.6),
            price_out: Some(1.8),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "glm-4.6v",
        vendor: "zai",
        context_window: 128000,
        metadata: Tags {
            price_in: Some(0.3),
            price_out: Some(0.9),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "qwen-max",
        vendor: "qwen",
        context_window: 32768,
        metadata: Tags {
            price_in: Some(0.3333),
            price_out: Some(1.3333),
            ..Tags::EMPTY
        },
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
        metadata: Tags {
            price_in: Some(0.6),
            price_out: Some(2.2),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "glm-4.6",
        vendor: "zai",
        context_window: 204800,
        metadata: Tags {
            price_in: Some(0.6),
            price_out: Some(2.2),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "glm-4.7",
        vendor: "zai",
        context_window: 204800,
        metadata: Tags {
            price_in: Some(0.6),
            price_out: Some(2.2),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "glm-5.1",
        vendor: "zai",
        context_window: 200000,
        metadata: Tags {
            price_in: Some(1.4),
            price_out: Some(4.4),
            ..BALANCED
        },
    },
    ModelInfo {
        id: "glm-5.2",
        vendor: "zai",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(1.4),
            price_out: Some(4.4),
            ..BALANCED
        },
    },
    ModelInfo {
        id: "glm-5.3",
        vendor: "zai",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(1.4),
            price_out: Some(4.4),
            ..BALANCED
        },
    },
    ModelInfo {
        id: "glm-5.4",
        vendor: "zai",
        context_window: 1000000,
        metadata: Tags {
            price_in: Some(1.4),
            price_out: Some(4.4),
            ..BALANCED
        },
    },
    ModelInfo {
        id: "gpt-4.1",
        vendor: "openai",
        context_window: 1047576,
        metadata: Tags {
            price_in: Some(2.0),
            price_out: Some(8.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "gpt-5.1",
        vendor: "openai",
        context_window: 400000,
        metadata: Tags {
            price_in: Some(1.25),
            price_out: Some(10.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "gpt-5.2",
        vendor: "openai",
        context_window: 400000,
        metadata: Tags {
            price_in: Some(1.75),
            price_out: Some(14.0),
            ..Tags::EMPTY
        },
    },
    ModelInfo {
        id: "gpt-5.4",
        vendor: "openai",
        context_window: 1050000,
        metadata: Tags {
            price_in: Some(2.5),
            price_out: Some(15.0),
            ..FRONTIER
        },
    },
    ModelInfo {
        id: "gpt-5.5",
        vendor: "openai",
        context_window: 1050000,
        metadata: Tags {
            price_in: Some(5.0),
            price_out: Some(30.0),
            ..FRONTIER
        },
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
        metadata: Tags {
            price_in: Some(2.5),
            price_out: Some(10.0),
            ..Tags::EMPTY
        },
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
        metadata: Tags {
            price_in: Some(1.0),
            price_out: Some(3.2),
            ..BALANCED
        },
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
        metadata: Tags {
            price_in: Some(1.25),
            price_out: Some(10.0),
            ..FRONTIER
        },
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
mod tests;

#[cfg(test)]
mod picker_integration;

#[cfg(test)]
mod frontier_tests;
