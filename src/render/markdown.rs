//! Markdown rendering shared by assistant replies and local previews.
//! Complete blocks use CommonMark; fenced code also streams one line at a time.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

fn safe_text(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\t')
        .collect::<String>()
        .replace('\t', "    ")
}

fn flush(lines: &mut Vec<Line<'static>>, spans: &mut Vec<Span<'static>>) {
    if !spans.is_empty() {
        lines.push(Line::from(std::mem::take(spans)));
    }
}

#[derive(Default)]
struct Table {
    rows: Vec<Vec<Vec<Span<'static>>>>,
    row: Vec<Vec<Span<'static>>>,
}

impl Table {
    fn render(self, width: usize) -> Vec<Line<'static>> {
        let columns = self.rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut widths = vec![0; columns];
        for row in &self.rows {
            for (i, cell) in row.iter().enumerate() {
                widths[i] = widths[i].max(Line::from(cell.clone()).width());
            }
        }
        for w in &mut widths { *w = (*w).max(2); }
        let separators = columns.saturating_sub(1) * 3;
        if columns * 2 + separators > width {
            // At very small widths keep each field readable vertically.
            return self.rows.into_iter().flat_map(|row| {
                row.into_iter().flat_map(|cell| {
                    crate::render::layout::wrap_line(&Line::from(cell), width, Style::default())
                        .into_iter().map(|row| Line::from(row.into_iter().map(|(span, _)| span).collect::<Vec<_>>()))
                }).chain(std::iter::once(Line::from("")))
            }).collect();
        }
        let available = width.saturating_sub(separators);
        // Share the available columns, capping large cells first. This keeps
        // short fields compact without letting one long URL dominate a table.
        if widths.iter().sum::<usize>() > available {
            let mut low = 2;
            let mut high = widths.iter().copied().max().unwrap_or(2);
            while low < high {
                let cap = (low + high).div_ceil(2);
                if widths.iter().map(|w| (*w).min(cap)).sum::<usize>() <= available {
                    low = cap;
                } else {
                    high = cap - 1;
                }
            }
            for w in &mut widths { *w = (*w).min(low).max(2); }
        }
        let mut lines = Vec::new();
        for (index, row) in self.rows.into_iter().enumerate() {
            let mut cells = Vec::new();
            for (i, cell) in row.into_iter().enumerate() {
                let cell = Line::from(cell.into_iter().map(|span| {
                    if index == 0 {
                        let style = Style::default()
                            .add_modifier(Modifier::BOLD)
                            .patch(span.style);
                        span.style(style)
                    } else {
                        span
                    }
                }).collect::<Vec<_>>());
                cells.push(crate::render::layout::wrap_line(&cell, widths[i], Style::default()));
            }
            let height = cells.iter().map(Vec::len).max().unwrap_or(1);
            for y in 0..height {
                let mut spans = Vec::new();
                for (i, cell) in cells.iter().enumerate() {
                    if i > 0 { spans.push(Span::raw(" │ ")); }
                    let mut used = 0;
                    if let Some(row) = cell.get(y) {
                        for (span, columns) in row {
                            spans.push(span.clone());
                            used += columns;
                        }
                    }
                    spans.push(Span::raw(" ".repeat(widths[i].saturating_sub(used))));
                }
                lines.push(Line::from(spans));
            }
            if index == 0 {
                lines.push(Line::from(Span::styled(
                    widths
                        .iter()
                        .map(|w| "─".repeat(*w))
                        .collect::<Vec<_>>()
                        .join("─┼─"),
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
        lines
    }
}

fn markdown_options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
}

/// Render Markdown directly to terminal spans: no HTML conversion or browser.
pub fn render_document(text: &str) -> Vec<Line<'static>> {
    render_document_width(text, usize::MAX / 4)
}

/// Retain Markdown structure while allocating table columns for this viewport.
pub(crate) fn render_document_width(text: &str, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut spans = Vec::new();
    let mut styles = vec![Style::default()];
    let mut links = Vec::new();
    let mut lists = Vec::<Option<u64>>::new();
    let mut quote_depth = 0usize;
    let mut image_depth = 0usize;
    let mut table: Option<Table> = None;
    for event in Parser::new_ext(
        text.strip_prefix('\u{feff}').unwrap_or(text),
        markdown_options(),
    ) {
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    flush(&mut lines, &mut spans);
                    let color = match level {
                        HeadingLevel::H1 => Color::Indexed(214),
                        HeadingLevel::H2 => Color::Indexed(220),
                        _ => Color::Indexed(228),
                    };
                    styles.push(Style::default().fg(color).add_modifier(Modifier::BOLD));
                }
                Tag::Strong | Tag::Emphasis | Tag::Strikethrough => {
                    let modifier = match tag {
                        Tag::Strong => Modifier::BOLD,
                        Tag::Emphasis => Modifier::ITALIC,
                        _ => Modifier::CROSSED_OUT,
                    };
                    styles.push(
                        styles
                            .last()
                            .copied()
                            .unwrap_or_default()
                            .add_modifier(modifier),
                    );
                }
                Tag::Link { dest_url, .. } => {
                    links.push(dest_url.into_string());
                    styles.push(
                        styles
                            .last()
                            .copied()
                            .unwrap_or_default()
                            .fg(Color::Indexed(75))
                            .add_modifier(Modifier::UNDERLINED),
                    );
                }
                Tag::Image { dest_url, .. } => {
                    image_depth += 1;
                    spans.push(Span::raw(format!("[image: {}] ", safe_text(&dest_url))));
                }
                Tag::BlockQuote(_) => {
                    flush(&mut lines, &mut spans);
                    quote_depth += 1;
                }
                Tag::CodeBlock(_) => {
                    flush(&mut lines, &mut spans);
                    styles.push(
                        Style::default()
                            .bg(Color::Indexed(236))
                            .fg(Color::Indexed(252)),
                    );
                }
                Tag::List(start) => {
                    flush(&mut lines, &mut spans);
                    lists.push(start);
                }
                Tag::Item => {
                    flush(&mut lines, &mut spans);
                    let indent = "  ".repeat(lists.len().saturating_sub(1));
                    let marker = match lists.last_mut() {
                        Some(Some(next)) => {
                            let value = *next;
                            *next = next.saturating_add(1);
                            format!("{value}. ")
                        }
                        _ => "• ".into(),
                    };
                    spans.push(Span::styled(
                        format!("{indent}{marker}"),
                        Style::default().fg(Color::Indexed(108)),
                    ));
                }
                Tag::Table(_) => {
                    flush(&mut lines, &mut spans);
                    table = Some(Table::default());
                }
                Tag::FootnoteDefinition(name) => {
                    flush(&mut lines, &mut spans);
                    spans.push(Span::raw(format!("[^{name}]: ")));
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Heading(_) | TagEnd::CodeBlock => {
                    flush(&mut lines, &mut spans);
                    styles.pop();
                    lines.push(Line::from(""));
                }
                TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough => {
                    styles.pop();
                }
                TagEnd::Link => {
                    styles.pop();
                    if let Some(url) = links.pop() {
                        spans.push(Span::styled(
                            format!(" ({})", safe_text(&url)),
                            Style::default().fg(Color::DarkGray),
                        ));
                    }
                }
                TagEnd::Image => image_depth = image_depth.saturating_sub(1),
                TagEnd::BlockQuote(_) => {
                    flush(&mut lines, &mut spans);
                    quote_depth = quote_depth.saturating_sub(1);
                }
                TagEnd::List(_) => {
                    flush(&mut lines, &mut spans);
                    lists.pop();
                }
                TagEnd::Item | TagEnd::FootnoteDefinition => flush(&mut lines, &mut spans),
                TagEnd::TableCell => {
                    if let Some(table) = &mut table {
                        table.row.push(std::mem::take(&mut spans));
                    }
                }
                TagEnd::TableHead | TagEnd::TableRow => {
                    if let Some(table) = &mut table {
                        table.rows.push(std::mem::take(&mut table.row));
                    }
                }
                TagEnd::Table => {
                    if let Some(table) = table.take() {
                        lines.extend(table.render(width.max(1)));
                    }
                    lines.push(Line::from(""));
                }
                TagEnd::Paragraph => {
                    flush(&mut lines, &mut spans);
                    if quote_depth == 0 && lists.is_empty() {
                        lines.push(Line::from(""));
                    }
                }
                _ => {}
            },
            Event::Text(text)
            | Event::Html(text)
            | Event::InlineHtml(text)
            | Event::InlineMath(text)
            | Event::DisplayMath(text) => {
                if image_depth > 0 {
                    continue;
                }
                for (i, piece) in text.split('\n').enumerate() {
                    if i > 0 {
                        // A trailing code newline terminates a row, including empty rows.
                        lines.push(Line::from(std::mem::take(&mut spans)));
                    }
                    if spans.is_empty() && quote_depth > 0 && !piece.is_empty() {
                        spans.push(Span::styled(
                            "▏ ".repeat(quote_depth),
                            Style::default().fg(Color::DarkGray),
                        ));
                    }
                    let piece = safe_text(piece);
                    if !piece.is_empty() {
                        spans.push(Span::styled(
                            piece,
                            styles.last().copied().unwrap_or_default(),
                        ));
                    }
                }
            }
            Event::Code(code) => spans.push(Span::styled(
                safe_text(&code),
                styles
                    .last()
                    .copied()
                    .unwrap_or_default()
                    .bg(Color::Indexed(236))
                    .fg(Color::Indexed(228)),
            )),
            Event::SoftBreak => spans.push(Span::raw(" ")),
            Event::HardBreak => {
                lines.push(Line::from(std::mem::take(&mut spans)));
            }
            Event::Rule => {
                flush(&mut lines, &mut spans);
                lines.push(Line::from(Span::styled(
                    "────────────────────────────────",
                    Style::default().fg(Color::DarkGray),
                )));
            }
            Event::TaskListMarker(checked) => spans.push(Span::styled(
                if checked { "☑ " } else { "☐ " },
                Style::default().fg(Color::Indexed(108)),
            )),
            Event::FootnoteReference(name) => spans.push(Span::raw(format!("[^{name}]"))),
        }
    }
    flush(&mut lines, &mut spans);
    while lines.last().is_some_and(|line| line.spans.is_empty()) {
        lines.pop();
    }
    lines
}

/// Render assistant replies through the same CommonMark pipeline as documents.
/// Keep the unfinished block until its structure is known (notably table
/// headers, setext headings and multiline emphasis); emit completed blocks
/// during the response. Top-level fenced code streams one line at a time.
#[derive(Default)]
pub struct StreamState {
    pending: String,
    fence: Option<CodeFence>,
}

/// A completed logical block. Keeping the source lets a resized viewport
/// recalculate Markdown layout instead of replaying old physical rows.
#[derive(Clone, Debug)]
pub(crate) enum Block {
    Markdown(String),
    Line(Line<'static>),
}

impl Block {
    pub(crate) fn render(&self, width: usize) -> Vec<Line<'static>> {
        match self {
            Self::Markdown(text) => render_document_width(text, width),
            Self::Line(line) => vec![line.clone()],
        }
    }
}

struct CodeFence {
    marker: char,
    length: usize,
    indent: usize,
}

impl StreamState {
    pub fn push_line(&mut self, line: &str) -> Vec<Line<'static>> {
        self.push_line_blocks(line).iter().flat_map(|b| b.render(usize::MAX / 4)).collect()
    }

    pub(crate) fn push_line_blocks(&mut self, line: &str) -> Vec<Block> {
        let line = line.trim_end_matches('\r');
        if let Some(fence) = &self.fence {
            let trimmed = line.trim_start_matches(' ');
            let indent = line.len() - trimmed.len();
            let length = trimmed.chars().take_while(|c| *c == fence.marker).count();
            if indent <= 3 && length >= fence.length && trimmed[length..].trim().is_empty() {
                self.fence = None;
                return vec![Block::Line(Line::from(""))];
            }
            let strip = line
                .chars()
                .take_while(|c| *c == ' ')
                .count()
                .min(fence.indent);
            return vec![Block::Line(Line::from(Span::styled(
                safe_text(&line[strip..]),
                Style::default()
                    .bg(Color::Indexed(236))
                    .fg(Color::Indexed(252)),
            )))];
        }

        self.pending.push_str(line);
        self.pending.push('\n');
        let mut depth = 0usize;
        let mut last_start = 0;
        let mut ready = false;
        let mut fenced = false;
        for (event, range) in Parser::new_ext(&self.pending, markdown_options()).into_offset_iter()
        {
            match event {
                Event::Start(tag) => {
                    if depth == 0 {
                        last_start = self.pending[..range.start].rfind('\n').map_or(0, |i| i + 1);
                        ready = matches!(tag, Tag::Heading { .. })
                            || (line.trim().is_empty()
                                && matches!(tag, Tag::Paragraph | Tag::Table(_)));
                        fenced = matches!(tag, Tag::CodeBlock(CodeBlockKind::Fenced(_)));
                    }
                    depth += 1;
                }
                Event::End(_) => depth = depth.saturating_sub(1),
                Event::Rule if depth == 0 => {
                    last_start = self.pending[..range.start].rfind('\n').map_or(0, |i| i + 1);
                    ready = true;
                    fenced = false;
                }
                _ => {}
            }
        }

        if fenced {
            // The parser has identified a top-level opener, so fenced code
            // inside a list/quote cannot accidentally change this state.
            let opener = self.pending[last_start..].trim_end_matches('\n');
            let trimmed = opener.trim_start_matches(' ');
            let marker = trimmed.chars().next().expect("a parsed fence has a marker");
            self.fence = Some(CodeFence {
                marker,
                length: trimmed.chars().take_while(|c| *c == marker).count(),
                indent: opener.len() - trimmed.len(),
            });
            let lines = vec![Block::Markdown(self.pending[..last_start].to_string())];
            self.pending.clear();
            return lines;
        }
        if ready {
            return self.finish_blocks();
        }
        if last_start > 0 {
            let lines = vec![Block::Markdown(self.pending[..last_start].to_string())];
            self.pending.drain(..last_start);
            return lines;
        }
        Vec::new()
    }

    /// Complete a reply before a tool call, error, cancellation or stream end.
    /// Draining makes repeated completion safe and prevents fence leakage.
    pub fn finish(&mut self) -> Vec<Line<'static>> {
        self.finish_blocks().iter().flat_map(|b| b.render(usize::MAX / 4)).collect()
    }

    pub(crate) fn finish_blocks(&mut self) -> Vec<Block> {
        self.fence = None;
        if self.pending.is_empty() { Vec::new() } else {
            vec![Block::Markdown(std::mem::take(&mut self.pending))]
        }
    }
}

#[derive(Debug, Default)]
pub struct MdState {
    /// True when we're inside a ``` fenced block. Every line rendered
    /// while true gets the code-block bg style, no inline parsing.
    pub in_code: bool,
}

/// Convert one line of markdown to a Vec<Span>. Mutates `state` when
/// the line is a fence delimiter.
pub fn render_line<'a>(line: &'a str, state: &mut MdState) -> Vec<Span<'a>> {
    // Fenced code block toggle.
    let trimmed_start = line.trim_start();
    if trimmed_start.starts_with("```") {
        state.in_code = !state.in_code;
        // Render the fence line as dim (it's a delimiter).
        return vec![Span::styled(
            line.to_string(),
            Style::default().fg(Color::DarkGray),
        )];
    }
    if state.in_code {
        return vec![Span::styled(
            line.to_string(),
            Style::default()
                .bg(Color::Indexed(236))
                .fg(Color::Indexed(252)),
        )];
    }

    // Headings.
    if let Some(rest) = trimmed_start.strip_prefix("# ") {
        return vec![Span::styled(
            format!("# {rest}"),
            Style::default()
                .fg(Color::Indexed(214))
                .add_modifier(Modifier::BOLD),
        )];
    }
    if let Some(rest) = trimmed_start.strip_prefix("## ") {
        return vec![Span::styled(
            format!("## {rest}"),
            Style::default()
                .fg(Color::Indexed(220))
                .add_modifier(Modifier::BOLD),
        )];
    }
    if let Some(rest) = trimmed_start.strip_prefix("### ") {
        return vec![Span::styled(
            format!("### {rest}"),
            Style::default()
                .fg(Color::Indexed(228))
                .add_modifier(Modifier::BOLD),
        )];
    }

    // Blockquotes → dim gutter bar + slightly-dimmed text.
    //
    // Deliberately NOT `DarkGray + ITALIC`: that is what the TUI uses
    // for the model's *thinking* stream, and a reply that quotes
    // something was rendering identically to the model muttering to
    // itself. These models quote tool output constantly, so the
    // collision fired on most turns — see the `> Hello, elon musk!`
    // case, where the reply and the reasoning above it were the same
    // grey italic.
    //
    // The gutter carries the "this is quoted" signal instead, which
    // is both what other renderers do and cheaper than spending
    // another color: 250 is legible enough to still read as speech,
    // where DarkGray reads as an aside.
    if let Some(rest) = trimmed_start
        .strip_prefix("> ")
        .or_else(|| (trimmed_start == ">").then_some(""))
    {
        return vec![
            Span::styled("▏ ", Style::default().fg(Color::DarkGray)),
            Span::styled(rest.to_string(), Style::default().fg(Color::Indexed(250))),
        ];
    }

    // List item marker — dim the `-` / `*` / `1.`, then parse the rest
    // as inline.
    let (marker, body) = split_list_marker(line);
    let mut out: Vec<Span> = Vec::new();
    if !marker.is_empty() {
        out.push(Span::styled(
            marker.to_string(),
            Style::default().fg(Color::Indexed(108)),
        ));
        out.extend(render_inline(body));
    } else {
        out.extend(render_inline(line));
    }
    out
}

/// If the line starts with `  - ` / `- ` / `* ` / `+ ` or `<digits>.` +
/// space, return (marker_prefix, rest). Otherwise ("", line).
fn split_list_marker(s: &str) -> (&str, &str) {
    let after_indent = s.trim_start_matches(|c: char| c == ' ' || c == '\t');
    let indent_len = s.len() - after_indent.len();

    // Bullet: -, *, + followed by a space
    for bullet in ["- ", "* ", "+ "] {
        if after_indent.starts_with(bullet) {
            let end = indent_len + bullet.len();
            return (&s[..end], &s[end..]);
        }
    }
    // Numbered: <digits>. or <digits>) then space
    let mut chars = after_indent.chars();
    let mut n = 0usize;
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            n += 1;
        } else if (c == '.' || c == ')') && n > 0 {
            // must be followed by a space
            if let Some(next) = chars.next() {
                if next == ' ' {
                    let end = indent_len + n + 2; // digits + '. ' or ') '
                    return (&s[..end], &s[end..]);
                }
            }
            break;
        } else {
            break;
        }
    }
    ("", s)
}

/// Inline markdown: **bold**, *italic*, `code`, [label](url).
/// Non-recursive — bold spans can't contain italics etc. Good enough
/// for typical assistant output.
fn render_inline(s: &str) -> Vec<Span<'_>> {
    let mut out: Vec<Span> = Vec::new();
    let mut i = 0;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        // Try inline code `code`
        if bytes[i] == b'`' {
            if let Some(end_rel) = s[i + 1..].find('`') {
                let end = i + 1 + end_rel;
                out.push(Span::styled(
                    s[i + 1..end].to_string(),
                    Style::default()
                        .bg(Color::Indexed(236))
                        .fg(Color::Indexed(228)),
                ));
                i = end + 1;
                continue;
            }
        }
        // Bold **text**
        if i + 1 < bytes.len() && &bytes[i..i + 2] == b"**" {
            if let Some(end_rel) = s[i + 2..].find("**") {
                let end = i + 2 + end_rel;
                out.push(Span::styled(
                    s[i + 2..end].to_string(),
                    Style::default().add_modifier(Modifier::BOLD),
                ));
                i = end + 2;
                continue;
            }
        }
        // Italic *text* or _text_ (single delim, one char each side)
        if bytes[i] == b'*' || bytes[i] == b'_' {
            let delim = bytes[i] as char;
            // Not part of **
            let is_bold_start = bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'*';
            if !is_bold_start {
                if let Some(end_rel) = s[i + 1..].find(delim) {
                    let end = i + 1 + end_rel;
                    // Content should not be empty
                    if end > i + 1 {
                        out.push(Span::styled(
                            s[i + 1..end].to_string(),
                            Style::default().add_modifier(Modifier::ITALIC),
                        ));
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        // Link [label](url)
        if bytes[i] == b'[' {
            if let Some(close_rel) = s[i + 1..].find(']') {
                let close = i + 1 + close_rel;
                if close + 1 < bytes.len() && bytes[close + 1] == b'(' {
                    if let Some(rparen_rel) = s[close + 2..].find(')') {
                        let rparen = close + 2 + rparen_rel;
                        out.push(Span::styled(
                            s[i + 1..close].to_string(),
                            Style::default()
                                .fg(Color::Indexed(75))
                                .add_modifier(Modifier::UNDERLINED),
                        ));
                        out.push(Span::styled(
                            format!(" ({})", &s[close + 2..rparen]),
                            Style::default().fg(Color::DarkGray),
                        ));
                        i = rparen + 1;
                        continue;
                    }
                }
            }
        }
        // Plain text run — advance until next markdown char.
        let start = i;
        while i < bytes.len()
            && bytes[i] != b'`'
            && bytes[i] != b'*'
            && bytes[i] != b'_'
            && bytes[i] != b'['
        {
            i += 1;
        }
        if i > start {
            out.push(Span::raw(s[start..i].to_string()));
        } else {
            // No markdown match; consume one char to avoid infinite loop.
            let ch = s[i..].chars().next().unwrap();
            let end = i + ch.len_utf8();
            out.push(Span::raw(s[i..end].to_string()));
            i = end;
        }
    }
    if out.is_empty() {
        out.push(Span::raw(""));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn concat_content(spans: &[Span]) -> String {
        spans
            .iter()
            .map(|s| s.content.to_string())
            .collect::<Vec<_>>()
            .join("")
    }

    #[test]
    fn heading_h1() {
        let mut st = MdState::default();
        let s = render_line("# Hello", &mut st);
        assert_eq!(s.len(), 1);
        assert!(s[0].style.add_modifier.contains(Modifier::BOLD));
        assert!(concat_content(&s).contains("Hello"));
    }

    /// A blockquote must not look like the thinking stream.
    ///
    /// The TUI renders thinking as `DarkGray + ITALIC`
    /// (`flush_thinking_buf`). Blockquotes used the same pair, so a
    /// reply quoting its tool output was indistinguishable from the
    /// model's reasoning. Asserting the *absence* of that exact
    /// combination is the point of the test — any future restyling
    /// that drifts back into it fails here.
    #[test]
    fn blockquote_is_not_styled_like_thinking() {
        let mut st = MdState::default();
        let s = render_line("> Hello, elon musk! — from my-plugin", &mut st);
        let body = s.last().expect("a body span");
        assert!(
            !body.style.add_modifier.contains(Modifier::ITALIC),
            "quoted text is italic again — that is the thinking style"
        );
        assert_ne!(
            body.style.fg,
            Some(Color::DarkGray),
            "quoted text is DarkGray again — that is the thinking color"
        );
        // The gutter replaces the raw `>`; the text itself survives.
        let rendered = concat_content(&s);
        assert!(rendered.starts_with('▏'), "no gutter: {rendered:?}");
        assert!(rendered.contains("Hello, elon musk!"), "{rendered:?}");
        assert!(!rendered.contains('>'), "raw marker left in: {rendered:?}");
    }

    /// A bare `>` is a blank quote line in markdown, and models emit
    /// it between quoted paragraphs. It must keep the gutter rather
    /// than falling through to inline parsing as literal text.
    #[test]
    fn a_bare_gt_is_still_a_quote_line() {
        let mut st = MdState::default();
        let s = render_line(">", &mut st);
        assert_eq!(concat_content(&s).trim_end(), "▏");
    }

    #[test]
    fn inline_bold_and_code() {
        let mut st = MdState::default();
        let s = render_line("run **npm test** to see `errors`", &mut st);
        // bold + code + others
        let has_bold = s
            .iter()
            .any(|sp| sp.style.add_modifier.contains(Modifier::BOLD));
        assert!(has_bold);
        assert!(concat_content(&s).contains("npm test"));
        assert!(concat_content(&s).contains("errors"));
    }

    #[test]
    fn italic_asterisk() {
        let mut st = MdState::default();
        let s = render_line("this is *very* important", &mut st);
        assert!(s
            .iter()
            .any(|sp| sp.style.add_modifier.contains(Modifier::ITALIC)));
    }

    #[test]
    fn list_marker_dashes() {
        let mut st = MdState::default();
        let s = render_line("- first item", &mut st);
        // The `- ` marker should be its own span, dim
        assert!(s.len() >= 2);
        assert!(concat_content(&s).contains("first item"));
    }

    #[test]
    fn numbered_list() {
        let mut st = MdState::default();
        let s = render_line("1. hi", &mut st);
        assert!(s.len() >= 2);
        assert!(concat_content(&s).starts_with("1. "));
    }

    #[test]
    fn fenced_code_toggles() {
        let mut st = MdState::default();
        let _ = render_line("```rust", &mut st);
        assert!(st.in_code);
        let s = render_line("fn main() {}", &mut st);
        // Inside code, no markdown parsing — just one span with code bg
        assert_eq!(s.len(), 1);
        let _ = render_line("```", &mut st);
        assert!(!st.in_code);
    }

    #[test]
    fn link_extracts_label_and_url() {
        let mut st = MdState::default();
        let s = render_line("see [docs](https://example.com) for more", &mut st);
        assert!(concat_content(&s).contains("docs"));
        assert!(concat_content(&s).contains("https://example.com"));
    }

    #[test]
    fn plain_text_passthrough() {
        let mut st = MdState::default();
        let s = render_line("just plain text", &mut st);
        assert_eq!(concat_content(&s), "just plain text");
    }

    #[test]
    fn complete_markdown_keeps_code_tables_nested_styles_and_images_readable() {
        let lines = render_document(
            "# Title\n\n| Key | Value |\n| --- | --- |\n| **bold** | `code` |\n\n```rust\nlet x = 1;\n\n```\n\n![logo](logo.png)\n",
        );
        let text = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Title"), "{text}");
        assert!(text.contains("Key  │ Value"), "{text}");
        assert!(text.contains("bold"), "{text}");
        assert!(text.contains("let x = 1;"), "{text}");
        assert!(text.contains("[image: logo.png]"), "{text}");
        assert!(
            !text.contains("logo.png logo"),
            "image alt text was duplicated: {text}"
        );
        assert!(lines.iter().any(|line| line.spans.iter().any(|span| {
            span.style.bg == Some(Color::Indexed(236)) && span.content.contains("let x")
        })));
    }

    #[test]
    fn table_reallocates_columns_without_losing_cell_contents() {
        let left = "中文列内容".repeat(8);
        let right = "long_url_segment_".repeat(8);
        let markdown = format!("| Name | Details |\n| --- | --- |\n| **{left}** | `{right}` |\n");
        for width in [1, 4, 12, 24, 40, 80, 200] {
            let lines = render_document_width(&markdown, width);
            assert!(lines.iter().all(|line| line.width() <= width), "table exceeds {width} columns");
            // In table mode each source column can be reconstructed by
            // reading its wrapped cell vertically, independently of others.
            if width >= 7 {
                let mut cells = [String::new(), String::new()];
                for line in lines.iter().skip_while(|line| !line.to_string().contains('┼')).skip(1) {
                    for (i, part) in line.to_string().split('│').enumerate() {
                        if i < 2 { cells[i].push_str(part.trim()); }
                    }
                }
                assert_eq!(cells, [left.clone(), right.clone()], "width {width}");
            }
        }
        let wide = render_document_width(&markdown, 200);
        let narrow = render_document_width(&markdown, 24);
        assert!(narrow.len() > wide.len());
        assert_eq!(render_document_width(&markdown, 200), wide);
    }

    #[test]
    fn completed_stream_blocks_keep_markdown_for_later_reflow() {
        let mut stream = StreamState::default();
        let source = "| Name | Status |\n| --- | --- |\n| very_long_unbroken_column_value | done |\n";
        let mut blocks = Vec::new();
        for line in source.lines() { blocks.extend(stream.push_line_blocks(line)); }
        blocks.extend(stream.finish_blocks());
        assert!(blocks.iter().any(|b| matches!(b, Block::Markdown(text) if text.contains("very_long_unbroken_column_value"))));
        let render = |width| blocks.iter().flat_map(|b| b.render(width)).collect::<Vec<_>>();
        assert!(render(15).len() > render(80).len());
        assert_eq!(render(80), render_document_width(source, 80));
    }

    #[test]
    fn streamed_markdown_renders_blocks_before_the_response_finishes() {
        let mut stream = StreamState::default();
        let heading = stream.push_line("# Heading");
        assert_eq!(heading[0].to_string(), "Heading");
        assert!(heading[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        assert!(stream.push_line("**bold *nested").is_empty());
        assert!(stream.push_line("style***").is_empty());
        let paragraph = stream.push_line("");
        assert_eq!(paragraph[0].to_string(), "bold nested style");
        assert!(paragraph[0].spans.iter().any(|span| {
            span.content.contains("nested")
                && span
                    .style
                    .add_modifier
                    .contains(Modifier::BOLD | Modifier::ITALIC)
        }));
        assert!(
            stream.finish().is_empty(),
            "already rendered blocks must not repeat"
        );
    }

    #[test]
    fn streamed_table_uses_the_document_renderer_without_a_command() {
        let mut stream = StreamState::default();
        let markdown = "| Name | State |\n| --- | --- |\n| 中文 | **done** |\n";
        for line in markdown.lines() {
            assert!(
                stream.push_line(line).is_empty(),
                "wait for the complete table"
            );
        }
        assert_eq!(stream.push_line(""), render_document(markdown));
        assert!(stream.finish().is_empty());
    }

    #[test]
    fn streamed_lists_keep_numbering_and_tasks_across_blank_lines() {
        let mut stream = StreamState::default();
        let markdown = "3. **third**\n\n4. fourth\n\n- [x] done\n- [ ] pending\n";
        let mut lines = Vec::new();
        for line in markdown.lines() {
            lines.extend(stream.push_line(line));
        }
        lines.extend(stream.finish());
        assert_eq!(lines, render_document(markdown));
        let text = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("3. third"), "{text}");
        assert!(text.contains("4. fourth"), "{text}");
        assert!(text.contains("☑ done"), "{text}");
        assert!(text.contains("☐ pending"), "{text}");
    }

    #[test]
    fn streamed_code_keeps_shorter_fences_literal_and_resets_at_message_boundaries() {
        let mut stream = StreamState::default();
        assert!(stream.push_line("  ````rust").is_empty());
        for (source, expected) in [("  let x = 1;", "let x = 1;"), ("```", "```"), ("", "")] {
            let lines = stream.push_line(source);
            assert_eq!(lines[0].to_string(), expected);
            assert_eq!(lines[0].spans[0].style.bg, Some(Color::Indexed(236)));
        }
        stream.push_line("  ````");
        let heading = stream.push_line("# After code");
        assert_eq!(heading[0].to_string(), "After code");
        assert!(heading[0].spans[0].style.bg.is_none());

        stream.push_line("~~~text");
        stream.push_line("literal **text**");
        assert!(stream.finish().is_empty());
        let next = stream.push_line("## New message");
        assert_eq!(next[0].to_string(), "New message");
        assert!(next[0].spans[0].style.bg.is_none());
    }

    #[test]
    fn streamed_setext_heading_and_final_table_flush_once() {
        let mut stream = StreamState::default();
        assert!(stream.push_line("Title").is_empty());
        let heading = stream.push_line("=====");
        assert_eq!(heading[0].to_string(), "Title");
        assert!(heading[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        stream.push_line("| Key | Value |");
        stream.push_line("| --- | --- |");
        stream.push_line("| a | b |");
        let tail = stream.finish();
        assert!(tail[0].to_string().contains('│'));
        assert!(stream.finish().is_empty());
    }
}
