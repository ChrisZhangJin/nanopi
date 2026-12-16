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
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget};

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

static RING: Mutex<Ring> = Mutex::new(Ring {
    lines: std::collections::VecDeque::new(),
    held: None,
});

fn ring() -> std::sync::MutexGuard<'static, Ring> {
    RING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Record a scrollback line. Returns `true` when it must NOT be written
/// to the terminal now (the panel is open; it is held for later).
pub fn record(line: &Line<'_>, bg: Option<Style>) -> bool {
    let rec = Recorded {
        spans: line
            .spans
            .iter()
            .map(|s| (s.content.to_string(), s.style))
            .collect(),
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
    r.lines
        .iter()
        .skip(r.lines.len().saturating_sub(n))
        .cloned()
        .collect()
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
    /// The post-run timeline: reconciled wall clock, tools, jobs, top spans
    /// — one page, with the drill-down detail (batches, counts, failed
    /// tries, span identities) on the same page (todo-0.19.1 item 2).
    Timeline,
}

impl Tab {
    /// Every view of the panel, in cycle order — also the resident tab bar.
    pub const ALL: [Tab; 4] = [
        Self::Brief,
        Self::ModelCalls,
        Self::Activity,
        Self::Timeline,
    ];

    /// `brief → model calls → activity → timeline → brief`: the first `Tab`
    /// press opens this agent's per-request response page, then the
    /// original views in their old order. There is no separate timeline
    /// detail page (todo-0.19.1 item 2): its content lives on `Timeline`.
    fn next(self) -> Self {
        match self {
            Self::Brief => Self::ModelCalls,
            Self::ModelCalls => Self::Activity,
            Self::Activity => Self::Timeline,
            Self::Timeline => Self::Brief,
        }
    }

    /// The reverse of [`Self::next`]: ← (the panel's previous page).
    fn prev(self) -> Self {
        match self {
            Self::Brief => Self::Timeline,
            Self::Timeline => Self::Activity,
            Self::Activity => Self::ModelCalls,
            Self::ModelCalls => Self::Brief,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Brief => "brief",
            Self::Activity => "dialog",
            Self::Timeline => "timeline",
            Self::ModelCalls => "model calls",
        }
    }

    /// The label used by the tab bar when the panel is too narrow for the
    /// full names (no wrapping; the current tab keeps its brackets).
    fn short_label(self) -> &'static str {
        match self {
            Self::Brief => "br",
            Self::Activity => "dlg",
            Self::Timeline => "time",
            Self::ModelCalls => "calls",
        }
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
    fn of(
        dir: &std::path::Path,
        transcript: &std::path::Path,
        tab: Tab,
        worker_ended: bool,
    ) -> Self {
        let stamp = |p: &std::path::Path| {
            std::fs::metadata(p)
                .ok()
                .map(|m| (m.len(), m.modified().ok()))
        };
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
                    std::fs::symlink_metadata(&steps)
                        .ok()
                        .filter(|m| m.is_dir())
                        .map(|_| {
                            std::array::from_fn(|i| {
                                stamp(&step_file(&steps, i + 1)).unwrap_or((0, None))
                            })
                        })
                },
                worker_ended,
                tab,
            },
            Tab::ModelCalls => Self {
                journal: journal(),
                transcript: stamp(transcript),
                brief: stamp(&dir.join("brief.md")),
                plan: stamp(&dir.join(crate::agent::brief::PLAN_FILE)),
                steps: None,
                worker_ended,
                tab,
            },
            _ => Self {
                journal: journal(),
                transcript: stamp(transcript),
                brief: None,
                plan: None,
                steps: None,
                worker_ended: false,
                tab,
            },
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

/// Which side owns the keyboard while the panel is open (design §4.3).
/// Only meaningful with the panel open; closing it resets to `Console`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    /// The input box and conversation (the keys behave as without a panel).
    #[default]
    Console,
    /// The panel: tabs, scrolling, `[` / `]`, Esc closes it.
    Panel,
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
    /// Content rows scrolled up from the bottom; 0 follows the tail.
    up: std::cell::Cell<usize>,
    /// Brief opens at its heading, even if it loads after the first draw.
    at_top: std::cell::Cell<bool>,
    /// The content rows of the last draw: the size of one scroll page.
    /// 0 before the first draw (then a page scrolls a single row).
    rows: std::cell::Cell<usize>,
    /// The most rows there are above the tail, as of the last draw.
    max_up: std::cell::Cell<usize>,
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
            up: std::cell::Cell::new(0),
            at_top: std::cell::Cell::new(true),
            rows: std::cell::Cell::new(0),
            max_up: std::cell::Cell::new(usize::MAX),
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
        let stamp = [
            crate::agent::brief::CACHE_SAMPLE_FILE,
            crate::agent::brief::CACHE_LIVE_FILE,
        ]
        .map(|f| {
            std::fs::metadata(self.dir.join(f))
                .ok()
                .map(|m| (m.len(), m.modified().ok()))
        });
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
                // One timeline page (todo-0.19.1 item 2): the drill-down
                // level is part of it, so the detail never appears twice.
                _ => super::agent_detail::timeline_lines(&dir, true, TIMELINE_WIDTH),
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

    /// Cycle the panel forward: brief → model calls → activity → timeline →
    /// brief (design §5, decision 11; the separate timeline-detail page is
    /// merged into timeline). The first press opens this agent's
    /// per-request response page. Returns the tab now shown.
    pub fn switch_tab(&mut self) -> Tab {
        self.show_tab(self.tab.next())
    }

    /// ← / →: step through the tabs backwards (`delta < 0`) or forwards,
    /// wrapping at either end. Returns the tab now shown.
    pub fn cycle_tab(&mut self, delta: i32) -> Tab {
        let tab = if delta < 0 {
            self.tab.prev()
        } else {
            self.tab.next()
        };
        self.show_tab(tab)
    }

    /// Show `tab` (Brief starts at its heading; others at the tail).
    /// Content is reloaded on the next `refresh`. Used by `switch_tab`,
    /// `cycle_tab` and when the panel moves to another agent while
    /// keeping the tab (design §4.12).
    pub fn show_tab(&mut self, tab: Tab) -> Tab {
        self.tab = tab;
        // Both views are rebuilt from disk on the next `refresh`; a build for
        // the old tab is dropped when it lands.
        self.timeline.checked = None;
        self.timeline.built = None;
        self.seen = None;
        self.scroll_to_bottom();
        self.at_top.set(tab == Tab::Brief);
        if self.tab != Tab::Activity {
            let what = match self.tab {
                Tab::Brief => "brief",
                Tab::ModelCalls => "model calls",
                _ => "timeline",
            };
            self.lines = vec![CardLine {
                kind: LineKind::Dim,
                text: format!("  loading {what}…"),
            }];
        }
        self.refresh(None);
        self.tab
    }

    /// The tab currently shown.
    pub fn tab(&self) -> Tab {
        self.tab
    }

    /// Scroll by whole pages (positive = up). A page is the content
    /// height of the last draw (one row before the first draw).
    pub fn scroll(&mut self, pages: i32) {
        let step = self.rows.get().max(1) as i64;
        let rows = (pages as i64).saturating_mul(step);
        let rows = rows.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        self.scroll_rows(rows);
    }

    /// Scroll by single content rows (positive = up), never past the top.
    pub fn scroll_rows(&mut self, rows: i32) {
        if self.at_top.get() {
            if rows >= 0 {
                return;
            }
            self.at_top.set(false);
        }
        let cur = self.up.get();
        let next = if rows >= 0 {
            cur.saturating_add(rows as usize)
        } else {
            cur.saturating_sub(rows.unsigned_abs() as usize)
        };
        self.up.set(next.min(self.max_up.get()));
        if self.up.get() == 0 {
            self.anchor.set(None);
        }
    }

    /// Jump to the top of what is shown (`Home`). Before the first draw
    /// the page count is unknown; the draw clamps it.
    pub fn scroll_to_top(&mut self) {
        self.at_top.set(true);
    }

    /// Back to the live tail (`End`).
    pub fn scroll_to_bottom(&mut self) {
        self.at_top.set(false);
        self.up.set(0);
        self.anchor.set(None);
    }

    /// Content rows the view is scrolled up, as of the last draw.
    pub fn rows_up(&self) -> usize {
        self.up.get()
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
    let indent = raw
        .chars()
        .take_while(|c| *c == ' ')
        .count()
        .min(BRIEF_INDENT);
    let body = super::agents_strip::redact(&super::agents_strip::sanitize(raw));
    let mut text = format!("{}{}", " ".repeat(indent), body);
    if text.chars().count() > BRIEF_LINE_CHARS {
        text = text.chars().take(BRIEF_LINE_CHARS).collect();
        text.push('…');
    }
    text
}

fn routing_lines(content: Option<&str>) -> Vec<CardLine> {
    use crate::agent::brief::front_matter_get;
    use LineKind::*;
    let field = |key| {
        front_matter_get(content?, key)
            .map(|value| brief_line(value.trim()))
            .filter(|value| !value.trim().is_empty())
    };
    let mut summary = Vec::new();
    for (label, value) in [
        ("account", field("account")),
        ("model", field("model")),
        ("policy", field("route_policy")),
        ("eligible", field("route_eligible")),
    ] {
        if let Some(value) = value {
            summary.push(format!("{label}: {value}"));
        } else if label == "policy" {
            if let Some(source) = field("route_source") {
                summary.push(format!("source: {source}"));
            }
        }
    }
    let reason = field("route_reason");
    let mut out = vec![CardLine {
        kind: Section,
        text: "Routing".into(),
    }];
    if !summary.is_empty() {
        out.push(CardLine {
            kind: Body,
            text: format!("  {}", summary.join(" · ")),
        });
    }
    if let Some(reason) = reason {
        out.push(CardLine {
            kind: Body,
            text: format!("  reason: {reason}"),
        });
    } else if summary.is_empty() {
        out.push(CardLine {
            kind: Dim,
            text: "  not recorded".into(),
        });
    }
    out
}

/// The default tab for one agent directory: the archived `brief.md`'s
/// allowlisted routing summary and dispatch task plus the `plan.json` steps.
/// Missing archive or missing plan each get their own line; the task is
/// shown either way. File I/O — call off the UI tick.
pub fn brief_lines(dir: &Path, worker_ended: bool) -> Vec<CardLine> {
    use LineKind::*;
    let mut out = Vec::new();
    let l = |kind, text: String| CardLine { kind, text };
    out.push(l(Section, "dispatch brief".into()));

    let brief =
        super::agent_detail::read_head(&dir.join("brief.md"), super::agent_detail::BRIEF_CAP);
    out.extend(routing_lines(
        brief.as_ref().map(|(content, _)| content.as_str()),
    ));
    match brief {
        None => out.push(l(
            Dim,
            "  no archived brief.md for this agent: the dispatch task cannot be shown".into(),
        )),
        Some((content, cut)) => match super::agent_detail::task_text(&content) {
            None => out.push(l(Dim, "  the archived brief.md holds no task text".into())),
            Some(task) => {
                out.push(l(Dim, "  task as dispatched (archived brief.md):".into()));
                let all: Vec<&str> = task.lines().collect();
                for raw in all.iter().take(BRIEF_MAX_LINES) {
                    out.push(l(Body, format!("  {}", brief_line(raw))));
                }
                if all.len() > BRIEF_MAX_LINES {
                    out.push(l(
                        Dim,
                        format!(
                            "  … {} more line(s) of the task not shown",
                            all.len() - BRIEF_MAX_LINES
                        ),
                    ));
                }
                if cut {
                    out.push(l(
                        Dim,
                        "  (brief.md was cut at the read cap; its tail is not shown)".into(),
                    ));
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
            out.push(l(
                Dim,
                format!("  progress counts plan steps 1–{}", plan.steps.len()),
            ));
            // The current step: the first one not yet submitted.
            let current = (!worker_ended)
                .then(|| (0..plan.steps.len()).find(|i| submitted & (1 << i) == 0))
                .flatten();
            for (g, goal) in plan.goals.iter().enumerate() {
                let members: Vec<usize> = (0..plan.steps.len())
                    .filter(|&i| plan.steps[i].goal == g + 1)
                    .collect();
                let done = members
                    .iter()
                    .filter(|&&i| submitted & (1 << i) != 0)
                    .count();
                out.push(l(
                    Section,
                    format!(
                        "  goal {}: {} · {done}/{}",
                        g + 1,
                        brief_line(&goal.goal),
                        members.len()
                    ),
                ));
                out.push(l(
                    Dim,
                    format!("    acceptance: {}", brief_line(&goal.acceptance)),
                ));
                for i in members {
                    let text = brief_line(&plan.steps[i].text);
                    if submitted & (1 << i) != 0 {
                        // One bounded header read per submitted step.
                        let (at, first) =
                            crate::agent::brief::step_preview(dir, i + 1).unwrap_or_default();
                        let at = chrono::DateTime::parse_from_rfc3339(&at)
                            .map(|t| {
                                t.with_timezone(&chrono::Local)
                                    .format("%Y-%m-%d %H:%M:%S")
                                    .to_string()
                            })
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
        None => out.push(l(
            Dim,
            "  plan: none supplied with this dispatch (the task above is shown as written)".into(),
        )),
    }
    out
}

// ── rendering ────────────────────────────────────────────────────────

/// Split `area` into (left, right). The panel gets ~45% of the width.
pub fn split(area: Rect) -> (Rect, Rect) {
    // In u32: `width * 45` overflows u16 above 1456 columns.
    let right_w = (u32::from(area.width) * 45 / 100) as u16;
    let right_w = right_w.max(40).min(area.width.saturating_sub(40));
    let left = Rect {
        width: area.width - right_w,
        ..area
    };
    let right = Rect {
        x: area.x + left.width,
        width: right_w,
        ..area
    };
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
    let secs = v
        .finished
        .unwrap_or(now)
        .saturating_duration_since(v.started)
        .as_secs();
    let label = v
        .label
        .as_deref()
        .map(|l| format!(" {l}"))
        .unwrap_or_default();
    let model = v
        .model
        .as_deref()
        .map(|m| format!(" · {}", truncate_to_width(m, 25)))
        .unwrap_or_default();
    let cache = crate::agent::brief::cache_label(v.cache)
        .map(|c| format!(" · {c}"))
        .unwrap_or_default();
    format!(
        " {}{}{model}{cache} · {} · {} · read-only ",
        v.id,
        label,
        v.state.as_str(),
        format_elapsed(secs)
    )
}

/// What the panel needs to know besides its agent: who has the keyboard,
/// what the focus-switch key is called right now (the live binding's
/// `Display`, never a literal) and where this agent sits among all of them.
#[derive(Debug, Clone)]
pub struct PanelCtx {
    pub focus: Focus,
    pub focus_key: String,
    /// `(1-based position, total)` in the agent order; `None` when unknown.
    pub pos: Option<(usize, usize)>,
}

impl PanelCtx {
    pub fn new(focus: Focus, focus_key: impl Into<String>, pos: Option<(usize, usize)>) -> Self {
        Self {
            focus,
            focus_key: focus_key.into(),
            pos,
        }
    }
}

/// The marker at the right end of the title row while the panel has the
/// keyboard. Text, not just colour, so it shows on a monochrome terminal.
pub const FOCUS_MARK: &str = " ● focus ";

/// [`title`], wrapped as `◀ … 2/4 ▶` when several agents can be paged
/// through with `[` / `]` (design §4.12).
pub fn panel_title(v: &PanelView, now: Instant, pos: Option<(usize, usize)>) -> String {
    let t = title(v, now);
    match pos {
        Some((i, n)) if n > 1 => format!(" ◀{}· {i}/{n} ▶ ", t.trim_end()),
        _ => t,
    }
}

/// Draw the panel into `area` (border included).
pub fn draw_panel(buf: &mut Buffer, area: Rect, v: &PanelView, now: Instant, ctx: &PanelCtx) {
    let focused = ctx.focus == Focus::Panel;
    let border = if !focused {
        Color::DarkGray
    } else {
        match v.state {
            AgentState::Running | AgentState::Queued => Color::Cyan,
            AgentState::Failed => Color::Red,
            AgentState::Completed => Color::Green,
            _ => Color::DarkGray,
        }
    };
    // The inner rect comes from the borders alone (titles live in the
    // border rows and do not change it). The rows and the clamped row
    // count are built first so the bottom hint can name the rows that
    // are really shown: `Home` may just have asked for the top before
    // any draw knew how many rows there are.
    let mut inner = Block::default().borders(Borders::ALL).inner(area);
    // The resident tab bar takes the topmost content row: all four views
    // are named there with the current one highlighted, on every panel.
    // A 3-row panel (one content row) keeps the bar and shows no content.
    let tab_row = if inner.height > 0 {
        let row = Rect { height: 1, ..inner };
        inner = Rect {
            y: inner.y + 1,
            height: inner.height - 1,
            ..inner
        };
        Some(row)
    } else {
        None
    };
    // The running tool's expected duration and a current watchdog info
    // finding each take a row at the top, outside the scrolled content, and
    // disappear with their condition. At least one content row is kept.
    let mut pinned: Vec<(Rect, String, Color)> = Vec::new();
    for (text, colour) in [
        (v.tool_expect.as_deref(), Color::Cyan),
        (v.watch_note.as_deref(), Color::Gray),
    ] {
        let Some(text) = text.filter(|_| inner.height > 1 && inner.width > 0) else {
            continue;
        };
        let row = Rect { height: 1, ..inner };
        inner = Rect {
            y: inner.y + 1,
            height: inner.height - 1,
            ..inner
        };
        pinned.push((row, truncate_to_width(text, row.width as usize), colour));
    }
    let width = inner.width as usize;
    let height = inner.height as usize;
    // The page size for `scroll`: the content rows of this draw.
    v.rows.set(height);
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
        let max_up = anchored_total.saturating_sub(height);
        v.max_up.set(max_up);
        let up = if v.at_top.get() {
            max_up
        } else {
            v.up.get().min(max_up)
        };
        v.up.set(up);
        let base = if up == 0 {
            v.anchor.set(None);
            total
        } else {
            // Anchor on first draw after scrolling up; later output is below.
            let a = anchored_total;
            v.anchor.set(Some(a));
            a
        };
        bottom = base.saturating_sub(up).max(height.min(total));
        top = bottom.saturating_sub(height);
    }
    // The tab name lives here as well as in the tab bar: the title is
    // already tight at the narrowest supported width and "read-only" must
    // stay visible, so the tab stays first in the hint (it must survive
    // truncation on a narrow panel). The arrow navigation of the bar is
    // spelled out next, then the paging keys — for Mac keyboards, where
    // PageUp/PageDown are Fn+↑/↓.
    let key = &ctx.focus_key;
    let hint = if !focused {
        format!(" Tab: {} · {key} focus panel ", v.tab.label())
    } else if v.rows_up() > 0 {
        format!(
            " Tab: {} · ←/→ tab · ↑{} row(s) · Shift+↓/PgDn live · Home top · [ ] agent · {key} console · Esc close ",
            v.tab.label(),
            v.rows_up()
        )
    } else {
        format!(
            " Tab: {} · ←/→ tab · PgUp/PgDn (Fn+↑/↓) · Shift+↑/↓ · Home/End · [ ] agent · {key} console · Esc close ",
            v.tab.label()
        )
    };
    // Double border + `● focus` while focused; plain, dim border otherwise.
    let mark = if focused { FOCUS_MARK } else { "" };
    let title_w = (area.width.saturating_sub(2) as usize).saturating_sub(mark.chars().count());
    let title_style = if focused {
        Style::default().fg(border).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(border)
    };
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(if focused {
            BorderType::Double
        } else {
            BorderType::Plain
        })
        .border_style(Style::default().fg(border))
        .title(Span::styled(
            truncate_to_width(&panel_title(v, now, ctx.pos), title_w),
            title_style,
        ))
        .title_bottom(Span::styled(hint, Style::default().fg(Color::DarkGray)));
    if focused && title_w > 0 {
        block = block.title(
            Line::from(Span::styled(
                mark,
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ))
            .right_aligned(),
        );
    }
    block.render(area, buf);
    if let Some(row) = tab_row {
        Paragraph::new(Line::from(tab_spans(v, row.width as usize))).render(row, buf);
    }
    for (row, text, colour) in pinned {
        Paragraph::new(Line::from(Span::styled(text, Style::default().fg(colour))))
            .render(row, buf);
    }
    if width > 0 && height > 0 {
        Paragraph::new(rows[top..bottom].to_vec()).render(inner, buf);
    }
}

/// The resident tab bar: every view of the panel named on one row, the
/// current one bracketed and bold — brackets as well as colour, so it
/// reads on a monochrome terminal. Narrow panels abbreviate the names,
/// then fall back to the current tab alone; the row never wraps (a
/// `Paragraph` without a wrap config clips instead).
fn tab_spans(v: &PanelView, width: usize) -> Vec<Span<'static>> {
    let build = |short: bool| {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut sep = "";
        for t in Tab::ALL {
            if !sep.is_empty() {
                spans.push(Span::raw(sep));
            }
            let name = if short { t.short_label() } else { t.label() };
            if t == v.tab {
                spans.push(Span::styled(
                    format!("[{name}]"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                spans.push(Span::styled(
                    name.to_string(),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            sep = if short { " " } else { " · " };
        }
        spans
    };
    let measure = |spans: &[Span<'_>]| -> usize {
        spans
            .iter()
            .map(|s| unicode_width::UnicodeWidthStr::width(s.content.as_ref()))
            .sum()
    };
    let full = build(false);
    if measure(&full) <= width {
        return full;
    }
    let short = build(true);
    if measure(&short) <= width {
        return short;
    }
    vec![Span::styled(
        format!("[{}]", v.tab.label()),
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    )]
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
            rec.spans
                .iter()
                .map(|(t, st)| Span::styled(t.as_str(), *st))
                .collect::<Vec<_>>(),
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
    let area = Rect {
        y: area.y + pad as u16,
        height: shown.len() as u16,
        ..area
    };
    Paragraph::new(shown).render(area, buf);
}

#[cfg(test)]
mod tests;
