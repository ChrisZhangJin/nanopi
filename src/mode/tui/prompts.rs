use super::*;

// ─────────────────────────────────────────────────────────────────────
// sudo confirmation (`crate::sudo`, `[sudo] mode = "ask"`)
// ─────────────────────────────────────────────────────────────────────

/// Called on every tick. Shows the next queued sudo request, or drops
/// the shown one if the tool call that asked has gone away (its turn
/// was cancelled). One request at a time; the rest wait in the queue.
pub(super) fn poll_sudo_request(term: &mut Term, app: &mut App) -> Result<()> {
    if let Some(req) = &app.sudo_pending {
        if req.is_abandoned() {
            app.sudo_pending = None;
            app.status_note = None;
            insert_line(
                term,
                Line::from(Span::styled(
                    "  sudo request withdrawn (the turn was cancelled)",
                    Style::default().fg(Color::DarkGray),
                )),
            )?;
        }
        return Ok(());
    }
    let Some(req) = crate::sudo::take_request() else {
        return Ok(());
    };
    if req.is_abandoned() {
        return Ok(());
    }
    insert_line(
        term,
        Line::from(Span::styled(
            "⚠ sudo requested — this command will run as root:",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
    )?;
    // Model-written text: strip control characters (escape sequences)
    // line by line, so a multi-line command keeps its shape.
    for line in req.command.lines() {
        insert_line(
            term,
            Line::from(Span::styled(
                format!("    {}", crate::mode::agents_strip::sanitize(line)),
                Style::default().fg(Color::Yellow),
            )),
        )?;
    }
    insert_line(
        term,
        Line::from(Span::styled(
            "  allow?  y = run it   n / Esc / Enter = refuse",
            Style::default().fg(Color::Yellow),
        )),
    )?;
    app.status_note = Some("sudo: allow? [y/N]".into());
    app.sudo_pending = Some(req);
    Ok(())
}

/// Key handling while a sudo request is shown. Returns `true` when the
/// key was consumed. Only `y` allows; refusing is the default. Ctrl-C
/// refuses AND falls through, so it still cancels the turn.
pub(super) fn handle_sudo_key(term: &mut Term, app: &mut App, k: KeyEvent) -> Result<bool> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let Some(allow) = sudo_key_decision(k) else {
        return Ok(true);
    };
    if let Some(req) = app.sudo_pending.take() {
        req.answer(allow);
    }
    app.status_note = None;
    let (text, color) = if allow {
        ("  sudo allowed", Color::Green)
    } else {
        ("  sudo refused", Color::Red)
    };
    insert_line(
        term,
        Line::from(Span::styled(text, Style::default().fg(color))),
    )?;
    Ok(!(ctrl && k.code == KeyCode::Char('c')))
}

/// The pure part of [`handle_sudo_key`]: `Some(true)` allow,
/// `Some(false)` refuse, `None` ignore (swallowed, nothing decided).
pub(super) fn sudo_key_decision(k: KeyEvent) -> Option<bool> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    match k.code {
        KeyCode::Char('c') if ctrl => Some(false),
        KeyCode::Char('y') | KeyCode::Char('Y') if !ctrl => Some(true),
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Enter => Some(false),
        _ => None,
    }
}

// ─────────────────────────────────────────────────────────────────────
// ask_user (`crate::tool::ask_user`)
// ─────────────────────────────────────────────────────────────────────

/// An open `ask_user` overlay and the request it answers.
pub(super) struct AskUserPrompt {
    pub(super) view: crate::mode::ask_user::AskView,
    pub(super) request: crate::tool::ask_user::AskUserRequest,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum AskUserTick {
    Nothing,
    Opened,
    Withdrawn,
}

/// The state half of [`poll_ask_user`]: close the overlay when the
/// asking tool call is gone (turn cancelled), otherwise open the next
/// request — but never over another prompt: a request waits in the
/// channel while a sudo question or another full-dock overlay is up.
pub(super) fn ask_user_tick(app: &mut App) -> AskUserTick {
    if let Some(p) = &app.ask_user {
        if p.request.is_abandoned() {
            app.ask_user = None;
            return AskUserTick::Withdrawn;
        }
        return AskUserTick::Nothing;
    }
    if app.sudo_pending.is_some()
        || app.backup_import.is_some()
        || app.profile_editor.is_some()
        || app.account_panel.is_some()
    {
        return AskUserTick::Nothing;
    }
    while let Ok(request) = app.ask_user_rx.try_recv() {
        if request.is_abandoned() {
            continue;
        }
        if app.ask_user_tool.is_unattended() {
            // Defensive: the tool refuses before sending while
            // automation runs, but a request that slipped through must
            // never open a prompt nobody will answer.
            request.answer(crate::tool::ask_user::AskUserReply::Cancelled);
            continue;
        }
        let view = crate::mode::ask_user::AskView::new(request.questions.clone());
        app.ask_user = Some(AskUserPrompt { view, request });
        return AskUserTick::Opened;
    }
    AskUserTick::Nothing
}

/// Called on every tick; see [`ask_user_tick`].
pub(super) fn poll_ask_user(term: &mut Term, app: &mut App) -> Result<()> {
    match ask_user_tick(app) {
        AskUserTick::Nothing => {}
        AskUserTick::Opened => redraw(term, app)?,
        AskUserTick::Withdrawn => {
            insert_line(
                term,
                Line::from(Span::styled(
                    "  question withdrawn (the turn was cancelled)",
                    Style::default().fg(Color::DarkGray),
                )),
            )?;
            redraw(term, app)?;
        }
    }
    Ok(())
}

/// What a key did to the open overlay.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum AskUserKey {
    /// Handled; the overlay stays open.
    Consumed,
    /// The reply was sent and the overlay closed. `lines` go to
    /// scrollback; `pass_through` (Ctrl-C) lets the key also reach the
    /// normal handler so it still interrupts the turn.
    Closed {
        lines: Vec<String>,
        submitted: bool,
        pass_through: bool,
    },
}

/// The state half of [`handle_ask_user_key`].
pub(super) fn ask_user_key(app: &mut App, k: KeyEvent) -> AskUserKey {
    use crate::mode::ask_user::AskEvent;
    use crate::tool::ask_user::AskUserReply;
    let Some(p) = app.ask_user.as_mut() else {
        return AskUserKey::Consumed;
    };
    let (reply, submitted) = match p.view.handle_key(k) {
        AskEvent::None => return AskUserKey::Consumed,
        AskEvent::Submit(answers) => (AskUserReply::Answered(answers), true),
        AskEvent::Cancel => (AskUserReply::Cancelled, false),
    };
    let Some(p) = app.ask_user.take() else {
        return AskUserKey::Consumed;
    };
    let lines = p.view.transcript(submitted);
    p.request.answer(reply);
    let pass_through = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
    AskUserKey::Closed {
        lines,
        submitted,
        pass_through,
    }
}

/// Key handling while the overlay is open: every key is consumed except
/// Ctrl-C, which cancels the question and falls through.
pub(super) fn handle_ask_user_key(term: &mut Term, app: &mut App, k: KeyEvent) -> Result<bool> {
    match ask_user_key(app, k) {
        AskUserKey::Consumed => Ok(true),
        AskUserKey::Closed {
            lines,
            submitted,
            pass_through,
        } => {
            let color = if submitted {
                Color::Green
            } else {
                Color::DarkGray
            };
            for l in lines {
                insert_line(
                    term,
                    Line::from(Span::styled(format!("  {l}"), Style::default().fg(color))),
                )?;
            }
            Ok(!pass_through)
        }
    }
}
