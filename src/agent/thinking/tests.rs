use super::*;

#[test]
fn effort_models_get_adaptive_thinking_and_effort() {
    use serde_json::json;
    for m in [
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
        "claude-fable-5-2",
        "claude-opus-4-7",
    ] {
        assert!(uses_effort(m), "{m}");
        let mut b = json!({"max_tokens": 4096});
        write_anthropic(&mut b, ThinkingLevel::Xhigh, m);
        assert_eq!(b["thinking"], json!({"type": "adaptive"}), "{m}");
        assert_eq!(b["output_config"]["effort"], "xhigh", "{m}");
        assert!(
            b["thinking"].get("budget_tokens").is_none(),
            "{m}: budget_tokens 400s here"
        );
        assert_eq!(b["max_tokens"], ADAPTIVE_MAX_TOKENS);
    }
    // Minimal has no effort of its own.
    assert_eq!(
        wire("claude-opus-5-5", ThinkingLevel::Minimal),
        ThinkingWire::Effort {
            effort: "low",
            clamped: false
        }
    );
    // 4.6 has no xhigh.
    assert_eq!(
        wire("claude-opus-4-6", ThinkingLevel::Xhigh),
        ThinkingWire::Effort {
            effort: "high",
            clamped: true
        }
    );
    assert_eq!(
        wire("claude-sonnet-4-6", ThinkingLevel::Max),
        ThinkingWire::Effort {
            effort: "max",
            clamped: false
        }
    );
    // An existing output_config (e.g. a format) is kept.
    let mut b = json!({"output_config": {"format": {"type": "json_schema"}}});
    write_anthropic(&mut b, ThinkingLevel::Low, "claude-opus-5-5");
    assert_eq!(b["output_config"]["format"]["type"], "json_schema");
    assert_eq!(b["output_config"]["effort"], "low");
}

#[test]
fn older_models_keep_budget_tokens_and_others_get_nothing() {
    use serde_json::json;
    for m in [
        "claude-opus-4-5",
        "claude-sonnet-4-5",
        "claude-opus-4-1",
        "claude-3-7-sonnet-latest",
    ] {
        assert!(!uses_effort(m), "{m}");
        assert_eq!(
            wire(m, ThinkingLevel::Medium),
            ThinkingWire::Budget(8192),
            "{m}"
        );
    }
    let mut b = json!({"max_tokens": 4096});
    write_anthropic(&mut b, ThinkingLevel::Medium, "claude-opus-4-5");
    assert_eq!(
        b["thinking"],
        json!({"type": "enabled", "budget_tokens": 8192})
    );
    assert!(b.get("output_config").is_none());
    let mut b = json!({});
    write_anthropic(&mut b, ThinkingLevel::High, "gpt-4o");
    assert_eq!(b, json!({}));
    assert_eq!(
        wire("gpt-4o", ThinkingLevel::High),
        ThinkingWire::Unsupported
    );
}

#[test]
fn describe_says_what_is_sent() {
    assert!(describe("claude-opus-5-5", Some(ThinkingLevel::High))
        .contains("output_config.effort = \"high\""));
    assert!(describe("claude-opus-4-6", Some(ThinkingLevel::Xhigh)).contains("not available"));
    assert!(
        describe("claude-opus-4-5", Some(ThinkingLevel::Medium)).contains("budget_tokens = 8192")
    );
    assert!(describe("claude-opus-5-5", None).contains("own default"));
    assert!(describe("gpt-4o", Some(ThinkingLevel::High)).contains("no thinking setting"));
}

#[test]
fn budget_tokens_match_pi_defaults() {
    assert_eq!(ThinkingLevel::Minimal.budget_tokens(), 1024);
    assert_eq!(ThinkingLevel::Low.budget_tokens(), 2048);
    assert_eq!(ThinkingLevel::Medium.budget_tokens(), 8192);
    assert_eq!(ThinkingLevel::High.budget_tokens(), 16384);
}

#[test]
fn xhigh_and_max_clamp_to_high() {
    // Claude token-based providers clamp above High — matches PI.
    assert_eq!(ThinkingLevel::Xhigh.budget_tokens(), 16384);
    assert_eq!(ThinkingLevel::Max.budget_tokens(), 16384);
}

#[test]
fn display_and_parse_roundtrip() {
    for &lvl in ThinkingLevel::all() {
        let s = lvl.to_string();
        let back: ThinkingLevel = s.parse().unwrap();
        assert_eq!(back, lvl, "roundtrip broken for {lvl}");
    }
}

#[test]
fn from_str_accepts_common_aliases() {
    assert_eq!(
        "MEDIUM".parse::<ThinkingLevel>().unwrap(),
        ThinkingLevel::Medium
    );
    assert_eq!(
        "med".parse::<ThinkingLevel>().unwrap(),
        ThinkingLevel::Medium
    );
    assert_eq!(
        "x-high".parse::<ThinkingLevel>().unwrap(),
        ThinkingLevel::Xhigh
    );
    assert!("nonsense".parse::<ThinkingLevel>().is_err());
}

#[test]
fn supports_thinking_allows_current_claude_family() {
    // Claude 5. These four lines are the regression: the gate in
    // `provider/anthropic.rs` reads this function to decide whether
    // to send `thinking` at all, so a missing family here disables
    // extended thinking outright while the UI still reports a level.
    assert!(supports_thinking("claude-opus-5"));
    assert!(supports_thinking("claude-sonnet-5"));
    assert!(supports_thinking("claude-fable-5"));
    assert!(supports_thinking("claude-sonnet-5-20260501"));
    assert!(supports_thinking("claude-opus-4-7"));
    assert!(supports_thinking("claude-opus-4-7-20260101"));
    assert!(supports_thinking("claude-sonnet-4-6"));
    assert!(supports_thinking("claude-3-7-sonnet-latest"));
}

#[test]
fn supports_thinking_rejects_older_and_unknown() {
    assert!(!supports_thinking("claude-3-5-sonnet"));
    assert!(!supports_thinking("claude-haiku-4-5"));
    assert!(!supports_thinking("gpt-4o"));
    assert!(!supports_thinking("unknown-model"));
}

#[test]
fn supports_vision_claude_5_family() {
    // Regression: Claude 5 ids were missing from the allowlist, so
    // images from `read` were stripped before reaching the model.
    assert!(supports_vision("claude-opus-5-5"));
    assert!(supports_vision("claude-sonnet-5"));
    assert!(supports_vision("claude-haiku-5-5"));
    assert!(supports_vision("claude-fable-5-1"));
    assert!(supports_vision("Claude-Opus-5-5"));
    assert!(!supports_vision("unknown-model"));
}

#[test]
fn normalize_model_id_strips_routing_prefixes() {
    assert_eq!(
        normalize_model_id("anthropic/claude-opus-5-5"),
        "claude-opus-5-5"
    );
    assert_eq!(
        normalize_model_id("office/anthropic/claude-haiku-5-5"),
        "claude-haiku-5-5"
    );
    assert_eq!(
        normalize_model_id("Anthropic/Claude-Sonnet-5"),
        "claude-sonnet-5"
    );
    assert_eq!(
        normalize_model_id("anthropic/claude-opus-5-5/"),
        "claude-opus-5-5"
    );
    assert_eq!(normalize_model_id("claude-opus-5-5"), "claude-opus-5-5");
    assert_eq!(normalize_model_id(""), "");
}

#[test]
fn supports_vision_routed_ids() {
    // Regression: routed workers use provider/account-qualified ids,
    // and both providers stripped images because the prefix match ran
    // on the full id.
    assert!(supports_vision("anthropic/claude-opus-5-5"));
    assert!(supports_vision("office/anthropic/claude-haiku-5-5"));
    assert!(supports_vision("Anthropic/Claude-Sonnet-5"));
    assert!(supports_vision("openai/gpt-4o-mini"));
    assert!(!supports_vision("openai/unknown-model"));
    assert!(!supports_vision("office/openai/unknown-model"));
}

/// The catalogue answers first, including `models.json`-style
/// entries, and a catalogue `false` overrides a matching name
/// pattern — so one user config line settles a model's vision.
#[test]
fn supports_vision_catalogue_answer_wins_over_names() {
    // `models.json` custom entries are merged into the catalogue;
    // this closure stands in for `models::lookup` so the test does
    // not install a process-global catalogue.
    let catalogue = |id: &str| match id {
        "office/acme/acme-omni-2" => Some(true),
        "acme-inline-art" => Some(false),
        "qwen-vl-max" => Some(false),
        _ => None,
    };
    assert!(supports_vision_with("office/acme/acme-omni-2", catalogue));
    assert!(!supports_vision_with("acme-inline-art", catalogue));
    // Catalogue `false` beats the `-vl` name pattern.
    assert!(!supports_vision_with("qwen-vl-max", catalogue));
    // No catalogue opinion for this id: the name pattern still applies.
    assert!(supports_vision_with("qwen-vl-max-extra", catalogue));
    // Catalogue `true` beats a name the patterns don't know.
    assert!(!vision_by_name("acme-omni-2"));
}

/// The catalogue consulted by the real entry point is
/// `models::lookup`, which resolves routed ids and the merged
/// catalogue (builtin tags here, `models.json` at runtime).
#[test]
fn supports_vision_reads_catalogue_tags() {
    // FRONTIER entries carry `vision: Some(true)`, and the name
    // patterns don't know these ids at all — so a true here can only
    // come from the catalogue.
    assert!(supports_vision("claude-opus-4-5"));
    assert!(supports_vision("claude-opus-4-5-20251101"));
    assert!(supports_vision("office/anthropic/claude-opus-4-5"));
    // Entries that leave vision unrated (BALANCED here) hand the
    // decision to the name patterns: MiniMax-M2.5 has no `-vl`.
    assert!(crate::models::lookup("MiniMax-M2.5").is_some());
    assert!(!supports_vision("MiniMax-M2.5"));
    // An id the catalogue has no entry for falls through to names.
    assert!(crate::models::lookup("acme-mystery-model-1").is_none());
    assert!(!supports_vision("acme-mystery-model-1"));
}

/// Families absent from the catalogue are recognised by name, on the
/// normalized id (routing prefixes stripped).
#[test]
fn supports_vision_name_patterns() {
    for m in [
        // Vision SKUs from DeepSeek, GLM, Qwen, MiniMax, InternVL.
        "deepseek-v4-flash-vision-exp",
        "deepseek/deepseek-v4-flash-vision-exp",
        "office/deepseek/deepseek-v4-flash-vision-exp",
        "glm-4.6v-flash",
        "glm-4v",
        "glm-4-6v-flash",
        "glm-5v-turbo",
        "qwen-vl-max",
        "qwen2-5-vl-72b-instruct",
        "qwen3-vl-235b-a22b",
        "MiniMax-VL-01",
        "internvl2.5-78b",
        // Hosted multimodal families.
        "gemini-2.5-pro",
        "gemini/gemini-2-flash",
        "gpt-5",
        "gpt-4.1-mini",
        "o3",
        "o4-mini",
        "pixtral-12b",
        "llava-1.6-7b",
        "molmo-72b",
    ] {
        assert!(supports_vision(m), "{m}");
    }
}

/// GLM-5.3 Flash / FlashX are natively multimodal (Z.ai). The catalogue
/// has no `vision` flag for them, so the name rule must catch them,
/// including account/vendor-routed ids.
#[test]
fn supports_vision_glm_5_3_flash_family() {
    assert_eq!(normalize_model_id("glm/glm-5.3-flash"), "glm-5.3-flash");
    assert_eq!(
        normalize_model_id("tencent/glm-5.3-flashx"),
        "glm-5.3-flashx"
    );
    for m in [
        "glm-5.3-flash",
        "glm-5.3-flashx",
        "glm-5.3-flashx-legal",
        "glm/glm-5.3-flash",
        "tencent/glm-5.3-flashx",
        "office/tencent/glm-5.3-flashx",
    ] {
        assert!(supports_vision(m), "{m}");
    }
    for m in ["glm-5.3", "glm-5.4", "glm-4.7-flash", "glm-4.7"] {
        assert!(!supports_vision(m), "{m}");
    }
}

/// Text-only and unknown ids stay false — the placeholder text is a
/// far better outcome than a 400 from a 5MB base64 payload.
#[test]
fn supports_vision_text_only_and_unknown_are_false() {
    for m in [
        "deepseek-v4-flash",
        "glm-4.7-flash",
        "glm-4.7",
        "qwen3-coder-480b-a35b-instruct",
        "qwen3-coder",
        "MiniMax-M2.5",
        "minimax/MiniMax-M2.5",
        "text-embedding-3-large",
        "unknown-model",
        "",
    ] {
        assert!(!supports_vision(m), "{m}");
    }
}

#[test]
fn supports_thinking_and_effort_routed_ids() {
    assert!(supports_thinking("anthropic/claude-opus-5-5"));
    assert!(supports_thinking("office/anthropic/claude-haiku-5-5"));
    assert!(supports_thinking("Anthropic/Claude-Sonnet-5"));
    assert!(supports_thinking("anthropic/claude-opus-4-5"));
    assert!(!supports_thinking("openai/unknown-model"));
    assert!(!supports_thinking("anthropic/claude-3-5-sonnet"));
    assert!(uses_effort("office/anthropic/claude-opus-5-5"));
    assert!(!uses_effort("anthropic/claude-opus-4-5"));
    assert_eq!(
        wire("anthropic/claude-opus-4-6", ThinkingLevel::Xhigh),
        ThinkingWire::Effort {
            effort: "high",
            clamped: true
        }
    );
    assert_eq!(
        wire("anthropic/claude-opus-4-5", ThinkingLevel::Medium),
        ThinkingWire::Budget(8192)
    );
    assert_eq!(
        wire("openai/unknown-model", ThinkingLevel::High),
        ThinkingWire::Unsupported
    );
}

#[test]
fn thinking_level_lowercase_roundtrip() {
    // settings.toml serialises as lowercase — any casing change
    // would silently break existing user files. Assert both the
    // exact string and roundtrip integrity.
    for lvl in ThinkingLevel::all() {
        let s = serde_json::to_string(lvl).unwrap();
        let parsed: ThinkingLevel = serde_json::from_str(&s).unwrap();
        assert_eq!(*lvl, parsed);
        assert!(
            s.chars().all(|c| !c.is_ascii_uppercase()),
            "expected lowercase serialisation, got {s}"
        );
    }
}
