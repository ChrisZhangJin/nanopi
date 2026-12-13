use super::*;
use std::path::PathBuf;

fn u(inp: u32, out: u32) -> Usage {
    Usage {
        input_tokens: inp,
        output_tokens: out,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        cache_sample: None,
    }
}

#[test]
fn cwd_folds_home() {
    // Only meaningful if HOME is set; on the test host it should be.
    if let Some(home) = std::env::var_os("HOME") {
        let p = PathBuf::from(home).join("workspace/x");
        let s = cwd_display(&p);
        assert!(s.starts_with("~/"), "got {s}");
    }
}

#[test]
fn tokens_summary_omits_zero_cache() {
    let s = tokens_summary(&u(1234, 567));
    assert!(s.contains("↑1.2k"));
    assert!(s.contains("↓567"));
    assert!(!s.contains("R"));
    assert!(!s.contains("W"));
}

#[test]
fn tokens_summary_omits_zero_counts_but_keeps_partial_usage() {
    assert_eq!(tokens_summary(&Usage::default()), "");
    assert_eq!(tokens_summary(&u(17, 0)), "↑17");
    assert_eq!(tokens_summary(&u(0, 42)), "↓42");
    let cache_only = Usage {
        cache_read_tokens: 42,
        ..Usage::default()
    };
    assert_eq!(tokens_summary(&cache_only), "R42");
}

#[test]
fn tokens_summary_includes_cache() {
    let usage = Usage {
        input_tokens: 300,
        output_tokens: 50,
        cache_read_tokens: 200,
        cache_write_tokens: 30,
        cache_sample: Some(crate::event::CacheSample {
            hits: 200,
            input: 300,
        }),
    };
    let s = tokens_summary(&usage);
    assert!(s.contains("R200"));
    assert!(s.contains("W30"));
    // CH = 200 / 300 = 66.7%
    assert!(s.contains("session cache hit 66.7%"), "got {s}");
}

#[test]
fn tokens_summary_no_ch_without_cache_read() {
    let s = tokens_summary(&u(500, 200));
    assert!(!s.contains("cache hit"));
}

#[test]
fn session_cache_rate_uses_only_reporting_calls_and_retains_reported_zero() {
    let mut usage: Usage = serde_json::from_str(
        r#"{"input_tokens":900,"output_tokens":20,"cache_read_tokens":0,"cache_write_tokens":0}"#,
    )
    .unwrap();
    assert!(!tokens_summary(&usage).contains("cache hit"));
    usage.record_cache_sample(Some(crate::event::CacheSample { hits: 0, input: 20 }));
    assert!(tokens_summary(&usage).contains("session cache hit 0.0%"));
    usage.record_cache_sample(Some(crate::event::CacheSample {
        hits: 20,
        input: 60,
    }));
    assert!(tokens_summary(&usage).contains("session cache hit 25.0%"));
}

#[test]
fn context_percent_reasonable() {
    // claude-opus-4-7 window = 1_000_000.
    // 400k chars → 100k tokens → 10.0%.
    let p = context_percent("claude-opus-4-7", 400_000).unwrap();
    assert!((p - 10.0).abs() < 0.01);
}

#[test]
fn context_status_formats_known_and_unknown_windows() {
    let (pct, ratio) = context_status("claude-opus-4-7", 400_000);
    assert_eq!(pct, Some(10.0));
    assert_eq!(ratio, "10.0%/1.0M");
    assert_eq!(context_status("claude-opus-4-7", 12_000).1, "0.3%/1.0M");
    assert_eq!(
        context_status("unknown-model-xyz", 50_000),
        (None, "?/128.0k".into())
    );
}

#[test]
fn context_percent_none_for_unknown_model() {
    // context_percent should still return None for unknown models
    // (so callers can distinguish known vs unknown)
    assert_eq!(context_percent("no-such-model", 10_000), None);
}

#[test]
fn context_bar_fill_is_proportional_and_fixed_width() {
    let joined = |pct: f64, cells: usize| {
        let (f, e) = context_bar_parts(pct, cells);
        format!("{f}{e}")
    };
    assert_eq!(joined(0.0, 8), "░░░░░░░░");
    assert_eq!(joined(50.0, 8), "████░░░░");
    assert_eq!(joined(100.0, 8), "████████");
    // A barely-used context reads empty rather than faking a cell:
    // one of eight would look like ~12%.
    assert_eq!(joined(0.1, 8), "░░░░░░░░");
    // Over-window (reachable before an auto-compact fires) and
    // negative both saturate instead of panicking or overflowing.
    assert_eq!(joined(150.0, 8), "████████");
    assert_eq!(joined(-5.0, 8), "░░░░░░░░");

    // Always exactly `cells` columns — the bar must never shift the
    // rest of the status line as usage changes.
    for cells in [0usize, 1, 8, 20] {
        for pct in [0.0, 0.4, 12.5, 49.9, 73.0, 99.9, 100.0] {
            let (f, e) = context_bar_parts(pct, cells);
            assert_eq!(
                f.chars().count() + e.chars().count(),
                cells,
                "pct {pct} at {cells} cells"
            );
        }
    }
}

#[test]
fn context_color_ranges() {
    assert_eq!(context_color(0.0), "green");
    assert_eq!(context_color(70.0), "yellow");
    assert_eq!(context_color(89.9), "yellow");
    assert_eq!(context_color(90.0), "red");
}
