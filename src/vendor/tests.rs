use super::*;

#[test]
fn fallback_vendor_is_openai_transport_no_thinking() {
    let v = FallbackVendor;
    assert_eq!(v.id(), "fallback");
    assert_eq!(v.transport(), ApiKind::Openai);
    assert!(!v.supports_thinking("anything"));
}

#[test]
fn url_is_anthropic_surface_matches_path_not_host() {
    // Path-based dual-protocol gateways.
    assert!(url_is_anthropic_surface(
        "https://token-plan-cn.xiaomimimo.com/anthropic"
    ));
    assert!(url_is_anthropic_surface(
        "https://token-plan-sgp.xiaomimimo.com/anthropic/"
    ));
    assert!(url_is_anthropic_surface("https://api.z.ai/api/anthropic"));
    assert!(url_is_anthropic_surface("HTTPS://X/ANTHROPIC"));
    // Host-only: the vendor already declares Anthropic transport,
    // and matching here would be a coincidence of the domain name.
    assert!(!url_is_anthropic_surface("https://api.anthropic.com"));
    assert!(!url_is_anthropic_surface("https://api.anthropic.com/"));
    // OpenAI-compat surfaces.
    assert!(!url_is_anthropic_surface(
        "https://token-plan-cn.xiaomimimo.com/v1"
    ));
    assert!(!url_is_anthropic_surface("https://api.openai.com/v1"));
}

/// The reported false positive: `base_url = "https://api.minimaxi.com/v1"`
/// with `api_kind = "openai"` is a correct, self-consistent config —
/// MiniMax serves an OpenAI-compatible API at `/v1` — and startup
/// warned that it contradicted the vendor. It warned because
/// `transport_for` returned the vendor's native Anthropic for ANY
/// URL, so the comparison in `main.rs` could never agree.
#[test]
fn a_dual_surface_vendor_agrees_with_a_matching_openai_url() {
    let base = "https://api.minimaxi.com/v1";
    let v = pick_vendor(None, Some(base), "minimax-M3");
    assert_eq!(v.id(), "minimax", "sanity: the sniff still finds MiniMax");
    assert_eq!(
        v.transport_for(base),
        ApiKind::Openai,
        "an explicit /v1 URL is the OpenAI surface — this is what \
             main.rs compares api_kind against, so disagreeing here is \
             exactly the spurious warning"
    );
    // And the other pairing is equally valid, with no warning.
    let anthropic_base = "https://api.minimaxi.com/anthropic";
    assert_eq!(
        pick_vendor(None, Some(anthropic_base), "minimax-M3").transport_for(anthropic_base),
        ApiKind::Anthropic
    );
}

/// A genuine contradiction must STILL warn — the whole point of the
/// check is that guessing wrong yields a bare 404 downstream.
#[test]
fn a_real_surface_mismatch_still_disagrees() {
    // `/anthropic` path but the user insists on OpenAI.
    let base = "https://api.minimaxi.com/anthropic";
    assert_ne!(
        pick_vendor(None, Some(base), "minimax-M3").transport_for(base),
        ApiKind::Openai
    );
    // A `/v1` path with `api_kind = "anthropic"` would POST
    // `/v1/messages` — also wrong, also worth a warning.
    let base = "https://api.minimaxi.com/v1";
    assert_ne!(
        pick_vendor(None, Some(base), "minimax-M3").transport_for(base),
        ApiKind::Anthropic
    );
}

/// A bare host discriminates nothing, so it must fall back to the
/// vendor's default surface rather than being read as "not
/// /anthropic, therefore OpenAI" — which would 404 every
/// `provider = "minimax"` config that omits the path.
#[test]
fn a_bare_host_falls_back_to_the_vendors_default_surface() {
    assert_eq!(
        MinimaxVendor.transport_for("https://api.minimaxi.com"),
        ApiKind::Anthropic
    );
    assert_eq!(
        MinimaxVendor.transport_for("https://api.minimaxi.com/"),
        ApiKind::Anthropic
    );
    // Xiaomi's default surface is the OpenAI one.
    assert_eq!(
        XiaomiVendor.transport_for("https://token-plan-cn.xiaomimimo.com"),
        ApiKind::Openai
    );
}

#[test]
fn url_has_path_distinguishes_bare_hosts() {
    assert!(!url_has_path("https://h"));
    assert!(!url_has_path("https://h/"));
    assert!(!url_has_path("h"));
    assert!(url_has_path("https://h/v1"));
    assert!(url_has_path("https://h/anthropic"));
    assert!(url_has_path("https://h/api/paas/v4"));
}

#[test]
fn transport_for_switches_openai_vendors_on_anthropic_surface() {
    let v = XiaomiVendor;
    assert_eq!(v.transport(), ApiKind::Openai, "native transport unchanged");
    assert_eq!(
        v.transport_for("https://token-plan-cn.xiaomimimo.com/anthropic"),
        ApiKind::Anthropic
    );
    assert_eq!(
        v.transport_for("https://token-plan-cn.xiaomimimo.com/v1"),
        ApiKind::Openai
    );
    // MiniMax is dual-surface too, so the path decides for it in
    // BOTH directions. This assertion used to read `Anthropic` —
    // it encoded the bug: an Anthropic-transport vendor ignored a
    // `/v1` URL entirely.
    assert_eq!(
        MinimaxVendor.transport_for("https://api.minimax.chat/v1"),
        ApiKind::Openai
    );
    // A single-protocol vendor is unaffected: api.anthropic.com
    // speaks Anthropic at every path, so there is nothing for a
    // path to discriminate.
    assert_eq!(
        AnthropicVendor.transport_for("https://api.anthropic.com"),
        ApiKind::Anthropic
    );
    assert_eq!(
        AnthropicVendor.transport_for("https://api.anthropic.com/v1"),
        ApiKind::Anthropic
    );
}

#[test]
fn openai_vendor_write_thinking_emits_reasoning_effort_high() {
    let v = OpenAiVendor;
    let mut body = json!({});
    v.write_thinking(&mut body, ThinkingLevel::High, "gpt-5");
    assert_eq!(body, json!({"reasoning_effort": "high"}));
}

#[test]
fn openai_vendor_supports_thinking_for_o1_o3_gpt5() {
    let v = OpenAiVendor;
    assert!(v.supports_thinking("o1-mini"));
    assert!(v.supports_thinking("o3-mini"));
    assert!(v.supports_thinking("gpt-5"));
    assert!(!v.supports_thinking("gpt-4o"));
}

#[test]
fn effort_string_clamps_xhigh_max_to_high() {
    assert_eq!(openai_effort_string(ThinkingLevel::Xhigh), "high");
    assert_eq!(openai_effort_string(ThinkingLevel::Max), "high");
}

#[test]
fn effort_string_minimal_low_collapse_to_low() {
    assert_eq!(openai_effort_string(ThinkingLevel::Minimal), "low");
    assert_eq!(openai_effort_string(ThinkingLevel::Low), "low");
}

#[test]
fn anthropic_vendor_write_thinking_full_shape_high() {
    let v = AnthropicVendor;
    let mut body = json!({});
    // Opus 4.7 rejects budget_tokens: adaptive thinking + effort.
    v.write_thinking(&mut body, ThinkingLevel::High, "claude-opus-4-7");
    assert_eq!(
        body,
        json!({
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "high"},
            "max_tokens": 64000,
        })
    );
    // Pre-4.6 models keep the token budget.
    let mut body = json!({});
    v.write_thinking(&mut body, ThinkingLevel::High, "claude-opus-4-5");
    assert_eq!(
        body,
        json!({
            "thinking": {"type": "enabled", "budget_tokens": 16384},
            "max_tokens": 20480,
        })
    );
}

#[test]
fn deepseek_vendor_write_thinking_dual_shape_high() {
    let v = DeepSeekVendor;
    let mut body = json!({});
    v.write_thinking(&mut body, ThinkingLevel::High, "deepseek-reasoner");
    assert_eq!(
        body,
        json!({
            "thinking": {"type": "enabled"},
            "reasoning_effort": "high",
        })
    );
}

#[test]
fn zai_vendor_write_thinking_clear_thinking_false() {
    let v = ZaiVendor;
    let mut body = json!({});
    v.write_thinking(&mut body, ThinkingLevel::High, "glm-4.6");
    assert_eq!(
        body,
        json!({
            "thinking": {"type": "enabled", "clear_thinking": false},
            "reasoning_effort": "high",
        })
    );
}

#[test]
fn qwen_vendor_write_thinking_enable_thinking_flag() {
    let v = QwenVendor;
    let mut body = json!({});
    v.write_thinking(&mut body, ThinkingLevel::High, "qwen3-max-thinking");
    assert_eq!(
        body,
        json!({
            "enable_thinking": true,
            "reasoning_effort": "high",
        })
    );
}

#[test]
fn minimax_vendor_uses_anthropic_transport_no_max_tokens() {
    let v = MinimaxVendor;
    assert_eq!(v.transport(), ApiKind::Anthropic);
    let mut body = json!({});
    v.write_thinking(&mut body, ThinkingLevel::High, "MiniMax-M2");
    assert_eq!(
        body,
        json!({
            "thinking": {"type": "enabled", "budget_tokens": 16384},
        })
    );
}

#[test]
fn xiaomi_vendor_default_reasoning_effort() {
    let v = XiaomiVendor;
    let mut body = json!({});
    v.write_thinking(&mut body, ThinkingLevel::High, "xiaomi-thinking");
    assert_eq!(body, json!({"reasoning_effort": "high"}));
}

#[test]
fn pick_vendor_explicit_provider_string_wins() {
    assert_eq!(
        pick_vendor(Some("deepseek"), None, "gpt-4o").id(),
        "deepseek"
    );
    assert_eq!(
        pick_vendor(Some("anthropic"), None, "gpt-4o").id(),
        "anthropic"
    );
    assert_eq!(pick_vendor(Some("zai"), None, "gpt-4o").id(), "zai");
}

#[test]
fn pick_vendor_unknown_provider_string_falls_through() {
    assert_eq!(
        pick_vendor(Some("nonsense"), None, "claude-opus-4-7").id(),
        "anthropic"
    );
}

#[test]
fn pick_vendor_base_url_domain_sniff() {
    assert_eq!(
        pick_vendor(None, Some("https://api.deepseek.com"), "m").id(),
        "deepseek"
    );
    assert_eq!(
        pick_vendor(None, Some("https://api.z.ai/api/paas/v4"), "m").id(),
        "zai"
    );
    assert_eq!(
        pick_vendor(None, Some("https://open.bigmodel.cn/api/paas/v4"), "m").id(),
        "zai"
    );
    assert_eq!(
        pick_vendor(None, Some("https://dashscope.aliyuncs.com/x"), "m").id(),
        "qwen"
    );
    assert_eq!(
        pick_vendor(None, Some("https://api.minimax.chat/anthropic"), "m").id(),
        "minimax"
    );
    assert_eq!(
        pick_vendor(None, Some("https://api.minimaxi.com/anthropic"), "m").id(),
        "minimax"
    );
    assert_eq!(
        pick_vendor(None, Some("https://xiaomimimo.example.com"), "m").id(),
        "xiaomi"
    );
    assert_eq!(
        pick_vendor(None, Some("https://api.anthropic.com"), "m").id(),
        "anthropic"
    );
}

#[test]
fn pick_vendor_model_prefix_when_base_url_missing() {
    assert_eq!(pick_vendor(None, None, "claude-opus-4-7").id(), "anthropic");
    assert_eq!(pick_vendor(None, None, "gpt-4o").id(), "openai");
    assert_eq!(pick_vendor(None, None, "o3-mini").id(), "openai");
    assert_eq!(
        pick_vendor(None, None, "deepseek-reasoner").id(),
        "deepseek"
    );
    assert_eq!(pick_vendor(None, None, "glm-4.6").id(), "zai");
    assert_eq!(pick_vendor(None, None, "qwen3-max").id(), "qwen");
    assert_eq!(pick_vendor(None, None, "qwq-32b").id(), "qwen");
    assert_eq!(pick_vendor(None, None, "MiniMax-M2").id(), "minimax");
}

#[test]
fn pick_vendor_no_signal_returns_fallback() {
    assert_eq!(
        pick_vendor(None, None, "some-random-model").id(),
        "fallback"
    );
}
