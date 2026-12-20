use crate::mode::tui::*;

/// Draw the 1-row activity strip between palette and input box.
/// - tool running → blue `$ cmd  Elapsed X.Xs` (matches PI's blue bar
///   in img/PI_work_status.jpg)
/// - thinking → `✻ thinking · NNs · <ticker>` — a single-line scroll
///   of the recent thinking stream, gone the moment thinking ends
/// - waiting on the model's first token → `⣷ thinking (X.Xs)` dim
/// - idle → blank row
///
/// The `Queued` area is drawn above this strip by `draw_dock`.
pub(in crate::mode::tui) fn draw_status_strip(buf: &mut Buffer, area: Rect, app: &App) {
    draw_status_strip_body(buf, area, app);
    draw_jobs_badge(buf, area, app);
}

/// The right-aligned badges on the strip row: `◉ watch …` (watch
/// sidecar, design §8.2) then `⚙ N jobs` (design §5.5). They only take
/// columns the strip left blank: a long command line, a notice or a
/// narrow terminal simply leaves them out.
fn draw_jobs_badge(buf: &mut Buffer, area: Rect, app: &App) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let now = std::time::Instant::now();
    let spans = badge_spans(app, now);
    let width: usize = spans
        .iter()
        .map(|(t, _)| unicode_width::UnicodeWidthStr::width(t.as_str()))
        .sum();
    if width == 0 || width + 2 > area.width as usize {
        return;
    }
    // Columns to the right of the last drawn character are free.
    let mut used_to = area.x;
    for x in area.x..area.x + area.width {
        if buf.cell((x, area.y)).is_some_and(|c| c.symbol() != " ") {
            used_to = x + 1;
        }
    }
    let start = area.x + area.width - width as u16;
    if start < used_to + 2 {
        return;
    }
    let mut x = start;
    for (text, style) in spans {
        let bg = buf.cell((x, area.y)).map(|c| c.bg);
        let style = match bg {
            Some(bg) if bg != Color::Reset => style.bg(bg),
            _ => style,
        };
        let (nx, _) = buf.set_stringn(x, area.y, &text, (area.x + area.width - x) as usize, style);
        x = nx;
    }
}

/// Watch badge (when any) followed by the jobs badge (when any).
pub(in crate::mode::tui) fn badge_spans(
    app: &App,
    now: std::time::Instant,
) -> Vec<(String, Style)> {
    let mut out = Vec::new();
    if let Some((text, warn)) = &app.watch_badge {
        let style = if *warn {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default().fg(Color::Indexed(180))
        };
        out.push((text.clone(), style));
    }
    let jobs = app.jobs_indicator.spans(now);
    if !out.is_empty() && !jobs.is_empty() {
        out.push(("  ".to_string(), Style::default()));
    }
    out.extend(jobs);
    out
}

/// The strip's saved-draft notice: the newest draft's one-line prefix
/// between quotes, then the two keys — `Unsent prompt saved: "binary
/// updated. 指导我…" · Alt+R restore · Alt+D discard`. Newlines collapse
/// to spaces; the prefix is cut by display width so the row never
/// exceeds `width`, with the key hints kept whole when the draft is
/// long. Several drafts pending are counted after `saved`.
pub(in crate::mode::tui) fn unsent_prompt_hint(
    drafts: &std::collections::VecDeque<String>,
    width: usize,
) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    const KEYS: &str = " · Alt+R restore · Alt+D discard";
    if drafts.is_empty() || width == 0 {
        return String::new();
    }
    let saved = match drafts.len() {
        1 => "Unsent prompt saved".to_string(),
        n => format!("Unsent prompt saved ({n})"),
    };
    let head = format!("{saved}: \"");
    let keys_w = UnicodeWidthStr::width(KEYS);
    // Reserve the keys, the closing quote and one cell of margin so a
    // full-width tail never pushes the row past `width`.
    let budget = width
        .saturating_sub(keys_w + 3)
        .saturating_sub(UnicodeWidthStr::width(head.as_str()));
    let collapsed: String = drafts
        .back()
        .map(|d| {
            d.chars()
                .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
                .collect()
        })
        .unwrap_or_default();
    // Cut by display columns (CJK-safe), stopping on the last char that
    // fits whole.
    let mut used = 0usize;
    let mut cut = 0usize;
    for (i, ch) in collapsed.char_indices() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > budget {
            break;
        }
        used += w;
        cut = i + ch.len_utf8();
    }
    let mut prefix = collapsed[..cut].trim_end().to_string();
    let ellipsised = cut < collapsed.len();
    if ellipsised || UnicodeWidthStr::width(prefix.as_str()) >= budget {
        prefix.push('…');
    }
    format!("{head}{prefix}\"{KEYS}")
}

fn draw_status_strip_body(buf: &mut Buffer, area: Rect, app: &App) {
    const BRAILLE: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let frame = ((std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
        / 120) as usize)
        % BRAILLE.len();

    // Tool running has priority.
    // Oldest in-flight call: with a parallel batch the strip can only
    // show one, and the one that has been running longest is the one
    // the elapsed clock actually belongs to. A background `agent`
    // dispatch returns at once and shows nothing of its own; a
    // foreground one only waits on workers and says so.
    let shown = app
        .pending_tool_calls
        .iter()
        .find(|(_, b)| b.wait != BarWait::Quiet);
    if let (Some(started), Some((_, bar))) = (app.tool_started_at, shown) {
        let elapsed = started.elapsed().as_secs_f64();
        if let BarWait::Workers(who) = &bar.wait {
            let line = Line::from(vec![
                Span::styled(
                    format!("⏳ waiting for {who}"),
                    Style::default()
                        .fg(Color::Indexed(180))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("  ({elapsed:.1}s)"),
                    Style::default()
                        .fg(Color::Indexed(245))
                        .add_modifier(Modifier::ITALIC),
                ),
            ]);
            buf.set_line(area.x, area.y, &line, area.width);
            return;
        }
        let blue_bg = Color::Indexed(24); // muted navy — matches Morandi
        let bar_style = Style::default()
            .bg(blue_bg)
            .fg(Color::Indexed(230))
            .add_modifier(Modifier::BOLD);
        let dim_style = Style::default()
            .bg(blue_bg)
            .fg(Color::Indexed(250))
            .add_modifier(Modifier::ITALIC);
        // truncate command to fit
        let width_budget = (area.width as usize).saturating_sub(30);
        let body_short = if bar.body.chars().count() > width_budget {
            let taken: String = bar.body.chars().take(width_budget).collect();
            format!("{taken}…")
        } else {
            bar.body.clone()
        };
        let line = Line::from(vec![
            Span::styled(format!("{} ", BRAILLE[frame]), bar_style),
            Span::styled(bar.leading.clone(), bar_style),
            Span::styled(body_short, bar_style),
            Span::styled(format!("  Elapsed {:.1}s", elapsed), dim_style),
        ]);
        // Row-fill with the bar bg so the strip extends to the edge.
        let full = Style::default().bg(blue_bg);
        for x in area.x..area.x + area.width {
            if let Some(cell) = buf.cell_mut((x, area.y)) {
                cell.set_char(' ').set_style(full);
            }
        }
        buf.set_line(area.x, area.y, &line, area.width);
        return;
    }

    // Assistant thinking / waiting.
    if app.chat_withdrawn || (!app.recovered_chats.is_empty() && app.pending_chat.is_none()) {
        let text = if !app.recovered_chats.is_empty() {
            unsent_prompt_hint(&app.recovered_chats, area.width as usize)
        } else {
            "Withdrawing prompt…".to_string()
        };
        buf.set_line(
            area.x,
            area.y,
            &Line::styled(text, Style::default().fg(Color::Yellow)),
            area.width,
        );
        return;
    }

    // Reports held back while the user types: dock only, not scrollback.
    if let Some(hint) = reports_waiting_hint(app.reports_waiting) {
        buf.set_line(
            area.x,
            area.y,
            &Line::styled(hint, Style::default().fg(Color::Yellow)),
            area.width,
        );
        return;
    }
    if let Some(started) = app.turn_started_at {
        // Thinking is live: `✻ thinking · NNs` plus the scrolling
        // ticker of the recent stream, recomputed every frame — the
        // strip's 120ms redraw IS the animation (same layer, in
        // place). The ticker lives only on this row; scrollback keeps
        // no trace of thinking.
        //
        // Thinking text wins; when there is none (waiting for the first
        // token, or a thinking block with no text yet) a rotating usage
        // tip fills the row instead. Tips run on the turn clock.
        let turn_elapsed = started.elapsed();
        let tip_style = Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::ITALIC);
        if app.thinking_active {
            let thinking_elapsed = app
                .thinking_started_at
                .map(|t| t.elapsed().as_secs())
                .unwrap_or_else(|| started.elapsed().as_secs());
            let left = format!("✻ thinking · {thinking_elapsed}s");
            let mut spans = vec![Span::styled(
                left.clone(),
                Style::default()
                    .fg(Color::Indexed(108))
                    .add_modifier(Modifier::ITALIC),
            )];
            // No thinking text yet: a tip fills the row. Otherwise (or
            // with tips off / too narrow) the ticker exactly as before.
            let tip = if app.thinking_buf.trim().is_empty() {
                tip_segment(app, turn_elapsed, area.width as usize, &left)
            } else {
                None
            };
            if let Some(seg) = tip {
                spans.push(Span::styled(seg, tip_style));
            } else if area.width >= THINKING_TICKER_MIN_WIDTH {
                // Narrow strip (< THINKING_TICKER_MIN_WIDTH): label + clock only.
                if let Some(t0) = app.thinking_started_at {
                    let window =
                        thinking_ticker_text(&app.thinking_buf, thinking_ticker_offset(t0));
                    spans.push(Span::styled(
                        format!(" · {window}"),
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::ITALIC),
                    ));
                }
            }
            buf.set_line(area.x, area.y, &Line::from(spans), area.width);
            return;
        }
        // Waiting on the model's first token.
        let elapsed = turn_elapsed.as_secs_f64();
        // A pending chat announces itself in the dock's Pending area
        // above (`Pending · Esc to edit`); repeating it here doubled
        // the message and let the two copies drift out of sync.
        let left = format!("{} thinking ({elapsed:.1}s)", BRAILLE[frame]);
        let mut spans = vec![Span::styled(
            left.clone(),
            Style::default()
                .fg(Color::Indexed(108))
                .add_modifier(Modifier::ITALIC),
        )];
        if let Some(seg) = tip_segment(app, turn_elapsed, area.width as usize, &left) {
            spans.push(Span::styled(seg, tip_style));
        }
        buf.set_line(area.x, area.y, &Line::from(spans), area.width);
    }
    // else: leave blank
}

/// Split a string at the given byte position, returning (pre, post).
pub(in crate::mode::tui) fn split_at_col(s: &str, col: usize) -> (&str, &str) {
    let clamped = col.min(s.len());
    s.split_at(clamped)
}

pub(in crate::mode::tui) fn draw_profile_delete(
    buf: &mut Buffer,
    area: Rect,
    confirm: &ProfileDeleteConfirm,
) {
    let rows = Layout::vertical([Constraint::Length(2), Constraint::Min(2)]).split(area);
    let title = format!("  Delete `{}`?", confirm.name);
    Paragraph::new(vec![
        Line::styled(
            title,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Line::raw("  Profile files are removed. Shared accounts are unaffected."),
    ])
    .render(rows[0], buf);
    draw_menu(buf, rows[1], &confirm.menu, "delete profile");
}

/// Same as draw_palette but for MenuState<String> (model picker etc).
/// A minimal re-implementation — TODO: unify via a trait once we have
/// a third menu type.
pub(in crate::mode::tui) fn draw_menu<T: Clone>(
    buf: &mut Buffer,
    area: Rect,
    m: &MenuState<T>,
    label: &str,
) {
    let vis = m.visible();
    let sel = m.cursor();
    let dim = Style::default()
        .fg(Color::DarkGray)
        .add_modifier(Modifier::ITALIC);

    // Free-text menus own their filter, so echo it — otherwise the user
    // is typing blind (the input box isn't receiving these keystrokes).
    let mut lines: Vec<Line> = Vec::new();
    let typed = m.owns_filter().then(|| m.filter()).unwrap_or("");
    if !typed.is_empty() {
        lines.push(Line::from(vec![
            Span::styled(format!("  {label}: "), dim),
            Span::styled(
                typed.to_string(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
    }

    if vis.is_empty() {
        // On a free-text menu "no match" is not a dead end: Enter takes
        // the typed id verbatim. Say so, or the user assumes they're stuck.
        lines.push(if m.is_free_text() && !typed.is_empty() {
            Line::from(vec![
                Span::styled("  (no match)  ", dim),
                Span::styled(
                    format!("⏎ use \"{typed}\""),
                    Style::default().fg(Color::Indexed(108)),
                ),
            ])
        } else {
            Line::from(vec![Span::styled(format!("  (no {label} matches)"), dim)])
        });
        Paragraph::new(lines).render(area, buf);
        return;
    }
    let max_rows = (area.height as usize).saturating_sub(lines.len()).max(1);
    let start = if vis.len() <= max_rows || sel < max_rows / 2 {
        0
    } else if sel >= vis.len() - (max_rows - max_rows / 2) {
        vis.len().saturating_sub(max_rows)
    } else {
        sel - max_rows / 2
    };
    let end = (start + max_rows).min(vis.len());
    let total_w = area.width as usize;
    let arrow_w = 2; // "→ " or "  " — both 2 display cols
    let gap_w = 2; // gap between label and right-aligned description
    for (i, item) in vis[start..end].iter().enumerate() {
        let absolute = start + i;
        let is_sel = absolute == sel;
        let arrow = if is_sel { "→ " } else { "  " };
        let label_style = if is_sel {
            Style::default()
                .fg(Color::Indexed(108))
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        let desc_style = Style::default().fg(Color::DarkGray);

        // Right-align description to the row's right edge; truncate
        // the label with an ellipsis when the two would collide.
        // Without this, long labels (e.g. a full user-message preview)
        // push the description off past the right edge and the column
        // stops aligning between rows.
        // Display columns, not chars: a CJK label counted per char would
        // push the right-aligned description past the row's edge.
        let desc_w = agents_strip::display_width(&item.description);
        let content_w = total_w.saturating_sub(arrow_w + gap_w);
        // Model metrics sit next to the name. Leave the name usable when
        // the metrics cannot all fit; clip the description at the edge.
        let inline = label == "model";
        let label_max = if inline {
            content_w.saturating_sub(content_w / 2)
        } else {
            content_w.saturating_sub(desc_w)
        };
        let label_w = agents_strip::display_width(&item.label);
        let label_str = if label_w > label_max {
            let mut s = agents_strip::truncate_to_width(&item.label, label_max.saturating_sub(1));
            s.push('…');
            s
        } else {
            item.label.clone()
        };
        let pad = if inline {
            0
        } else {
            label_max.saturating_sub(agents_strip::display_width(&label_str))
        };
        let label_padded = format!("{}{}", label_str, " ".repeat(pad));

        lines.push(Line::from(vec![
            Span::styled(arrow, label_style),
            Span::styled(label_padded, label_style),
            Span::styled(" ".repeat(gap_w), desc_style),
            Span::styled(item.description.clone(), desc_style),
        ]));
    }
    if end < vis.len() {
        let count = vis.len() - end;
        if let Some(last) = lines.last_mut() {
            last.spans.push(Span::styled(
                format!("   (+{count} more)"),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            ));
        }
    }
    Paragraph::new(lines).render(area, buf);
}

/// Render the slash-command palette in the given rect. Selected item
/// gets green `→` + bold label; others get grey.
pub(in crate::mode::tui) fn draw_palette(buf: &mut Buffer, area: Rect, m: &MenuState<SlashCmd>) {
    let vis = m.visible();
    let sel = m.cursor();
    if vis.is_empty() {
        let msg = Line::from(vec![Span::styled(
            "  (no matches)",
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        )]);
        Paragraph::new(msg).render(area, buf);
        return;
    }
    let max_rows = area.height as usize;
    // Center the window around the cursor if items overflow.
    let start = if vis.len() <= max_rows || sel < max_rows / 2 {
        0
    } else if sel >= vis.len() - (max_rows - max_rows / 2) {
        vis.len().saturating_sub(max_rows)
    } else {
        sel - max_rows / 2
    };
    let end = (start + max_rows).min(vis.len());
    // Dynamic label pad: line up descriptions past the widest visible
    // label (with a 2-space gutter). Prevents descriptions from
    // crashing into long `/skill:<name>` labels when the palette
    // mixes built-in commands with skills.
    let label_w = vis
        .iter()
        .map(|it| it.label.chars().count())
        .max()
        .unwrap_or(0)
        .max(10); // baseline for the short built-ins
    let pad = label_w + 2;
    let mut lines: Vec<Line> = Vec::new();
    for (i, item) in vis[start..end].iter().enumerate() {
        let absolute = start + i;
        let is_sel = absolute == sel;
        let arrow = if is_sel { "→ " } else { "  " };
        let label_style = if is_sel {
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        let desc_style = Style::default().fg(Color::DarkGray);
        lines.push(Line::from(vec![
            Span::styled(arrow, label_style),
            Span::styled(format!("{:<pad$}", item.label, pad = pad), label_style),
            Span::styled(item.description.clone(), desc_style),
        ]));
    }
    // Overflow indicator on last row if more items exist below.
    if end < vis.len() {
        let count = vis.len() - end;
        if let Some(last) = lines.last_mut() {
            last.spans.push(Span::styled(
                format!("   (+{count} more)"),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            ));
        }
    }
    Paragraph::new(lines).render(area, buf);
}

#[cfg(test)]
mod unsent_prompt_hint_tests {
    use super::*;

    fn drafts(items: &[&str]) -> std::collections::VecDeque<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// Full form: newest draft's collapsed prefix in quotes, both keys.
    #[test]
    fn hint_shows_the_newest_prefix_and_both_keys() {
        let d = drafts(&["binary updated. 指导我继续\n第二行"]);
        let h = unsent_prompt_hint(&d, 200);
        assert_eq!(
            h,
            "Unsent prompt saved: \"binary updated. 指导我继续 第二行\" · Alt+R restore · Alt+D discard",
            "{h}"
        );
    }

    /// Several pending drafts are counted after `saved`.
    #[test]
    fn hint_counts_several_saved_drafts() {
        let d = drafts(&["one", "two", "three"]);
        let h = unsent_prompt_hint(&d, 200);
        assert!(h.starts_with("Unsent prompt saved (3): \"three\""), "{h}");
    }

    /// A long draft is cut by display width; the whole row fits and the
    /// key hints survive whole. CJK counts double.
    #[test]
    fn hint_truncates_by_display_width_keeping_the_keys() {
        let long = format!("{}{}", "汉".repeat(80), "tail");
        let d = drafts(&[&long]);
        let width = 60;
        let h = unsent_prompt_hint(&d, width);
        use unicode_width::UnicodeWidthStr;
        assert!(UnicodeWidthStr::width(h.as_str()) <= width, "{h}");
        assert!(h.ends_with(" · Alt+R restore · Alt+D discard"), "{h}");
        assert!(h.contains('…'), "a cut prefix is marked: {h}");
    }

    /// Newlines collapse to spaces; empty stack or zero width → nothing.
    #[test]
    fn hint_collapses_newlines_and_is_empty_without_drafts() {
        let d = drafts(&["a\nb"]);
        assert!(
            unsent_prompt_hint(&d, 200).contains("\"a b\""),
            "newline becomes a space"
        );
        assert!(unsent_prompt_hint(&drafts(&[]), 40).is_empty());
        assert!(unsent_prompt_hint(&drafts(&["x"]), 0).is_empty());
    }
}
