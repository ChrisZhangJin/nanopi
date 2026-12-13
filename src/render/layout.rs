//! Display-column layout shared by terminal scrollback and the agent panel.

use ratatui::style::Style;
use ratatui::text::{Line, Span};

/// Wrap `line` to `width` display columns, grapheme by grapheme.
///
/// - Graphemes are segmented over the whole line, so a combined character
///   (ZWJ emoji, base + combining mark) is never split at a span boundary.
///   A grapheme spanning styles uses its first character's style: terminals
///   cannot style only part of a combined character.
/// - Tabs expand to four spaces, `\n` starts a new row, other control
///   characters are dropped. Zero-width characters stay attached to the
///   previous cell (a leading one gets a visible `◌` base).
/// - Wide characters (CJK) count by display width. Breaks prefer the last
///   space; the space at the break point is dropped so continuation rows do
///   not start with a blank column. Long unbroken text wraps mid-word.
/// - A grapheme wider than `width` (e.g. CJK on a one-column terminal) is
///   shown as visible `\u{..}` escapes, one column per row, instead of being
///   replaced or clipped.
pub(crate) fn wrap_line(
    line: &Line<'_>,
    width: usize,
    base: Style,
) -> Vec<Vec<(Span<'static>, usize)>> {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    let width = width.max(1);
    let mut text = String::new();
    // (end byte offset in `text`, style) per span.
    let mut styles = Vec::new();
    for span in &line.spans {
        for ch in span.content.chars() {
            match ch {
                '\t' => text.push_str("    "),
                '\n' => text.push('\n'),
                ch if !ch.is_control() => text.push(ch),
                _ => {}
            }
        }
        styles.push((text.len(), base.patch(line.style).patch(span.style)));
    }
    let mut rows = Vec::new();
    let mut row = Vec::<(Span<'static>, usize)>::new();
    let mut used = 0;
    let mut style_index = 0;
    for (offset, symbol) in text.grapheme_indices(true) {
        while styles[style_index].0 <= offset {
            style_index += 1;
        }
        let style = styles[style_index].1;
        if symbol == "\n" {
            rows.push(std::mem::take(&mut row));
            used = 0;
            continue;
        }
        let mut columns = symbol.width();
        let mut glyph = Span::styled(symbol.to_string(), style);
        if columns > width {
            // A terminal cell cannot display this grapheme at the current
            // width. Preserve its code points in visible ASCII across rows.
            if !row.is_empty() {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            for ch in symbol.chars() {
                for escaped in format!("\\u{{{:x}}}", ch as u32).chars() {
                    rows.push(vec![(Span::styled(escaped.to_string(), style), 1)]);
                }
            }
            continue;
        }
        if columns == 0 {
            // Keep format/combining characters instead of silently dropping
            // them. A leading combining mark needs a visible base cell.
            if let Some((last, _)) = row.last_mut() {
                last.content.to_mut().push_str(symbol);
                continue;
            }
            glyph.content = format!("◌{symbol}").into();
            columns = glyph.content.width();
        }
        if !row.is_empty() && used + columns > width {
            if symbol == " " && row.iter().any(|(g, _)| g.content != " ") {
                // Break here; the space itself is the break point.
                rows.push(std::mem::take(&mut row));
                used = 0;
                continue;
            }
            let split = row.iter().rposition(|(g, _)| g.content == " ");
            if let Some(i) = split.filter(|&i| row[..i].iter().any(|(g, _)| g.content != " ")) {
                let tail = row.split_off(i + 1);
                row.pop(); // the break-point space
                rows.push(std::mem::replace(&mut row, tail));
                used = row.iter().map(|(_, w)| w).sum();
            }
            if !row.is_empty() && used + columns > width {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
        }
        row.push((glyph, columns));
        used += columns;
    }
    if !row.is_empty() || rows.is_empty() {
        rows.push(row);
    }
    rows
}
