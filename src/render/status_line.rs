//! Status-line component builders shared by both the `--tui` footer
//! and the print-mode pre-/post-turn dim status line.
//!
//! Each function returns a `String` (or an `Option<String>`) of a
//! single info fragment. The caller assembles them with the separator
//! it wants and applies whatever styling fits its renderer.

use std::path::Path;

use crate::event::Usage;
use crate::models;

/// Default context window fallback (in tokens) when the model's actual
/// window is unknown. Matches PI's behavior: assume 128k to avoid hiding
/// the context indicator entirely.
pub const DEFAULT_CONTEXT_WINDOW: u32 = 128_000;

/// Human-readable current-directory string, with `$HOME` folded to `~`.
pub fn cwd_display(cwd: &Path) -> String {
    let s = cwd.to_string_lossy();
    if let Some(home) = std::env::var_os("HOME") {
        let home_s = home.to_string_lossy().to_string();
        if let Some(rest) = s.strip_prefix(&home_s) {
            return format!("~{}", rest);
        }
    }
    s.into_owned()
}

/// `feature/foo` if we're on a branch, `HEAD@abc1234` if detached,
/// empty string if not in a git repo.
pub fn git_branch(cwd: &Path) -> String {
    crate::util::git::branch_of(cwd).unwrap_or_default()
}

/// First 8 chars of a session UUID — enough to disambiguate visually
/// without overwhelming the status line.
pub fn short_session_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// Main-session token totals and cache-hit proportion for reporting calls.
#[cfg(test)]
pub fn tokens_summary(u: &Usage) -> String {
    let mut counts = token_counts(u);
    if let Some(pct) = cache_hit_percent(u) {
        if !counts.is_empty() {
            counts.push(' ');
        }
        counts.push_str(&format!("session cache hit {pct:.1}%"));
    }
    counts
}

pub(crate) fn cache_hit_percent(u: &Usage) -> Option<f64> {
    let sample = u.cache_sample.filter(|s| s.input > 0 && s.hits <= s.input)?;
    Some(sample.hits as f64 / sample.input as f64 * 100.0)
}

pub(crate) fn token_counts(u: &Usage) -> String {
    let mut parts = Vec::new();
    if u.input_tokens > 0 {
        parts.push(format!("↑{}", models::fmt_tokens(u.input_tokens)));
    }
    if u.output_tokens > 0 {
        parts.push(format!("↓{}", models::fmt_tokens(u.output_tokens)));
    }
    if u.cache_read_tokens > 0 {
        parts.push(format!("R{}", models::fmt_tokens(u.cache_read_tokens)));
    }
    if u.cache_write_tokens > 0 {
        parts.push(format!("W{}", models::fmt_tokens(u.cache_write_tokens)));
    }
    parts.join(" ")
}

/// Context usage as a fraction of the model's window. Returns None if
/// the window isn't known. `chars` is the current
/// `Context::estimate_chars` value; we approximate tokens = chars/4.
/// Full precision so callers can format `.1f` — PI-style.
#[cfg(test)]
pub fn context_percent(model: &str, chars: usize) -> Option<f64> {
    Some(context_usage_percent(models::context_window(model)?, chars))
}

fn context_usage_percent(window: u32, chars: usize) -> f64 {
    let est_tokens = chars / 4;
    let pct = (est_tokens as f64 / window as f64) * 100.0;
    pct.clamp(0.0, 999.0)
}

/// Format the known context percentage and window (e.g. `1.4%/205.0k`),
/// or show `?/128.0k` when the model's context window is unknown.
pub fn context_status(model: &str, chars: usize) -> (Option<f64>, String) {
    match models::context_window(model) {
        Some(window) => {
            let pct = context_usage_percent(window, chars);
            (Some(pct), format!("{pct:.1}%/{}", models::fmt_tokens(window)))
        }
        None => (None, format!("?/{}", models::fmt_tokens(DEFAULT_CONTEXT_WINDOW))),
    }
}

/// Default width, in terminal cells, of the context usage bar.
pub const CONTEXT_BAR_CELLS: usize = 6;

/// Split a context-usage bar into its filled and empty halves, so the
/// caller can colour them separately (filled by threshold, empty dim).
///
/// Both glyphs are single-width, so the bar is always exactly `cells`
/// columns — it must not shift the rest of the status line around.
///
/// The fill is honestly rounded rather than floored-to-at-least-one: a
/// 0.1% context shows an empty bar. Forcing a first cell would read as
/// ~8% at the default width, and the exact figure is printed right
/// next to it anyway. Over 100% (possible before an auto-compact
/// fires) saturates rather than overflowing.
pub fn context_bar_parts(pct: f64, cells: usize) -> (String, String) {
    if cells == 0 {
        return (String::new(), String::new());
    }
    let clamped = pct.clamp(0.0, 100.0);
    let filled = ((clamped / 100.0) * cells as f64).round() as usize;
    let filled = filled.min(cells);
    ("█".repeat(filled), "░".repeat(cells - filled))
}

/// Pick a color name (returned as a `&'static str` matching ratatui /
/// ANSI conventions) for a context percentage.
pub fn context_color(pct: f64) -> &'static str {
    if pct >= 90.0 {
        "red"
    } else if pct >= 70.0 {
        "yellow"
    } else {
        "green"
    }
}

#[cfg(test)]
mod tests {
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
        let cache_only = Usage { cache_read_tokens: 42, ..Usage::default() };
        assert_eq!(tokens_summary(&cache_only), "R42");
    }

    #[test]
    fn tokens_summary_includes_cache() {
        let usage = Usage {
            input_tokens: 300,
            output_tokens: 50,
            cache_read_tokens: 200,
            cache_write_tokens: 30,
            cache_sample: Some(crate::event::CacheSample { hits: 200, input: 300 }),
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
        ).unwrap();
        assert!(!tokens_summary(&usage).contains("cache hit"));
        usage.record_cache_sample(Some(crate::event::CacheSample { hits: 0, input: 20 }));
        assert!(tokens_summary(&usage).contains("session cache hit 0.0%"));
        usage.record_cache_sample(Some(crate::event::CacheSample { hits: 20, input: 60 }));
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
        assert_eq!(context_status("unknown-model-xyz", 50_000), (None, "?/128.0k".into()));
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
}
