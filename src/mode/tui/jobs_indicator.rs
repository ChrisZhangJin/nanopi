//! The `⚙ N jobs` badge on the status strip (design §5.5).
//!
//! Fed from [`JobManager::views`] on the existing tick — no timer of its
//! own, no file read. Shows only while there is something to say: jobs
//! running, a job that ended in the last [`FLASH`], or a failed job the user
//! has not dismissed with `/jobs clean`.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use ratatui::style::{Color, Modifier, Style};

use crate::tool::job::{JobState, JobView};

/// How long a job's end stays highlighted.
pub(super) const FLASH: Duration = Duration::from_secs(5);

/// A failed job: could not run / killed, timed out, or a real non-zero exit.
pub(super) fn is_bad(v: &JobView) -> bool {
    match v.state {
        JobState::Failed | JobState::TimedOut => true,
        JobState::Exited => v.exit_code.is_some_and(|c| c != 0),
        _ => false,
    }
}

#[derive(Debug, Default)]
pub(super) struct JobsIndicator {
    running: usize,
    /// Failed and not yet cleaned.
    failed: usize,
    seen_done: HashSet<String>,
    flash: Option<Flash>,
}

#[derive(Debug)]
struct Flash {
    text: String,
    bad: bool,
    until: Instant,
}

impl JobsIndicator {
    pub(super) fn refresh(&mut self, views: &[JobView], now: Instant) {
        self.running = views.iter().filter(|v| !v.state.is_terminal()).count();
        self.failed = views.iter().filter(|v| is_bad(v) && !v.dismissed).count();
        for v in views.iter().filter(|v| v.state.is_terminal()) {
            if !self.seen_done.insert(v.short_id.clone()) {
                continue;
            }
            let ago = Duration::from_millis(v.ended_ago_ms.unwrap_or(u64::MAX));
            if ago >= FLASH {
                continue; // ended long before we looked: not news
            }
            let (word, bad) = match (v.state, v.exit_code) {
                (JobState::Cancelled, _) => ("cancelled".to_string(), false),
                (JobState::TimedOut, _) => ("timed out".to_string(), true),
                (_, Some(c)) if c != 0 => (format!("failed (exit {c})"), true),
                (JobState::Failed, _) => ("failed".to_string(), true),
                _ => ("done".to_string(), false),
            };
            self.flash = Some(Flash {
                text: format!("⚙ {} {word}", v.short_id),
                bad,
                until: now + (FLASH - ago),
            });
        }
        if self.flash.as_ref().is_some_and(|f| now >= f.until) {
            self.flash = None;
        }
    }

    /// Whether the badge wants frames (keeps the tick redrawing so the
    /// highlight can expire on its own).
    pub(super) fn visible(&self) -> bool {
        self.running > 0 || self.failed > 0 || self.flash.is_some()
    }

    /// Spans of text and style, or empty when there is nothing to show.
    pub(super) fn spans(&self, now: Instant) -> Vec<(String, Style)> {
        let flash = self.flash.as_ref().filter(|f| now < f.until);
        let mut out = Vec::new();
        let plain = Style::default().fg(Color::Indexed(180));
        let red = Style::default().fg(Color::Red).add_modifier(Modifier::BOLD);
        match flash {
            Some(f) if f.bad => out.push((f.text.clone(), red)),
            Some(f) => out.push((
                f.text.clone(),
                Style::default()
                    .fg(Color::Indexed(114))
                    .add_modifier(Modifier::BOLD),
            )),
            None if self.running > 0 => {
                let noun = if self.running == 1 { "job" } else { "jobs" };
                out.push((format!("⚙ {} {noun}", self.running), plain));
            }
            None => {}
        }
        if self.failed > 0 {
            out.push((if out.is_empty() { "⚙ !" } else { " !" }.to_string(), red));
        }
        out
    }

    /// Display columns the badge needs (0 when hidden). The strip now
    /// measures the merged watch + jobs spans (`draw::badge_spans`).
    #[cfg(test)]
    pub(super) fn width(&self, now: Instant) -> usize {
        use unicode_width::UnicodeWidthStr;
        self.spans(now)
            .iter()
            .map(|(t, _)| UnicodeWidthStr::width(t.as_str()))
            .sum()
    }
}
