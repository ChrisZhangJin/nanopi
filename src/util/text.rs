//! Text shortening shared by status lines, logs and tables.

/// At most `max` characters of `s`, ending in `…` when it was cut.
pub fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

/// Runs of whitespace (newlines included) collapsed to single spaces.
pub fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A token count scaled for display: `999`, `1.2k`, `1.2M`.
pub fn fmt_tokens(v: f64) -> String {
    if v >= 1e6 {
        format!("{:.1}M", v / 1e6)
    } else if v >= 1e3 {
        format!("{:.1}k", v / 1e3)
    } else {
        format!("{v:.0}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_counts_chars_not_bytes() {
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(clip("abcd", 3), "abc…");
        assert_eq!(clip("你好世界", 2), "你好…");
        assert_eq!(clip("", 0), "");
        assert_eq!(clip("x", 0), "…");
    }

    #[test]
    fn collapse_ws_joins_with_single_spaces() {
        assert_eq!(collapse_ws("  a \n\tb   c "), "a b c");
        assert_eq!(collapse_ws(" \n "), "");
    }
}
