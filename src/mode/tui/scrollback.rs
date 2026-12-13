use super::*;

// ─────────────────────────────────────────────────────────────────────
// Agent event → scrollback insertion
// ─────────────────────────────────────────────────────────────────────

pub(super) fn worker_route_line(notice: crate::agent_registry::WorkerRouteNotice) -> String {
    // Bound characters as well as display columns (combining characters can
    // have zero width). Flatten separators and discard terminal/bidi controls.
    fn clean(s: &str, width: usize) -> String {
        let limited: String = s.chars().take(240).map(|c| if c.is_whitespace() { ' ' } else { c })
            .filter(|c| !c.is_control() && !matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
            .collect();
        fit_width(
            &limited.split_whitespace().collect::<Vec<_>>().join(" "),
            width,
        )
    }
    let route = notice.route;
    let model = route.model.as_deref().unwrap_or_default();
    let model = route.account.as_deref().map_or_else(
        || model.to_owned(),
        |a| crate::worker_routing::model_label(a, model),
    );
    let reason = clean(route.reason.as_deref().unwrap_or_default(), 100);
    let source = match route.source.as_deref() {
        Some("auto") => "Auto",
        Some("economy") => "Economy",
        Some("fast") => "Fast", // archives from before the Economy rename
        Some("high_quality") => "High Quality",
        Some("override") => "routing override",
        Some("agent_file") => "agent file",
        Some("fallback") => "fallback",
        Some("default") => "default",
        _ => "configured endpoint",
    };
    let changed = if notice.changed && source != "fallback" {
        "route changed · "
    } else {
        ""
    };
    let detail = if reason.is_empty() {
        source.to_owned()
    } else {
        let reason = reason
            .strip_prefix(source)
            .and_then(|s| s.strip_prefix(": "))
            .unwrap_or(&reason);
        format!("{source}: {reason}")
    };
    format!(
        "↳ {} · {} · {changed}{detail}",
        notice.id,
        clean(&model, 64)
    )
}

pub(super) fn drain_worker_routes(
    term: &mut Term,
    notices: &mut Option<mpsc::UnboundedReceiver<crate::agent_registry::WorkerRouteNotice>>,
) -> Result<()> {
    if let Some(rx) = notices {
        while let Ok(notice) = rx.try_recv() {
            dim_line(term, &worker_route_line(notice))?;
        }
    }
    Ok(())
}

/// The first reply arrived: the pending prompt leaves the dock's
/// Pending area and becomes history. Returns the text to echo into the
/// output area — `Some` exactly once per pending chat, `None` after.
pub(super) fn commit_pending_chat(app: &mut App) -> Option<String> {
    let chat = app.pending_chat.take()?;
    app.input.push_history(&chat.draft);
    Some(chat.text)
}

pub(super) fn on_agent_event(term: &mut Term, app: &mut App, ev: AgentEvent) -> Result<()> {
    match ev {
        AgentEvent::ChatCommitted => {
            if let Some(text) = commit_pending_chat(app) {
                render_prompt_echo(term, app, &text)?;
            }
        }
        AgentEvent::SteerTaken { text } => {
            // The running turn took this message out of the pending
            // ledger at a model-call boundary: it is in context and in
            // the session file now, and this is the one moment it is
            // allowed into scrollback — before this it existed only in
            // the dock's `Queued` area (sending it was never a
            // display), and it must not be shown again later.
            render_prompt_echo(term, app, &text)?;
        }
        AgentEvent::TextDelta { text, .. } => {
            // Real assistant text → thinking is over (its ticker dies
            // here), then accumulate + emit full lines through the
            // markdown parser.
            end_thinking(app);
            app.stream_buf.push_str(&text);
            while let Some(nl) = app.stream_buf.find('\n') {
                let line: String = app.stream_buf.drain(..=nl).collect();
                let trimmed = line.trim_end_matches('\n');
                let spans = crate::render::markdown::render_line(trimmed, &mut app.md_state);
                insert_line(term, Line::from(spans))?;
            }
        }
        AgentEvent::ThinkingDelta { text, .. } => {
            // Thinking is status, not transcript: the delta only feeds
            // the status strip's scrolling ticker — never scrollback.
            note_thinking_delta(app, &text);
        }
        AgentEvent::ToolCall { call, .. } => {
            if call.name != crate::loops::TOOL_NAME {
                app.turn_tool_calls += 1;
            }
            flush_stream_buf(term, app)?;
            end_thinking(app);
            let (leading, body) = tool_call_bar_text(&call.name, &call.arguments);
            let bg_default =
                crate::agent_registry::global().is_some_and(|r| r.background_default());
            let wait = bar_wait(&call.name, &call.arguments, bg_default);
            app.pending_tool_calls.push((
                call.id.clone(),
                PendingBar {
                    leading,
                    body,
                    wait,
                },
            ));
            // Start the live "Elapsed X.Xs" clock so the dock can
            // render a blue running-state strip until ToolResult.
            app.tool_started_at = Some(std::time::Instant::now());
        }
        AgentEvent::ToolCallRewritten {
            call_id,
            tool_name,
            arguments,
        } => {
            // The card is only drawn when the result arrives, so the
            // stashed bar can still be corrected in place — the user
            // ends up seeing what actually ran rather than what the
            // model asked for. `↻` replaces the usual chip so the
            // difference is visible rather than silently swapped.
            let (_, body) = tool_call_bar_text(&tool_name, &arguments);
            if let Some(slot) = app
                .pending_tool_calls
                .iter_mut()
                .find(|(id, _)| *id == call_id)
            {
                slot.1.leading = format!(" ↻ {} ", tool_name.to_ascii_lowercase());
                slot.1.body = body;
            }
        }
        AgentEvent::ToolResult {
            call_id,
            tool_name,
            content,
            is_error,
            elapsed_ms,
        } => {
            flush_stream_buf(term, app)?;
            end_thinking(app);
            let preview = if matches!(tool_name.as_str(), "agent" | "send_message")
                && content.contains("# Report\n")
            {
                Some(collapsed_report_preview(term, app, &content))
            } else {
                None
            };
            render_tool_card(
                term,
                app,
                &call_id,
                &tool_name,
                preview.as_deref().unwrap_or(&content),
                is_error,
                elapsed_ms,
            )?;
            // Only once every in-flight call has reported: with
            // parallel execution the batch is still running.
            if app.pending_tool_calls.is_empty() {
                app.tool_started_at = None;
            }
            // Stash full output so Ctrl+O can expand it later — with
            // the outcome flag so expansion uses matching bg.
            app.last_tool_output = Some(LastTool {
                content,
                is_error,
                expanded: false,
            });
        }
        AgentEvent::Error { error } => {
            flush_stream_buf(term, app)?;
            end_thinking(app);
            insert_line(
                term,
                Line::from(vec![Span::styled(
                    format!("[error: {error}]"),
                    Style::default().fg(Color::Red),
                )]),
            )?;
        }
        AgentEvent::CompactionStart { .. } => {
            // The live panel above the input shows the pass; just make
            // sure streamed text so far is in the scrollback first.
            flush_stream_buf(term, app)?;
            end_thinking(app);
        }
        AgentEvent::CompactionEnd {
            replaced_count,
            used_llm,
            chars_before,
            chars_after,
            usage,
        } => {
            let via = if used_llm { "summary" } else { "truncation" };
            // Calculate before/after in tokens (chars / 4) and savings percentage
            let tokens_before = chars_before / 4;
            let tokens_after = chars_after / 4;
            let savings_pct = if chars_before > 0 {
                chars_before.saturating_sub(chars_after).saturating_mul(100) / chars_before
            } else {
                0
            };
            let detail = format!(
                "[compacted {replaced_count} messages via {via} · {}→{} tokens (-{}%)]",
                crate::models::fmt_tokens(tokens_before as u32),
                crate::models::fmt_tokens(tokens_after as u32),
                savings_pct
            );
            insert_line(
                term,
                Line::from(vec![Span::styled(
                    detail,
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                )]),
            )?;
            // Separate notice for what the summarization call itself
            // cost — distinct from the before/after context size above.
            // Matches PI's `addCompactionCostNotice` ("Compaction: N
            // tokens billed"); nanopi has no per-model pricing table
            // yet, so unlike PI this omits the `(~$0.15)` cost suffix.
            if let Some(u) = usage {
                let billed = u.input_tokens.saturating_add(u.output_tokens);
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        format!(
                            "Compaction: {} tokens billed",
                            crate::models::fmt_tokens(billed)
                        ),
                        Style::default().fg(Color::Yellow),
                    )]),
                )?;
            }
            // Update cached context estimate immediately to the new value
            app.context_chars = chars_after;
        }
        AgentEvent::SkillInvocation {
            name,
            location: _,
            base_dir,
            body,
            user_message,
        } => {
            flush_stream_buf(term, app)?;
            end_thinking(app);
            render_skill_card(term, &name)?;
            // Stash for Ctrl-O expansion, using a second slot alongside
            // last_tool_output so tool + skill expand paths don't
            // collide. Expand-once semantics match tool expansion (see
            // BACKLOG.md — collapse-back isn't feasible on our
            // append-only scrollback).
            app.last_skill_block = Some(CollapsedSkill {
                name,
                base_dir,
                body,
                user_message,
                expanded: false,
            });
        }
        // A turn's thinking run ends with the turn. `Start` begins a
        // fresh one with no ticker yet, so clearing there is a no-op
        // that keeps stale state impossible across messages.
        AgentEvent::Done { .. } | AgentEvent::Start { .. } => end_thinking(app),
    }
    Ok(())
}

/// If any partial (no trailing newline) assistant text sits in the
/// stream buffer, insert it as a line and clear.
pub(super) fn flush_stream_buf(term: &mut Term, app: &mut App) -> Result<()> {
    if !app.stream_buf.is_empty() {
        let text = std::mem::take(&mut app.stream_buf);
        let spans = crate::render::markdown::render_line(&text, &mut app.md_state);
        // Own the strings so lifetime isn't tied to `text` which drops
        // at end of scope.
        let owned: Vec<Span<'static>> = spans
            .into_iter()
            .map(|s| Span::styled(s.content.into_owned(), s.style))
            .collect();
        insert_line(term, Line::from(owned))?;
    }
    Ok(())
}

/// How much of the thinking stream the status-strip ticker keeps: the
/// most recent ~400 columns.
pub(super) const THINKING_TICKER_WINDOW: usize = 400;
/// Columns the ticker advances per strip frame (120ms — the braille
/// spinner's cadence), so it scrolls rather than sits still.
pub(super) const THINKING_TICKER_STEP: usize = 3;
/// Strip widths below this show only `✻ thinking · NNs` — no ticker.
pub(super) const THINKING_TICKER_MIN_WIDTH: u16 = 40;

/// A thinking delta arrived: start (or continue) the ticker run and
/// append the text. Thinking NEVER reaches scrollback — newlines
/// become spaces so the whole stream stays one scrollable row, and
/// the window keeps only the most recent [`THINKING_TICKER_WINDOW`]
/// columns so a long run can't grow without bound.
pub(super) fn note_thinking_delta(app: &mut App, text: &str) {
    if !app.thinking_active {
        app.thinking_active = true;
        app.thinking_started_at = Some(std::time::Instant::now());
    }
    for c in text.chars() {
        app.thinking_buf
            .push(if matches!(c, '\n' | '\r') { ' ' } else { c });
    }
    let len = app.thinking_buf.chars().count();
    if len > THINKING_TICKER_WINDOW {
        app.thinking_buf = app
            .thinking_buf
            .chars()
            .skip(len - THINKING_TICKER_WINDOW)
            .collect();
    }
}

/// Thinking is over — first real content event, Esc, or turn end.
/// Drop the ticker state; nothing was ever written to scrollback, so
/// there is nothing to erase there (zero residue by construction).
pub(super) fn end_thinking(app: &mut App) {
    app.thinking_active = false;
    app.thinking_buf.clear();
    app.thinking_started_at = None;
}

/// How far the ticker has scrolled: [`THINKING_TICKER_STEP`] columns
/// per 120ms since the run started.
pub(super) fn thinking_ticker_offset(started: std::time::Instant) -> usize {
    (started.elapsed().as_millis() / 120) as usize * THINKING_TICKER_STEP
}

/// The visible ticker slice: `window` scrolled by `offset` columns,
/// doubled so the wrap point reads seamlessly mid-scroll.
pub(super) fn thinking_ticker_text(window: &str, offset: usize) -> String {
    if window.is_empty() {
        return String::new();
    }
    let len = window.chars().count();
    window
        .repeat(2)
        .chars()
        .skip(offset % len)
        .take(len)
        .collect()
}

/// Build the two parts of the tool-call bar:
///   leading (fixed short chip like ` $ ` or ` read `)
///   body    (the meat: command / path / pattern)
///
/// bash mimics a shell prompt: ` $ ls -la /tmp`.
/// Other tools show ` <name> <arg>`: ` read /etc/hostname`.
pub(super) fn tool_call_bar_text(name: &str, args: &serde_json::Value) -> (String, String) {
    let name_lc = name.to_ascii_lowercase();
    match name_lc.as_str() {
        "bash" => {
            let cmd = args
                .get("command")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(String::new);
            (" $ ".to_string(), truncate_bar_body(&cmd))
        }
        "read" | "write" | "edit" | "ls" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            (format!(" {} ", name_lc), truncate_bar_body(path))
        }
        "grep" | "find" => {
            let pat = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
            (
                format!(" {} ", name_lc),
                truncate_bar_body(&format!("'{pat}'")),
            )
        }
        _ => {
            let s = args.to_string();
            (format!(" {} ", name_lc), truncate_bar_body(&s))
        }
    }
}

pub(super) fn truncate_bar_body(s: &str) -> String {
    const MAX: usize = 120;
    if s.chars().count() <= MAX {
        s.to_string()
    } else {
        let taken: String = s.chars().take(MAX).collect();
        format!("{taken}…")
    }
}

/// Replace `\t` with four spaces so styled backgrounds fill the whole
/// visible line inside skill / user cards (and cut error tails in
/// tool cards). Bare `\t` bytes reach the terminal and are expanded by
/// the terminal itself using its DEFAULT (unstyled) background — the
/// styled span covers only the one tab character, leaving 3-7 columns
/// of black gap per tab. Most visible on TypeScript / Go / Makefile
/// output where tabs are the indent standard. See SCR-20260810-bfry.png
/// for the bug we're fixing.
pub(super) fn expand_tabs(s: &str) -> String {
    s.replace('\t', "    ")
}
