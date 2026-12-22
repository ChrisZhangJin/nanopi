use super::*;
use crate::mode::theme::SECTION;

/// Columns of the failure reason on a failed call's summary line.
const TOOL_REASON_COLUMNS: usize = 60;

/// How a tool call stands, for [`tool_summary_line`].
pub(super) enum ToolOutcome<'a> {
    Running,
    Done {
        is_error: bool,
        /// 0 when unknown (replayed history): no duration is shown.
        elapsed_ms: u64,
        /// Appended on failure; empty for none.
        reason: &'a str,
    },
    Interrupted,
}

/// The one line a tool call gets, in scrollback and in the tools pane:
///
///   ✓ bash  cargo test --offline  12.3s
///   ✗ bash  false  5ms  command exited with status 1
///
/// Cut to `width`; the argument summary gives way first, so the duration
/// and reason stay visible. No background. The full output is one
/// Ctrl+O away (`last_tool_output`).
pub(super) fn tool_summary_line(
    leading: &str,
    body: &str,
    outcome: ToolOutcome<'_>,
    width: usize,
) -> Line<'static> {
    // 256-colour Indexed(...) so it renders identically on truecolor
    // and 256-only terminals:
    //   108 = #87af87  soft green   (success, same as the strip)
    //   131 = #af5f5f  dusty rose   (failure)
    //   137 = #af875f  muted amber  (interrupted)
    let (mark, color, suffix) = match outcome {
        ToolOutcome::Running => ("…", Color::Indexed(245), String::new()),
        ToolOutcome::Interrupted => ("■", Color::Indexed(137), "  (interrupted)".to_string()),
        ToolOutcome::Done {
            is_error,
            elapsed_ms,
            reason,
        } => {
            let mut suffix = match elapsed_ms {
                0 => String::new(),
                ms if ms < 50 => format!("  {ms}ms"),
                ms => format!("  {:.1}s", ms as f64 / 1000.0),
            };
            if is_error && !reason.is_empty() {
                let cap = TOOL_REASON_COLUMNS.min(width / 2);
                suffix.push_str("  ");
                suffix.push_str(&fit_width(reason, cap));
            }
            if is_error {
                ("✗", Color::Indexed(131), suffix)
            } else {
                ("✓", SECTION, suffix)
            }
        }
    };
    let name = match leading.trim() {
        "$" => "bash",
        other => other,
    };
    let head = format!("{mark} {name}");
    let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let body = agents_strip::sanitize(&body);
    let budget = width.saturating_sub(
        agents_strip::display_width(&head) + agents_strip::display_width(&suffix) + 2,
    );
    let body = match fit_width(&body, budget) {
        b if b.is_empty() => b,
        b => format!("  {b}"),
    };
    Line::styled(
        fit_width(&format!("{head}{body}{suffix}"), width),
        Style::default().fg(color),
    )
}

/// The last non-empty line of a failed call's output: what says why. A
/// collapsed agent report ([`report_preview`]) ends with a key hint and
/// says how it ended on its first line instead.
pub(super) fn failure_reason(content: &str) -> String {
    let mut lines = content
        .lines()
        .map(clean_line)
        .filter(|l| !l.trim().is_empty());
    let first = lines.next().unwrap_or_default();
    let last = lines.last().unwrap_or_else(|| first.clone());
    let report = last.starts_with("… ") && last.ends_with(" shows the full report");
    if report { first } else { last }.trim().to_string()
}

/// Draw a finished call's [`tool_summary_line`] into scrollback.
///
/// The pending bar text was stashed by the earlier ToolCall event,
/// matched on call id so a parallel batch can't mislabel a line. If
/// missing (replayed history, renumbered ids), we fall back to the
/// tool's name, the one thing the result event always carries.
pub(super) fn render_tool_card(
    term: &mut Term,
    app: &mut App,
    call_id: &str,
    tool_name: &str,
    content: &str,
    is_error: bool,
    elapsed_ms: u64,
) -> Result<()> {
    let pending = take_pending_bar(app, call_id).unwrap_or_else(|| PendingBar {
        leading: match tool_name {
            "" => " tool ".to_string(),
            n => format!(" {} ", n.to_ascii_lowercase()),
        },
        body: String::new(),
        wait: BarWait::Run,
    });
    let width = usize::from(term.size()?.width.max(1));
    let reason = if is_error {
        failure_reason(content)
    } else {
        String::new()
    };
    let outcome = ToolOutcome::Done {
        is_error,
        elapsed_ms,
        reason: &reason,
    };
    insert_line(
        term,
        tool_summary_line(&pending.leading, &pending.body, outcome, width),
    )
}

/// Insert a collapsed skill invocation card into scrollback. Mirrors
/// PI's `SkillInvocationMessageComponent` (`skill-invocation-message.ts`)
/// in its collapsed state: a single row with `[skill] name (Ctrl+O to
/// expand)`, styled with the same subtle bg used for custom messages.
/// The expanded body lands in scrollback via `expand_last_skill_block`.
/// Rows of the collapsed skill card as `(line, row_background)` pairs.
///
/// Split out from `render_skill_card` so the card's shape is testable
/// without a live terminal — `insert_before` needs a real `Term`.
///
/// The two padded rows carrying `bg` are what make this read as a
/// block rather than a lone tinted line. PI gets them from
/// `SkillInvocationMessageComponent extends Box(1, 1, customMessageBg)`
/// — a padding of 1 whose rows are painted with the background. Our
/// `render_user_echo` already builds the same pad/content/pad shape
/// for user messages; the skill card was emitting unstyled blanks
/// instead, so an invoked skill barely announced itself.
pub(super) fn skill_card_rows(name: &str) -> Vec<(Line<'static>, Option<Style>)> {
    let bg = Style::default()
        .bg(Color::Indexed(236))
        .fg(Color::Indexed(255));
    let dim = Style::default().bg(Color::Indexed(236)).fg(Color::DarkGray);
    let pad = || (Line::from(vec![Span::styled("", bg)]), Some(bg));
    vec![
        (Line::from(""), None),
        pad(),
        (
            Line::from(vec![
                Span::styled("  [skill] ".to_string(), bg.add_modifier(Modifier::BOLD)),
                Span::styled(name.to_string(), bg),
                Span::styled(" (Ctrl+O to expand)".to_string(), dim),
            ]),
            Some(bg),
        ),
        pad(),
        (Line::from(""), None),
    ]
}

pub(super) fn render_skill_card(term: &mut Term, name: &str) -> Result<()> {
    for (line, bg) in skill_card_rows(name) {
        match bg {
            Some(b) => insert_line_bg(term, line, Some(b))?,
            None => insert_line(term, line)?,
        }
    }
    Ok(())
}

pub(super) const REPORT_PREVIEW_LINES: usize = 3;

pub(super) fn report_header(line: &str) -> Option<(&str, &str)> {
    let (header, _) = line.strip_prefix("[agent ")?.split_once(']')?;
    let (id, state) = header.split_once(" finished: ")?;
    (id.strip_prefix('a')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        && matches!(
            state,
            "done" | "failed" | "stopped" | "limit_reached" | "interrupted"
        ))
    .then_some((id, state))
}

/// The name of agent `id` in this run, from its brief.
pub(super) fn agent_codename(id: &str) -> Option<String> {
    let reg = crate::agent_registry::global()?;
    let entry = reg.snapshot().into_iter().find(|e| e.id == id)?;
    let brief = crate::memory::read_limited(&entry.dir.join("brief.md"), 64 * 1024).ok()?;
    crate::agent::brief::front_matter_get(&brief, "name")
        .map(|n| agents_strip::sanitize(&n))
        .filter(|n| !n.trim().is_empty() && n != "(none)")
}

pub(super) fn is_agent_report(msg: &str) -> bool {
    msg.lines().next().and_then(report_header).is_some()
        || msg.starts_with("[chain finished] ")
        || group_notice(msg).is_some()
}

/// A background chain's final notice (`[chain c1 finished: ...]`) or a
/// background batch's integration notice (`[batch b1 integration] ...`).
pub(super) fn group_notice(msg: &str) -> Option<&str> {
    let head = msg.lines().next()?;
    let (header, _) = head.split_once(']')?;
    let rest = header
        .strip_prefix("[chain c")
        .or_else(|| header.strip_prefix("[batch b"))?;
    rest.split_once(' ')
        .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .then(|| &head[..=header.len()])
}

pub(super) fn report_preview(msg: &str, width: usize, key: &str) -> String {
    let headline = msg.lines().next().unwrap_or_default();
    let headline = if let Some((id, state)) = report_header(headline) {
        // How it ended, from the report (a limit and its config key, a
        // failure's reason), not just the state word.
        let outcome = crate::agent_registry::AgentState::from_disk_str(state)
            .map(|s| agents_strip::outcome_from_report(s, msg.split_once("] ").map(|(_, r)| r)))
            .unwrap_or_else(|| state.to_string());
        let glyph = match state {
            "done" => "✓",
            "limit_reached" => "⏱",
            "failed" => "✗",
            _ => "■",
        };
        match agent_codename(id) {
            Some(name) => format!("{glyph} [{name} ({id}) {outcome}]"),
            None => format!("{glyph} [agent {id} {outcome}]"),
        }
    } else if msg.starts_with("[chain finished] ") {
        "[chain finished]".into()
    } else if let Some(h) = group_notice(msg) {
        h.to_string()
    } else {
        "[agent report]".into()
    };
    let summary = msg
        .split_once("\n## Summary\n")
        .map(|(_, rest)| rest)
        .unwrap_or_else(|| msg.split_once("] ").map_or(msg, |(_, rest)| rest));
    let mut rows = vec![headline];
    for line in summary
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take_while(|l| !l.starts_with("## "))
        .take(REPORT_PREVIEW_LINES)
    {
        let clean = agents_strip::sanitize(line);
        let short = agents_strip::truncate_to_width(&clean, width.min(100).saturating_sub(5));
        if short.len() < clean.len() {
            rows.push(format!("{short}…"));
        } else if !short.is_empty() {
            rows.push(short);
        }
    }
    rows.push(format!("… {key} shows the full report"));
    rows.join("\n")
}

/// Recover a capped report only from the registered agent directory, and
/// only if the file still starts with that report's exact delivered text.
pub(super) fn expand_agent_report(report: &str) -> String {
    let Some(registry) = crate::agent_registry::global() else {
        return report.to_owned();
    };
    let entries = registry.snapshot();
    let mut expanded = report.to_owned();
    // Also handles multiple finished reports batched into one prompt.
    for part in report
        .split_inclusive("\n")
        .filter(|line| line.starts_with("…(report truncated at "))
    {
        let marker = part.trim_end();
        let Some((_, path)) = marker.split_once(" KiB; full report: ") else {
            continue;
        };
        let Some(path) = path.strip_suffix(')') else {
            continue;
        };
        let Some(file) = entries
            .iter()
            .map(|e| e.dir.join("report.md"))
            .find(|p| p.to_string_lossy() == path)
        else {
            continue;
        };
        let Ok(full) = crate::memory::read_limited(&file, 8 * 1024 * 1024) else {
            continue;
        };
        let prefix_len = 8192.min(full.len());
        let mut boundary = prefix_len;
        while !full.is_char_boundary(boundary) {
            boundary -= 1;
        }
        if full.len() <= boundary {
            continue;
        }
        let capped = format!("{}\n{marker}", &full[..boundary]);
        if let Some(index) = expanded.find(&capped) {
            expanded.replace_range(index..index + capped.len(), &full);
        }
    }
    expanded
}

pub(super) fn cache_report(app: &mut App, report: &str) {
    const RECENT_REPORT_LIMIT: usize = 16;
    if app.collapsed_reports.len() == RECENT_REPORT_LIMIT {
        app.collapsed_reports.pop_front();
    }
    app.collapsed_reports.push_back(report.to_owned());
}

pub(super) fn collapsed_report_preview(term: &Term, app: &mut App, report: &str) -> String {
    let width = term.size().map(|size| size.width).unwrap_or(80) as usize;
    let key = app
        .bindings
        .get(crate::keys::ActionId::ToggleAgentsStrip)
        .map_or_else(|| "Ctrl+G".to_owned(), |key| key.to_string());
    cache_report(app, report);
    report_preview(report, width, &key)
}

pub(super) fn render_prompt_echo(term: &mut Term, app: &mut App, msg: &str) -> Result<()> {
    if is_agent_report(msg) {
        let preview = collapsed_report_preview(term, app, msg);
        render_user_echo(term, &preview)
    } else {
        render_user_echo(term, msg)
    }
}

/// Insert a PI-style gray card into scrollback.
pub(super) fn render_user_echo(term: &mut Term, msg: &str) -> Result<()> {
    // 256-color palette (Indexed 238) — visible on tmux-256color too;
    // truecolor fails silently there.
    let user_bg = Style::default()
        .bg(Color::Indexed(238))
        .fg(Color::Indexed(255));
    insert_line(term, Line::from(""))?;
    insert_line_bg(
        term,
        Line::from(vec![Span::styled("", user_bg)]),
        Some(user_bg),
    )?;
    for line in msg.lines() {
        insert_line_bg(
            term,
            Line::from(vec![
                Span::styled("  ", user_bg),
                Span::styled(expand_tabs(line), user_bg),
            ]),
            Some(user_bg),
        )?;
    }
    insert_line_bg(
        term,
        Line::from(vec![Span::styled("", user_bg)]),
        Some(user_bg),
    )?;
    insert_line(term, Line::from(""))?;
    Ok(())
}

/// Redraw a session's transcript into scrollback by walking its
/// entries and dispatching each to `on_agent_event` (assistant text
/// / tool calls / tool results) or rendering directly (user echo,
/// compaction markers, branch summaries). Called from
/// KeyAction::ResumeSession so `/resume` shows the full past
/// conversation, matching PI's behavior.
/// Upper bound on how many trailing session entries we *visually*
/// repaint into scrollback on resume. The full history is always
/// loaded into the model's context by `Agent::load_session` — this cap
/// only affects the cosmetic transcript redraw. Without it, resuming a
/// long session (hundreds of tool calls / large payloads) paints every
/// line one-by-one through `insert_before`, which is slow terminal I/O
/// and floods the screen for many seconds before the prompt appears.
///
/// Overridable via `max_replay_entries` in config.toml; this is the
/// fallback when the field is unset.
pub(super) const DEFAULT_MAX_REPLAY_ENTRIES: usize = 40;

pub(super) fn replay_history(
    term: &mut Term,
    app: &mut App,
    entries: &[session::SessionEntry],
) -> Result<()> {
    // Ensure any live-streaming state is fresh (fenced-block toggle etc).
    app.md_state = crate::render::markdown::MdState::default();
    app.stream_buf.clear();
    end_thinking(app);
    app.pending_tool_calls.clear();
    app.collapsed_reports.clear();

    // The replay below also feeds the trace; keep what it replaces aside.
    let trace = Trace::from_entries(entries);

    // Only repaint the tail of long transcripts. The hidden prefix is
    // still in context; we just note how much was elided so the user
    // knows the screen isn't the whole story. `max_replay_entries` (from
    // config.toml) tunes the cap; 0 shows only the summary line.
    let cap = app.max_replay_entries;
    let entries: &[session::SessionEntry] = if entries.len() > cap {
        let hidden = entries.len() - cap;
        insert_line(
            term,
            Line::from(vec![Span::styled(
                format!(
                    "[{hidden} earlier entries hidden — full history loaded into context; showing last {cap}]"
                ),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            )]),
        )?;
        insert_line(term, Line::from(""))?;
        &entries[entries.len() - cap..]
    } else {
        entries
    };

    for entry in entries {
        match entry {
            session::SessionEntry::Message { role, content, .. } => match role.as_str() {
                "user" => render_prompt_echo(term, app, content)?,
                "assistant" => {
                    // Feed a single big TextDelta so on_agent_event
                    // splits on newlines + renders through markdown
                    // exactly like the live streaming path.
                    let mut text = content.clone();
                    if !text.ends_with('\n') {
                        text.push('\n');
                    }
                    on_agent_event(
                        term,
                        app,
                        AgentEvent::TextDelta {
                            content_index: 0,
                            text,
                        },
                    )?;
                    // Blank spacer between assistant reply and next turn.
                    insert_line(term, Line::from(""))?;
                }
                _ => {}
            },
            session::SessionEntry::ToolCall {
                id,
                tool_name,
                arguments,
                ..
            } => {
                on_agent_event(
                    term,
                    app,
                    AgentEvent::ToolCall {
                        content_index: 0,
                        call: crate::event::ToolCall {
                            id: id.clone(),
                            name: tool_name.clone(),
                            arguments: arguments.clone(),
                        },
                    },
                )?;
            }
            session::SessionEntry::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } => {
                on_agent_event(
                    term,
                    app,
                    AgentEvent::ToolResult {
                        call_id: tool_call_id.clone(),
                        tool_name: String::new(),
                        content: content.clone(),
                        is_error: *is_error,
                        elapsed_ms: 0,
                    },
                )?;
            }
            session::SessionEntry::Compaction {
                summary,
                replaced_count,
                ..
            } => {
                let preview: String = summary
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(80)
                    .collect();
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        format!("[compaction: {replaced_count} msgs → {preview}]"),
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::ITALIC),
                    )]),
                )?;
            }
            session::SessionEntry::BranchSummary { summary, .. } => {
                let preview: String = summary
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(80)
                    .collect();
                insert_line(
                    term,
                    Line::from(vec![Span::styled(
                        format!("[branch summary: {preview}]"),
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::ITALIC),
                    )]),
                )?;
            }
            session::SessionEntry::SkillInvocation {
                name,
                location,
                base_dir,
                body,
                user_message,
                ..
            } => {
                on_agent_event(
                    term,
                    app,
                    AgentEvent::SkillInvocation {
                        name: name.clone(),
                        location: location.clone(),
                        base_dir: base_dir.clone(),
                        body: body.clone(),
                        user_message: user_message.clone(),
                    },
                )?;
            }
            _ => {}
        }
    }
    // Flush any tail assistant text that didn't end on a newline.
    flush_stream_buf(term, app)?;
    // Replayed calls are history, not the running turn's.
    app.panes.clear();
    app.trace = trace;
    Ok(())
}
