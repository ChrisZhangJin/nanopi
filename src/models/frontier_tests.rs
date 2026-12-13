use super::*;

#[test]
fn frontier_is_exact_and_picker_only_shows_tier_and_latency() {
    for id in [
        "claude-opus-5-5",
        "anthropic/claude-opus-5-5",
        "openai/gpt-5.6-sol",
        "deepseek-v4-pro",
        "z-ai/glm-5.4",
        "MiniMax-M3",
        "qwen/qwen3.8-max",
    ] {
        assert_eq!(
            picker_metrics(id, Tags::EMPTY, Some(42.0)),
            "Frontier · avg complete 42 ms"
        );
    }
    for id in [
        "gpt-5.4",
        "gpt-5.5-pro",
        "claude-opus-4-8",
        "gpt-5.6-luna",
        "gpt-5.6-terra",
        "openai/gpt-5.6-mini",
        "deepseek-v4-flash",
        "MiniMax-M3.1-Flash",
        "org/gpt-5.6",
        "gpt-5.6-2026-11-30",
        "GPT-5.6",
        "brand-new-gateway-model",
    ] {
        assert_eq!(
            picker_metrics(id, FRONTIER, None),
            "Non-frontier · catalogue speed 2/5"
        );
    }
    assert_eq!(
        picker_metrics("unknown", Tags::EMPTY, None),
        "Non-frontier · Unknown latency"
    );
}
