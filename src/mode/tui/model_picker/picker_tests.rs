use super::picker_lists;
use crate::account::{Account, ModelSettings};
use crate::models::{latency_label, Tags};

#[test]
fn off_accounts_and_models_are_hidden() {
    let mut a = Account {
        base_url: "https://a.example/v1".into(),
        ..Default::default()
    };
    a.models.insert(
        "off".into(),
        ModelSettings {
            enabled: Some(false),
            ..Default::default()
        },
    );
    a.models.insert(
        "on".into(),
        ModelSettings {
            enabled: Some(true),
            ..Default::default()
        },
    );
    assert!(picker_lists(&a, "on"));
    assert!(picker_lists(&a, "unlisted"));
    assert!(!picker_lists(&a, "off"));
    a.enabled = Some(false);
    assert!(!picker_lists(&a, "on"));
    assert!(!picker_lists(&a, "unlisted"));
}

#[test]
fn picker_labels_carry_latency_but_no_frontier_tier() {
    let fast = Tags {
        speed: Some(4),
        ..Tags::EMPTY
    };
    for (tags, ms, want) in [
        (Tags::EMPTY, Some(42.0), "avg complete 42 ms"),
        (fast, None, "catalogue speed 4/5"),
        (Tags::EMPTY, None, "Unknown latency"),
    ] {
        let s = latency_label(tags, ms);
        assert_eq!(s, want);
        assert!(!s.contains("rontier"), "{s}");
    }
}
