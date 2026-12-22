use super::*;

/// Glyph table (D-03). `Interrupted`/`waiting-for-permission` has no
/// dedicated glyph since the current revision never prompts.
pub fn glyph_for(state: AgentState) -> &'static str {
    match state {
        AgentState::Running => "●",
        AgentState::Queued => "◐",
        AgentState::Completed => "✓",
        AgentState::Failed => "✗",
        AgentState::Stopped => "■",
        AgentState::LimitReached => "⏱",
        AgentState::Interrupted => "?",
    }
}

/// Strip control characters from model-influenced text before it ever
/// reaches layout (T-05-01): escape sequences in brief/report/transcript
/// text must not reach the terminal.
///
/// Uses the same per-character rule as `clean_line`: every control char
/// (C0, C1, DEL) and the invisible format chars that reorder or hide text
/// (bidi overrides/isolates, zero-width chars, BOM) are dropped, and a tab
/// becomes one space. Line/paragraph separators are dropped too, so the
/// result is always one line. Ordinary text, including its spacing, is
/// left untouched.
pub(crate) fn sanitize(s: &str) -> String {
    s.chars()
        .filter_map(|c| match c {
            '\t' => Some(' '),
            '\u{2028}' | '\u{2029}' => None,
            c if unsafe_display_char(c) => None,
            c => Some(c),
        })
        .collect()
}

/// Characters that must never reach the terminal: controls (Cc) and the
/// Cf chars that can visually reorder or hide text (Trojan Source).
pub(super) fn unsafe_display_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

/// Width-aware truncation (CJK-safe) using display columns, not chars.
pub(crate) fn truncate_to_width(s: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > width {
            break;
        }
        used += w;
        out.push(ch);
    }
    out
}

pub(crate) fn display_width(s: &str) -> usize {
    use unicode_width::UnicodeWidthChar;
    s.chars()
        .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
        .sum()
}

/// `s` clipped to `width` display columns, ending in `…` when it was cut
/// (the ellipsis counts toward `width`; `""` when `width` is 0).
pub(crate) fn clip_ellipsis(s: &str, width: usize) -> String {
    if display_width(s) <= width {
        return s.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = truncate_to_width(s, width - 1);
    out.push('…');
    out
}

/// Display-safe one-line text: drops escape sequences (CSI/OSC/other ESC
/// forms), every control char (C0, C1, DEL), bidi overrides and zero-width
/// format chars, collapses whitespace, and keeps only the first non-blank
/// line (with ` …` when more lines followed). Nothing left can move the
/// cursor or restyle the terminal.
pub(crate) fn display_safe(s: &str) -> String {
    let mut lines = s
        .split([
            '\n', '\r', '\u{2028}', '\u{2029}', '\u{0b}', '\u{0c}', '\u{85}',
        ])
        .map(clean_line)
        .filter(|l| !l.is_empty());
    let first = lines.next().unwrap_or_default();
    if lines.next().is_some() {
        format!("{first} …")
    } else {
        first
    }
}

pub(super) fn clean_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' || c == '\u{9b}' || c == '\u{9d}' {
            let kind = if c == '\u{9b}' {
                Some('[')
            } else if c == '\u{9d}' {
                Some(']')
            } else {
                chars.next()
            };
            match kind {
                // CSI: parameters/intermediates up to a final byte 0x40..=0x7e.
                Some('[') => {
                    for n in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&n) {
                            break;
                        }
                    }
                }
                // OSC/DCS/PM/APC/SOS: up to BEL or ST (ESC \).
                Some(']' | 'P' | '^' | '_' | 'X') => {
                    while let Some(n) = chars.next() {
                        if n == '\u{07}' || n == '\u{9c}' {
                            break;
                        }
                        if n == '\u{1b}' {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if c == '\t' {
            out.push(' ');
            continue;
        }
        if unsafe_display_char(c) {
            continue;
        }
        out.push(c);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}
