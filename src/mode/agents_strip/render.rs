use super::*;

pub(super) fn style_for_state(state: AgentState) -> Style {
    match state {
        AgentState::Running => Style::default().fg(Color::Cyan),
        AgentState::Failed => Style::default().fg(Color::Red),
        AgentState::Completed => Style::default().fg(Color::Green),
        _ => Style::default().fg(Color::DarkGray),
    }
}

pub(super) fn elapsed_secs_for(info: &AgentInfo, now: Instant) -> u64 {
    let end = info.finished_seen.unwrap_or(now);
    end.saturating_duration_since(info.started).as_secs()
}

/// Glyph shown in front of every worker row (Claude Code style); the
/// row's colour carries the state instead.
pub(super) const WORKER_GLYPH: &str = "○";
/// Glyph for the orchestrator's own `main` row.
pub(super) const MAIN_GLYPH: &str = "●";
/// Widest the name column may get before names are truncated.
pub(super) const MAX_NAME_WIDTH: usize = 24;

/// The name shown for an agent: its label/description, else `#id`.
pub(super) fn display_name(info: &AgentInfo) -> String {
    if info.description.trim().is_empty() {
        format!("#{}", info.id)
    } else {
        info.description.clone()
    }
}

/// `quiet` is appended to a running tool only at or above this (design §2.3).
pub const QUIET_SHOW_MS: u64 = 60_000;

/// Below this many columns the short variants of §2.3 are used.
pub const NARROW_COLS: usize = 60;

/// Duration for the narrow variants: the largest unit only (`42s`, `3m`, `1h`).
pub(super) fn narrow_elapsed(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3600)
    }
}

/// Live strip text for a [`LiveView`] (design §2.2 precedence, §2.3 strings).
///
/// `cols` is the available width: below [`NARROW_COLS`] the short variants are
/// used. Only fixed enum labels, numbers and the recorded HTTP status or
/// network cause appear; no provider text, and never `stuck`/`hung`/`deadlock`
/// /`thinking`. Retry text comes only from the live process's open request
/// (`view.retry`), so a finished or exited retry cannot leak into it.
///
/// Spans owned by the supervisor (queue, startup, continuation cooldown) are
/// not in `view.active`; their durations fall back to the view's own clock
/// (`elapsed_ms`), and the continuation countdown is shown without a number.
pub fn live_status_text(view: &crate::agent::worker_timeline::LiveView, cols: usize) -> String {
    use crate::agent::worker_timeline::{LiveState, Phase};
    let narrow = cols < NARROW_COLS;
    let t = |ms: u64| {
        if narrow {
            narrow_elapsed(ms)
        } else {
            format_elapsed(ms / 1000)
        }
    };
    let span_ms = |ph: Phase| view.active.iter().find(|s| s.ph == ph).map(|s| s.ms);
    let retry = view.retry;
    match view.state {
        LiveState::Finished | LiveState::Failed | LiveState::Stopped | LiveState::Interrupted => {
            view.state.label().to_string()
        }
        LiveState::Queued => format!("queued {}", t(view.elapsed_ms)),
        LiveState::Starting => {
            let ms = span_ms(Phase::Startup).unwrap_or(view.elapsed_ms);
            if narrow {
                format!("start {}", t(ms))
            } else {
                format!("starting… {}", t(ms))
            }
        }
        LiveState::Paused => format!("paused {}", t(span_ms(Phase::Pause).unwrap_or(0))),
        LiveState::RetryWait => {
            let Some(r) = retry else {
                return format!("retry in {}", t(0));
            };
            let left = r
                .wait_ms
                .unwrap_or(0)
                .saturating_sub(span_ms(Phase::RetryWait).unwrap_or(0));
            if narrow {
                format!("retry in {}", t(left))
            } else {
                format!(
                    "provider unavailable · last: {} · retry in {} (try {})",
                    recorded(&retry),
                    t(left),
                    r.try_ + 1
                )
            }
        }
        LiveState::Continuing => {
            let cont = view.cont.unwrap_or(1);
            if narrow {
                format!("cont#{cont}")
            } else {
                format!("continuing (continuation {cont})")
            }
        }
        LiveState::Compacting => {
            let ms = span_ms(Phase::Compact).unwrap_or(0);
            if narrow {
                format!("compact {}", t(ms))
            } else {
                format!("compacting context {}", t(ms))
            }
        }
        LiveState::Tool => {
            let mut tools: Vec<&crate::agent::worker_timeline::LiveSpan> = view
                .active
                .iter()
                .filter(|s| matches!(s.ph, Phase::Tool | Phase::Job))
                .collect();
            tools.sort_by(|a, b| b.ms.cmp(&a.ms));
            let Some(top) = tools.first() else {
                return "running".into();
            };
            let name = top.tool.map_or("tool", |k| k.label());
            let extra = tools.len() - 1;
            let quiet = view.quiet_ms >= QUIET_SHOW_MS;
            if narrow {
                let more = if extra > 0 {
                    format!(" +{extra}")
                } else {
                    String::new()
                };
                let q = if quiet {
                    format!(" quiet {}", narrow_elapsed(view.quiet_ms))
                } else {
                    String::new()
                };
                format!("▶ {name}{more} {}{q}", narrow_elapsed(top.ms))
            } else {
                let more = if extra > 0 {
                    format!(" · +{extra} more")
                } else {
                    String::new()
                };
                let q = if quiet {
                    format!(" · quiet {}", t(view.quiet_ms))
                } else {
                    String::new()
                };
                format!("▶ {name} · {}{more}{q}", t(top.ms))
            }
        }
        LiveState::Receiving => {
            let body = view.active.iter().find(|s| s.ph == Phase::Body);
            let ms = body.map_or(0, |s| s.ms);
            // The live view carries no body byte count (`LiveSpan.out_bytes` is
            // tool output only), so the byte figure of §2.3 is omitted rather
            // than shown from the wrong counter.
            if narrow {
                format!("recv {}", t(ms))
            } else {
                format!("receiving {}", t(ms))
            }
        }
        LiveState::Headers => {
            let ms = span_ms(Phase::Headers).unwrap_or(0);
            match (retry, narrow) {
                (Some(r), true) => format!("retry#{} hdr {}", r.try_ + 1, t(ms)),
                (Some(r), false) => format!(
                    "provider unavailable · {} · try {} · waiting for response headers {}",
                    recorded(&retry),
                    r.try_ + 1,
                    t(ms)
                ),
                (None, true) => format!("wait hdr {}", t(ms)),
                (None, false) => format!("waiting for response headers {}", t(ms)),
            }
        }
        LiveState::Local => {
            let ms = view.progress_age_ms.min(view.elapsed_ms);
            if narrow {
                format!("local {}", t(ms))
            } else {
                format!("working (local) {}", t(ms))
            }
        }
        LiveState::NoData => {
            if narrow {
                "running".into()
            } else {
                "running · no live data".into()
            }
        }
    }
}

/// The recorded HTTP status or network cause of an open retry, as fixed text.
/// Never provider text. Falls back to `network error` without either.
pub(super) fn recorded(retry: &Option<crate::agent::worker_timeline::RetryInfo>) -> String {
    match retry {
        Some(r) => match (r.status, r.cause) {
            (Some(status), _) => status.to_string(),
            (None, Some(cause)) => cause.label().to_string(),
            (None, None) => "network error".into(),
        },
        None => "network error".into(),
    }
}

/// Live status, not the historical activity log.
pub(super) fn status_text(info: &AgentInfo, now: Instant) -> String {
    status_text_at(info, now, usize::MAX)
}

/// [`status_text`] for a known column width. With a live timeline view the
/// §2.2 state machine decides; legacy workers keep the old `Phase` text.
pub(super) fn status_text_at(info: &AgentInfo, now: Instant, cols: usize) -> String {
    let mut text = status_text_core(info, now, cols);
    // The running tool's usual duration follows its elapsed time (wide
    // rows only; the strip is tight below `NARROW_COLS`).
    let running_tool = info
        .live
        .as_ref()
        .is_some_and(|v| v.state == crate::agent::worker_timeline::LiveState::Tool);
    if let (Some(hint), AgentState::Running, true, true) = (
        &info.tool_expect,
        info.state,
        running_tool,
        cols >= NARROW_COLS,
    ) {
        text = format!("{text} / {hint}");
    }
    // A current watchdog info finding rides at the end of a running row.
    match (&info.watch_note, info.state) {
        (Some(note), AgentState::Running) => format!("{text} · {note}"),
        _ => text,
    }
}

pub(super) fn status_text_core(info: &AgentInfo, now: Instant, cols: usize) -> String {
    if let Some(view) = &info.live {
        // A live view for a non-running agent: the registry state (queued,
        // finished, …) still wins, as before.
        match info.state {
            AgentState::Running => return live_status_text(view, cols),
            AgentState::Queued => return "queued".to_string(),
            other => {
                return info
                    .outcome
                    .clone()
                    .unwrap_or_else(|| other.as_str().to_string())
            }
        }
    }
    match info.state {
        AgentState::Running => match (&info.provider, &info.phase) {
            (Some(p), _) => p.describe(now),
            (None, Phase::InFlight(tool)) => format!("▶ {}", tool.label),
            (None, Phase::AfterResult { label, at }) => match at {
                Some(at) => format!(
                    "thinking · after {label} ({}s ago)",
                    now.saturating_duration_since(*at).as_secs()
                ),
                None => format!("thinking · after {label}"),
            },
            (None, Phase::Replying) => "replying".to_string(),
            (None, Phase::Starting) => "starting…".to_string(),
        },
        AgentState::Queued => "queued".to_string(),
        other => info
            .outcome
            .clone()
            .unwrap_or_else(|| other.as_str().to_string()),
    }
}

/// Width of the name column across exactly the agents passed in, so
/// statuses line up under each other.
///
/// Takes the agents rather than the whole view because the collapsed
/// strip draws only `collapsed_rows` — at most two agents plus a
/// `+N more` row. Measuring every agent in the view would pad the
/// column to the width of a name that is not on screen, and the gap
/// would jump whenever a hidden agent started or finished.
pub(super) fn name_column_width<'a>(agents: impl Iterator<Item = &'a AgentInfo>) -> usize {
    agents
        .map(|a| display_width(&display_name(a)))
        .max()
        .unwrap_or(0)
        .min(MAX_NAME_WIDTH)
}

/// Build the single-line text for one worker row:
/// `○ <name padded to name_w>  <status> … <elapsed>`. The status is
/// dropped below 40 columns, the name is truncated further below that.
/// Never exceeds `width` display columns (CJK-safe).
pub(super) fn agent_line(info: &AgentInfo, name_w: usize, width: usize, now: Instant) -> String {
    let elapsed = format_elapsed(elapsed_secs_for(info, now));
    let name = truncate_to_width(&display_name(info), name_w);
    let name_pad = " ".repeat(name_w.saturating_sub(display_width(&name)));
    let who = info
        .codename
        .as_deref()
        .map(|c| format!("{c} ({}) ", info.id))
        .unwrap_or_default();
    let left = if width < 40 {
        format!("{WORKER_GLYPH} {who}{name}")
    } else {
        let text = if info.live.is_some() {
            status_text_at(info, now, width)
        } else {
            info.activity
                .last()
                .cloned()
                .unwrap_or_else(|| status_text(info, now))
        };
        format!("{WORKER_GLYPH} {who}{name}{name_pad}  {text}")
    };
    let total = info.total_steps();
    let busy = info.state == AgentState::Running && !info.has_progress();
    let meter = if busy {
        if width < 45 {
            String::new()
        } else {
            let ms = now.saturating_duration_since(info.started).as_millis();
            let bar: String = crate::mode::compact_bar::bar_cells(8, None, false, ms)
                .into_iter()
                .map(|(c, _)| c)
                .collect();
            format!(" {bar} {} ·", info.calls_label())
        }
    } else if total == 0 || width < 24 {
        String::new()
    } else if width < 45 {
        format!(" {}/{total}", info.steps_done())
    } else {
        // Eighths for a smooth leading edge.
        let units = 64 * info.steps_done() / total;
        let mut bar = "█".repeat(units / 8);
        if units % 8 > 0 {
            bar.push_str(["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"][units % 8]);
        }
        let cells = bar.chars().count();
        format!(
            " {bar}{} {}/{total}",
            "░".repeat(8 - cells),
            info.steps_done()
        )
    };
    pad_line(&left, &format!("{meter} {elapsed}"), width)
}

/// The orchestrator's own row: `● agents` plus a dim summary of how many
/// agents it is waiting on and the details key.
/// The header row: what the rows below are, how many are working, and the
/// details key.
pub(super) fn main_line(view: &AgentsView, opts: &StripOpts) -> (String, String) {
    let live = view.live_count();
    let ended = view.len() - live;
    let working = if live > 0 {
        format!("{live} working")
    } else {
        "none working".to_string()
    };
    let just = if ended > 0 {
        format!(" · {ended} just ended")
    } else {
        String::new()
    };
    let hint = format!("  {working}{just} · {} details", opts.toggle_key_label);
    (format!("{MAIN_GLYPH} agents"), hint)
}

pub(super) fn pad_line(left: &str, right: &str, width: usize) -> String {
    let left = truncate_to_width(left, width.saturating_sub(display_width(right).min(width)));
    let left_w = display_width(&left);
    let right_w = display_width(right);
    if left_w + right_w >= width {
        return truncate_to_width(&format!("{left}{right}"), width);
    }
    let pad = width - left_w - right_w;
    format!("{left}{}{right}", " ".repeat(pad))
}

/// Per-agent detail snapshot requested by the user (D-04). Give long
/// task labels and live tool summaries their own lines, without sharing
/// the worker row's width with the identity, model, and progress meter.
pub fn expanded_detail_lines(view: &AgentsView, width: usize, now: Instant) -> Vec<String> {
    // This path lists EVERY agent, so measure every agent.
    let name_w = name_column_width(view.agents.iter());
    let mut out = Vec::new();
    for info in ordered_agents(view) {
        out.push(if info.model.is_some() {
            agent_row(info, name_w, width, now, 0).to_string()
        } else {
            agent_line(info, name_w, width, now)
        });
        if display_width(&info.description) > MAX_NAME_WIDTH {
            out.push(clip_label(&format!("  task: {}", info.description), width));
        }
        if let Some(tool) = &info.pending_tool {
            let elapsed = tool
                .started
                .map(|t| {
                    format!(
                        " · {}",
                        format_elapsed(now.saturating_duration_since(t).as_secs())
                    )
                })
                .unwrap_or_default();
            out.push(clip_label(
                &format!("  current: {}{elapsed}", tool.label),
                width,
            ));
        }
        // Recent completed calls, oldest first, under the current one.
        for (label, ok) in &info.recent {
            let mark = if *ok { "✓" } else { "✗" };
            out.push(clip_label(&format!("  {mark} {label}"), width));
        }
        for (index, step) in info.steps.iter().enumerate() {
            let mark = if info.submitted & (1 << index) != 0 {
                "✓"
            } else {
                "○"
            };
            out.push(truncate_to_width(
                &format!("  {mark} {}. {}", index + 1, sanitize(step)),
                width,
            ));
        }
        if info.state == AgentState::Running && !info.has_progress() {
            out.push(truncate_to_width(
                &format!("  busy · {} (no dispatch plan)", info.busy_counts(now)),
                width,
            ));
        }
        let cache = crate::agent::brief::cache_label(info.cache);
        if info.turns.is_some() || info.tokens.is_some() {
            let turns = info.turns.clone().unwrap_or_else(|| "?".to_string());
            let tokens = info.tokens.clone().unwrap_or_else(|| "?".to_string());
            let cache = cache.map(|c| format!(" · {c}")).unwrap_or_default();
            out.push(truncate_to_width(
                &format!("  turns {turns} · tokens {tokens}{cache}"),
                width,
            ));
        } else if let Some(cache) = cache {
            out.push(truncate_to_width(&format!("  {cache}"), width));
        }
        if let Some(w) = &info.worktree {
            let branch = info.branch.clone().unwrap_or_default();
            let line = if branch.is_empty() {
                format!("  worktree {w}")
            } else {
                format!("  worktree {w} ({branch})")
            };
            out.push(truncate_to_width(&line, width));
        }
        out.push(truncate_to_width(
            &format!("  report {}", info.report_path.display()),
            width,
        ));
    }
    out
}

/// Each agent row's name colour, by position, so names are told apart
/// at a glance.
pub(super) fn name_color(index: usize) -> Color {
    const NAMES: [u8; 6] = [117, 183, 150, 216, 152, 225];
    Color::Indexed(NAMES[index % NAMES.len()])
}

pub(super) fn spinner_color(phase: usize) -> Color {
    const RAMP: [u8; 8] = [51, 45, 39, 33, 63, 99, 135, 171];
    Color::Indexed(RAMP[phase % RAMP.len()])
}

/// One worker row, with its elapsed time beside the name and id. The
/// task and progress fields are secondary when the terminal is narrow.
pub(super) fn agent_row(
    info: &AgentInfo,
    name_w: usize,
    width: usize,
    now: Instant,
    index: usize,
) -> ratatui::text::Line<'static> {
    worker_row(info, name_w, width, now, index, false).0
}

/// Return the rendered row and the display column where its name or ID starts.
pub(super) fn worker_row(
    info: &AgentInfo,
    name_w: usize,
    width: usize,
    now: Instant,
    index: usize,
    identity_only: bool,
) -> (ratatui::text::Line<'static>, usize) {
    use ratatui::style::Modifier;
    use ratatui::text::Span;
    let ms = now.saturating_duration_since(info.started).as_millis();
    let dim = Style::default().fg(Color::DarkGray);
    let (glyph, glyph_style) = match info.state {
        AgentState::Running => {
            const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let f = (ms / 80) as usize + index * 3;
            (
                FRAMES[f % FRAMES.len()],
                Style::default()
                    .fg(spinner_color((ms / 160) as usize + index))
                    .add_modifier(Modifier::BOLD),
            )
        }
        AgentState::Queued => (
            "◌",
            Style::default().fg(if (ms / 600) % 2 == 0 {
                Color::Gray
            } else {
                Color::DarkGray
            }),
        ),
        AgentState::Failed => (
            "✗",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        AgentState::LimitReached => (
            "⏱",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        AgentState::Completed => (
            "✓",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        other => (glyph_for(other), style_for_state(other)),
    };
    let elapsed = format_elapsed(elapsed_secs_for(info, now));
    // Appended last, and only when the whole segment fits: never clips or
    // displaces anything already on the row. `cache 0%` is a warning.
    let cache_span = crate::agent::brief::cache_label(info.cache).map(|label| {
        let colour = if label == "cache 0%" {
            Color::Yellow
        } else {
            Color::DarkGray
        };
        Span::styled(format!("  {label}"), Style::default().fg(colour))
    });
    let mut spans = Vec::new();
    let mut room = width;
    let mut push = |span: Span<'static>| {
        let size = display_width(&span.content);
        if size <= room && size > 0 {
            room -= size;
            spans.push(span);
        }
        room
    };
    let who_style = Style::default()
        .fg(name_color(index))
        .add_modifier(Modifier::BOLD);
    let id_w = display_width(&info.id);
    let glyph_w = display_width(glyph);
    if width < id_w + glyph_w + 1 {
        push(Span::styled(clip_label(&info.id, width), who_style));
        return (ratatui::text::Line::from(spans), 0);
    }
    // Keep a recognizable codename prefix as well as the actual worker id.
    let mut spare = width - id_w - glyph_w - 1;
    if spare >= 2 {
        push(Span::raw(" "));
        spare -= 1;
    }
    push(Span::styled(glyph, glyph_style));
    let content_col = width - push(Span::raw(" "));
    let who = info.codename.as_deref().unwrap_or_default();
    let who_w = display_width(who).min(14);
    let model = info.model.as_deref().unwrap_or_default();
    let model_w = display_width(model);
    let clock = format!(" · {elapsed}");
    let clock_w = display_width(&clock);
    let model_min = if model_w > 0 { model_w.min(10) + 2 } else { 0 };
    // In the detailed layout keep the worker clock even when the model must
    // be clipped; the clock on the second row is for the pending tool only.
    let reserved = if identity_only && spare >= clock_w {
        clock_w + model_min
    } else if model_min > 0 {
        model_min
    } else {
        clock_w
    };
    let who_room = who_w.min(spare.saturating_sub(reserved + 1));
    let who_room = if who_room < 3 && who_room < who_w {
        0
    } else {
        who_room
    };
    if who_room > 0 {
        push(Span::styled(clip_label(who, who_room), who_style));
        push(Span::raw(" "));
        spare -= who_room + 1;
    }
    push(Span::styled(
        info.id.clone(),
        if who_room > 0 { dim } else { who_style },
    ));
    let clock_budget = if identity_only {
        clock_w
    } else {
        clock_w + if model_w > 0 { model_w + 2 } else { 0 }
    };
    if spare >= clock_budget {
        push(Span::styled(clock, Style::default().fg(Color::Gray)));
        spare -= clock_w;
    }
    let mut room = spare;
    if model_w > 0 && room > 2 {
        room = push(Span::styled(
            format!("  {}", clip_label(model, room - 2)),
            Style::default().fg(Color::LightBlue),
        ));
    }
    if !info.description.trim().is_empty() && room > 2 {
        let label_w = name_w.min(room - 2);
        let label = truncate_to_width(&info.description, label_w);
        let pad = " ".repeat(label_w.saturating_sub(display_width(&label)));
        room = push(Span::styled(
            format!("  {label}{pad}"),
            Style::default().fg(Color::White),
        ));
    }
    if identity_only {
        if let Some(span) = cache_span {
            push(span);
        }
        return (ratatui::text::Line::from(spans), content_col);
    }
    if info.state.is_terminal() {
        let outcome = info
            .outcome
            .as_deref()
            .unwrap_or_else(|| info.state.as_str());
        let colour = match info.state {
            AgentState::Completed => Color::Green,
            AgentState::LimitReached => Color::Yellow,
            AgentState::Failed => Color::Red,
            _ => Color::Gray,
        };
        if room > 2 {
            push(Span::styled(
                format!("  {}", truncate_to_width(outcome, room - 2)),
                Style::default().fg(colour),
            ));
        }
        if let Some(span) = cache_span {
            push(span);
        }
        return (ratatui::text::Line::from(spans), content_col);
    }
    let total = info.total_steps();
    let busy = info.state == AgentState::Running && !info.has_progress();
    let count = match (info.state, total) {
        (AgentState::Queued, _) => " queued".to_string(),
        _ if busy => format!(" {}", info.calls_label()),
        (_, 0) => " plan…".to_string(),
        _ => format!(" {}/{total}", info.steps_done().min(total)),
    };
    let count_w = display_width(&count);
    if width >= 70 && room >= BAR_W + 4 + count_w {
        let frac = info.shown_fraction(now);
        let edge = Style::default().fg(Color::Indexed(238));
        push(Span::raw("  "));
        push(Span::styled("▕", edge));
        let cells = match info.state {
            AgentState::Running => crate::mode::compact_bar::bar_cells(BAR_W, frac, false, ms),
            _ => crate::mode::compact_bar::bar_cells(BAR_W, Some(frac.unwrap_or(0.0)), false, 0),
        };
        for (sym, st) in cells {
            push(Span::styled(sym, st));
        }
        room = push(Span::styled("▏", edge));
    }
    if (width >= 45 || info.state == AgentState::Queued) && room >= count_w {
        let st = if total > 0 && !busy {
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            dim
        };
        room = push(Span::styled(count, st));
    }
    let mut cache_span = cache_span;
    if width >= 40 && info.state != AgentState::Queued && room >= 8 {
        // Reserve room for the cache rate only when the status text still
        // keeps its minimum; otherwise the status wins and cache is dropped.
        let cache_w = cache_span.as_ref().map_or(0, |s| display_width(&s.content));
        let reserve = if cache_w > 0 && room >= 8 + cache_w {
            cache_w
        } else {
            0
        };
        push(Span::styled(
            format!(
                "  {}",
                truncate_to_width(&status_text_at(info, now, width), room - 2 - reserve)
            ),
            Style::default().fg(Color::Gray),
        ));
        let cache = cache_span.take();
        if reserve > 0 {
            if let Some(span) = cache {
                push(span);
            }
        }
    }
    if let Some(span) = cache_span {
        push(span);
    }
    (ratatui::text::Line::from(spans), content_col)
}

#[cfg(test)]
pub(super) fn running_detail(
    info: &AgentInfo,
    width: usize,
    content_col: usize,
    now: Instant,
) -> ratatui::text::Line<'static> {
    running_detail_rows(info, width, content_col, now, 0).swap_remove(0)
}

/// The detail row (`bar k/N  activity · Ns`), plus up to `max_extra`
/// continuation rows, indented to the activity column, for an activity
/// label too long for it. The last continuation row ends in `…` if the
/// label is longer still. With `max_extra == 0` the label is clipped.
pub(super) fn running_detail_rows(
    info: &AgentInfo,
    width: usize,
    content_col: usize,
    now: Instant,
    max_extra: usize,
) -> Vec<ratatui::text::Line<'static>> {
    use ratatui::style::Modifier;
    use ratatui::text::{Line, Span};
    let mut room = width;
    let mut spans = Vec::new();
    let mut push = |span: Span<'static>| {
        let w = display_width(&span.content);
        if w <= room {
            room -= w;
            spans.push(span);
        }
        room
    };
    let total = info.total_steps();
    let busy = !info.has_progress();
    let count = if busy {
        info.busy_counts(now)
    } else {
        format!("{}/{total}", info.steps_done().min(total))
    };
    let count_w = display_width(&count);
    if width.saturating_sub(content_col) < count_w {
        return vec![Line::default()];
    }
    if content_col > 0 {
        push(Span::raw(" ".repeat(content_col)));
    }
    let dim = Style::default().fg(Color::DarkGray);
    if width >= content_col + BAR_W + 3 + count_w + 12 {
        let phase = now.saturating_duration_since(info.started).as_millis();
        push(Span::styled("▕", dim));
        for (sym, st) in
            crate::mode::compact_bar::bar_cells(BAR_W, info.shown_fraction(now), false, phase)
        {
            push(Span::styled(sym, st));
        }
        push(Span::styled("▏ ", dim));
    }
    let count_style = if busy {
        Style::default().fg(Color::Gray)
    } else {
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD)
    };
    let remaining = push(Span::styled(count, count_style));
    let mut extra = Vec::new();
    if remaining >= 5 {
        push(Span::raw("  "));
        let activity = status_text_at(info, now, width);
        let in_flight = match &info.phase {
            Phase::InFlight(tool) => Some(tool),
            _ => None,
        };
        let clock = in_flight
            .and_then(|t| t.started)
            .map(|t| format!(" · {}s", now.saturating_duration_since(t).as_secs()))
            .unwrap_or_default();
        let remaining = remaining - 2;
        let clock_w = display_width(&clock);
        let show_clock = remaining >= clock_w + 5;
        let first_w = remaining - if show_clock { clock_w } else { 0 };
        let gray = Style::default().fg(Color::Gray);
        // The activity column; continuation rows use the full rest of the row.
        let act_col = width - remaining;
        if max_extra > 0 && remaining >= MIN_WRAP_W && display_width(&activity) > first_w {
            let (head, mut rest) = split_at_width(&activity, first_w);
            push(Span::styled(head, gray));
            if show_clock {
                push(Span::styled(clock, dim));
            }
            for k in 0..max_extra {
                if rest.is_empty() {
                    break;
                }
                let text = if k + 1 == max_extra {
                    clip_label(&std::mem::take(&mut rest), remaining)
                } else {
                    let (h, r) = split_at_width(&rest, remaining);
                    rest = r;
                    h
                };
                extra.push(Line::from(vec![
                    Span::raw(" ".repeat(act_col)),
                    Span::styled(text, gray),
                ]));
            }
        } else {
            push(Span::styled(clip_label(&activity, first_w), gray));
            if show_clock {
                push(Span::styled(clock, dim));
            }
        }
    }
    let mut out = vec![Line::from(spans)];
    out.extend(extra);
    out
}

/// Pure draw function: writes the `● agents` row and one row per agent
/// into `buf` at `area`. Reads only in-memory cached data from `view`.
/// With sufficient room, a running worker also gets a detail row.
pub fn draw_agents_strip(buf: &mut Buffer, area: Rect, view: &AgentsView, opts: &StripOpts) {
    if view.is_empty() || area.height == 0 || area.width == 0 {
        return;
    }
    let width = area.width as usize;
    // Record the area first: the dock height for the *next* frame is
    // measured from these cells (see `detailed_strip_height_at`), and in
    // the panel split that width is the narrower left column.
    view.note_draw_area(area.width, opts.term_rows);
    // The watchdog row sits at the very bottom, only on a detailed-size
    // terminal and only when the area holds every agent row (and wrap
    // row) the dock height counted above it: short of room it is the
    // first thing to go. Same rule as `detailed_strip_height_at`.
    let watch = view.watch.line().filter(|_| {
        view.watch_rows() > 0
            && opts.term_rows >= DETAIL_TERM_ROWS
            && area.height > agent_rows_height_at(view, area.width, opts.now)
    });
    if let Some((text, warn)) = &watch {
        let y = area.y + area.height - 1;
        let style = Style::default().fg(if *warn {
            Color::Yellow
        } else {
            Color::DarkGray
        });
        buf.set_string(area.x, y, truncate_to_width(text, width), style);
    }
    let area = if watch.is_some() {
        Rect {
            height: area.height - 1,
            ..area
        }
    } else {
        area
    };
    let detailed = opts.term_rows >= DETAIL_TERM_ROWS
        && view.len() <= 3
        && area.height >= detailed_base_height(view);
    // Rows left for wrapped activity labels; any beyond the area are dropped.
    let mut wrap_budget = (area.height
        - if detailed {
            detailed_base_height(view)
        } else {
            area.height
        }) as usize;
    let top = area.y;

    let (main, hint) = main_line(view, opts);
    let main = truncate_to_width(&main, width);
    buf.set_string(
        area.x,
        top,
        &main,
        Style::default()
            .fg(Color::White)
            .add_modifier(ratatui::style::Modifier::BOLD),
    );
    let hint_x = display_width(&main);
    let hint = truncate_to_width(&hint, width.saturating_sub(hint_x));
    buf.set_string(
        area.x + hint_x as u16,
        top,
        &hint,
        Style::default().fg(Color::DarkGray),
    );

    if opts.term_rows < 15 || area.height < 2 {
        return;
    }

    // Measure only the agents that actually get a row — see
    // `name_column_width`.
    let rows = collapsed_rows(view);
    let drawn = || {
        rows.iter().filter_map(|r| match r {
            StripRow::Agent(info) => Some(*info),
            StripRow::More { .. } => None,
        })
    };
    let name_w = name_column_width(drawn());
    let mut y = top + 1;
    for (i, row) in rows.iter().enumerate() {
        if y >= area.y + area.height {
            break;
        }
        match row {
            StripRow::Agent(info) => {
                if detailed && info.state == AgentState::Running {
                    let (line, content_col) = worker_row(info, name_w, width, opts.now, i, true);
                    buf.set_line(area.x, y, &line, area.width);
                    let lines = running_detail_rows(
                        info,
                        width,
                        content_col,
                        opts.now,
                        wrap_budget.min(MAX_WRAP_ROWS),
                    );
                    wrap_budget -= lines.len() - 1;
                    for line in &lines {
                        y += 1;
                        if y >= area.y + area.height {
                            break;
                        }
                        buf.set_line(area.x, y, line, area.width);
                    }
                } else {
                    buf.set_line(
                        area.x,
                        y,
                        &agent_row(info, name_w, width, opts.now, i),
                        area.width,
                    );
                }
            }
            StripRow::More { count, running } => {
                let text = truncate_to_width(
                    &format!(" {WORKER_GLYPH} +{count} more ({running} running)"),
                    width,
                );
                buf.set_string(area.x, y, &text, Style::default().fg(Color::DarkGray));
            }
        }
        y += 1;
    }
}
