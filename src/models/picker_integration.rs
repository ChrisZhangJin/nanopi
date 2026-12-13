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
