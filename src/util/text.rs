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
