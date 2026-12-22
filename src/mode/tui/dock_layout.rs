use super::*;

/// The read-only live agent panel while it is open: a full-screen
/// terminal on the alternate screen, and what it shows.
pub(super) struct AgentPanel {
    pub(super) term: Term,
    /// `None` while the Trace panel has the right column.
    pub(super) view: Option<crate::mode::agent_panel::PanelView>,
    pub(super) screen: AgentPanelScreen,
}

/// Owns the screen switch from the first write, including setup failures.
pub(super) struct AgentPanelScreen(pub(super) bool);

impl AgentPanelScreen {
    pub(super) fn leave(&mut self) -> io::Result<()> {
        crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen)?;
        self.0 = false;
        Ok(())
    }
}

impl Drop for AgentPanelScreen {
    fn drop(&mut self) {
        if self.0 {
            let _ = self.leave();
            crate::mode::agent_panel::release();
            if std::thread::panicking() {
                let _ = disable_raw_mode();
                crate::render::raw_tty::set_raw_mode(false);
                let _ = crossterm::execute!(
                    io::stdout(),
                    DisableBracketedPaste,
                    crossterm::cursor::Show
                );
            }
        }
    }
}

pub(super) fn dock_overlay_open(app: &App) -> bool {
    app.quit_confirm.is_some()
        || app.profile_delete.is_some()
        || app.summary_prompt.is_some()
        || app.resume_picker.is_some()
        || app.agents_picker.is_some()
        || app.fork_picker.is_some()
        || app.model_picker.is_some()
        || app.palette.is_some()
        || app.settings_menu.is_some()
        || app.keybindings_menu.is_some()
}

/// Grow only for optional running-worker detail rows, and only on a tall
/// terminal. Compact worker rows still use the existing input slack.
pub(super) fn wanted_dock_height(app: &App) -> u16 {
    wanted_dock_height_at(app, app.agents_view.draw_width(), app.term_rows)
}

/// [`wanted_dock_height`] for a dock drawn `width` columns wide. The agent
/// panel draws the dock in the left column of its split, which is narrower
/// than the terminal: long activity labels then need continuation rows the
/// full-width measurement did not count, so the height has to be re-derived
/// at the width that will actually be drawn.
pub(super) fn wanted_dock_height_at(app: &App, width: u16, term_rows: u16) -> u16 {
    if app.account_editor.is_some() {
        return crate::mode::overlay::wanted_height(term_rows, DOCK_HEIGHT);
    }
    if app.backup_import.is_some() {
        return crate::mode::backup_import::ImportView::wanted_height(term_rows, DOCK_HEIGHT);
    }
    if app.profile_editor.is_some() {
        return crate::mode::profile_editor::ProfileEditor::wanted_height(term_rows, DOCK_HEIGHT);
    }
    if app.account_panel.is_some() {
        return crate::mode::account_panel::AccountPanel::wanted_height(term_rows, DOCK_HEIGHT);
    }
    if app.ask_user.is_some() {
        return crate::mode::ask_user::AskView::wanted_height(term_rows, DOCK_HEIGHT);
    }
    // The Queued area grows the dock exactly like the strip does —
    // and hides under the same conditions, so `draw_dock`'s layout and
    // this height always agree (a mismatch would squeeze the input
    // box, since the fixed rows would no longer fit). The Pending
    // preview sits above it and grows the dock by the same rule.
    if app.quit_confirm.is_some() {
        return DOCK_HEIGHT + QUIT_CONFIRM_EXTRA_ROWS;
    }
    let queued = queued_area_rows(app) + pending_area_rows(app);
    if dock_overlay_open(app) {
        return DOCK_HEIGHT + queued;
    }
    let base = base_dock_height(app, width, term_rows);
    let (think, tools) = panes_for(app, base, term_rows);
    base + think + tools
}

/// The dock's height without the think and tools panes, with no overlay.
fn base_dock_height(app: &App, width: u16, term_rows: u16) -> u16 {
    let queued = queued_area_rows(app) + pending_area_rows(app);
    let compact = agents_strip::strip_height(&app.agents_view, term_rows, false);
    let desired = if term_rows >= agents_strip::DETAIL_TERM_ROWS {
        agents_strip::detailed_strip_height_at(&app.agents_view, width)
    } else {
        compact
    };
    // Leave some conversation visible and keep the input usable.
    let growth = desired.saturating_sub(compact.min(4));
    DOCK_HEIGHT
        .saturating_add(queued)
        .saturating_add(growth)
        .min(
            term_rows
                .saturating_sub(3)
                .max(DOCK_HEIGHT.saturating_add(queued)),
        )
}

/// Pane rows for a `base`-high dock: what fits while leaving a quarter of
/// the screen (at least 3 rows) to the conversation.
fn panes_for(app: &App, base: u16, term_rows: u16) -> (u16, u16) {
    let conversation = (term_rows / 4).max(3);
    pane_heights(
        app,
        term_rows.saturating_sub(conversation).saturating_sub(base),
    )
}

/// Think and tools pane rows of a dock drawn in `area`.
pub(super) fn dock_pane_rows(app: &App, area: Rect) -> (u16, u16) {
    let base = base_dock_height(app, area.width, app.term_rows);
    let (think, tools) = panes_for(app, base, app.term_rows);
    let room = area
        .height
        .saturating_sub(DOCK_HEIGHT + queued_area_rows(app) + pending_area_rows(app));
    let tools = tools.min(room);
    (think.min(room - tools), tools)
}

/// Rows the dock's `Queued` area needs: one header, up to
/// [`QUEUED_PREVIEW_ROWS`] message previews, and a remainder line when
/// more are waiting. Zero when nothing waits, when a dropdown overlay
/// owns the top of the dock (the menu wins the slack, exactly like the
/// compaction bar), or when the terminal cannot hold `DOCK_HEIGHT` plus
/// the area without pushing the dock off-screen — hidden beats broken.
pub(super) fn queued_area_rows(app: &App) -> u16 {
    if dock_overlay_open(app) {
        return 0;
    }
    let total = app.steer_ledger.len();
    if total == 0 {
        return 0;
    }
    area_rows_for(total as u16, app.term_rows)
}

/// Rows the dock's `Pending` area needs: the same shape as the Queued
/// area — one header, up to [`QUEUED_PREVIEW_ROWS`] preview lines, and
/// a remainder line beyond that. Shown between Enter and the first
/// reply (the window `app.pending_chat` covers); hidden while an
/// overlay owns the dock, or when the terminal cannot hold the dock
/// plus the area.
pub(super) fn pending_area_rows(app: &App) -> u16 {
    if dock_overlay_open(app) {
        return 0;
    }
    let Some(chat) = app.pending_chat.as_ref() else {
        return 0;
    };
    // Multi-line prompts preview line-broken (not collapsed like the
    // Queued steers): the pending window is short and the shape of the
    // message is part of what the user double-checks in it.
    let total = chat.preview_text().lines().count().max(1) as u16;
    area_rows_for(total, app.term_rows)
}

/// Header + up to [`QUEUED_PREVIEW_ROWS`] previews + optional remainder,
/// clamped so `DOCK_HEIGHT` + the area still fits the terminal — hidden
/// beats broken, the same rule `queued_area_rows` has always applied.
pub(super) fn area_rows_for(total: u16, term_rows: u16) -> u16 {
    let shown = total.min(QUEUED_PREVIEW_ROWS as u16);
    let want = 1 + shown + u16::from(total > QUEUED_PREVIEW_ROWS as u16);
    if DOCK_HEIGHT + want > term_rows {
        return 0;
    }
    want
}

/// Message previews the `Queued` area draws before the remainder line.
pub(super) const QUEUED_PREVIEW_ROWS: usize = 3;

/// Rows the dock has grown by for the agents strip, as far as `area`
/// actually has them.
pub(super) fn dock_extra(app: &App, area: Rect) -> u16 {
    app.dock_h
        .saturating_sub(DOCK_HEIGHT)
        .min(area.height.saturating_sub(DOCK_HEIGHT))
}

/// On resize, anchor the inline viewport from its previous top, clamped
/// so the dock still fits. Ratatui 0.29 otherwise queries the cursor in
/// `resize`, which races with the active EventStream.
pub(super) fn sync_inline_size(term: &mut Term) -> Result<Size> {
    let screen = term.size()?;
    let prev = term.backend_mut().inline_size;
    if prev != Some(screen) {
        let old = term.get_frame().area();
        // A dock pinned to the bottom stays pinned: terminals keep the
        // cursor row anchored to the bottom when they grow (pulling
        // scrollback down) or shrink (pushing lines up), so the old y
        // would leave a gap under the footer and the `clear` in `resize`
        // would wipe the body rows that were pulled down.
        let pinned = prev.is_some_and(|p| old.y.saturating_add(old.height) == p.height);
        let top = if pinned {
            screen.height.saturating_sub(old.height)
        } else {
            old.y.min(screen.height.saturating_sub(old.height))
        };
        // `resize` subtracts (last known cursor y - old viewport top) from
        // the cursor it queries, so record the old top as the last known
        // cursor (offset 0) and put the real cursor at the new top.
        term.set_cursor_position((0, old.y))?;
        ratatui::backend::Backend::set_cursor_position(term.backend_mut(), (0, top))?;
        term.backend_mut().cursor = Some((0, top).into());
        term.resize(Rect::from((ratatui::layout::Position::ORIGIN, screen)))?;
        term.backend_mut().inline_size = Some(screen);
    }
    Ok(screen)
}

/// The new viewport's top. A bottom-pinned dock stays at the bottom
/// when it shrinks, except with `keep_top` (a pane went away): there the
/// top stays put, so the rows freed are below the dock, where the next
/// scrollback lines fill them, rather than a blank block in the middle
/// of the conversation.
pub(super) fn dock_top(old: Rect, screen_height: u16, height: u16, keep_top: bool) -> u16 {
    let bottom = old.y.saturating_add(old.height).min(screen_height);
    if height < old.height && !keep_top {
        bottom.saturating_sub(height)
    } else {
        old.y
    }
}

/// Rebuild the inline viewport at a new height. ratatui 0.29 cannot
/// resize an inline viewport in place, so the dock is cleared and a new
/// one is anchored to the old one's position. Growing pushes the
/// scrollback up; shrinking keeps a bottom-pinned dock at the bottom.
pub(super) fn set_dock_height(
    term: &mut Term,
    app: &mut App,
    height: u16,
    keep_top: bool,
) -> Result<()> {
    let old = term.get_frame().area();
    let screen = term.size()?;
    let top = dock_top(old, screen.height, height, keep_top);
    term.clear()?;
    term.set_cursor_position((0, top))?;
    *term = Terminal::with_options(
        DockBackend::at(ratatui::layout::Position { x: 0, y: top }),
        TerminalOptions {
            viewport: Viewport::Inline(height),
        },
    )?;
    term.backend_mut().inline_size = Some(screen);
    app.dock_h = height;
    Ok(())
}

/// Draw the screen: the inline dock normally, the full-screen split while
/// the agent panel is open. Every redraw goes through here.
pub(super) fn redraw(term: &mut Term, app: &mut App) -> Result<()> {
    if !crate::diagnostics::enabled() {
        return redraw_inner(term, app);
    }
    crate::diagnostics::ui_phase(crate::diagnostics::UiPhase::Render);
    let mut span = crate::diagnostics::Span::new(
        crate::diagnostics::Metric::Redraw,
        crate::diagnostics::Label::None,
    );
    let result = redraw_inner(term, app);
    span.finish(result.is_ok());
    result
}

pub(super) fn redraw_inner(term: &mut Term, app: &mut App) -> Result<()> {
    if let Some(mut p) = app.agent_panel.take() {
        let r = {
            let AgentPanel {
                term: full, view, ..
            } = &mut p;
            full.draw(|f| {
                let area = f.area();
                draw_split(f.buffer_mut(), area, app, view.as_ref());
            })
            .map(|_| ())
        };
        app.agent_panel = Some(p);
        return r.map_err(Into::into);
    }
    let screen = sync_inline_size(term)?;
    // The inline dock spans the terminal, so that is the width its strip is
    // measured at (the panel split records the narrower left column instead).
    app.agents_view.note_draw_area(screen.width, app.term_rows);
    let want = wanted_dock_height(app);
    let (think, tools) = dock_pane_rows(
        app,
        Rect {
            x: 0,
            y: 0,
            width: screen.width,
            height: want,
        },
    );
    if want != app.dock_h {
        let keep_top = think + tools < app.panes.dock_rows;
        set_dock_height(term, app, want, keep_top)?;
    }
    app.panes.dock_rows = think + tools;
    term.draw(|f| {
        let area = f.area();
        draw_dock(f.buffer_mut(), area, app);
    })?;
    Ok(())
}

/// Re-derive `app.dock_h` for the split's left column and return the dock
/// area to draw in. The inline viewport is not touched: the panel lives on
/// the alternate screen, and `close_agent_panel` re-syncs the inline one.
/// Cheap and pure over `App`, so it runs on every split frame — that keeps
/// the height right through agent state changes (a worker starting or
/// finishing adds or drops a detail row) and through resizes.
pub(super) fn split_dock_height(app: &mut App, left: Rect) -> u16 {
    // Measure at the left column: the strip's continuation rows and the
    // detailed-layout check both depend on the width it is drawn in.
    app.agents_view.note_draw_area(left.width, app.term_rows);
    let want = wanted_dock_height_at(app, left.width, app.term_rows);
    // Never taller than the column it lives in (the conversation keeps
    // whatever is left; the existing wrap cap still limits the extra rows).
    app.dock_h = want.min(left.height);
    app.dock_h
}

/// Left: the recent conversation above the usual dock. Right: the agent
/// panel (`view`), or the Trace panel when there is no agent view.
pub(super) fn draw_split(
    buf: &mut Buffer,
    area: Rect,
    app: &mut App,
    view: Option<&crate::mode::agent_panel::PanelView>,
) {
    use crate::mode::agent_panel as ap;
    let focus = app.agent_focus;
    // A narrow Trace panel shows one side at a time: the focused one,
    // and always the console while a question waits for an answer.
    let full = view.is_none() && area.width < TRACE_SPLIT_MIN;
    if full && focus == ap::Focus::Panel && !dock_taken_over(app) && app.sudo_pending.is_none() {
        draw_trace_panel(buf, area, app);
        return;
    }
    let (left, right) = if full {
        (area, Rect { width: 0, ..area })
    } else {
        ap::split(area)
    };
    let dock_h = split_dock_height(app, left);
    let convo = Rect {
        height: left.height - dock_h,
        ..left
    };
    let dock = Rect {
        y: left.y + convo.height,
        height: dock_h,
        ..left
    };
    ap::draw_conversation(buf, convo);
    draw_dock(buf, dock, app);
    if full {
        return;
    }
    match view {
        Some(view) => {
            let ctx = ap::PanelCtx::new(focus, focus_key_label(app), panel_position(app, &view.id));
            ap::draw_panel(buf, right, view, std::time::Instant::now(), &ctx);
        }
        None => draw_trace_panel(buf, right, app),
    }
    // The side without the keyboard is dimmed (design §4.3); the double
    // border and `● focus` still tell the two apart without colour.
    let dimmed = if focus == ap::Focus::Panel {
        left
    } else {
        right
    };
    buf.set_style(dimmed, Style::default().add_modifier(Modifier::DIM));
}

/// `(1-based position, total)` of agent `id` in the panel's agent order.
pub(super) fn panel_position(_app: &App, id: &str) -> Option<(usize, usize)> {
    let reg = crate::agent_registry::global()?;
    position_in(&reg.snapshot(), id)
}

pub(super) fn position_in(
    snapshot: &[crate::agent_registry::AgentEntry],
    id: &str,
) -> Option<(usize, usize)> {
    let order = agent_detail::order_ids(snapshot, std::time::Instant::now());
    let at = order.iter().position(|x| x == id)?;
    Some((at + 1, order.len()))
}

/// Panel focus `[` / `]`: show the previous (`-1`) / next (`+1`) agent in
/// the picker's order, wrapping around. Same panel, same tab, scroll back at
/// the tail; nothing else moves (design §4.12).
pub(super) fn cycle_agent_panel(term: &mut Term, app: &mut App, delta: i32) -> Result<()> {
    let Some(reg) = crate::agent_registry::global() else {
        return Ok(());
    };
    cycle_agent_panel_in(term, app, &reg.snapshot(), delta)
}

/// [`cycle_agent_panel`] over an explicit registry snapshot.
pub(super) fn cycle_agent_panel_in(
    term: &mut Term,
    app: &mut App,
    snapshot: &[crate::agent_registry::AgentEntry],
    delta: i32,
) -> Result<()> {
    let Some(cur) = app.agent_panel_id.clone() else {
        return Ok(());
    };
    let order = agent_detail::order_ids(snapshot, std::time::Instant::now());
    let n = order.len() as i32;
    let Some(at) = order.iter().position(|x| *x == cur) else {
        return Ok(());
    };
    if n < 2 {
        return Ok(());
    }
    let next = (at as i32 + delta).rem_euclid(n) as usize;
    show_agent_in_panel(term, app, snapshot, &order[next])
}

/// Swap the agent shown by the already-open panel, keeping its tab. No
/// alternate-screen round trip: the terminal, the held scrollback and the
/// focus all stay as they are.
fn show_agent_in_panel(
    term: &mut Term,
    app: &mut App,
    snapshot: &[crate::agent_registry::AgentEntry],
    id: &str,
) -> Result<()> {
    let Some(entry) = snapshot.iter().find(|e| e.id == id) else {
        return insert_line(
            term,
            Line::from(Span::styled(
                format!("no agent {id} in this session"),
                Style::default().fg(Color::Yellow),
            )),
        );
    };
    let label = panel_label(snapshot, id);
    let mut view = crate::mode::agent_panel::PanelView::new(entry, label);
    if let Some(p) = app.agent_panel.as_mut() {
        if let Some(old) = p.view.as_ref() {
            view.show_tab(old.tab());
        }
        p.view = Some(view);
    }
    app.trace_view = None;
    app.agent_panel_id = Some(id.to_string());
    redraw(term, app)
}

fn panel_label(snapshot: &[crate::agent_registry::AgentEntry], id: &str) -> Option<String> {
    agent_detail::collect_rows(snapshot, std::time::Instant::now())
        .into_iter()
        .find(|r| r.id == id)
        .and_then(|r| r.label.or(r.role))
}

/// The key currently bound to `FocusSwitch`, as `Display` shows it (never a
/// hard-coded name: the user may have rebound it).
pub(super) fn focus_key_label(app: &App) -> String {
    app.bindings
        .get(crate::keys::ActionId::FocusSwitch)
        .map_or_else(|| "(unbound)".to_string(), |s| s.to_string())
}

/// Whether the right column is open (agent or Trace panel).
pub(super) fn side_panel_open(app: &App) -> bool {
    app.agent_panel_id.is_some() || app.trace_view.is_some()
}

/// Show a transient panel hint in the dock's status note for `ttl`.
pub(super) fn set_panel_note(app: &mut App, note: String, ttl: std::time::Duration) {
    app.status_note = Some(note);
    app.panel_note_until = Some(std::time::Instant::now() + ttl);
}

/// Open the live panel for agent `id`: enter the alternate screen and
/// start holding scrollback output for later.
pub(super) fn open_agent_panel(term: &mut Term, app: &mut App, id: &str) -> Result<()> {
    let Some(reg) = crate::agent_registry::global() else {
        return insert_line(
            term,
            Line::from(Span::styled(
                "no agent registry in this session",
                Style::default().fg(Color::Yellow),
            )),
        );
    };
    open_agent_panel_in(term, app, &reg.snapshot(), id)
}

/// [`open_agent_panel`] over an explicit registry snapshot.
pub(super) fn open_agent_panel_in(
    term: &mut Term,
    app: &mut App,
    snapshot: &[crate::agent_registry::AgentEntry],
    id: &str,
) -> Result<()> {
    let snapshot = snapshot.to_vec();
    let Some(entry) = snapshot.iter().find(|e| e.id == id) else {
        return insert_line(
            term,
            Line::from(Span::styled(
                format!("no agent {id} in this session"),
                Style::default().fg(Color::Yellow),
            )),
        );
    };
    if app.agent_panel.is_some() {
        // Already open: switch in place (design §4.12) and hand the
        // keyboard to the panel, as any open does.
        app.agent_focus = crate::mode::agent_panel::Focus::Panel;
        return show_agent_in_panel(term, app, &snapshot, id);
    }
    let label = panel_label(&snapshot, id);
    let view = crate::mode::agent_panel::PanelView::new(entry, label);
    app.trace_view = None;
    app.agent_panel_id = Some(id.to_string());
    enter_split(term, app, Some(view))
}

/// Ctrl+T: open the Trace panel in the right column (taking it over from
/// an open agent panel), or close it.
pub(super) fn toggle_trace_panel(term: &mut Term, app: &mut App) -> Result<()> {
    if app.trace_view.is_some() {
        return close_agent_panel(term, app);
    }
    app.trace_view = Some(TraceView::default());
    app.agent_panel_id = None;
    app.agent_focus = crate::mode::agent_panel::Focus::Panel;
    if let Some(p) = app.agent_panel.as_mut() {
        p.view = None;
        return redraw(term, app);
    }
    enter_split(term, app, None)
}

/// Enter the alternate screen with the split and start holding scrollback.
fn enter_split(
    term: &mut Term,
    app: &mut App,
    view: Option<crate::mode::agent_panel::PanelView>,
) -> Result<()> {
    // Unit tests must not switch the developer's real terminal.
    let screen = AgentPanelScreen(!cfg!(test));
    if !cfg!(test) {
        crossterm::execute!(io::stdout(), crossterm::terminal::EnterAlternateScreen)?;
    }
    let mut full = Terminal::new(DockBackend::new())?;
    full.clear()?;
    crate::mode::agent_panel::hold();
    // Opening always hands the keyboard to the panel (design §4.8).
    app.agent_focus = crate::mode::agent_panel::Focus::Panel;
    app.agent_panel = Some(AgentPanel {
        term: full,
        view,
        screen,
    });
    if !app.agent_focus_hint_shown {
        app.agent_focus_hint_shown = true;
        let note = format!(
            "{} switches focus; rebind it in /settings → Keybindings",
            focus_key_label(app)
        );
        set_panel_note(app, note, std::time::Duration::from_secs(6));
    }
    redraw(term, app)
}

/// Close the panel: back to the inline screen, then write everything held
/// back meanwhile into the real scrollback.
pub(super) fn close_agent_panel(term: &mut Term, app: &mut App) -> Result<()> {
    app.agent_panel_id = None;
    app.trace_view = None;
    app.agent_focus = crate::mode::agent_panel::Focus::Console;
    let Some(mut panel) = app.agent_panel.take() else {
        return Ok(());
    };
    let leave = panel.screen.leave();
    let held = crate::mode::agent_panel::release();
    leave?;
    // The inline viewport did not receive resize events on the alternate
    // screen; synchronize it before inserting any rows into scrollback.
    sync_inline_size(term)?;
    for rec in held {
        let spans: Vec<Span> = rec
            .spans
            .into_iter()
            .map(|(t, st)| Span::styled(t, st))
            .collect();
        match rec.bg {
            Some(bg) => insert_line_bg_raw(term, Line::from(spans), Some(bg))?,
            None => insert_line_raw(term, Line::from(spans))?,
        }
    }
    term.clear()?;
    redraw(term, app)
}

/// Insert a line into scrollback above the viewport. Wraps to
/// multiple rows when the content exceeds the terminal width so long
/// assistant replies stay visible instead of getting silently
/// truncated at the right edge (matches PI's wrapping — see
/// SCR-20260808-sihi.png).
pub(super) fn insert_line(term: &mut Term, line: Line<'_>) -> Result<()> {
    if crate::mode::agent_panel::record(&line, None) {
        return Ok(());
    }
    insert_line_raw(term, line)
}

/// [`insert_line`] without recording: writes straight to scrollback.
pub(super) fn insert_line_raw(term: &mut Term, line: Line<'_>) -> Result<()> {
    insert_line_bg_raw(term, line, None)
}

/// Wrap styled graphemes by display columns, preserving indentation and
/// breaking at a space when possible. Long unbroken text (including CJK)
/// wraps without dropping characters; tabs expand, zero-width characters
/// stay attached, combined emoji are never split (see
/// [`crate::render::layout::wrap_line`]).
pub(super) fn wrap_scrollback(
    line: &Line<'_>,
    width: usize,
    base: Style,
) -> Vec<Vec<(Span<'static>, usize)>> {
    crate::render::layout::wrap_line(line, width, base)
}

/// Insert one line with an optional full-row background style. If
/// `bg_style` is Some, unset cells beyond the text get that style
/// (PI's "user echo" gray bar effect).
pub(super) fn insert_line_bg(
    term: &mut Term,
    line: Line<'_>,
    bg_style: Option<Style>,
) -> Result<()> {
    if crate::mode::agent_panel::record(&line, bg_style) {
        return Ok(());
    }
    insert_line_bg_raw(term, line, bg_style)
}
