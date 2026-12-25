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
/// and reason stay visible. No background. Used by the trace panel's Tools
/// tab only; the conversation shows no tool lines.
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

/// Each agent report of a prompt that batches several (blank-line joined).
fn split_reports(msg: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    for (at, _) in msg.match_indices("\n\n[agent ") {
        if msg[at + 2..]
            .lines()
            .next()
            .and_then(report_header)
            .is_some()
        {
            parts.push(&msg[start..at]);
            start = at + 2;
        }
    }
    parts.push(&msg[start..]);
    parts
}

/// ` · time` after a report title: when the report `ended`, else when it
/// was `sent_at`; never the current time. Shortened to the clock time,
/// then left out, when the title row has no room.
fn report_time(report: &str, sent_at: Option<&str>, title: &str, width: usize) -> Option<String> {
    let stamp = report
        .split_once("] ")
        .filter(|_| report.lines().next().and_then(report_header).is_some())
        .and_then(|(_, body)| crate::agent::brief::front_matter_get(body, "ended"))
        .and_then(|t| turn_stamp(&t, &chrono::Local))
        .or_else(|| turn_stamp(sent_at?, &chrono::Local))?;
    let cols = |s: &str| Span::raw(s).width();
    // The card indents every row by two columns.
    let room = width.saturating_sub(2 + cols(title));
    let clock = stamp.rsplit(' ').next()?;
    [stamp.as_str(), clock]
        .iter()
        .map(|t| format!(" · {t}"))
        .find(|t| cols(t) <= room)
}

/// The rows of a collapsed report card as `(text, muted time)`.
pub(super) fn report_preview(
    msg: &str,
    sent_at: Option<&str>,
    width: usize,
    key: &str,
) -> Vec<(String, Option<String>)> {
    let mut rows = Vec::new();
    for report in split_reports(msg) {
        report_rows(report, sent_at, width, &mut rows);
    }
    rows.push((format!("… {key} shows the full report"), None));
    rows
}

/// The title and summary rows of one report.
fn report_rows(
    msg: &str,
    sent_at: Option<&str>,
    width: usize,
    rows: &mut Vec<(String, Option<String>)>,
) {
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
    let time = report_time(msg, sent_at, &headline, width);
    rows.push((headline, time));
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
            rows.push((format!("{short}…"), None));
        } else if !short.is_empty() {
            rows.push((short, None));
        }
    }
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

pub(super) fn collapsed_report_preview(
    term: &Term,
    app: &mut App,
    report: &str,
    sent_at: Option<&str>,
) -> Vec<(String, Option<String>)> {
    let width = term.size().map(|size| size.width).unwrap_or(80) as usize;
    let key = app
        .bindings
        .get(crate::keys::ActionId::ToggleAgentsStrip)
        .map_or_else(|| "Ctrl+G".to_owned(), |key| key.to_string());
    cache_report(app, report);
    report_preview(report, sent_at, width, &key)
}

/// Whether a stored user turn was written by software. Entries without an
/// `origin` (older sessions, print mode) are recognised by the fixed
/// prefixes nanopi itself writes.
fn replayed_auto(content: &str, origin: Option<&str>) -> bool {
    if let Some(origin) = origin {
        return origin == "auto";
    }
    is_agent_report(content)
        || crate::agent::loop_::compact_gate::is_synthetic_user_text(content)
        || ["[watch ", "[/loop ", "[goal: the last turn failed "]
            .iter()
            .any(|p| content.starts_with(p))
        || (content.starts_with("Goal: ")
            && content.contains("Work toward this goal until it is met."))
        || content == goal::TURN_RETRY_NUDGE
}

/// Echo a prompt; `sent_at` is its original send time. `auto` marks text
/// the user did not type; agent reports carry no header, only the time on
/// each report's title.
pub(super) fn render_prompt_echo(
    term: &mut Term,
    app: &mut App,
    msg: &str,
    sent_at: Option<&str>,
    auto: bool,
) -> Result<()> {
    app.reply_group = Default::default();
    if !auto {
        render_user_echo(term, msg, true, sent_at)
    } else if is_agent_report(msg) {
        let preview = collapsed_report_preview(term, app, msg, sent_at);
        let width = usize::from(term.size()?.width);
        for (line, bg) in report_card_rows(&preview, width) {
            insert_line_bg(term, line, bg)?;
        }
        Ok(())
    } else {
        render_notice_echo(term, msg, sent_at)
    }
}

/// The unlabelled user card, with each report time in the muted color.
fn report_card_rows(
    preview: &[(String, Option<String>)],
    width: usize,
) -> Vec<(Line<'static>, Option<Style>)> {
    let text: Vec<&str> = preview.iter().map(|(text, _)| text.as_str()).collect();
    let mut rows = user_echo_rows(&text.join("\n"), false, None, width);
    // The body starts after the blank row and the (empty) header row.
    for ((line, bg), (_, time)) in rows.iter_mut().skip(2).zip(preview) {
        if let Some(time) = time {
            let style = bg.unwrap_or_default().fg(Color::Indexed(103));
            line.spans.push(Span::styled(time.clone(), style));
        }
    }
    rows
}

/// Insert a card for text the user did not type.
pub(super) fn render_notice_echo(term: &mut Term, msg: &str, sent_at: Option<&str>) -> Result<()> {
    let width = usize::from(term.size()?.width);
    for (line, bg) in notice_rows(msg, sent_at, width) {
        insert_line_bg(term, line, bg)?;
    }
    Ok(())
}

/// The user card with a muted `Notice` header in place of `You`.
pub(super) fn notice_rows(
    msg: &str,
    sent_at: Option<&str>,
    width: usize,
) -> Vec<(Line<'static>, Option<Style>)> {
    let mut rows = user_echo_rows(msg, false, None, width);
    let (line, bg) = &mut rows[1];
    let base = bg.unwrap_or_default();
    *line = Line::from(header_spans(
        "  ",
        "Notice",
        sent_at,
        width,
        base.fg(Color::Indexed(246)),
        base.fg(Color::Indexed(103)),
    ));
    rows
}

/// `YYYY-MM-DD HH:mm:ss` in `tz` for a stored RFC 3339 time; `None` when
/// it does not parse, so no made-up time is ever shown.
pub(super) fn turn_stamp<Tz: chrono::TimeZone>(sent_at: &str, tz: &Tz) -> Option<String>
where
    Tz::Offset: std::fmt::Display,
{
    let t = chrono::DateTime::parse_from_rfc3339(sent_at).ok()?;
    Some(t.with_timezone(tz).format("%Y-%m-%d %H:%M:%S").to_string())
}

/// `{lead}{name} · {time}` in one row of at most `width` columns: the time
/// is left out when unknown or when it does not fit, then the name is cut
/// with `…`, so a header never wraps.
fn header_spans(
    lead: &str,
    name: &str,
    sent_at: Option<&str>,
    width: usize,
    name_style: Style,
    time_style: Style,
) -> Vec<Span<'static>> {
    let cols = |s: &str| Span::raw(s).width();
    let room = width.saturating_sub(cols(lead));
    let mut name = name.to_owned();
    if cols(&name) > room {
        while !name.is_empty() && cols(&name) + 1 > room {
            name.pop();
        }
        if room > 0 {
            name.push('…');
        }
    }
    if name.is_empty() {
        return Vec::new();
    }
    let time = sent_at
        .and_then(|t| turn_stamp(t, &chrono::Local))
        .map(|t| format!(" · {t}"))
        .filter(|t| cols(&name) + cols(t) <= room);
    let mut spans = vec![Span::styled(format!("{lead}{name}"), name_style)];
    spans.extend(time.map(|t| Span::styled(t, time_style)));
    spans
}

/// `◆ model · time` above a model reply; `Assistant` when the model was
/// not recorded.
pub(super) fn reply_header(
    model: Option<&str>,
    sent_at: Option<&str>,
    width: usize,
) -> Line<'static> {
    let model = model.filter(|m| !m.is_empty()).unwrap_or("Assistant");
    Line::from(header_spans(
        "◆ ",
        model,
        sent_at,
        width,
        Style::default()
            .fg(Color::Indexed(37))
            .add_modifier(Modifier::BOLD),
        Style::default().fg(Color::Indexed(66)),
    ))
}

/// Same-model replies closer together than this share one header.
const REPLY_HEADER_GAP_SECS: i64 = 60;

/// The last visible reply segment since the latest input or session
/// boundary; reset to `default()` at each boundary.
#[derive(Default)]
pub(super) struct ReplyGroup(Option<(String, chrono::DateTime<chrono::FixedOffset>)>);

impl ReplyGroup {
    /// Record a visible segment and say whether it needs a header. Live
    /// output and replay both decide here. An unreadable time always does.
    fn starts(&mut self, model: &str, sent_at: &str) -> bool {
        let now = chrono::DateTime::parse_from_rfc3339(sent_at).ok();
        let grouped = matches!(
            (&self.0, now),
            (Some((last, at)), Some(now))
                if last == model && (now - *at).num_seconds() < REPLY_HEADER_GAP_SECS
        );
        self.0 = now.map(|now| (model.to_owned(), now));
        !grouped
    }
}

pub(super) fn render_reply_header(
    term: &mut Term,
    group: &mut ReplyGroup,
    model: &str,
    sent_at: &str,
) -> Result<()> {
    if !group.starts(model, sent_at) {
        return Ok(());
    }
    let width = usize::from(term.size()?.width);
    insert_line(term, reply_header(Some(model), Some(sent_at), width))
}

/// Rows of the user card as `(line, row_background)` pairs. The `You`
/// header sits in the top padding row, which stays blank for cards that
/// are not a user turn (`you` false).
pub(super) fn user_echo_rows(
    msg: &str,
    you: bool,
    sent_at: Option<&str>,
    width: usize,
) -> Vec<(Line<'static>, Option<Style>)> {
    // 256-color palette (Indexed 238) — visible on tmux-256color too;
    // truecolor fails silently there.
    let user_bg = Style::default()
        .bg(Color::Indexed(238))
        .fg(Color::Indexed(255));
    let header = if you {
        header_spans(
            "  ",
            "You",
            sent_at,
            width,
            user_bg.fg(Color::Indexed(117)).add_modifier(Modifier::BOLD),
            user_bg.fg(Color::Indexed(103)),
        )
    } else {
        Vec::new()
    };
    let mut rows = vec![(Line::from(""), None), (Line::from(header), Some(user_bg))];
    rows.extend(msg.lines().map(|line| {
        (
            Line::from(vec![
                Span::styled("  ", user_bg),
                Span::styled(expand_tabs(line), user_bg),
            ]),
            Some(user_bg),
        )
    }));
    rows.push((Line::from(vec![Span::styled("", user_bg)]), Some(user_bg)));
    rows.push((Line::from(""), None));
    rows
}

/// Insert a PI-style gray card into scrollback.
pub(super) fn render_user_echo(
    term: &mut Term,
    msg: &str,
    you: bool,
    sent_at: Option<&str>,
) -> Result<()> {
    let width = usize::from(term.size()?.width);
    for (line, bg) in user_echo_rows(msg, you, sent_at, width) {
        insert_line_bg(term, line, bg)?;
    }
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
    header_model: &str,
) -> Result<()> {
    // Ensure any live-streaming state is fresh (fenced-block toggle etc).
    app.md_state = crate::render::markdown::MdState::default();
    app.stream_buf.clear();
    end_thinking(app);
    app.pending_tool_calls.clear();
    app.collapsed_reports.clear();
    app.reply_group = Default::default();

    // The replay below also feeds the trace; keep what it replaces aside.
    let trace = Trace::from_entries(entries);

    // Only repaint the tail of long transcripts. The hidden prefix is
    // still in context; we just note how much was elided so the user
    // knows the screen isn't the whole story. `max_replay_entries` (from
    // config.toml) tunes the cap; 0 shows only the summary line.
    let cap = app.max_replay_entries;
    // The recorded model in force where the repaint starts.
    let mut model = header_model.to_owned();
    for entry in &entries[..entries.len().saturating_sub(cap)] {
        if let session::SessionEntry::ModelChange { to, .. } = entry {
            model.clone_from(to);
        }
    }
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
            session::SessionEntry::Message {
                role,
                content,
                timestamp,
                model: reply_model,
                origin,
                ..
            } => match role.as_str() {
                "user" => {
                    let auto = replayed_auto(content, origin.as_deref());
                    render_prompt_echo(term, app, content, Some(timestamp), auto)?
                }
                "assistant" => {
                    // Feed a single big TextDelta so on_agent_event
                    // splits on newlines + renders through markdown
                    // exactly like the live streaming path.
                    if !content.trim().is_empty() && content != session::ABORTED_REPLY {
                        flush_stream_buf(term, app)?;
                        render_reply_header(
                            term,
                            &mut app.reply_group,
                            reply_model.as_deref().unwrap_or(&model),
                            timestamp,
                        )?;
                    }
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
            session::SessionEntry::ModelChange { to, .. } => model.clone_from(to),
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
                app.reply_group = Default::default();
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
    // The next live reply is the first one after this boundary.
    app.reply_group = Default::default();
    Ok(())
}
