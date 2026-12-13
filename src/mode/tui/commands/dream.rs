use crate::mode::tui::*;

// ── Dream ──────────────────────────────────────────────────────────

/// One change Dream made, as its log records it, taken apart for
/// display: `(icon, verb, colour, entry id, detail)`. `None` for lines
/// that are not a change (summaries, skips, budget notes).
pub(in crate::mode::tui) fn dream_change(
    line: &str,
) -> Option<(&'static str, &'static str, Color, String, String)> {
    let id_of = |rest: &str| -> Option<(String, String)> {
        let rest = rest.strip_prefix('`')?;
        let (id, after) = rest.split_once('`')?;
        Some((id.to_string(), after.to_string()))
    };
    let (icon, verb, colour, rest) = if let Some(r) = line.strip_prefix("created ") {
        ("+", "created", Color::Green, r)
    } else if let Some(r) = line.strip_prefix("merged new evidence into ") {
        ("~", "merged", Color::Cyan, r)
    } else if let Some(r) = line.strip_prefix("marked ") {
        ("!", "review", Color::Yellow, r)
    } else if let Some(r) = line.strip_prefix("archived ") {
        ("▫", "archived", Color::Gray, r)
    } else if let Some(r) = line.strip_prefix("forgot ") {
        ("−", "forgot", Color::Red, r)
    } else if let Some(r) = line.strip_prefix("unpinned ") {
        ("↓", "unpinned", Color::Gray, r)
    } else if let Some(r) = line.strip_prefix("pinned ") {
        ("↑", "pinned", Color::Magenta, r)
    } else {
        return None;
    };
    let (id, after) = id_of(rest)?;
    // `(troubleshooting): reason`, ` needs review: reason`, `: reason`.
    let after = after.trim_start();
    let detail = if let Some(r) = after.strip_prefix('(') {
        match r.split_once("):") {
            Some((kind, why)) => format!("{kind} · {}", why.trim()),
            None => after.to_string(),
        }
    } else {
        after
            .split_once(':')
            .map(|(_, why)| why.trim().to_string())
            .unwrap_or_else(|| after.to_string())
    };
    Some((icon, verb, colour, id, detail))
}

/// A change as one aligned row: `  + created   <id>   <kind · reason>`.
pub(in crate::mode::tui) fn dream_change_line(
    line: &str,
    id_width: usize,
    width: usize,
) -> Line<'static> {
    let dim = Style::default().fg(Color::DarkGray);
    let Some((icon, verb, colour, id, detail)) = dream_change(line) else {
        return Line::from(Span::styled(
            format!("  {}", agents_strip::sanitize(line)),
            dim,
        ));
    };
    let id = agents_strip::truncate_to_width(&agents_strip::sanitize(&id), id_width);
    let pad = " ".repeat(id_width.saturating_sub(agents_strip::display_width(&id)));
    let used = 2 + 2 + 9 + id_width + 3;
    let detail = agents_strip::truncate_to_width(
        &agents_strip::sanitize(&detail),
        width.saturating_sub(used + 1).max(10),
    );
    Line::from(vec![
        Span::raw("  "),
        Span::styled(
            format!("{icon} "),
            Style::default().fg(colour).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("{verb:<9}"), Style::default().fg(colour)),
        Span::styled(
            format!("{id}{pad}"),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("   {detail}"), Style::default().fg(Color::Gray)),
    ])
}

pub(in crate::mode::tui) fn dream_id_width<'a>(lines: impl Iterator<Item = &'a str>) -> usize {
    lines
        .filter_map(dream_change)
        .map(|(_, _, _, id, _)| agents_strip::display_width(&id))
        .max()
        .unwrap_or(0)
        .min(44)
}

/// The block printed when a Dream run finishes: a headline with the
/// time and counts, a row per change, the model's summary, and where
/// to look for more.
pub(in crate::mode::tui) fn dream_report_lines(
    r: &crate::memory::DreamReport,
    width: usize,
) -> Vec<Line<'static>> {
    let dim = Style::default().fg(Color::DarkGray);
    let mut out = vec![Line::from(vec![
        Span::styled(
            "◆ ",
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "Dream finished",
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                " · {} · {} → {} · {}",
                crate::mode::compact_bar::fmt_elapsed(r.elapsed),
                if r.notes_processed == 1 {
                    "1 note".to_string()
                } else {
                    format!("{} notes", r.notes_processed)
                },
                if r.changes.len() == 1 {
                    "1 change".to_string()
                } else {
                    format!("{} changes", r.changes.len())
                },
                if r.range == "unprocessed notes" {
                    r.model.clone()
                } else {
                    format!("{} · {}", r.range, r.model)
                }
            ),
            dim,
        ),
    ])];
    let id_width = dream_id_width(r.changes.iter().map(String::as_str));
    for change in &r.changes {
        out.push(dream_change_line(change, id_width, width));
    }
    if r.changes.is_empty() {
        out.push(Line::from(Span::styled(
            "  no changes: nothing new worth keeping",
            dim,
        )));
    }
    for summary in &r.summaries {
        out.push(Line::from(Span::styled(
            format!(
                "  “{}”",
                agents_strip::truncate_to_width(
                    &agents_strip::sanitize(summary),
                    width.saturating_sub(6)
                )
            ),
            Style::default()
                .fg(Color::Gray)
                .add_modifier(Modifier::ITALIC),
        )));
    }
    let mut tail = format!("  ↳ {} pending", r.pending);
    if r.withheld > 0 {
        tail.push_str(&format!(" · {} withheld by disclosure", r.withheld));
    }
    tail.push_str(" · /dream log for details");
    out.push(Line::from(Span::styled(tail, dim)));
    out
}

/// A failed or stopped run: its reason first, then the summary line.
pub(in crate::mode::tui) fn dream_failure_lines(e: &str) -> Vec<Line<'static>> {
    let mut lines = e
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>();
    let reason = if lines.len() > 1 { lines.pop() } else { None };
    let mut out = vec![Line::from(vec![
        Span::styled(
            "◆ ",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "Dream stopped",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                " · {}",
                agents_strip::sanitize(
                    reason.unwrap_or(lines.first().copied().unwrap_or("unknown error"))
                )
            ),
            Style::default().fg(Color::Red),
        ),
    ])];
    if reason.is_some() {
        for l in lines {
            out.push(Line::from(Span::styled(
                format!("  {}", agents_strip::sanitize(l)),
                Style::default().fg(Color::DarkGray),
            )));
        }
    }
    out.push(Line::from(Span::styled(
        "  ↳ progress so far is kept · /dream log for details",
        Style::default().fg(Color::DarkGray),
    )));
    out
}

/// `/dream status` and `/dream log` with structure: status labels in
/// colour and details dim beneath them; log run headings as `◆` lines
/// and each change as an aligned, coloured row.
pub(in crate::mode::tui) fn dream_text_lines(text: &str, width: usize) -> Vec<Line<'static>> {
    let label_w = crate::memory::DREAM_STATUS_LABEL;
    let id_width = dream_id_width(
        text.lines()
            .filter_map(|l| l.trim_start().strip_prefix("- ")),
    );
    let dim = Style::default().fg(Color::DarkGray);
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = agents_strip::sanitize(raw);
        if let Some(head) = line.strip_prefix("## ") {
            if !out.is_empty() {
                out.push(Line::from(""));
            }
            let (title, rest) = head.split_once(" · ").unwrap_or((head, ""));
            out.push(Line::from(vec![
                Span::styled(
                    "◆ ",
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    title.to_string(),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    if rest.is_empty() {
                        String::new()
                    } else {
                        format!(" · {rest}")
                    },
                    dim,
                ),
            ]));
        } else if let Some(change) = line.trim_start().strip_prefix("- ") {
            if let Some(summary) = change.strip_prefix("summary: ") {
                out.push(Line::from(Span::styled(
                    format!("  “{summary}”"),
                    Style::default()
                        .fg(Color::Gray)
                        .add_modifier(Modifier::ITALIC),
                )));
            } else {
                out.push(dream_change_line(change, id_width, width));
            }
        } else if line.chars().next().is_some_and(|c| !c.is_whitespace()) && line.len() > label_w {
            let (label, value) = line.split_at(
                line.char_indices()
                    .nth(label_w)
                    .map_or(line.len(), |(i, _)| i),
            );
            out.push(Line::from(vec![
                Span::styled(
                    label.to_string(),
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(value.to_string()),
            ]));
        } else if line.trim().is_empty() {
            out.push(Line::from(""));
        } else {
            out.push(Line::from(Span::styled(line, dim)));
        }
    }
    out
}
