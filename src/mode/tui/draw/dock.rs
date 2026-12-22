use crate::mode::tui::*;

// ─────────────────────────────────────────────────────────────────────
// Dock rendering (5-row region at bottom)
// ─────────────────────────────────────────────────────────────────────

/// Compute the `[start, end)` slice of buffer lines to show in the input
/// box so the cursor row stays visible. Once the buffer overflows the
/// `visible` window, the window anchors to the bottom (cursor pinned to
/// the last visible row) — Claude Code's bounded-viewport scroll.
pub(in crate::mode::tui) fn input_scroll_window(
    cursor_row: usize,
    total: usize,
    visible: usize,
) -> (usize, usize) {
    let visible = visible.max(1);
    let start = if cursor_row < visible {
        0
    } else {
        cursor_row + 1 - visible
    };
    let end = (start + visible).min(total);
    (start, end)
}

/// One on-screen row of the input box after soft-wrapping. Points back
/// into a logical line by byte range so the renderer can slice the text
/// and place the cursor without re-measuring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::mode::tui) struct InputDisplayRow {
    /// Which logical line (index into `TextBuffer::lines`) this came from.
    pub(in crate::mode::tui) logical_row: usize,
    /// First wrapped segment of its logical line — gets the `> ` marker.
    pub(in crate::mode::tui) is_first: bool,
    /// Byte range `[start, end)` within the logical line.
    pub(in crate::mode::tui) start: usize,
    pub(in crate::mode::tui) end: usize,
}

/// Soft-wrap logical input lines to `width` display columns (wide/CJK
/// chars count as 2). Returns the flat list of display rows plus the
/// index of the row the cursor sits on. A long single line becomes
/// several display rows so its tail — and the cursor — stay visible.
pub(in crate::mode::tui) fn wrap_input_lines(
    lines: &[String],
    width: usize,
    cursor: (usize, usize),
) -> (Vec<InputDisplayRow>, usize) {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    let width = width.max(1);
    let (crow, ccol) = cursor;
    let mut rows: Vec<InputDisplayRow> = Vec::new();
    let mut cursor_index = 0usize;
    for (li, line) in lines.iter().enumerate() {
        let seg_start_before = rows.len();
        let mut seg_start = 0usize;
        let mut col = 0usize;
        let mut is_first = true;
        // Whole graphemes: a ZWJ emoji or base + combining mark is never
        // split across display rows.
        for (bi, glyph) in line.grapheme_indices(true) {
            let w = glyph.width();
            if col + w > width && bi > seg_start {
                rows.push(InputDisplayRow {
                    logical_row: li,
                    is_first,
                    start: seg_start,
                    end: bi,
                });
                is_first = false;
                seg_start = bi;
                col = 0;
            }
            col += w;
        }
        // Always push the trailing segment (covers empty lines too).
        rows.push(InputDisplayRow {
            logical_row: li,
            is_first,
            start: seg_start,
            end: line.len(),
        });
        // Leave a visible cell for the cursor when it sits just after a
        // full row; otherwise Paragraph clips it at the right edge.
        if li == crow && ccol == line.len() && col >= width {
            rows.push(InputDisplayRow {
                logical_row: li,
                is_first: false,
                start: line.len(),
                end: line.len(),
            });
        }
        // Locate the cursor's display row within this logical line.
        if li == crow {
            let mut found = None;
            for (idx, r) in rows.iter().enumerate().skip(seg_start_before) {
                if ccol >= r.start && ccol < r.end {
                    found = Some(idx);
                    break;
                }
            }
            // At end-of-line (ccol == line.len()) no segment contains it;
            // pin to the last segment of this logical line.
            cursor_index = found.unwrap_or_else(|| rows.len() - 1);
        }
    }
    (rows, cursor_index)
}

/// Pure helper (T-05-05: reuses `agents_strip`'s own sanitization — all
/// text in `view` was already control-char-stripped by `AgentsView::
/// refresh`) building the lines Ctrl+G inserts into scrollback: per-agent
/// activity, turns/tokens, worktree/branch and the report path (D-04).
pub(in crate::mode::tui) fn agents_detail_block(app: &App, width: usize) -> Vec<String> {
    agents_strip::expanded_detail_lines(&app.agents_view, width, std::time::Instant::now())
}

/// WR-02: once all agents finish and `app.agents_view` empties out, clear
/// `agents_strip_expanded` so a later, unrelated run's strip always starts
/// collapsed (Ctrl+G is documented as the only way to expand it, per D-05).
/// Without this, an expand left over from a previous run would leak into
/// the next agent's first appearance and immediately dump a detail block
/// into scrollback with no user action.
pub(in crate::mode::tui) fn reset_strip_expanded_on_became_empty(
    app: &mut App,
    became_empty: bool,
) {
    if became_empty {
        app.agents_strip_expanded = false;
    }
}

/// What a background `/compact` reports back.
#[derive(Debug)]
pub(in crate::mode::tui) struct CompactOutcome {
    pub(in crate::mode::tui) ran: bool,
    pub(in crate::mode::tui) before: usize,
    pub(in crate::mode::tui) after: usize,
    pub(in crate::mode::tui) usage: crate::event::Usage,
    pub(in crate::mode::tui) endpoint_usage: crate::event::Usage,
    pub(in crate::mode::tui) turn_count: u32,
}

/// Compaction is running (a manual `/compact`, or an automatic pass
/// inside a turn): new input waits in `compact_queue` until it ends.
pub(in crate::mode::tui) fn compacting(app: &App) -> bool {
    app.compact_task.is_some() || crate::agent::compact_progress::running()
}

/// ISSUE #5: whether an idle compaction pass may be considered now. Off
/// unless configured; otherwise only when nothing runs or waits (`idle`,
/// empty queues) and the session has been quiet for the configured time.
/// Size, budget and version checks follow in `Agent::idle_compact_precheck`.
pub(in crate::mode::tui) fn idle_compact_due(
    app: &App,
    idle: bool,
    queues_empty: bool,
    now: std::time::Instant,
) -> bool {
    let Some(after) = app.idle_compact_after else {
        return false;
    };
    idle && queues_empty
        && app.compact_queue.is_empty()
        && app.idle_compact.is_none()
        && app.turn_retry.is_none()
        && app.goal_eval.is_none()
        && app.summarize_task.is_none()
        && app.command_task.is_none()
        && app.dream_task.is_none()
        && app.ask_user.is_none()
        && app.sudo_pending.is_none()
        && now.saturating_duration_since(app.last_activity) >= after
}

/// ISSUE #5: the idle timer's start after a load, from the session's
/// local last-activity time (RFC3339, `CompactGate::last_activity`).
/// `now - max(0, now_utc - saved)`; a missing, unparsable or future time
/// falls back to `now`. Local only: never part of a provider request.
pub(in crate::mode::tui) fn restored_last_activity(
    saved: Option<&str>,
    now: std::time::Instant,
    now_utc: chrono::DateTime<chrono::Utc>,
) -> std::time::Instant {
    saved
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .and_then(|saved| (now_utc - saved.with_timezone(&chrono::Utc)).to_std().ok())
        .and_then(|quiet| now.checked_sub(quiet))
        .unwrap_or(now)
}

/// Start an idle pass if the agent is in its slot and passes the
/// request-free precheck. Never blocks on the slot.
pub(in crate::mode::tui) fn start_idle_compact(
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
) {
    // One check per quiet period; a new period starts with new activity.
    app.last_activity = std::time::Instant::now();
    let Ok(mut g) = agent_slot.try_lock() else {
        return;
    };
    let Some(agent) = g.as_mut() else {
        return;
    };
    // Existing balance view (local cache/stats only, never the network).
    // An account without a balance source is never exhausted.
    let budget_ok = crate::paths::nanopi_home()
        .as_deref()
        .is_none_or(|home| !crate::provider::balance::exhausted_for_routing(home, &app.account_id));
    if agent.idle_compact_precheck(budget_ok).is_err() {
        return;
    }
    drop(g);
    let token = CancellationToken::new();
    app.idle_compact = Some(token.clone());
    let slot = agent_slot.clone();
    app.compact_task = Some(tokio::spawn(async move {
        let Some(mut a) = slot.lock().await.take() else {
            return CompactOutcome {
                ran: false,
                before: 0,
                after: 0,
                usage: Default::default(),
                endpoint_usage: Default::default(),
                turn_count: 0,
            };
        };
        let before = a.context.estimate_chars();
        let ran = a.idle_compact_now(token).await;
        let out = CompactOutcome {
            ran,
            before,
            after: a.context.estimate_chars(),
            usage: a.usage_total.clone(),
            endpoint_usage: a.main_usage.current().clone(),
            turn_count: a.turn_count,
        };
        *slot.lock().await = Some(a);
        out
    }));
}

/// Run the resume gate right after a session is loaded (`--continue`,
/// `/resume`, fork, import) instead of on the first message. Background,
/// like [`start_idle_compact`]: the agent leaves its slot for the check,
/// so input typed meanwhile queues in `compact_queue`. The pass reports
/// through `idle_compact`, so a skip (`ran == false`) stays silent and a
/// commit shows the usual `CompactFinished` line. The check ignores the
/// token: a resume pass is not cancelled by input, the input just waits.
/// No-op when the gate is not armed or the slot is busy (the start of the
/// next turn still runs the check).
pub(in crate::mode::tui) fn start_resume_compact(
    app: &mut App,
    agent_slot: &Arc<Mutex<Option<Agent>>>,
) -> bool {
    if app.compact_task.is_some() {
        return false;
    }
    let Ok(g) = agent_slot.try_lock() else {
        return false;
    };
    if !g.as_ref().is_some_and(Agent::compact_gate_pending) {
        return false;
    }
    drop(g);
    app.idle_compact = Some(CancellationToken::new());
    let slot = agent_slot.clone();
    app.compact_task = Some(tokio::spawn(async move {
        let Some(mut a) = slot.lock().await.take() else {
            return CompactOutcome {
                ran: false,
                before: 0,
                after: 0,
                usage: Default::default(),
                endpoint_usage: Default::default(),
                turn_count: 0,
            };
        };
        let before = a.context.estimate_chars();
        let ran = a.check_compact_gate_now().await.unwrap_or(false);
        let out = CompactOutcome {
            ran,
            before,
            after: a.context.estimate_chars(),
            usage: a.usage_total.clone(),
            endpoint_usage: a.main_usage.current().clone(),
            turn_count: a.turn_count,
        };
        *slot.lock().await = Some(a);
        out
    }));
    true
}

/// The input box's frame. While browsing history, the top border names
/// the position: `── History 98/100 ──`.
pub(in crate::mode::tui) fn input_block(position: Option<(usize, usize)>) -> Block<'static> {
    let block = Block::default().borders(Borders::TOP | Borders::BOTTOM);
    match position {
        // A short run of border first, so the label reads as part of
        // the line rather than starting flush at the left edge.
        Some((at, total)) => block.title(Line::from(vec![
            Span::raw("──"),
            Span::styled(
                format!(" History {at}/{total} "),
                Style::default().fg(Color::DarkGray),
            ),
        ])),
        None => block,
    }
}

pub(in crate::mode::tui) fn draw_dock(buf: &mut Buffer, area: Rect, app: &App) {
    draw_dock_at(buf, area, app, std::time::Instant::now());
}

/// [`draw_dock`] with an explicit time for the worker strip and compaction.
pub(in crate::mode::tui) fn draw_dock_at(
    buf: &mut Buffer,
    area: Rect,
    app: &App,
    now: std::time::Instant,
) {
    // The backup import review takes over the whole dock (no input box:
    // it owns every key, and its own hint line replaces the footer).
    if let Some(form) = &app.account_editor {
        form.draw(buf, area, &app.input.as_string());
        return;
    }
    if let Some(b) = &app.backup_import {
        b.view.draw(buf, area);
        return;
    }
    if let Some(e) = &app.profile_editor {
        e.draw(buf, area);
        return;
    }
    if let Some(p) = &app.account_panel {
        p.draw(buf, area);
        return;
    }
    if let Some(a) = &app.ask_user {
        a.view.draw(buf, area);
        return;
    }
    // Is a dropdown overlay open? When one is, it claims the top 4 rows
    // and the input box collapses to a single content line. When none is
    // open, the input box grows into those rows (up to MAX_INPUT_LINES)
    // and scrolls internally to keep the cursor visible.
    let overlay_open = dock_overlay_open(app);
    // The Queued area: manual steers the model has not taken yet,
    // directly above the status strip (the chat / thinking / command
    // line) so a waiting message reads as belonging to the input
    // rather than to the scrollback. Above it, the Pending area holds
    // the prompt sent this turn until the first reply commits it —
    // the two stay separate (Pending above, Queued below, each with
    // its own label). Hidden with nothing waiting or while an overlay
    // owns the dock — see `queued_area_rows` / `pending_area_rows`.
    let pending_rows = pending_area_rows(app);
    let queued_rows = queued_area_rows(app);
    // The live think and tools panes sit above both (`panes.rs`).
    let (think_rows, tools_rows) = dock_pane_rows(app, area);
    let pane_rows = think_rows + tools_rows;
    // Agents strip height (D-01/D-07/D-08, 05-03-PLAN.md rendering_decision).
    // When an overlay is open the overlay wins the top slack: the strip
    // collapses to its header line only, or hides entirely if there would
    // be under 5 slack rows left (keeps menus from ever shrinking).
    let compact = if overlay_open {
        None
    } else {
        crate::agent::compact_progress::snapshot(now)
    };
    // How much of the dock's growth belongs to the strip: everything
    // `dock_extra` reports except the Queued/Pending areas' own rows
    // and the panes' (they grow the dock for their blocks, not for the
    // strip).
    let strip_extra = dock_extra(app, area).saturating_sub(queued_rows + pending_rows + pane_rows);
    let strip_h: u16 = if app.agents_view.is_empty() {
        0
    } else if overlay_open {
        // Rows the overlay would get if the strip took none. With an
        // overlay open the input box is 2 borders + exactly 1 content
        // line (`max_input_lines` below is 1), i.e. 3 — counting it as
        // 2 here overstated the slack by a row and let the strip take
        // one anyway, shrinking the dropdown it was meant to protect.
        let base_slack = area.height.saturating_sub(1 + 3 + FOOTER_ROWS); // status + input + footer
        if base_slack < OVERLAY_MIN_ROWS {
            0
        } else {
            1
        }
    } else {
        // Rows the dock grew by for the strip (see `wanted_dock_height`).
        let height =
            agents_strip::strip_height(&app.agents_view, app.term_rows, app.agents_strip_expanded)
                .min(4)
                .saturating_add(strip_extra);
        let reserved = 1
            + 3
            + FOOTER_ROWS
            + queued_rows
            + pending_rows
            + pane_rows
            + if compact.is_some() {
                crate::mode::compact_bar::HEIGHT
            } else {
                0
            };
        height.min(area.height.saturating_sub(reserved))
    };
    // The live compaction panel takes the top slack unless a menu does.
    // Dream's live panel, when no compaction (which wins) or menu shows.
    let dream = if overlay_open || compact.is_some() {
        None
    } else {
        crate::memory::dream_progress::snapshot()
    };
    let compact_h = if compact.is_some() {
        crate::mode::compact_bar::HEIGHT as usize
    } else if dream.is_some() {
        crate::mode::compact_bar::DREAM_HEIGHT as usize
    } else {
        0
    };
    let max_input_lines = if overlay_open {
        1
    } else {
        MAX_INPUT_LINES
            .saturating_sub((strip_h.saturating_sub(strip_extra)) as usize + compact_h)
            .max(1)
    };
    // Content width available for the input text: full dock width minus
    // the 2-column `> ` marker (the box has no left/right border). Wrap
    // the buffer to that width so long lines occupy several display rows
    // instead of running off the right edge.
    let input_width = (area.width as usize).saturating_sub(2);
    let secret = app
        .profile_wizard
        .as_ref()
        .is_some_and(|w| w.flow.asking_secret())
        || app.account_editor.as_ref().is_some_and(AccountForm::masked)
        || app
            .backup_prompt
            .as_ref()
            .is_some_and(crate::backup::cli::Prompt::masked);
    let masked = [if app.input.is_empty() {
        String::new()
    } else {
        "••••".into()
    }];
    // Paste/image chips are drawn as their `[paste#N · N lines]` labels;
    // the buffer (and what Enter submits) keeps the original text.
    let (shown_lines, shown_cursor) = app.input.display();
    let (lines, cursor) = if secret {
        (masked.as_slice(), (0, masked[0].len()))
    } else {
        (shown_lines.as_slice(), shown_cursor)
    };
    let (wrapped_rows, cursor_display_index) = wrap_input_lines(lines, input_width, cursor);
    let input_content_h = wrapped_rows.len().clamp(1, max_input_lines) as u16;

    // An overlay (palette, picker…) squeezes the box to one content row.
    // A long line then used to render only its LAST wrapped segment
    // (scroll-window anchored to the cursor), so a pasted path showed
    // `…3ce42b.png (line 1/1)` and looked truncated from the FRONT while
    // the buffer was fine. With a single visible row, anchor at the
    // START of the cursor's line instead and mark the tail with `…`:
    // what is hidden is what FOLLOWS, which is what a one-row box means
    // everywhere else, and the head of the line — the part that
    // disambiguates `/tmp/…` from `p/…` — stays visible. Secrets keep
    // the masked rendering (nothing of a secret should be shown anyway).
    let (cursor_display_index, single_row_marker) =
        if max_input_lines == 1 && wrapped_rows.len() > 1 && !secret {
            let (crow, _) = cursor;
            let head = wrapped_rows
                .iter()
                .position(|r| r.logical_row == crow)
                .unwrap_or(cursor_display_index);
            (head, true)
        } else {
            (cursor_display_index, false)
        };

    // Layout: [overlay/top-slack] + think + tools + pending(pending_rows) +
    // queued(queued_rows) + status(1) + input(2 border+content) +
    // footer(2) + strip(strip_h). `Min(0)` absorbs the slack at the
    // top so the input box grows upward; when an overlay is open it
    // lands in that same top region. Pending sits above Queued, both
    // directly above the status strip — the chat / thinking / command
    // line — so waiting messages read as part of the input rather
    // than of the scrollback. The agents strip sits at the very
    // bottom, under the footer (Claude Code style), drawn from the row
    // budget the input box would otherwise grow into (ratatui 0.29 cannot
    // grow the fixed inline viewport per frame).
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(0),                      // palette / overlay / slack
            Constraint::Length(think_rows),          // think pane
            Constraint::Length(tools_rows),          // tools pane
            Constraint::Length(pending_rows),        // Pending (this turn's prompt)
            Constraint::Length(queued_rows),         // Queued (hidden when empty)
            Constraint::Length(1),                   // status strip
            Constraint::Length(2 + input_content_h), // input box (borders + content)
            Constraint::Length(1),                   // cwd + branch
            Constraint::Length(1),                   // stats + profile
            Constraint::Length(strip_h),             // agents strip
        ])
        .split(area);

    // ── Overlay menus (dropdown). Priority matches interpret_key:
    // summary > resume > fork > model > slash palette.
    if let Some(confirm) = &app.quit_confirm {
        draw_quit_confirm(buf, chunks[0], confirm);
    } else if let Some(confirm) = &app.profile_delete {
        draw_profile_delete(buf, chunks[0], confirm);
    } else if let Some(m) = &app.summary_prompt {
        draw_menu(buf, chunks[0], m, "summarize branch?");
    } else if let Some(m) = &app.settings_menu {
        draw_menu(buf, chunks[0], m, "settings");
    } else if let Some(m) = &app.keybindings_menu {
        draw_menu(buf, chunks[0], m, "keybindings");
    } else if let Some(m) = &app.resume_picker {
        draw_menu(buf, chunks[0], m, "resume session");
    } else if let Some(m) = &app.agents_picker {
        draw_menu(buf, chunks[0], m, "agent");
    } else if let Some(m) = &app.fork_picker {
        draw_menu(buf, chunks[0], m, "user message");
    } else if let Some(m) = &app.model_picker {
        draw_menu(buf, chunks[0], m, "model");
    } else if let Some(m) = &app.palette {
        draw_palette(buf, chunks[0], m);
    } else if let Some(p) = &compact {
        crate::mode::compact_bar::draw(
            buf,
            chunks[0],
            p,
            now,
            app.compact_queue.len(),
            app.compact_queue.back().map(QueuedTurn::text),
        );
    } else if let Some(p) = &dream {
        crate::mode::compact_bar::draw_dream(buf, chunks[0], p, now);
    }

    draw_think_pane(buf, chunks[1], app);
    draw_tools_pane(buf, chunks[2], app);

    // ── Pending area (this turn's prompt, awaiting its first reply) ─
    // Zero-height (and skipped) without a pending chat or under an
    // overlay; `pending_area_rows` decided that. Sits above the Queued
    // area so the two never blur into one waiting blob: what THIS turn
    // is answering stays the topmost thing in the dock.
    if pending_rows > 0 {
        if let Some(chat) = app.pending_chat.as_ref() {
            draw_pending_area(buf, chunks[3], &chat.preview_text());
        }
    }

    // ── Queued area (waiting manual steers) ──────────────────────
    // Zero-height (and skipped) when nothing waits or an overlay is
    // open; `queued_area_rows` decided that, and the chunk follows.
    if queued_rows > 0 {
        let preview = app.steer_ledger.preview(QUEUED_PREVIEW_ROWS);
        // The force-insert hint (todo-0.19.1 §5): only while the
        // operation is offered — a cancellable request streaming —
        // and under its CURRENT binding, so a rebind shows here too.
        let insert_key =
            (app.status == Status::Streaming && !app.turn_was_cancelled && !app.chat_withdrawn)
                .then(|| {
                    app.bindings
                        .get(crate::keys::ActionId::ForceInsertQueued)
                        .map(|spec| spec.to_string())
                })
                .flatten();
        draw_queued_area(buf, chunks[4], &preview, insert_key.as_deref());
    }

    // ── Status strip ─────────────────────────────────────────────
    // Priority: tool running (blue bar) > turn thinking > blank.
    draw_status_strip(buf, chunks[5], app);

    // ── Agents strip (UI-01, under the footer) ─────────────────────
    if strip_h > 0 {
        let toggle_key_label = app
            .bindings
            .get(crate::keys::ActionId::ToggleAgentsStrip)
            .map(|s| s.to_string())
            .unwrap_or_else(|| "Ctrl+G".to_string());
        let opts = StripOpts {
            expanded: app.agents_strip_expanded,
            term_rows: app.term_rows,
            toggle_key_label,
            now,
        };
        agents_strip::draw_agents_strip(buf, chunks[9], &app.agents_view, &opts);
    }

    // ── Input box ────────────────────────────────────────────────
    // The box shows up to `input_content_h` buffer lines, scrolling so
    // the cursor's line stays visible. The bordered block is
    // (2 + input_content_h) rows total (top ─, content…, bottom ─).
    let (cursor_row, cursor_col) = cursor;
    let total = wrapped_rows.len();
    let visible = input_content_h as usize;
    let (start, end) = input_scroll_window(cursor_display_index, total, visible);

    let marker_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let mut input_lines: Vec<Line> = Vec::with_capacity(end - start);
    for idx in start..end {
        let dr = &wrapped_rows[idx];
        let line = lines.get(dr.logical_row).map(String::as_str).unwrap_or("");
        let text = &line[dr.start..dr.end.min(line.len())];
        // Head-anchored single-row view: the rest of the line does not
        // fit. Clip the text one column early so the `…` marker is
        // never pushed off the right edge (a clipped `…` is no marker
        // at all — the tail marker is the whole point). Applies to the
        // cursor row too, which the head row normally IS.
        let head_clip = single_row_marker && idx == cursor_display_index;
        let text: String = if head_clip {
            use unicode_segmentation::UnicodeSegmentation;
            use unicode_width::UnicodeWidthStr;
            // `> ` marker, the reverse-video cursor cell, and `…` each
            // take a column before the marker can land on-screen.
            let budget = area
                .width
                .saturating_sub(2)
                .saturating_sub(1) // cursor cell
                .saturating_sub(1) // … marker
                as usize;
            let mut out = String::new();
            let mut w = 0usize;
            for g in text.graphemes(true) {
                let cw = g.width();
                if w + cw > budget {
                    break;
                }
                out.push_str(g);
                w += cw;
            }
            out
        } else {
            text.to_string()
        };
        let text = text.as_str();
        // Prompt marker on the first wrapped segment of the first logical
        // line; continuation / wrapped rows get a matching 2-space indent
        // so text stays column-aligned.
        let marker = if dr.logical_row == 0 && dr.is_first {
            "> "
        } else {
            "  "
        };
        let mut spans: Vec<Span> = vec![Span::styled(marker, marker_style)];
        // With the keyboard on the agent panel the input box shows no cursor
        // and says how to get back (design §4.3).
        let panel_focused = app.agent_panel_id.is_some()
            && app.agent_focus == crate::mode::agent_panel::Focus::Panel;
        if panel_focused {
            spans.push(Span::styled(
                text.to_string(),
                Style::default().fg(Color::DarkGray),
            ));
            if idx == cursor_display_index {
                spans.push(Span::styled(
                    format!(
                        "{}focus is on the panel · {} to return",
                        if text.is_empty() { "" } else { "  " },
                        focus_key_label(app)
                    ),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::ITALIC),
                ));
            }
        } else if idx == cursor_display_index {
            // Cursor column is a byte offset into the logical line; make
            // it relative to this display segment.
            use unicode_segmentation::UnicodeSegmentation;
            let rel = cursor_col.saturating_sub(dr.start).min(text.len());
            // Snap to a grapheme start so the cursor block covers a whole
            // combined character (ZWJ emoji, base + combining mark).
            let rel = if rel == text.len() {
                rel
            } else {
                text.grapheme_indices(true)
                    .take_while(|(i, _)| *i <= rel)
                    .last()
                    .map_or(0, |(i, _)| i)
            };
            let (pre, post) = split_at_col(text, rel);
            spans.push(Span::raw(pre.to_string()));
            // Reverse-video block as cursor; grapheme under it or a space.
            let cursor_char = post.graphemes(true).next().unwrap_or(" ");
            spans.push(Span::styled(
                cursor_char.to_string(),
                Style::default().add_modifier(Modifier::REVERSED),
            ));
            spans.push(Span::raw(
                post.get(cursor_char.len()..).unwrap_or("").to_string(),
            ));
            if let Some(note) = &app.status_note {
                spans.push(Span::raw("  "));
                spans.push(Span::styled(
                    format!("({note})"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::ITALIC),
                ));
            }
        } else {
            spans.push(Span::raw(text.to_string()));
        }
        // …and say what was hidden, right where the text stops.
        if head_clip {
            spans.push(Span::styled(
                "…",
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            ));
        }
        // Only when the buffer overflows the box do we hint at scroll
        // position — shown once, on the top visible row.
        if total > visible && idx == start {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(
                format!("(line {}/{})", cursor_row + 1, lines.len()),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            ));
        }
        input_lines.push(Line::from(spans));
    }
    let input_para = Paragraph::new(input_lines).block(input_block(app.input.history_position()));
    input_para.render(chunks[6], buf);

    let width = |row: usize| chunks[row + 2].width as usize;
    let cwd = crate::render::status_line::cwd_display(&app.cwd);
    // Cached: a redraw never touches the filesystem (see `refresh_git_branch`).
    let branch = app.git_branch.branch.as_str();
    Paragraph::new(location_footer(app, &cwd, branch, width(5))).render(chunks[7], buf);
    Paragraph::new(stats_footer(app, width(6))).render(chunks[8], buf);
}
