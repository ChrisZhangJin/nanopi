use crate::mode::theme::SECTION;
use crate::mode::tui::*;

/// How often the tick re-reads the branch when `cwd` has not changed.
pub(in crate::mode::tui) const GIT_BRANCH_REFRESH: std::time::Duration =
    std::time::Duration::from_secs(2);

/// The dock's branch label and when/where it was read.
#[derive(Default)]
pub(in crate::mode::tui) struct GitBranchCache {
    pub(in crate::mode::tui) branch: String,
    /// The `cwd` the branch was read for; None before the first read.
    pub(in crate::mode::tui) cwd: Option<PathBuf>,
    pub(in crate::mode::tui) read_at: Option<std::time::Instant>,
    /// Number of `.git/HEAD` reads, for tests.
    #[cfg(test)]
    pub(in crate::mode::tui) reads: usize,
}

/// Re-read `app.cwd`'s branch when the cwd changed or the cached value is
/// at least [`GIT_BRANCH_REFRESH`] old. Called from the tick; returns true
/// when it read the filesystem.
pub(in crate::mode::tui) fn refresh_git_branch(app: &mut App, now: std::time::Instant) -> bool {
    let cache = &mut app.git_branch;
    let fresh = cache.cwd.as_deref() == Some(app.cwd.as_path())
        && cache
            .read_at
            .is_some_and(|at| now.saturating_duration_since(at) < GIT_BRANCH_REFRESH);
    if fresh {
        return false;
    }
    cache.branch = crate::render::status_line::git_branch(&app.cwd);
    cache.cwd = Some(app.cwd.clone());
    cache.read_at = Some(now);
    #[cfg(test)]
    {
        cache.reads += 1;
    }
    true
}

pub(in crate::mode::tui) fn location_footer(
    app: &App,
    cwd: &str,
    branch: &str,
    width: usize,
) -> Line<'static> {
    use crate::render::status_line::short_session_id;
    use unicode_width::UnicodeWidthStr;

    let cwd = agents_strip::sanitize(cwd);
    let branch = agents_strip::sanitize(branch);
    let session = format!(
        "session {}",
        short_session_id(&agents_strip::sanitize(&app.session_id))
    );
    // Protect the session and a useful piece of the path on narrow terminals.
    let session_w = session.width() + FOOTER_SEP_COLS;
    let show_session = width >= session_w + 6;
    let path_and_branch = width - if show_session { session_w } else { 0 };
    let branch_room = if path_and_branch >= 18 && !branch.is_empty() {
        let inner = path_and_branch - 3; // " (" and ")"
        branch
            .width()
            .min((inner / 2).max(inner.saturating_sub(cwd.width())))
    } else {
        0
    };
    let path_room = path_and_branch - if branch_room > 0 { branch_room + 3 } else { 0 };
    let mut line = Line::from(Span::styled(
        fit_width(&cwd, path_room),
        Style::new().fg(Color::Cyan),
    ));
    if branch_room > 0 {
        line.spans.push(Span::styled(" (", STATUS_DIM));
        line.spans.push(Span::styled(
            fit_width(&branch, branch_room),
            Style::new().fg(Color::Magenta),
        ));
        line.spans.push(Span::styled(")", STATUS_DIM));
    }
    if show_session {
        push_footer_field(&mut line, width, Span::styled(session, STATUS_DIM));
    }
    if let Some(brief) = footer_brief(app, width.saturating_sub(line.width())) {
        line.spans.push(Span::styled(
            agents_strip::sanitize(&brief),
            Style::new().fg(Color::Magenta),
        ));
    }
    line
}

/// Display reasoning controls from the same adapters that write the request.
/// With no explicit setting, we don't infer a provider default.
pub(in crate::mode::tui) fn footer_effort(app: &App) -> Option<String> {
    let level = app.thinking?;
    let vendor = app.footer_vendor.as_deref();
    let mut fields = serde_json::json!({});
    let native = app.footer_api_kind == crate::provider::ApiKind::Anthropic;
    if native {
        crate::agent::thinking::write_anthropic(&mut fields, level, &app.model);
    }
    if let Some(vendor) =
        vendor.filter(|v| (!native || v.id() != "anthropic") && v.supports_thinking(&app.model))
    {
        if native {
            fields.as_object_mut()?.remove("thinking");
            vendor.write_anthropic_thinking(&mut fields, level, &app.model);
        } else {
            vendor.write_thinking(&mut fields, level, &app.model);
        }
    }
    if let Some(effort) = fields["output_config"]["effort"]
        .as_str()
        .or(fields["reasoning_effort"].as_str())
    {
        Some(format!("effort:{effort}"))
    } else {
        let budget = fields["thinking"]["budget_tokens"].as_u64()?;
        Some(format!(
            "thinking:{}",
            crate::models::fmt_tokens(budget as u32)
        ))
    }
}

pub(in crate::mode::tui) fn stats_footer(app: &App, width: usize) -> Line<'static> {
    use crate::render::status_line;
    use unicode_width::UnicodeWidthStr;

    // Keep both measurements legible before spending columns on the model,
    // vendor, or decoration. Only the main agent's usage since its current
    // account/model became active is used (workers and earlier endpoints
    // are in `/usage`).
    let (pct, ratio) = status_line::context_status(&app.model, app.context_chars);
    let ctx_color = match pct.map(status_line::context_color) {
        Some("red") => Color::Red,
        Some("yellow") => Color::Yellow,
        _ => SECTION,
    };
    let mut context = format!("ctx {ratio}");
    let mut cache =
        status_line::cache_hit_percent(&app.endpoint_usage).map(|pct| format!("cache {pct:.1}%"));
    let metrics_width = |ctx: &str, cache: Option<&str>| {
        ctx.width() + cache.map_or(0, |s| FOOTER_SEP_COLS + s.width())
    };
    if metrics_width(&context, cache.as_deref()) > width {
        // Drop the context label if that fits both measurements.
        if metrics_width(&ratio, cache.as_deref()) <= width || context.width() > width {
            context = ratio;
        }
        if metrics_width(&context, cache.as_deref()) > width {
            cache = None;
        }
    }
    let available = width.saturating_sub(metrics_width(&context, cache.as_deref()));
    // Reserve a useful profile label only once the numeric metrics and a
    // recognizable part of the main model can fit. Bound a long profile so
    // it cannot crowd out the other fields on an otherwise roomy terminal.
    let profile = format!("profile: {}", agents_strip::sanitize(&app.active_profile));
    let profile_room = available.saturating_sub(2 * FOOTER_SEP_COLS + 6).min(28);
    let profile = (profile_room >= 11).then(|| fit_width(&profile, profile_room));
    let mut model_room = available.saturating_sub(
        FOOTER_SEP_COLS
            + profile
                .as_deref()
                .map_or(0, |p| FOOTER_SEP_COLS + p.width()),
    );
    let mut operational = Vec::new();
    if !app.orchestrator {
        operational.push(Span::styled("⎈ solo", Style::new().fg(Color::Yellow)));
    }
    if app.status == Status::Streaming {
        operational.push(Span::styled("streaming", Style::new().fg(Color::Yellow)));
    }
    // Session work personality (todo-0.19.1 #7). Shown only when set:
    // unset keeps the footer byte-identical to before. Wide terminals
    // get the full name, narrow ones the short form — `push_
    // footer_field` drops fields that no longer fit either way.
    if let Some(p) = app.personality {
        let field = if width >= 60 {
            p.label().to_ascii_lowercase()
        } else {
            p.short_footer().to_string()
        };
        operational.push(Span::styled(field, Style::new().fg(SECTION)));
    }
    for seg in goal_loop_segments(app, std::time::Instant::now()) {
        operational.push(Span::styled(seg, Style::new().fg(Color::Magenta)));
    }
    // Don't let a long model identifier consume the room for live status.
    for field in &operational {
        let needed = FOOTER_SEP_COLS + field.width();
        if model_room >= 6 + needed {
            model_room -= needed;
        }
    }
    let mut line = Line::default();
    if model_room >= 6 {
        let id = crate::worker_routing::model_label(&app.account_id, &app.model);
        push_footer_field(
            &mut line,
            width,
            Span::styled(
                fit_width(&agents_strip::sanitize(&id), model_room),
                Style::new()
                    .fg(Color::LightBlue)
                    .add_modifier(Modifier::BOLD),
            ),
        );
    }
    push_footer_field(
        &mut line,
        width,
        Span::styled(fit_width(&context, width), Style::new().fg(ctx_color)),
    );
    let bar_position = line.spans.len();
    if let Some(cache) = cache {
        push_footer_field(
            &mut line,
            width,
            Span::styled(cache, Style::new().fg(Color::LightCyan)),
        );
    }
    if let Some(profile) = profile {
        push_footer_field(
            &mut line,
            width,
            Span::styled(profile, Style::new().fg(Color::Cyan)),
        );
    }
    for field in operational {
        push_footer_field(&mut line, width, field);
    }
    if let Some(effort) = footer_effort(app) {
        push_footer_field(
            &mut line,
            width,
            Span::styled(effort, Style::new().fg(Color::Gray)),
        );
    }
    if let Some(vendor) = app
        .footer_vendor
        .as_deref()
        .filter(|v| v.id() != "fallback")
    {
        push_footer_field(
            &mut line,
            width,
            Span::styled(vendor.id().to_string(), STATUS_DIM),
        );
    }
    push_footer_field(
        &mut line,
        width,
        Span::styled(status_line::token_counts(&app.endpoint_usage), STATUS_DIM),
    );
    if let Some(pct) = pct.filter(|_| width >= line.width() + 1 + status_line::CONTEXT_BAR_CELLS) {
        let (filled, empty) = status_line::context_bar_parts(pct, status_line::CONTEXT_BAR_CELLS);
        line.spans.splice(
            bar_position..bar_position,
            [
                Span::raw(" "),
                Span::styled(filled, Style::new().fg(ctx_color)),
                Span::styled(empty, STATUS_DIM),
            ],
        );
    }
    line
}

/// Render the full tool output as an extension of the last tool card —
/// same green (or red) bg, with the whole content this time (not the
/// 6-line preview). Matches PI's behavior: the expanded output lives
/// INSIDE the colored zone (see tool-execution.ts:265).
pub(in crate::mode::tui) fn render_tool_expansion(
    term: &mut Term,
    content: &str,
    is_error: bool,
) -> Result<()> {
    let (bar_bg, hint_fg) = if is_error {
        (Color::Indexed(131), Color::Indexed(250))
    } else {
        (Color::Indexed(65), Color::Indexed(250))
    };
    let bar_style = Style::default().bg(bar_bg).fg(Color::Indexed(230));
    let hint_style = Style::default()
        .bg(bar_bg)
        .fg(hint_fg)
        .add_modifier(Modifier::ITALIC);

    // Header: `── expanded (N lines) ──` inside the colored zone.
    let n = content.lines().count();
    insert_line_bg(
        term,
        Line::from(vec![Span::styled(
            format!("  ── expanded output ({n} lines) ──"),
            hint_style,
        )]),
        Some(bar_style),
    )?;
    // Every content line rendered as `  <line>` on the same bg.
    // Expand tabs so the bg doesn't tear open on tab-indented output.
    for line in content.lines() {
        insert_line_bg(
            term,
            Line::from(vec![
                Span::styled("  ", bar_style),
                Span::styled(expand_tabs(line), bar_style),
            ]),
            Some(bar_style),
        )?;
    }
    // Trailing padding row + blank outside for breathing room.
    insert_line_bg(
        term,
        Line::from(vec![Span::styled("", bar_style)]),
        Some(bar_style),
    )?;
    insert_line(term, Line::from(""))?;
    Ok(())
}

/// Expanded skill card: header + full SKILL.md body rendered through
/// the markdown pipeline, styled with the same subtle bg as the
/// collapsed row. If the user passed args after `/skill:name`, they
/// appear as an italic footer. PI equivalent: expanded
/// `SkillInvocationMessageComponent`.
pub(in crate::mode::tui) fn render_skill_expansion(
    term: &mut Term,
    s: &CollapsedSkill,
) -> Result<()> {
    let bg = Style::default()
        .bg(Color::Indexed(236))
        .fg(Color::Indexed(255));
    let dim = Style::default()
        .bg(Color::Indexed(236))
        .fg(Color::Indexed(250));
    insert_line_bg(
        term,
        Line::from(vec![Span::styled(
            format!("  ── skill: {} ({}) ──", s.name, s.base_dir),
            dim.add_modifier(Modifier::ITALIC),
        )]),
        Some(bg),
    )?;
    // Render body through the shared markdown parser so headings /
    // code / emphasis look consistent with assistant replies. Expand
    // tabs BEFORE parsing so both the markdown parser and the bg
    // paint agree on column widths.
    let mut md = crate::render::markdown::MdState::default();
    for raw_line in s.body.lines() {
        let expanded = expand_tabs(raw_line);
        let spans = crate::render::markdown::render_line(&expanded, &mut md);
        let mut owned: Vec<Span<'static>> = vec![Span::styled("  ", bg)];
        for sp in spans {
            owned.push(Span::styled(sp.content.into_owned(), bg.patch(sp.style)));
        }
        insert_line_bg(term, Line::from(owned), Some(bg))?;
    }
    if let Some(u) = &s.user_message {
        insert_line_bg(term, Line::from(vec![Span::styled("", bg)]), Some(bg))?;
        insert_line_bg(
            term,
            Line::from(vec![Span::styled(
                format!("  > {u}"),
                dim.add_modifier(Modifier::ITALIC),
            )]),
            Some(bg),
        )?;
    }
    insert_line_bg(term, Line::from(vec![Span::styled("", bg)]), Some(bg))?;
    insert_line(term, Line::from(""))?;
    Ok(())
}

/// Draw the `Queued` area: a header, up to [`QUEUED_PREVIEW_ROWS`]
/// waiting message previews, and a remainder line when more are
/// waiting. `draw_dock` gives it its own chunk directly above
/// [`draw_status_strip`] — the chat / thinking / command line — so a
/// message that has been sent but not yet taken reads as waiting on
/// the input, not as something that already reached the transcript.
/// Nothing is echoed into scrollback for these; the console sees a
/// message only when a turn actually takes it.
///
/// `insert_key` is the chord that force-inserts the oldest entry
/// (todo-0.19.1 §5): shown ONLY while that operation is actually
/// offered — a cancellable request streaming — and always as the
/// LIVE binding, so a rebind in settings is what the hint names.
pub(in crate::mode::tui) fn draw_queued_area(
    buf: &mut Buffer,
    area: Rect,
    preview: &crate::steer_ledger::QueuedPreview,
    insert_key: Option<&str>,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let header = match insert_key {
        Some(key) => format!("Queued · {key} to force-insert"),
        None => "Queued".to_string(),
    };
    let mut lines: Vec<Line> = Vec::with_capacity(preview.shown.len() + 2);
    lines.push(Line::from(Span::styled(
        header,
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    )));
    let text_width = (area.width as usize).saturating_sub(2);
    for text in &preview.shown {
        // One display line per message: collapse the line breaks of a
        // multi-line steer so the bounded area stays bounded.
        let merged: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
        lines.push(Line::from(vec![
            Span::styled("  ", Style::default().fg(Color::DarkGray)),
            Span::raw(fit_width(&merged, text_width)),
        ]));
    }
    if preview.total > preview.shown.len() {
        lines.push(Line::from(Span::styled(
            format!("  +{} more", preview.total - preview.shown.len()),
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        )));
    }
    buf.set_style(area, Style::default());
    for (i, line) in lines.into_iter().enumerate() {
        if i as u16 >= area.height {
            break;
        }
        buf.set_line(area.x, area.y + i as u16, &line, area.width);
    }
}

/// The dock's Pending area: the prompt this turn is answering, between
/// Enter and the first reply. Gray header `Pending · Esc to edit`,
/// then up to [`QUEUED_PREVIEW_ROWS`] preview lines and a `…(+N lines)`
/// remainder — a preview, not a display, so it is bounded and dim. The
/// form shown is the submitted editor's own rendering (chips keep
/// their `[paste#N · N lines]` labels) when it held chips, else the
/// prompt text; control and bidi characters are sanitized and every
/// line is cut to display width.
pub(in crate::mode::tui) fn draw_pending_area(buf: &mut Buffer, area: Rect, preview_text: &str) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let text_width = (area.width as usize).saturating_sub(2);
    let shown: Vec<&str> = preview_text.lines().take(QUEUED_PREVIEW_ROWS).collect();
    let total_lines = preview_text.lines().count().max(1);
    let mut lines: Vec<Line> = Vec::with_capacity(shown.len() + 2);
    lines.push(Line::from(Span::styled(
        "Pending · Esc to edit",
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    )));
    for text in shown {
        // Gray: a preview of what was sent, not a reply.
        lines.push(Line::from(vec![
            Span::styled("  ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                fit_width(text, text_width),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    }
    if total_lines > QUEUED_PREVIEW_ROWS {
        lines.push(Line::from(Span::styled(
            format!("  …(+{} lines)", total_lines - QUEUED_PREVIEW_ROWS),
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        )));
    }
    buf.set_style(area, Style::default());
    for (i, line) in lines.into_iter().enumerate() {
        if i as u16 >= area.height {
            break;
        }
        buf.set_line(area.x, area.y + i as u16, &line, area.width);
    }
}
