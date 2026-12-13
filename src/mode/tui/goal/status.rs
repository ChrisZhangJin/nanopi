use crate::mode::tui::*;

// ── /goal and /loop ───────────────────────────────────────────────────
//
// The logic (parsing, prompts, verdicts, scheduling) lives in
// `crate::goal` and `crate::loops`; these functions only connect it to
// the TUI's turn lifecycle: judge a turn when it ends, start the next
// one from the tick when the session is idle.

/// What a goal evaluation sends back: the goal generation it was made
/// for, the tool calls of the judged turn, the blocker the turn asked
/// about if any (a decision only the user can make), and the verdict.
pub(in crate::mode::tui) type GoalEvalResult = (
    u64,
    usize,
    Option<String>,
    Result<(crate::goal::Evaluation, crate::event::Usage), String>,
);

pub(in crate::mode::tui) fn usage_tokens(u: &crate::event::Usage) -> u64 {
    u64::from(u.input_tokens) + u64::from(u.output_tokens)
}

pub(in crate::mode::tui) fn dim_line(term: &mut Term, text: &str) -> Result<()> {
    insert_line(
        term,
        Line::from(vec![Span::styled(
            text.to_string(),
            Style::default().fg(Color::DarkGray),
        )]),
    )
}

pub(in crate::mode::tui) fn goal_line(term: &mut Term, text: &str, color: Color) -> Result<()> {
    insert_line(
        term,
        Line::from(vec![Span::styled(
            text.to_string(),
            Style::default().fg(color),
        )]),
    )
}

/// `/goal` status, as lines. Pure so it can be tested.
pub(in crate::mode::tui) fn goal_status_lines(app: &App, now: std::time::Instant) -> Vec<String> {
    use crate::goal::format_duration as fd;
    let mut out = Vec::new();
    if let Some(p) = &app.goal_prep {
        out.push(format!("◎ aligning goal (not started): {}", p.condition));
        out.push("  the alignment interview is asking; nothing runs until you confirm".into());
        if let Some(g) = &p.previous {
            out.push(format!(
                "  replaces the goal: {} (resumes if you cancel)",
                g.condition
            ));
        }
        return out;
    }
    if let Some(g) = &app.goal {
        out.push(format!("◎ goal: {}", g.condition));
        if let Some(a) = &g.agreement {
            for l in a.lines().into_iter().skip(1) {
                out.push(format!("  {l}"));
            }
        }
        let mut l = format!(
            "  running {} · {} turn(s) evaluated · {} tokens",
            fd(now.duration_since(g.started)),
            g.turns_evaluated,
            g.spent(usage_tokens(&app.usage))
        );
        if app.goal_eval.is_some() {
            l.push_str(" · checking now");
        }
        out.push(l);
        if let Some(r) = &g.last_reason {
            out.push(format!("  last check: {r}"));
        }
        if let Some(p) = &g.paused {
            out.push(format!(
                "  paused: {p} — send a message to resume, or /goal clear"
            ));
        }
        if let Some(t) = g.retry_at {
            out.push(format!(
                "  retrying in {}",
                fd(t.saturating_duration_since(now))
            ));
        }
    } else if let Some(d) = &app.goal_done {
        out.push(format!(
            "no active goal · last goal {}: {}",
            if d.achieved { "achieved" } else { "failed" },
            d.condition
        ));
        out.push(format!(
            "  {} · {} turn(s) · {} tokens — {}",
            fd(d.elapsed),
            d.turns,
            d.tokens,
            d.reason
        ));
    } else {
        out.push("No goal set.".into());
        out.push(crate::goal::USAGE.into());
    }
    out
}

pub(in crate::mode::tui) fn loop_status_lines(app: &App, now: std::time::Instant) -> Vec<String> {
    let Some(l) = &app.loop_state else {
        return vec!["No loop running.".into(), crate::loops::USAGE.into()];
    };
    let prompt = l.prompt.clone().unwrap_or_else(|| {
        let (_, src) = crate::loops::default_prompt(&app.cwd);
        format!("({src})")
    });
    let mut out = vec![format!(
        "⟳ loop {} · {} iteration(s) · {}",
        l.describe_pace(),
        l.iterations,
        prompt
    )];
    match l.next_fire {
        Some(t) => out.push(format!(
            "  next in {}",
            crate::loops::human(std::time::Duration::from_secs(
                t.saturating_duration_since(now).as_secs()
            ))
        )),
        None => out.push("  iteration running".into()),
    }
    if let Some(r) = &l.last_reason {
        out.push(format!("  last: {r}"));
    }
    out.push("  /loop stop, or Esc on an empty prompt, ends it".into());
    out
}

/// Footer segments for an active goal and loop.
pub(in crate::mode::tui) fn goal_loop_segments(app: &App, now: std::time::Instant) -> Vec<String> {
    let mut out = Vec::new();
    if app.background_pending {
        out.push(
            if live_agents(crate::agent_registry::global().as_deref()) > 0 {
                "◐ to background after agents report".to_string()
            } else {
                "◐ to background after this turn".to_string()
            },
        );
    }
    if app.goal_prep.is_some() {
        out.push("◎ goal: aligning".to_string());
    }
    if let Some(g) = &app.goal {
        out.push(if g.paused.is_some() {
            "◎ goal paused".to_string()
        } else {
            format!(
                "◎ goal {}",
                crate::goal::format_duration(now.duration_since(g.started))
            )
        });
    }
    if let Some(l) = &app.loop_state {
        let pace = match l.pace {
            crate::loops::Pace::Fixed(d) => crate::loops::human(d),
            crate::loops::Pace::SelfPaced => "auto".into(),
        };
        out.push(match l.next_fire {
            Some(t) => {
                let left = t.saturating_duration_since(now).as_secs();
                format!(
                    "⟳ loop {pace} · next {}",
                    crate::goal::format_duration(std::time::Duration::from_secs(left))
                )
            }
            None => format!("⟳ loop {pace} · running"),
        });
    }
    out.extend(crate::schedule::footer_segment(
        &app.schedule.pending(),
        now,
    ));
    out
}

/// `  · ◎ <goal>` (or `  · ⟳ <loop prompt>`) for the footer's first
/// line, fitted into `room` terminal columns. `None` when there is
/// nothing to show or no room for a useful part of it.
pub(in crate::mode::tui) fn footer_brief(app: &App, room: usize) -> Option<String> {
    let (mark, text) = if let Some(g) = &app.goal {
        ("◎", g.condition.clone())
    } else if let Some(l) = &app.loop_state {
        (
            "⟳",
            l.prompt
                .clone()
                .unwrap_or_else(|| "loop.md / maintenance prompt".into()),
        )
    } else {
        return None;
    };
    let prefix = format!("  · {mark} ");
    let prefix_w = unicode_width::UnicodeWidthStr::width(prefix.as_str());
    // Below this, a sliver of the goal says nothing.
    if room < prefix_w + 8 {
        return None;
    }
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(format!("{prefix}{}", fit_width(&text, room - prefix_w)))
}

/// `s` cut to `cols` terminal columns, with `…` when cut. Wide (CJK)
/// characters count as two.
pub(in crate::mode::tui) fn fit_width(s: &str, cols: usize) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    if cols == 0 {
        return String::new();
    }
    if s.width() <= cols {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw + 1 > cols {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

pub(in crate::mode::tui) fn abort_goal_eval(app: &mut App) {
    if let Some(t) = app.goal_eval.take() {
        t.abort();
    }
}
