//! Read-only live panel for one agent, shown on the right of a full-screen
//! split while the orchestrator keeps the left side and the keyboard.
//!
//! The TUI is normally inline (scrollback above a fixed dock), which has no
//! room for a side pane. While the panel is open the TUI switches to the
//! alternate screen and draws a split: the left column is the recent
//! conversation plus the usual dock, the right column is this panel. Every
//! scrollback line produced meanwhile is held back and written to the real
//! scrollback when the panel closes, so nothing is lost.
//!
//! Nothing here touches the agent: the panel only reads its own agent's
//! files (transcript tail, archived `brief.md` + `plan.json`, timeline
//! journal — all bounded, re-read only when the file changes) and the
//! registry's state. Nothing from another agent's archive is ever read,
//! and no global average is used anywhere in this view.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Widget};

use super::agent_detail::{panel_lines, CardLine, LineKind};
use super::agents_strip::{format_elapsed, read_tail_lines, truncate_to_width};
use crate::agent_registry::{AgentEntry, AgentState};

/// Scrollback lines kept in memory for the left pane.
const RING_CAP: usize = 2000;
/// Layout width the Timeline tab is rendered at before the panel wraps it.
const TIMELINE_WIDTH: usize = 200;

// ── scrollback record ────────────────────────────────────────────────

/// One scrollback line as the TUI emitted it: styled spans, plus the
/// full-row background of a "bar" line (user echo, tool output).
#[derive(Clone, Debug)]
pub struct Recorded {
    pub spans: Vec<(String, Style)>,
    pub bg: Option<Style>,
}

#[derive(Default)]
struct Ring {
    lines: std::collections::VecDeque<Recorded>,
    /// While the panel is open: lines not yet written to the terminal.
    held: Option<Vec<Recorded>>,
}

static RING: Mutex<Ring> = Mutex::new(Ring { lines: std::collections::VecDeque::new(), held: None });

fn ring() -> std::sync::MutexGuard<'static, Ring> {
    RING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Record a scrollback line. Returns `true` when it must NOT be written
/// to the terminal now (the panel is open; it is held for later).
pub fn record(line: &Line<'_>, bg: Option<Style>) -> bool {
    let rec = Recorded {
        spans: line.spans.iter().map(|s| (s.content.to_string(), s.style)).collect(),
        bg,
    };
    let mut r = ring();
    r.lines.push_back(rec.clone());
    while r.lines.len() > RING_CAP {
        r.lines.pop_front();
    }
    match r.held.as_mut() {
        Some(h) => {
            h.push(rec);
            true
        }
        None => false,
    }
}

/// Start holding scrollback lines back (the panel opened).
pub fn hold() {
    let mut r = ring();
    if r.held.is_none() {
        r.held = Some(Vec::new());
    }
}

/// Stop holding; returns the lines to write to the real scrollback now.
pub fn release() -> Vec<Recorded> {
    ring().held.take().unwrap_or_default()
}

/// The last `n` recorded lines, oldest first.
pub fn recent(n: usize) -> Vec<Recorded> {
    let r = ring();
    r.lines.iter().skip(r.lines.len().saturating_sub(n)).cloned().collect()
}

// ── the panel's view state ───────────────────────────────────────────

/// Which view the panel shows. The Timeline tab reads the agent directory, so
/// it works while the agent runs and again after the archive is reopened
/// (design §5, decision 11). The default is the dispatch brief, the one view
/// that says what this agent was asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    /// The archived `brief.md` dispatch task plus the `plan.json` steps —
    /// the default view.
    Brief,
    /// One entry per provider request: tries, timing, linked tools, plan
    /// estimate vs actual (`super::model_calls`).
    ModelCalls,
    /// The transcript as a dialog: prompts, replies and tool cards (label "dialog").
    Activity,
    /// The post-run timeline: reconciled wall clock, tools, jobs, top spans.
    Timeline,
    /// The same, with the drill-down level expanded (groups → spans).
    TimelineDetail,
}

impl Tab {
    /// `brief → model calls → activity → timeline → timeline (detail) →
    /// brief`: the first `Tab` press opens this agent's per-request
    /// response page, then the original views in their old order.
    fn next(self) -> Self {
        match self {
            Self::Brief => Self::ModelCalls,
            Self::ModelCalls => Self::Activity,
            Self::Activity => Self::Timeline,
            Self::Timeline => Self::TimelineDetail,
            Self::TimelineDetail => Self::Brief,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Brief => "brief",
            Self::Activity => "dialog",
            Self::Timeline => "timeline",
            Self::TimelineDetail => "timeline · detail",
            Self::ModelCalls => "model calls",
        }
    }

    fn detail(self) -> bool {
        self == Self::TimelineDetail
    }
}

/// How often the Timeline tab checks whether its source changed.
const TIMELINE_CHECK: std::time::Duration = std::time::Duration::from_secs(1);

/// Cheap change stamp for a tab: `metadata` only (length, mtime and, for
/// the journal, its identity), never a file read. Each tab stamps only the
/// files it reads, including at most 12 canonical step paths on the brief tab.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TimelineKey {
    journal: Option<(u64, Option<SystemTime>)>,
    transcript: Option<(u64, Option<SystemTime>)>,
    /// The brief tab's own sources; `None` on every other tab.
    brief: Option<(u64, Option<SystemTime>)>,
    /// `plan.json`, read by the brief and model-calls tabs.
    plan: Option<(u64, Option<SystemTime>)>,
    /// File stamps also catch edits to existing submissions.
    steps: Option<[(u64, Option<SystemTime>); crate::agent::brief::PLAN_MAX_STEPS]>,
    /// The brief drops its current-step highlight at terminal state;
    /// model calls also rebuild then, even without a `run_end` event.
    worker_ended: bool,
    tab: Tab,
}

impl TimelineKey {
    fn of(dir: &std::path::Path, transcript: &std::path::Path, tab: Tab, worker_ended: bool) -> Self {
        let stamp = |p: &std::path::Path| std::fs::metadata(p).ok().map(|m| (m.len(), m.modified().ok()));
        let journal = || stamp(&dir.join(crate::agent::worker_timeline::FILE));
        match tab {
            Tab::Brief => Self {
                journal: None,
                transcript: None,
                brief: stamp(&dir.join("brief.md")),
                plan: stamp(&dir.join(crate::agent::brief::PLAN_FILE)),
                steps: {
                    use crate::agent::brief::{step_file, STEPS_DIR};
                    let steps = dir.join(STEPS_DIR);
                    std::fs::symlink_metadata(&steps).ok().filter(|m| m.is_dir()).map(|_| {
                        std::array::from_fn(|i| stamp(&step_file(&steps, i + 1)).unwrap_or((0, None)))
                    })
                },
                worker_ended,
                tab,
            },
            Tab::ModelCalls => Self {
                journal: journal(),
                transcript: stamp(transcript),
                brief: None,
                plan: stamp(&dir.join(crate::agent::brief::PLAN_FILE)),
                steps: None,
                worker_ended,
                tab,
            },
            _ => Self { journal: journal(), transcript: stamp(transcript), brief: None, plan: None, steps: None, worker_ended: false, tab },
        }
    }
}

#[derive(Default)]
struct TimelineLoad {
    /// When the stamp was last checked (gates the next check).
    checked: Option<Instant>,
    /// Stamp the shown lines were built from.
    built: Option<TimelineKey>,
    /// The build in flight and the stamp it is building.
    pending: Option<(TimelineKey, tokio::task::JoinHandle<Vec<CardLine>>)>,
    /// Stamp checks performed (tests).
    stats: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Full rebuilds started (each reads the directory; tests).
    loads: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

pub struct PanelView {
    pub id: String,
    pub label: Option<String>,
    model: Option<String>,
    /// Prompt-cache sample ([`crate::agent::brief::read_cache_sample`]),
    /// re-read on each refresh with the state, never by draw code.
    cache: Option<crate::event::CacheSample>,
    /// (length, mtime) of the final and live cache files when last read.
    cache_seen: Option<[Option<(u64, Option<SystemTime>)>; 2]>,
    transcript: PathBuf,
    /// (length, mtime) of the transcript when last read.
    seen: Option<(u64, Option<SystemTime>)>,
    dir: PathBuf,
    tab: Tab,
    /// Timeline tab loader: change check and background rebuild (finding 8).
    timeline: TimelineLoad,
    lines: Vec<CardLine>,
    /// Pages scrolled up from the bottom; 0 follows the tail.
    pages_up: std::cell::Cell<usize>,
    /// The most pages there are above the tail, as of the last draw.
    max_pages: std::cell::Cell<usize>,
    /// While scrolled up: the row count the view is anchored to, so new
    /// output from the agent does not move it.
    anchor: std::cell::Cell<Option<usize>>,
    pub state: AgentState,
    started: Instant,
    finished: Option<Instant>,
    /// Current watchdog `info` line for this agent (`⊙ a3: waiting 47s for
    /// response headers (try 0)`), pinned above the tab content while it
    /// holds. Set by the TUI each tick; `None` once the condition is gone.
    pub watch_note: Option<String>,
    /// The running tool with its usual duration from the watchdog baseline
    /// (`cargo test · 1m12s / expected ~45s`), pinned above the tab content
    /// while that tool runs. Set by the TUI each tick; `None` without a
    /// baseline or when no tool is running.
    pub tool_expect: Option<String>,
}

impl PanelView {
    pub fn new(entry: &AgentEntry, label: Option<String>) -> Self {
        let mut v = Self {
            id: entry.id.clone(),
            label,
            model: entry.route.short_model().map(super::agents_strip::sanitize),
            cache: None,
            cache_seen: None,
            transcript: entry.dir.join("transcript.jsonl"),
            seen: None,
            dir: entry.dir.clone(),
            tab: Tab::Brief,
            timeline: TimelineLoad::default(),
            lines: Vec::new(),
            pages_up: std::cell::Cell::new(0),
            max_pages: std::cell::Cell::new(usize::MAX),
            anchor: std::cell::Cell::new(None),
            state: entry.state,
            started: entry.started,
            finished: entry.finished,
            watch_note: None,
            tool_expect: None,
        };
        v.refresh(Some(entry));
        v
    }

    /// Pick up the agent's latest state and transcript. The transcript is
    /// re-read only when its size or mtime changed. Returns whether
    /// anything visible changed.
    pub fn refresh(&mut self, entry: Option<&AgentEntry>) -> bool {
        let mut changed = false;
        if let Some(e) = entry {
            changed |= e.state != self.state || e.finished != self.finished;
            self.state = e.state;
            self.finished = e.finished;
            let model = e.route.short_model().map(super::agents_strip::sanitize);
            changed |= model != self.model;
            self.model = model;
        }
        // Metadata only on the tick; the files are read when either changed.
        let stamp = [crate::agent::brief::CACHE_SAMPLE_FILE, crate::agent::brief::CACHE_LIVE_FILE]
            .map(|f| std::fs::metadata(self.dir.join(f)).ok().map(|m| (m.len(), m.modified().ok())));
        if self.cache_seen != Some(stamp) {
            self.cache_seen = Some(stamp);
            let cache = crate::agent::brief::read_cache_sample(&self.dir);
            changed |= cache.map(|c| (c.hits, c.input)) != self.cache.map(|c| (c.hits, c.input));
            self.cache = cache;
        }
        if self.tab != Tab::Activity {
            changed |= self.refresh_timeline(Instant::now());
            return changed;
        }
        let meta = std::fs::metadata(&self.transcript).ok();
        let key = meta.map(|m| (m.len(), m.modified().ok()));
        if key != self.seen {
            self.seen = key;
            let (tail, cut) = read_tail_lines(&self.transcript);
            self.lines = panel_lines(&tail, cut);
            changed = true;
        }
        changed
    }

    /// A non-activity tab on one UI tick (design §2.4 "UI tick: no file
    /// I/O", finding 8). The tab is built from the agent directory (brief,
    /// plan, journal, summary, transcript labels), which can mean reading
    /// up to 20 MiB, so:
    /// - a finished background build is collected (memory only);
    /// - the change stamp — bounded metadata calls, no reads — is
    ///   checked at most once per [`TIMELINE_CHECK`];
    /// - only a changed stamp (or tab) starts a rebuild, on the blocking
    ///   pool, whose lines replace the shown ones when it finishes.
    ///
    /// Outside a Tokio runtime (unit tests, print mode) the build runs inline.
    fn refresh_timeline(&mut self, now: Instant) -> bool {
        let mut changed = false;
        let t = &mut self.timeline;
        if t.pending.as_ref().is_some_and(|(_, h)| h.is_finished()) {
            if let Some((key, handle)) = t.pending.take() {
                if let Some(Ok(lines)) = futures_util::FutureExt::now_or_never(handle) {
                    if key.tab == self.tab {
                        self.lines = lines;
                        t.built = Some(key);
                        changed = true;
                    }
                } else {
                    // A failed build is retried on the next check.
                    t.built = None;
                }
            }
        }
        if t.pending.is_some() || t.checked.is_some_and(|c| now < c + TIMELINE_CHECK) {
            return changed;
        }
        t.checked = Some(now);
        t.stats.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let worker_ended = self.state.is_terminal();
        let key = TimelineKey::of(&self.dir, &self.transcript, self.tab, worker_ended);
        if t.built.as_ref() == Some(&key) {
            return changed;
        }
        let dir = self.dir.clone();
        let tab = self.tab;
        let loads = t.loads.clone();
        let build = move || {
            loads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            match tab {
                Tab::Brief => brief_lines(&dir, worker_ended),
                Tab::ModelCalls => super::model_calls::lines(&dir, worker_ended),
                _ => super::agent_detail::timeline_lines(&dir, tab.detail(), TIMELINE_WIDTH),
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => t.pending = Some((key, handle.spawn_blocking(build))),
            Err(_) => {
                self.lines = build();
                t.built = Some(key);
                changed = true;
            }
        }
        changed
    }

    /// Cycle the panel: brief → model calls → activity → timeline →
    /// timeline (detail) → brief (design §5, decision 11). The first press
    /// opens this agent's per-request response page. Returns the tab now
    /// shown.
    pub fn switch_tab(&mut self) -> Tab {
        self.tab = self.tab.next();
        // Both views are rebuilt from disk on the next `refresh`; a build for
        // the old tab is dropped when it lands.
        self.timeline.checked = None;
        self.timeline.built = None;
        self.seen = None;
        self.pages_up.set(0);
        self.anchor.set(None);
        if self.tab != Tab::Activity {
            let what = match self.tab {
                Tab::Brief => "brief",
                Tab::ModelCalls => "model calls",
                _ => "timeline",
            };
            self.lines = vec![CardLine { kind: LineKind::Dim, text: format!("  loading {what}…") }];
        }
        self.refresh(None);
        self.tab
    }

    /// The tab currently shown.
    pub fn tab(&self) -> Tab {
        self.tab
    }

    /// Scroll by whole pages (positive = up), never past the top.
    pub fn scroll(&mut self, pages: i32) {
        let cur = self.pages_up.get();
        let next = if pages >= 0 {
            cur.saturating_add(pages as usize)
        } else {
            cur.saturating_sub(pages.unsigned_abs() as usize)
        };
        self.pages_up.set(next.min(self.max_pages.get()));
        if self.pages_up.get() == 0 {
            self.anchor.set(None);
        }
    }

    /// Jump to the top of what is shown (`Home`). Before the first draw
    /// the page count is unknown; the draw clamps it.
    pub fn scroll_to_top(&mut self) {
        self.pages_up.set(self.max_pages.get());
        if self.pages_up.get() == 0 {
            self.anchor.set(None);
        }
    }

    /// Back to the live tail (`End`).
    pub fn scroll_to_bottom(&mut self) {
        self.pages_up.set(0);
        self.anchor.set(None);
    }

    pub fn pages_up(&self) -> usize {
        self.pages_up.get()
    }

    /// Whether the clock in the title is still moving.
    pub fn live(&self) -> bool {
        matches!(self.state, AgentState::Queued | AgentState::Running)
    }
}

// ── the dispatch brief tab ───────────────────────────────────────────

/// Task lines rendered from the archived brief (rendering bound).
const BRIEF_MAX_LINES: usize = 200;
/// Characters kept per task/plan line before it is cut with an ellipsis.
const BRIEF_LINE_CHARS: usize = 500;
/// Leading spaces re-added after redaction (which collapses space runs).
const BRIEF_INDENT: usize = 8;

/// One line of brief or plan text: control characters stripped, secrets
/// redacted (same helpers as every other view), indentation kept up to
/// [`BRIEF_INDENT`] columns, length capped at [`BRIEF_LINE_CHARS`].
fn brief_line(raw: &str) -> String {
    let indent = raw.chars().take_while(|c| *c == ' ').count().min(BRIEF_INDENT);
    let body = super::agents_strip::redact(&super::agents_strip::sanitize(raw));
    let mut text = format!("{}{}", " ".repeat(indent), body);
    if text.chars().count() > BRIEF_LINE_CHARS {
        text = text.chars().take(BRIEF_LINE_CHARS).collect();
        text.push('…');
    }
    text
}

/// The default tab for one agent directory: the archived `brief.md`'s
/// dispatch task (the `## Task` body, never the front matter — routing
/// fields, accounts and model stay on disk) plus the `plan.json` steps.
/// Missing archive or missing plan each get their own line; the task is
/// shown either way. File I/O — call off the UI tick.
pub fn brief_lines(dir: &Path, worker_ended: bool) -> Vec<CardLine> {
    use LineKind::*;
    let mut out = Vec::new();
    let l = |kind, text: String| CardLine { kind, text };
    out.push(l(Section, "dispatch brief".into()));

    match super::agent_detail::read_head(&dir.join("brief.md"), super::agent_detail::BRIEF_CAP) {
        None => out.push(l(Dim, "  no archived brief.md for this agent: the dispatch task cannot be shown".into())),
        Some((content, cut)) => match super::agent_detail::task_text(&content) {
            None => out.push(l(Dim, "  the archived brief.md holds no task text".into())),
            Some(task) => {
                out.push(l(Dim, "  task as dispatched (archived brief.md):".into()));
                let all: Vec<&str> = task.lines().collect();
                for raw in all.iter().take(BRIEF_MAX_LINES) {
                    out.push(l(Body, format!("  {}", brief_line(raw))));
                }
                if all.len() > BRIEF_MAX_LINES {
                    out.push(l(Dim, format!("  … {} more line(s) of the task not shown", all.len() - BRIEF_MAX_LINES)));
                }
                if cut {
                    out.push(l(Dim, "  (brief.md was cut at the read cap; its tail is not shown)".into()));
                }
            }
        },
    }

    match crate::agent::brief::load_plan(dir) {
        Some(plan) => {
            let submitted = crate::agent::brief::submitted_steps(dir, plan.steps.len());
            out.push(l(
                Dim,
                format!(
                    "  plan: {}/{} steps submitted · estimated {} request(s) (orchestrator's estimate, not a measurement)",
                    submitted.count_ones(), plan.steps.len(),
                    crate::agent::brief::estimated_calls_label(plan.estimated_calls)
                ),
            ));
            out.push(l(Dim, format!("  progress counts plan steps 1–{}", plan.steps.len())));
            // The current step: the first one not yet submitted.
            let current = (!worker_ended).then(|| (0..plan.steps.len())
                .find(|i| submitted & (1 << i) == 0)).flatten();
            for (g, goal) in plan.goals.iter().enumerate() {
                let members: Vec<usize> = (0..plan.steps.len()).filter(|&i| plan.steps[i].goal == g + 1).collect();
                let done = members.iter().filter(|&&i| submitted & (1 << i) != 0).count();
                out.push(l(Section, format!("  goal {}: {} · {done}/{}", g + 1, brief_line(&goal.goal), members.len())));
                out.push(l(Dim, format!("    acceptance: {}", brief_line(&goal.acceptance))));
                for i in members {
                    let text = brief_line(&plan.steps[i].text);
                    if submitted & (1 << i) != 0 {
                        // One bounded header read per submitted step.
                        let (at, first) = crate::agent::brief::step_preview(dir, i + 1).unwrap_or_default();
                        let at = chrono::DateTime::parse_from_rfc3339(&at)
                            .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string())
                            .unwrap_or_else(|_| "?".into());
                        out.push(l(Body, format!("    ✓ {}. {text} · {at}", i + 1)));
                        if !first.trim().is_empty() {
                            out.push(l(Dim, format!("        {}", brief_line(&first))));
                        }
                    } else if Some(i) == current {
                        out.push(l(Header, format!("    ▶ {}. {text}", i + 1)));
                    } else {
                        out.push(l(Body, format!("    ○ {}. {text}", i + 1)));
                    }
                }
            }
        }
        None => out.push(l(Dim, "  plan: none supplied with this dispatch (the task above is shown as written)".into())),
    }
    out
}

// ── rendering ────────────────────────────────────────────────────────

/// Split `area` into (left, right). The panel gets ~45% of the width.
pub fn split(area: Rect) -> (Rect, Rect) {
    // In u32: `width * 45` overflows u16 above 1456 columns.
    let right_w = (u32::from(area.width) * 45 / 100) as u16;
    let right_w = right_w.max(40).min(area.width.saturating_sub(40));
    let left = Rect { width: area.width - right_w, ..area };
    let right = Rect { x: area.x + left.width, width: right_w, ..area };
    (left, right)
}

/// Wrap `text` to `width` display columns (CJK counts two).
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    let width = width.max(1);
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut w = 0;
    // Whole graphemes: never split a ZWJ emoji or combining sequence.
    for glyph in text.graphemes(true) {
        let cw = glyph.width();
        if w + cw > width && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            w = 0;
        }
        cur.push_str(glyph);
        w += cw;
    }
    out.push(cur);
    out
}

fn style_of(kind: LineKind, state: AgentState) -> Style {
    match kind {
        LineKind::Header => Style::default().fg(Color::Cyan),
        LineKind::Section => Style::default().fg(Color::Indexed(108)),
        LineKind::Body => Style::default(),
        LineKind::Dim => Style::default().fg(Color::DarkGray),
        LineKind::Error => Style::default().fg(match state {
            AgentState::Failed => Color::Red,
            _ => Color::Yellow,
        }),
    }
}

/// The panel's title: id, label, state, elapsed, and that it is read-only.
pub fn title(v: &PanelView, now: Instant) -> String {
    let secs = v.finished.unwrap_or(now).saturating_duration_since(v.started).as_secs();
    let label = v.label.as_deref().map(|l| format!(" {l}")).unwrap_or_default();
    let model = v.model.as_deref().map(|m| format!(" · {}", truncate_to_width(m, 25))).unwrap_or_default();
    let cache = crate::agent::brief::cache_label(v.cache).map(|c| format!(" · {c}")).unwrap_or_default();
    format!(" {}{}{model}{cache} · {} · {} · read-only ", v.id, label, v.state.as_str(), format_elapsed(secs))
}

/// Draw the panel into `area` (border included).
pub fn draw_panel(buf: &mut Buffer, area: Rect, v: &PanelView, now: Instant) {
    let border = match v.state {
        AgentState::Running | AgentState::Queued => Color::Cyan,
        AgentState::Failed => Color::Red,
        AgentState::Completed => Color::Green,
        _ => Color::DarkGray,
    };
    // The inner rect comes from the borders alone (titles live in the
    // border rows and do not change it). The rows and the clamped page
    // count are built first so the bottom hint can name the pages that
    // are really shown: `Home` may just have asked for the top before
    // any draw knew how many pages there are.
    let mut inner = Block::default().borders(Borders::ALL).inner(area);
    // The running tool's expected duration and a current watchdog info
    // finding each take a row at the top, outside the scrolled content, and
    // disappear with their condition. At least one content row is kept.
    let mut pinned: Vec<(Rect, String, Color)> = Vec::new();
    for (text, colour) in [(v.tool_expect.as_deref(), Color::Cyan), (v.watch_note.as_deref(), Color::Gray)] {
        let Some(text) = text.filter(|_| inner.height > 1 && inner.width > 0) else { continue };
        let row = Rect { height: 1, ..inner };
        inner = Rect { y: inner.y + 1, height: inner.height - 1, ..inner };
        pinned.push((row, truncate_to_width(text, row.width as usize), colour));
    }
    let width = inner.width as usize;
    let height = inner.height as usize;
    let mut rows: Vec<Line> = Vec::new();
    let mut top = 0usize;
    let mut bottom = 0usize;
    if width > 0 && height > 0 {
        for l in &v.lines {
            for piece in wrap(&l.text, width) {
                rows.push(Line::from(Span::styled(piece, style_of(l.kind, v.state))));
            }
        }
        if rows.is_empty() {
            rows.push(Line::from(Span::styled(
                "(no activity yet)",
                Style::default().fg(Color::DarkGray),
            )));
        }
        let total = rows.len();
        let anchored_total = v.anchor.get().unwrap_or(total).min(total);
        let max_pages = anchored_total.saturating_sub(height).div_ceil(height);
        v.max_pages.set(max_pages);
        let pages = v.pages_up.get().min(max_pages);
        v.pages_up.set(pages);
        let base = if pages == 0 {
            v.anchor.set(None);
            total
        } else {
            // Anchor on first draw after scrolling up; later output is below.
            let a = anchored_total;
            v.anchor.set(Some(a));
            a
        };
        bottom = base.saturating_sub(pages * height).max(height.min(total));
        top = bottom.saturating_sub(height);
    }
    // The tab name lives here, not in the title: the title is already tight
    // at the narrowest supported width and "read-only" must stay visible. The
    // tab therefore comes first in the hint (it must survive truncation on a
    // narrow panel), then the paging keys — spelled out for Mac keyboards,
    // where PageUp/PageDown are Fn+↑/↓.
    let hint = if v.pages_up() > 0 {
        format!(" Tab: {} · ↑{} page(s) · Shift+↓/PgDn live · Home top · Esc ", v.tab.label(), v.pages_up())
    } else {
        format!(" Tab: {} · PgUp/PgDn (Fn+↑/↓) · Shift+↑/↓ · Home/End · Esc ", v.tab.label())
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border))
        .title(Span::styled(
            truncate_to_width(&title(v, now), area.width.saturating_sub(2) as usize),
            Style::default().fg(border).add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Span::styled(hint, Style::default().fg(Color::DarkGray)));
    block.render(area, buf);
    for (row, text, colour) in pinned {
        Paragraph::new(Line::from(Span::styled(text, Style::default().fg(colour)))).render(row, buf);
    }
    if width > 0 && height > 0 {
        Paragraph::new(rows[top..bottom].to_vec()).render(inner, buf);
    }
}

/// Draw the recent conversation into `area`, bottom-aligned.
pub fn draw_conversation(buf: &mut Buffer, area: Rect) {
    let width = area.width as usize;
    let height = area.height as usize;
    if width == 0 || height == 0 {
        return;
    }
    let mut rows: Vec<Line> = Vec::new();
    for rec in recent(height * 4) {
        // Same wrapping as the real scrollback (graphemes, tabs, wide
        // characters, break at spaces), with the record's row background.
        let line = Line::from(
            rec.spans.iter().map(|(t, st)| Span::styled(t.as_str(), *st)).collect::<Vec<_>>(),
        );
        rows.extend(
            crate::render::layout::wrap_line(&line, width, rec.bg.unwrap_or_default())
                .into_iter()
                .map(|row| Line::from(row.into_iter().map(|(span, _)| span).collect::<Vec<_>>())),
        );
    }
    let top = rows.len().saturating_sub(height);
    let shown = rows[top..].to_vec();
    let pad = height - shown.len();
    let area = Rect { y: area.y + pad as u16, height: shown.len() as u16, ..area };
    Paragraph::new(shown).render(area, buf);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(dir: &std::path::Path, state: AgentState) -> AgentEntry {
        AgentEntry {
            route: Default::default(),
            id: "a1".into(),
            pid: None,
            transcript_start: None,
            state,
            started: Instant::now(),
            finished: None,
            dir: dir.to_path_buf(),
        }
    }

    /// An archived brief written the way dispatch writes it: front matter
    /// carrying routing, account and model, then the task body.
    fn write_brief(dir: &std::path::Path, task: &str) {
        let body = format!(
            "---\nid: a1\nrole: reviewer\nmodel: office/claude-opus-5-5\ntools: read, bash\nstate: running\nstarted: 2026-12-09T17:44:28+08:00\nparent: 20261209-162324-9749ffd6\naccount: office\nroute_source: auto\nroute_reason: Auto: random pick among eligible workers\nroute_policy: Auto\nroute_eligible: 7\n---\n\n# Brief\n\n## Task\n\n{task}\n\n## Role\n\nreviewer\n\n## Tools\n\n- read\n- bash\n\n## Model\n\n(office/claude-opus-5-5)\n\n<!-- nanopi:amendments -->\n"
        );
        std::fs::write(dir.join("brief.md"), body).unwrap();
    }

    #[test]
    fn title_shows_worker_cache_hit_rate() {
        use crate::agent::brief::{CACHE_LIVE_FILE, CACHE_SAMPLE_FILE};
        let dir = tempfile::tempdir().unwrap();
        let mut worker = entry(dir.path(), AgentState::Running);
        let mut v = PanelView::new(&worker, None);
        let now = Instant::now();
        assert!(!title(&v, now).contains("cache"), "{}", title(&v, now));
        std::fs::write(dir.path().join(CACHE_LIVE_FILE), r#"{"hits":0,"input":5086186}"#).unwrap();
        assert!(v.refresh(Some(&worker)), "a new sample is a visible change");
        assert!(title(&v, now).contains(" · cache 0% · running · "), "{}", title(&v, now));
        std::fs::write(dir.path().join(CACHE_SAMPLE_FILE), r#"{"hits":1118848,"input":1175650}"#).unwrap();
        worker.state = AgentState::Completed;
        v.refresh(Some(&worker));
        assert!(title(&v, now).contains(" · cache 95% · "), "{}", title(&v, now));
    }

    /// Cycle tabs until `target` is shown (the panel now opens on `Brief`).
    fn to_tab(v: &mut PanelView, target: Tab) {
        for _ in 0..=5 {
            if v.tab() == target {
                return;
            }
            v.switch_tab();
        }
        panic!("tab {target:?} is not in the cycle");
    }

    fn draw_text(v: &PanelView, area: Rect) -> String {
        let mut buf = Buffer::empty(area);
        draw_panel(&mut buf, area, v, Instant::now());
        text(&buf, area)
    }

    /// A `brief_lines` / `model_calls::lines` result as plain text.
    fn card_text(lines: &[CardLine]) -> String {
        lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n")
    }

    fn text(buf: &Buffer, area: Rect) -> String {
        let mut s = String::new();
        for y in area.y..area.y + area.height {
            for x in area.x..area.x + area.width {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        s
    }

    /// Finding 8: the non-activity tabs do no file I/O on the 120 ms UI tick.
    /// Ticks inside the check interval touch nothing; a check with an
    /// unchanged stamp does not rebuild (no journal/transcript read); only a
    /// changed journal starts a rebuild.
    #[test]
    fn timeline_tab_ticks_do_no_reads_until_the_stamp_changes() {
        use crate::agent::worker_timeline as tl;
        use std::sync::atomic::Ordering::Relaxed;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("transcript.jsonl"), "").unwrap();
        let writer = tl::TimelineWriter::for_dir(dir.path());
        let dispatch = writer.begin_run();
        assert!(writer.flush());

        let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
        let loads = v.timeline.loads.clone();
        let checks = v.timeline.stats.clone();
        assert_eq!(v.tab(), Tab::Brief, "the panel opens on the brief");
        assert_eq!(loads.load(Relaxed), 1, "the brief is built once when opened");
        v.switch_tab(); // → model calls
        assert_eq!(loads.load(Relaxed), 2, "the per-request page is built once");
        v.switch_tab(); // → activity
        assert_eq!(v.tab(), Tab::Activity);
        assert_eq!(loads.load(Relaxed), 2, "the transcript is read directly, not built");
        v.switch_tab(); // → timeline
        assert_eq!(v.tab(), Tab::Timeline);
        assert_eq!(loads.load(Relaxed), 3, "the timeline is built once when opened");
        let checked = checks.load(Relaxed);

        // Many UI ticks inside one check interval: no metadata, no read.
        let t0 = v.timeline.checked.unwrap();
        for i in 1..8 {
            v.refresh_timeline(t0 + std::time::Duration::from_millis(120 * i));
        }
        assert_eq!(checks.load(Relaxed), checked, "no stamp check inside the interval");
        assert_eq!(loads.load(Relaxed), 3, "no rebuild");

        // A check after the interval with the journal unchanged: stamp only.
        v.refresh_timeline(t0 + TIMELINE_CHECK);
        assert_eq!(checks.load(Relaxed), checked + 1);
        assert_eq!(loads.load(Relaxed), 3, "unchanged stamp: nothing is read");

        // The journal grows: the next check rebuilds once.
        writer.end_run(dispatch, tl::Outcome::Ok);
        assert!(writer.flush());
        v.refresh_timeline(t0 + TIMELINE_CHECK * 2);
        assert_eq!(loads.load(Relaxed), 4, "a changed journal rebuilds");
        v.refresh_timeline(t0 + TIMELINE_CHECK * 3);
        assert_eq!(loads.load(Relaxed), 4);
    }

    /// Finding 8 inside a runtime: the rebuild runs on the blocking pool and
    /// its lines are picked up by a later tick.
    #[tokio::test(flavor = "multi_thread")]
    async fn timeline_tab_builds_off_the_ui_thread() {
        use crate::agent::worker_timeline as tl;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("transcript.jsonl"), "").unwrap();
        let writer = tl::TimelineWriter::for_dir(dir.path());
        let d = writer.begin_run();
        writer.end_run(d, tl::Outcome::Ok);
        assert!(writer.flush());
        let mut v = PanelView::new(&entry(dir.path(), AgentState::Completed), None);
        to_tab(&mut v, Tab::Timeline);
        assert_eq!(v.tab(), Tab::Timeline);
        assert!(v.timeline.pending.is_some(), "the build was handed to the blocking pool");
        // Ticks keep coming while the build runs; one of them collects it.
        // Generous budget: the blocking pool is shared with a loaded suite.
        let mut collected = false;
        for _ in 0..1000 {
            if v.refresh(None) {
                collected = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(collected, "the finished build is collected on a tick");
        assert!(v.lines.iter().any(|l| l.text.contains("where the time went")), "{:?}", v.lines.iter().map(|l| &l.text).collect::<Vec<_>>());
    }

    /// Decision 11: every view is a tab of this panel, not a second view.
    /// It opens on the dispatch brief; the first `Tab` is this agent's
    /// per-request page, then the original activity and timeline views, and
    /// the cycle returns to the brief. Each tab reads the agent directory,
    /// so it works for a finished agent whose archive was reopened.
    #[test]
    fn panel_switches_between_the_activity_and_timeline_tabs() {
        use crate::agent::worker_timeline as tl;
        let dir = tempfile::tempdir().unwrap();
        let body: String = (0..3)
            .map(|i| {
                serde_json::json!({"type":"message","id":"m","timestamp":"t","role":"assistant","content":format!("step {i}")})
                    .to_string()
                    + "\n"
            })
            .collect();
        std::fs::write(dir.path().join("transcript.jsonl"), body).unwrap();
        write_brief(dir.path(), "reconcile the timeline fixture");
        std::fs::write(
            dir.path().join("plan.json"),
            r#"{"v":2,"goals":[{"goal":"fixture goal","acceptance":"fixture accepted"}],"steps":[{"text":"write the fixture","goal":1},{"text":"check the tabs","goal":1}]}"#,
        )
        .unwrap();

        // A finished dispatch, written the way the hooks write it.
        let writer = tl::TimelineWriter::for_dir(dir.path());
        let dispatch = writer.begin_run();
        let ids = tl::Ids::new().with_dispatch(dispatch).with_tool_call(1, 1);
        let tool = writer.span(tl::Phase::Tool, ids, Some(tl::ToolKind::Bash));
        std::thread::sleep(std::time::Duration::from_millis(3));
        tool.end(tl::Outcome::Ok, tl::Fields { out_bytes: Some(2048), ..tl::Fields::default() });
        writer.end_run(dispatch, tl::Outcome::Ok);
        assert!(writer.flush());

        let mut v = PanelView::new(&entry(dir.path(), AgentState::Completed), None);
        let area = Rect::new(0, 0, 100, 20);

        // The default view: this agent's dispatch task and plan steps.
        assert_eq!(v.tab(), Tab::Brief);
        let brief = draw_text(&v, area);
        assert!(brief.contains("reconcile the timeline fixture") && brief.contains("1. write the fixture"), "{brief}");
        assert!(brief.contains("Tab: brief"), "{brief}");

        // First Tab: this agent's own per-request response page.
        assert_eq!(v.switch_tab(), Tab::ModelCalls);
        let calls = draw_text(&v, area);
        assert!(calls.contains("model calls") && calls.contains("no provider requests recorded"), "{calls}");
        assert!(calls.contains("Tab: model calls"), "{calls}");
        assert!(!calls.contains("reconcile the timeline fixture"), "the brief is not shown here: {calls}");

        // ... then the original views, in their old order.
        assert_eq!(v.switch_tab(), Tab::Activity);
        let activity = draw_text(&v, area);
        assert!(activity.contains("step 2") && activity.contains("Tab: dialog"), "{activity}");

        assert_eq!(v.switch_tab(), Tab::Timeline);
        let timeline = draw_text(&v, area);
        assert!(timeline.contains("where the time went"), "{timeline}");
        assert!(timeline.contains("reconciled"), "{timeline}");
        assert!(timeline.contains("tools"), "{timeline}");
        assert!(timeline.contains("Tab: timeline"), "{timeline}");
        assert!(!timeline.contains("step 2"), "the transcript is not shown here: {timeline}");

        // The drill-down level lists the tool groups and the longest spans.
        assert_eq!(v.switch_tab(), Tab::TimelineDetail);
        let detail = draw_text(&v, area);
        assert!(detail.contains("longest spans") && detail.contains("bash #1"), "{detail}");

        // ... and the cycle returns to the brief.
        assert_eq!(v.switch_tab(), Tab::Brief);
        assert!(draw_text(&v, area).contains("reconcile the timeline fixture"));
    }

    #[test]
    fn panel_follows_the_transcript_and_says_it_is_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("transcript.jsonl");
        std::fs::write(&t, "").unwrap();
        let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), Some("migrate".into()));
        let area = Rect::new(0, 0, 50, 8);
        // The default view is the brief; this archive holds none, so it says
        // so instead of inventing a task.
        let s = draw_text(&v, area);
        assert!(s.contains("a1 migrate") && s.contains("running") && s.contains("read-only"), "{s}");
        assert!(s.contains("no archived brief.md"), "{s}");
        assert!(s.contains("Tab: brief"), "{s}");

        to_tab(&mut v, Tab::Activity);
        let s = draw_text(&v, area);
        assert!(s.contains("no activity yet"), "{s}");

        // The agent writes more; the next refresh shows the newest lines.
        let mut body = String::new();
        for i in 0..30 {
            body.push_str(&serde_json::json!({"type":"message","id":"m","timestamp":"t","role":"assistant","content":format!("step {i}")}).to_string());
            body.push('\n');
        }
        std::fs::write(&t, body).unwrap();
        assert!(v.refresh(None));
        assert!(!v.refresh(None), "unchanged file is not re-read");
        let mut buf = Buffer::empty(area);
        draw_panel(&mut buf, area, &v, Instant::now());
        let s = text(&buf, area);
        assert!(s.contains("step 29") && !s.contains("step 0 "), "{s}");
        // PgUp shows older lines; PgDn returns to the live tail.
        v.scroll(1);
        let mut buf = Buffer::empty(area);
        draw_panel(&mut buf, area, &v, Instant::now());
        assert!(!text(&buf, area).contains("step 29"));
        v.scroll(-5);
        assert_eq!(v.pages_up(), 0);
    }

    #[test]
    fn held_lines_are_released_once_and_recorded_for_the_left_pane() {
        let _g = crate::test_lock();
        let _ = release();
        assert!(!record(&Line::from("before"), None), "not held: written now");
        hold();
        assert!(record(&Line::from("while open"), None), "held while the panel is open");
        let out = release();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].spans[0].0, "while open");
        assert!(release().is_empty());
        let recent: Vec<String> = recent(2).into_iter().map(|r| r.spans[0].0.clone()).collect();
        assert_eq!(recent, ["before", "while open"]);
    }

    fn write_steps(t: &std::path::Path, n: usize) {
        let mut body = String::new();
        for i in 0..n {
            body.push_str(&serde_json::json!({"type":"message","id":"m","timestamp":"t","role":"assistant","content":format!("step {i}")}).to_string());
            body.push('\n');
        }
        std::fs::write(t, body).unwrap();
    }

    /// PgUp stops at the top of the transcript, and the counter does not
    /// keep growing past it.
    #[test]
    fn scrolling_up_is_capped_at_the_top() {
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("transcript.jsonl");
        // Each reply is two rows (`◂ response` + text): 15 replies, 30 rows.
        write_steps(&t, 15);
        let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
        to_tab(&mut v, Tab::Activity);
        // 8 rows minus 2 borders = 6 visible: 30 rows give 4 pages above the tail.
        let area = Rect::new(0, 0, 50, 8);
        draw_panel(&mut Buffer::empty(area), area, &v, Instant::now());
        v.scroll(50);
        assert_eq!(v.pages_up(), 4);
        let mut buf = Buffer::empty(area);
        draw_panel(&mut buf, area, &v, Instant::now());
        assert!(text(&buf, area).contains("step 0"), "the top is reachable");
        v.scroll(-1);
        assert_eq!(v.pages_up(), 3, "one PgDn moves one page");
    }

    /// While scrolled up, new output from the agent does not move the view.
    #[test]
    fn scrolled_view_stays_put_while_the_agent_writes() {
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("transcript.jsonl");
        write_steps(&t, 30);
        let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
        to_tab(&mut v, Tab::Activity);
        let area = Rect::new(0, 0, 50, 8);
        draw_panel(&mut Buffer::empty(area), area, &v, Instant::now());
        v.scroll(1);
        let mut before = Buffer::empty(area);
        draw_panel(&mut before, area, &v, Instant::now());
        write_steps(&t, 45);
        assert!(v.refresh(None));
        let mut after = Buffer::empty(area);
        draw_panel(&mut after, area, &v, Instant::now());
        let inner = Rect::new(1, 1, 48, 6);
        assert_eq!(text(&before, inner), text(&after, inner));
        // Back at the bottom it follows the tail again.
        v.scroll(-1);
        let mut live = Buffer::empty(area);
        draw_panel(&mut live, area, &v, Instant::now());
        assert!(text(&live, inner).contains("step 44"));
    }

    #[test]
    fn split_does_not_overflow_on_very_wide_terminals() {
        let (l, r) = split(Rect::new(0, 0, 2000, 10));
        assert_eq!(l.width + r.width, 2000);
        assert_eq!(r.width, 900);
    }

    // ── the dispatch brief tab ─────────────────────────────────────────

    /// The default view is the archived task text plus the plan steps, and
    /// never the front matter: routing fields, account, model, role and
    /// tools stay on disk.
    #[test]
    fn default_tab_shows_the_task_and_plan_but_no_routing_fields() {
        let dir = tempfile::tempdir().unwrap();
        write_brief(dir.path(), "Fix the parser\nand add a regression test");
        std::fs::write(
            dir.path().join("plan.json"),
            r#"{"v":2,"goals":[{"goal":"fixture goal","acceptance":"fixture accepted"}],"steps":[{"text":"read the parser","goal":1},{"text":"fix it","goal":1},{"text":"run the tests","goal":1}],"estimated_calls":{"min":5,"max":10}}"#,
        )
        .unwrap();

        let v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
        assert_eq!(v.tab(), Tab::Brief, "the panel opens on the dispatch brief");
        let s = draw_text(&v, Rect::new(0, 0, 90, 30));
        assert!(s.contains("dispatch brief") && s.contains("task as dispatched"), "{s}");
        assert!(s.contains("Fix the parser") && s.contains("and add a regression test"), "{s}");
        assert!(s.contains("1. read the parser") && s.contains("3. run the tests"), "{s}");
        assert!(s.contains("estimated 5–10 request(s)"), "{s}");
        for internal in ["route_reason", "random pick", "route_policy", "office/claude", "reviewer", "read, bash"] {
            assert!(!s.contains(internal), "{internal} leaked into the panel: {s}");
        }
    }

    #[test]
    fn brief_panel_updates_when_a_step_is_submitted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        write_brief(path, "complete the plan");
        std::fs::write(path.join("plan.json"), r#"{"v":2,"goals":[{"goal":"g","acceptance":"a"}],"steps":[{"text":"first","goal":1},{"text":"second","goal":1}]}"#).unwrap();
        let worker = entry(path, AgentState::Running);
        let mut panel = PanelView::new(&worker, None);
        let area = Rect::new(0, 0, 90, 30);
        assert!(draw_text(&panel, area).contains("0/2 steps submitted"));
        std::fs::create_dir(path.join("steps")).unwrap();
        std::fs::write(path.join("steps/02.md"), "submitted second first").unwrap();
        panel.timeline.checked = None;
        assert!(panel.refresh(Some(&worker)));
        let rendered = draw_text(&panel, area);
        assert!(rendered.contains("1/2 steps submitted") && rendered.contains("✓ 2. second") && rendered.contains("▶ 1. first"), "{rendered}");
    }

    /// Steps grouped under their goal with `k/n`, submitted ones ticked
    /// with time and summary line, the first unsubmitted one highlighted.
    #[test]
    fn brief_tab_groups_steps_by_goal_and_highlights_the_current_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        write_brief(path, "two goals");
        std::fs::write(path.join("plan.json"), r#"{"v":2,"goals":[{"goal":"build","acceptance":"compiles"},{"goal":"ship","acceptance":"docs"}],"steps":[{"text":"write code","goal":1},{"text":"write docs","goal":2},{"text":"run tests","goal":1}]}"#).unwrap();
        std::fs::create_dir(path.join("steps")).unwrap();
        std::fs::write(path.join("steps/01.md"), "# Step 1: write code\n\nCompleted: 2026-12-10T06:07:00.000Z\n\n## Summary\n\nparser fixed\nmore detail\n").unwrap();
        let lines = brief_lines(path, false);
        let t = card_text(&lines);
        assert!(t.contains("progress counts plan steps 1–3"), "{t}");
        let g1 = t.find("goal 1: build · 1/2").unwrap();
        let g2 = t.find("goal 2: ship · 0/1").unwrap();
        let s1 = t.find("✓ 1. write code · ").unwrap();
        let s3 = t.find("○ 3. run tests").unwrap();
        let s2 = t.find("▶ 2. write docs").unwrap();
        assert!(g1 < s1 && s1 < s3 && s3 < g2 && g2 < s2, "{t}");
        assert!(t.contains("parser fixed") && !t.contains("more detail"), "{t}");
        let current = lines.iter().find(|l| l.text.contains("▶ 2.")).unwrap();
        assert_eq!(current.kind, LineKind::Header, "the current step is highlighted");
        let header = lines.iter().find(|l| l.text.contains("goal 2: ship")).unwrap();
        assert_eq!(header.kind, LineKind::Section);
        assert!(!card_text(&brief_lines(path, true)).contains('▶'));
        let mut panel = PanelView::new(&entry(path, AgentState::Running), None);
        std::fs::write(path.join("steps/01.md"), "Completed: 2026-12-10T06:08:00.000Z\n\n## Summary\n\nreplacement summary\n").unwrap();
        panel.timeline.checked = None;
        assert!(panel.refresh(None));
        assert!(card_text(&panel.lines).contains("replacement summary"));
    }

    /// Two archives side by side: each panel reads only its own agent's
    /// files, so no task or plan step of one appears in the other.
    #[test]
    fn two_agent_archives_never_mix_in_the_brief_tab() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        write_brief(a.path(), "alpha: migrate the CRM export");
        write_brief(b.path(), "beta: rewrite the billing report");
        std::fs::write(a.path().join("plan.json"), r#"{"v":2,"goals":[{"goal":"fixture goal","acceptance":"fixture accepted"}],"steps":[{"text":"alpha step one","goal":1}]}"#).unwrap();
        std::fs::write(b.path().join("plan.json"), r#"{"v":2,"goals":[{"goal":"fixture goal","acceptance":"fixture accepted"}],"steps":[{"text":"beta step one","goal":1}]}"#).unwrap();

        let mut va = PanelView::new(&entry(a.path(), AgentState::Running), None);
        let vb = PanelView::new(&entry(b.path(), AgentState::Completed), None);
        let area = Rect::new(0, 0, 90, 30);
        let sa = draw_text(&va, area);
        let sb = draw_text(&vb, area);
        assert!(sa.contains("alpha: migrate the CRM export") && sa.contains("alpha step one"), "{sa}");
        assert!(!sa.contains("beta"), "b's archive leaked into a: {sa}");
        assert!(sb.contains("beta: rewrite the billing report") && sb.contains("beta step one"), "{sb}");
        assert!(!sb.contains("alpha"), "a's archive leaked into b: {sb}");

        // Rebuilding one view after the other changed still shows only its
        // own archive's new content.
        write_brief(a.path(), "alpha: migrate the CRM export, take two");
        va.timeline.checked = None;
        assert!(va.refresh(None));
        let sa = draw_text(&va, area);
        assert!(sa.contains("take two") && !sa.contains("beta"), "{sa}");
    }

    /// Old, missing or malformed inputs: the task is still shown, and what
    /// is absent is said out loud rather than invented.
    #[test]
    fn a_missing_or_old_archive_still_reports_the_task() {
        // No brief.md at all: a hint, and no plan either.
        let d1 = tempfile::tempdir().unwrap();
        let t1 = card_text(&brief_lines(d1.path(), false));
        assert!(t1.contains("no archived brief.md"), "{t1}");
        assert!(t1.contains("plan: none supplied"), "{t1}");

        // An old or hand-written brief without front matter and without a
        // `## Task` heading: its whole body is the task.
        let d2 = tempfile::tempdir().unwrap();
        std::fs::write(d2.path().join("brief.md"), "just do the thing\nsecond line\n").unwrap();
        let t2 = card_text(&brief_lines(d2.path(), false));
        assert!(t2.contains("just do the thing") && t2.contains("second line"), "{t2}");

        // A malformed or foreign-shape plan.json is ignored; the task stays.
        let d3 = tempfile::tempdir().unwrap();
        write_brief(d3.path(), "keep showing this task");
        std::fs::write(d3.path().join("plan.json"), "{not json").unwrap();
        let t3 = card_text(&brief_lines(d3.path(), false));
        assert!(t3.contains("keep showing this task") && t3.contains("plan: none supplied"), "{t3}");

        // A valid plan beside a missing brief: steps still shown, task
        // announced as unavailable.
        let d4 = tempfile::tempdir().unwrap();
        std::fs::write(d4.path().join("plan.json"), r#"{"v":2,"goals":[{"goal":"fixture goal","acceptance":"fixture accepted"}],"steps":[{"text":"only a step","goal":1}]}"#).unwrap();
        let t4 = card_text(&brief_lines(d4.path(), false));
        assert!(t4.contains("no archived brief.md") && t4.contains("1. only a step"), "{t4}");

        // A front matter block that never closes has no usable body.
        let d5 = tempfile::tempdir().unwrap();
        std::fs::write(d5.path().join("brief.md"), "---\nid: a1\n").unwrap();
        let t5 = card_text(&brief_lines(d5.path(), false));
        assert!(t5.contains("holds no task text"), "{t5}");
    }

    /// Bounded read and render, control characters stripped, secrets
    /// redacted — whatever the archive happens to contain.
    #[test]
    fn the_brief_tab_is_bounded_cleaned_and_redacted() {
        let dir = tempfile::tempdir().unwrap();
        let mut task = String::from("first line \u{1b}[31mred\u{1b}[0m token sk-live-abcdefghijklmnopqrstuvwxyz0123\n");
        for i in 0..500 {
            task.push_str(&format!("filler line {i} with a longish body of text\n"));
        }
        write_brief(dir.path(), &task);

        let lines = brief_lines(dir.path(), false);
        assert!(lines.len() <= BRIEF_MAX_LINES + 8, "{} rendered lines", lines.len());
        let t = card_text(&lines);
        assert!(t.contains("filler line 0"), "{t}");
        assert!(t.contains("…"), "the tail of a long task is cut: {t}");
        assert!(!t.contains('\u{1b}'), "escape sequences never reach the panel");
        assert!(!t.contains("sk-live-abcdefghijklmnopqrstuvwxyz0123"), "secrets are redacted: {t}");
        for l in &lines {
            assert!(!l.text.chars().any(|c| c.is_control()), "control char in {:?}", l.text);
        }
    }

    /// No journal at all: the per-request page says the samples are missing
    /// and never fills a duration with `0`.
    #[test]
    fn the_per_request_page_reports_missing_samples_without_zeros() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("transcript.jsonl"), "").unwrap();
        let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
        assert_eq!(v.switch_tab(), Tab::ModelCalls, "the first Tab is the per-request page");
        let s = draw_text(&v, Rect::new(0, 0, 100, 24));
        assert!(s.contains("no provider requests recorded"), "{s}");
        assert!(s.contains("ETA: unknown"), "{s}");
        assert!(s.contains("total = whole request"), "{s}");
        assert!(!s.contains("total 0"), "{s}");
        assert!(!s.contains("headers 0ms") && !s.contains("body 0ms"), "{s}");
    }

    /// The bottom hint names every paging key, including the Mac
    /// `Fn+↑/↓` spelling of PageUp/PageDown, and the way back to the live
    /// tail once scrolled up.
    #[test]
    fn the_bottom_hint_names_the_paging_keys() {
        let dir = tempfile::tempdir().unwrap();
        let mut body = String::new();
        for i in 0..30 {
            body.push_str(&serde_json::json!({"type":"message","id":"m","timestamp":"t","role":"assistant","content":format!("step {i}")}).to_string());
            body.push('\n');
        }
        std::fs::write(dir.path().join("transcript.jsonl"), body).unwrap();
        let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
        to_tab(&mut v, Tab::Activity);
        let area = Rect::new(0, 0, 200, 12);
        let s = draw_text(&v, area);
        assert!(s.contains("PgUp/PgDn (Fn+↑/↓)"), "{s}");
        assert!(s.contains("Shift+↑/↓"), "{s}");
        assert!(s.contains("Home/End"), "{s}");

        v.scroll(1);
        let s = draw_text(&v, area);
        assert!(s.contains("page(s)"), "{s}");
        assert!(s.contains("Shift+↓"), "{s}");
        assert!(s.contains("Home top"), "{s}");
        assert!(s.contains("Tab: dialog"), "{s}");
    }

    /// The panel knows the worker reached a terminal state even when its
    /// journal never recorded a `run_end`: the per-request page says
    /// "end not recorded" and never reads as still in flight.
    #[test]
    fn a_finished_worker_without_run_end_does_not_read_as_in_flight() {
        use crate::agent::worker_timeline as tl;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("transcript.jsonl"), "").unwrap();
        let writer = tl::TimelineWriter::for_dir(dir.path());
        let dispatch = writer.begin_run();
        let open = writer.span(tl::Phase::Request, tl::Ids::new().with_dispatch(dispatch).with_request(1, 0), None);
        // The span and the run never close on disk (the writer died before
        // it could record the end); only the registry knows it is over.
        std::mem::forget(open);
        assert!(writer.flush());

        let mut v = PanelView::new(&entry(dir.path(), AgentState::Completed), None);
        assert_eq!(v.switch_tab(), Tab::ModelCalls);
        let s = draw_text(&v, Rect::new(0, 0, 200, 30));
        assert!(!s.contains("in flight"), "{s}");
        assert!(s.contains("end not recorded"), "{s}");
        assert!(s.contains("ETA: unknown (worker already ended"), "{s}");
        assert!(s.contains("never recorded a run_end"), "{s}");
    }

    #[test]
    fn split_and_wrap() {
        let (l, r) = split(Rect::new(0, 0, 120, 40));
        assert_eq!(l.width + r.width, 120);
        assert!(r.width >= 40 && l.width >= 40);
        assert_eq!(wrap("abcdef", 4), ["abcd", "ef"]);
        assert_eq!(wrap("你好世界", 4), ["你好", "世界"]);
        assert_eq!(wrap("a👩\u{200d}💻你", 3), ["a👩\u{200d}💻", "你"]);
    }

    /// A current watchdog info finding is pinned on the panel's first row
    /// and goes away with the condition.
    #[test]
    fn watchdog_info_line_is_pinned_and_disappears() {
        let dir = tempfile::tempdir().unwrap();
        write_brief(dir.path(), "do the thing");
        let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
        let area = Rect::new(0, 0, 70, 10);
        assert!(!draw_text(&v, area).contains("⊙"));
        v.watch_note = Some("⊙ a1: waiting 50s for response headers (try 0)".into());
        let shown = draw_text(&v, area);
        assert!(shown.contains("⊙ a1: waiting 50s for response headers"), "{shown}");
        assert!(shown.contains("dispatch brief"), "the tab content is still shown: {shown}");
        v.watch_note = None;
        assert!(!draw_text(&v, area).contains("⊙"));
    }

    /// The running tool's expected duration is pinned above the content
    /// (and above an info line), and disappears without a baseline.
    #[test]
    fn tool_expect_line_is_pinned_above_the_content() {
        let dir = tempfile::tempdir().unwrap();
        write_brief(dir.path(), "do the thing");
        let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
        let area = Rect::new(0, 0, 70, 10);
        assert!(!draw_text(&v, area).contains("expected"));
        v.tool_expect = Some("cargo test · 1m12s / expected ~45s".into());
        v.watch_note = Some("⊙ a1: waiting 50s for response headers (try 0)".into());
        let shown = draw_text(&v, area);
        let expect_at = shown.find("cargo test · 1m12s / expected ~45s").expect(&shown);
        let note_at = shown.find("⊙ a1: waiting 50s").expect(&shown);
        assert!(expect_at < note_at, "the tool line is first: {shown}");
        assert!(shown.contains("dispatch brief"), "the tab content is still shown: {shown}");
        v.tool_expect = None;
        assert!(!draw_text(&v, area).contains("expected"));
    }
}
