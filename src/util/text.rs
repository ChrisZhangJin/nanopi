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

/// The largest index `<= max` that is a UTF-8 char boundary of `s`
/// (`s.len()` when `max` is past the end). Safe to slice or truncate at;
/// 0 when `max` falls inside the first character.
pub fn floor_char_boundary(s: &str, max: usize) -> usize {
    if max >= s.len() {
        return s.len();
    }
    let mut cut = max;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    cut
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
mod tests;
