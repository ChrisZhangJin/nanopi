use super::*;

/// Every non-chat id from the LiteLLM `office` account report, and the
/// chat families that must never be hidden.
pub(crate) const NON_CHAT: &[&str] = &[
    "tts-1",
    "tts-1-hd",
    "gpt-4o-mini-tts",
    "speech-2.8-hd",
    "minimax-speech-2.8-hd",
    "minimax/speech-02-turbo",
    "qwen3-tts-flash",
    "whisper-1",
    "gpt-4o-transcribe",
    "gpt-4o-mini-transcribe",
    "gpt-4o-transcribe-diarize",
    "Qwen/Qwen3-ASR-1.7B",
    "gpt-live-transcribe",
    "gpt-image-1",
    "gpt-image-1-mini",
    "gpt-image-1.5",
    "chatgpt-image-latest",
    "dall-e-2",
    "dall-e-3",
    "sora-2",
    "sora-2-pro",
    "gemini-2.5-flash-image",
    "gemini-3-pro-image-preview",
    "openai/high/1024-x-1024/gpt-image-1",
    "openai/standard/1536-x-1024/dall-e-3",
    "openai/low/1024-x-1536/gpt-image-1-mini",
    "text-embedding-3-small",
    "text-embedding-3-large",
    "text-embedding-ada-002",
    "gemini-embedding-001",
    "omni-moderation-latest",
    "omni-moderation-2024-09-26",
    "text-moderation-latest",
    "gpt-realtime",
    "gpt-realtime-mini",
    "gpt-realtime-2025-08-28",
    "gpt-4o-realtime-preview",
    "gpt-4o-mini-realtime-preview-2024-12-17",
    "gpt-audio",
    "gpt-audio-mini",
    "gpt-4o-audio-preview",
    "gpt-4o-mini-audio-preview-2024-12-17",
    "gpt-live-1",
    "gpt-live-mini",
    "babbage-002",
    "davinci-002",
    "ft:gpt-4o-mini:org::abc123",
    "gpt-3.5-turbo-instruct",
    "gpt-3.5-turbo-instruct-0914",
    "container",
    "computer-use-preview",
    "computer-use-preview-2025-03-11",
    "gpt-4o-search-preview",
    "gpt-4o-mini-search-preview-2025-03-11",
    "gpt-5-search-api",
    "gpt-5-search-api-2025-10-14",
    "o3-deep-research",
    "o3-deep-research-2025-06-26",
    "o4-mini-deep-research",
    "o4-mini-deep-research-2025-06-26",
    "veo-3.0-generate-001",
    "imagen-4.0-generate-001",
    // Real cache misses: 3D, image, video, speech, gateway-labelled chat.
    "hy-3d-3.0",
    "hy-3d-polygen-mesh-3.0",
    "hy-3d-texture",
    "hy-3d-rigging",
    "hy-3d-uv",
    "hi3d-2.1",
    "hy-image-v3.5-preview",
    "hidream-image-o1-1.5",
    "hidream-image-o1-1.5-edit",
    "hy-video-v1.5",
    "Xing-Video2.1",
    "hy-asr-3.0",
    "mimo-v2.5-asr",
    "mimo-v2.5-tts",
    "mimo-v2.5-tts-voiceclone",
    "mimo-v2.5-tts-voicedesign",
    "indextts-2",
    "gemini-2.5-pro-preview-tts",
    "openai/gpt-audio",
    "openai/gpt-audio-mini-2025-10-06",
    "openai/gpt-4o-audio-preview-2024-12-17",
    "openai/gpt-4o-mini-search-preview",
    "openai/gpt-5-search-api",
    "openai/o3-deep-research",
    "openai/o4-mini-deep-research-2025-06-26",
];
pub(crate) const CHAT: &[&str] = &[
    "claude-opus-4-6",
    "claude-sonnet-4-5",
    "claude-haiku-4-5-20251001",
    "anthropic/claude-sonnet-4-5",
    "gpt-5",
    "gpt-5.4",
    "gpt-5-mini",
    "gpt-5.3-codex",
    "gpt-5.2-chat-latest",
    "openai/gpt-5",
    "gpt-4.1",
    "gpt-4.1-mini",
    "gpt-4.1-2025-04-14",
    "gpt-4o",
    "gpt-4o-mini",
    "gpt-4o-2024-11-20",
    "o3",
    "o3-pro",
    "o4-mini",
    "o1",
    "gemini-2.5-pro",
    "gemini-2.5-flash",
    "gemini-3-pro-preview",
    "gemini-3.1-pro",
    "gemini-3-flash",
    "gemini/gemini-3.5-flash",
    "gemini-4-carbon",
    "qwen3-max",
    "qwen3-coder-plus",
    "Qwen/Qwen3-235B-A22B",
    "qwen3-omni-flash",
    "deepseek-v4-pro",
    "deepseek-chat",
    "deepseek-reasoner",
    "glm-5",
    "glm-4.6v",
    "mimo-v2.5-pro",
    "MiniMax-M3",
    "minimax-m2.7",
    "minimax/minimax-m2",
    "kimi-k2",
    "kimi-k2-thinking",
    "moonshotai/kimi-k2-instruct",
    "llama-4-maverick",
    "meta-llama/Llama-3.3-70B-Instruct",
    "vertex_ai/claude-opus-4-5",
    "bedrock/anthropic.claude-sonnet-4-5",
    "qwen-deep-research",
    "grok-4",
    "mistral-large-latest",
    "codestral-latest",
    "some-brand-new-llm-9000",
    // Multimodal chat models that must stay selectable.
    "hunyuan-t1-vision-20250916",
    "hy-vision-2.0-instruct",
    "xing-vl2.0",
    "deepseek/deepseek-v4-flash-vision-exp",
    "hunyuan-turbos-vision-video-20250728",
    "glm-5.3-flash",
    "claude-opus-5-5",
    "mimo-v2.6-flash",
    "hy4-flash",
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
    assert_eq!(
        capability("openai/high/1024-x-1024/gpt-image-1"),
        ModelKind::Image
    );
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
    assert_eq!(
        capability("openai/gpt-4o-audio-preview-2024-12-17"),
        ModelKind::Audio
    );
    assert_eq!(capability("openai/gpt-5-search-api"), ModelKind::Search);
    assert_eq!(capability("openai/o3-deep-research"), ModelKind::Search);
    assert_eq!(ModelKind::ThreeD.as_str(), "3d");
    assert_eq!(serde_json::to_string(&ModelKind::ThreeD).unwrap(), "\"3d\"");
    assert_eq!(
        ModelKind::from_metadata(Some("search"), None),
        Some(ModelKind::Search)
    );
}

#[test]
fn metadata_kind_overrides_name() {
    assert_eq!(
        ModelKind::from_metadata(Some("audio_speech"), None),
        Some(ModelKind::Audio)
    );
    assert_eq!(
        ModelKind::from_metadata(Some("chat"), None),
        Some(ModelKind::Chat)
    );
    assert_eq!(
        ModelKind::from_metadata(Some("image_generation"), None),
        Some(ModelKind::Image)
    );
    assert_eq!(ModelKind::from_metadata(Some("model"), None), None);
    let out = vec!["image".to_string()];
    assert_eq!(
        ModelKind::from_metadata(None, Some(&out)),
        Some(ModelKind::Image)
    );
    let out = vec!["text".to_string(), "image".to_string()];
    assert_eq!(
        ModelKind::from_metadata(None, Some(&out)),
        Some(ModelKind::Chat)
    );
}

#[test]
fn lookup_strips_gateway_prefixes() {
    let id = |m: &str| lookup(m).map(|i| i.id);
    assert_eq!(id("anthropic/claude-sonnet-4-5"), Some("claude-sonnet-4-5"));
    assert_eq!(id("openai/gpt-5"), Some("gpt-5"));
    assert_eq!(id("openai/gpt-5.4"), Some("gpt-5.4"));
    assert_eq!(id("vertex_ai/claude-opus-4-5"), Some("claude-opus-4-5"));
    assert_eq!(
        id("bedrock/anthropic.claude-sonnet-4-5-20250929-v1:0"),
        Some("claude-sonnet-4-5-20250929")
    );
    assert_eq!(
        id("bedrock/us.anthropic.claude-haiku-4-5"),
        Some("claude-haiku-4-5")
    );
    assert_eq!(
        context_window("anthropic/claude-opus-4-7"),
        context_window("claude-opus-4-7")
    );
    assert_ne!(
        lookup("anthropic/claude-sonnet-4-5").unwrap().metadata,
        Tags::EMPTY
    );
    // Existing semantics untouched.
    assert_eq!(id("claude-opus-4-7-20260101"), Some("claude-opus-4-7"));
    assert_eq!(id("org/no-such-model"), None);
    assert_eq!(id("no-such-model"), None);
}

#[test]
fn dated_alias() {
    assert_eq!(
        undated_alias("claude-opus-4-6-20260205"),
        Some("claude-opus-4-6")
    );
    assert_eq!(undated_alias("gpt-4.1-2025-04-14"), Some("gpt-4.1"));
    assert_eq!(undated_alias("gpt-4.1"), None);
    assert_eq!(undated_alias("qwen3-235b-a22b"), None);
    assert_eq!(undated_alias("gpt-3.5-turbo-0125"), None);
}

/// The brief's sample of the `office` account: how many survive.
#[test]
fn office_sample_survivors() {
    let kept = NON_CHAT
        .iter()
        .chain(CHAT)
        .filter(|id| is_chat_model(id))
        .count();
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

/// Real list prices for two cheap ids, so the router stops treating
/// them as unpriced. Source: modelbank.ai (the vendor's official API
/// price), fetched 2026-12-20; mirrored in `PRICES` in
/// `scripts/gen-models.py`. The generic `deepseek-v4.1-flash` entry
/// stays unpriced on purpose — only the `-1214` variant's price was
/// verified, not `-1017`'s.
#[test]
fn modelbank_prices_for_hy4_and_deepseek_flash_1214() {
    let price = |id: &str| {
        lookup(id)
            .and_then(|m| m.metadata.price_in.zip(m.metadata.price_out))
            .map(|(i, o)| (i, o))
    };
    assert_eq!(price("hy4-flash"), Some((0.07, 0.28)));
    // Gateway-shaped id: the vendor prefix is stripped by the retry.
    assert_eq!(price("tencent/hy4-flash"), Some((0.07, 0.28)));
    assert_eq!(price("deepseek-v4.1-flash-1214"), Some((0.034, 0.6)));
    assert_eq!(
        price("deepseek/deepseek-v4.1-flash-1214"),
        Some((0.034, 0.6))
    );
    // Unverified sibling variants keep falling back to the generic,
    // unpriced entry.
    assert_eq!(price("deepseek-v4.1-flash-1017"), None);
    assert_eq!(price("deepseek-v4.1-flash"), None);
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

/// TeleAI Xing: `xing4.1-preview` is a 1M-context model (product page:
/// "原生支持 1M 上下文"); the page gives no exact 1,048,576, so the
/// catalogue stays at 1_000_000 rather than risk overshooting.
#[test]
fn xing_context_windows_case_insensitive() {
    for id in ["xing4.1-preview", "Xing4.1-Preview", "XING4.1-PREVIEW"] {
        assert_eq!(context_window(id), Some(1_000_000), "{id}");
        assert_eq!(model_vendor(id), Some("teleai"), "{id}");
    }
    assert_eq!(context_window("Xing4.0-29B-A4B"), Some(512_000));
    assert_eq!(context_window("xing4.0-29b-intent"), Some(256_000));
    // The shorter 29b-a4b id must not shadow the intent variant.
    assert_ne!(
        context_window("xing4.0-29b-intent"),
        context_window("xing4.0-29b-a4b")
    );
    // Gateway-prefixed ids resolve through the last path segment.
    assert_eq!(context_window("teleai/xing4.1-preview"), Some(1_000_000));
    // Non-chat Xing models are deliberately absent.
    assert_eq!(context_window("xing-vl2.0"), None);
    assert_eq!(context_window("Xing-Video2.1"), None);
}

/// Xing ids must not be claimed by another vendor's prefix sniff.
#[test]
fn xing_is_not_sniffed_as_another_vendor() {
    let v = crate::vendor::pick_vendor(
        None,
        Some("https://api-maas.teleai.com.cn/"),
        "xing4.1-preview",
    );
    assert_eq!(v.id(), "fallback");
}
