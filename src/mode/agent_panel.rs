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

use crate::mode::theme::SECTION;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget};

use super::agent_detail::{CardLine, LineKind};
use super::agents_strip::{format_elapsed, truncate_to_width};
use crate::agent_registry::{AgentEntry, AgentState};
use unicode_width::UnicodeWidthStr;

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

// ── scroll state ─────────────────────────────────────────────────────

/// Tail-following scroll of a column of wrapped rows, shared by the right
/// column's views. The interior mutability lets draw code clamp it.
#[derive(Default)]
pub struct Scroll {
    /// Content rows scrolled up from the bottom; 0 follows the tail.
    up: std::cell::Cell<usize>,
    at_top: std::cell::Cell<bool>,
    /// The content rows of the last draw: the size of one scroll page.
    /// 0 before the first draw (then a page scrolls a single row).
    rows: std::cell::Cell<usize>,
    /// The most rows there are above the tail, as of the last draw
    /// (`None` before the first one: unbounded).
    max_up: std::cell::Cell<Option<usize>>,
    /// While scrolled up: the row count the view is anchored to, so new
    /// output does not move it.
    anchor: std::cell::Cell<Option<usize>>,
}

impl Scroll {
    /// Scroll by whole pages (positive = up). A page is the content
    /// height of the last draw (one row before the first draw).
    pub fn page(&self, pages: i32) {
        let step = self.rows.get().max(1) as i64;
        let rows = (pages as i64).saturating_mul(step);
        self.by(rows.clamp(i32::MIN as i64, i32::MAX as i64) as i32);
    }

    /// Scroll by single content rows (positive = up), never past the top.
    pub fn by(&self, rows: i32) {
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
        self.up
            .set(next.min(self.max_up.get().unwrap_or(usize::MAX)));
        if self.up.get() == 0 {
            self.anchor.set(None);
        }
    }

    /// Jump to the top of what is shown (`Home`). Before the first draw
    /// the page count is unknown; the draw clamps it.
    pub fn to_top(&self) {
        self.at_top.set(true);
    }

    /// Back to the live tail (`End`).
    pub fn to_bottom(&self) {
        self.at_top.set(false);
        self.up.set(0);
        self.anchor.set(None);
    }

    /// Content rows the view is scrolled up, as of the last draw.
    pub fn rows_up(&self) -> usize {
        self.up.get()
    }

    /// The `(top, bottom)` rows to show of `total`, in a `height`-row view.
    pub fn window(&self, total: usize, height: usize) -> (usize, usize) {
        self.rows.set(height);
        let anchored_total = self.anchor.get().unwrap_or(total).min(total);
        let max_up = anchored_total.saturating_sub(height);
        self.max_up.set(Some(max_up));
        let up = if self.at_top.get() {
            max_up
        } else {
            self.up.get().min(max_up)
        };
        self.up.set(up);
        let base = if up == 0 {
            self.anchor.set(None);
            total
        } else {
            // Anchor on first draw after scrolling up; later output is below.
            self.anchor.set(Some(anchored_total));
            anchored_total
        };
        let bottom = base.saturating_sub(up).max(height.min(total));
        (bottom.saturating_sub(height), bottom)
    }

    /// Put row `top` of `total` at the top of the view.
    pub fn set_top(&self, top: usize, total: usize, height: usize) {
        let up = total.saturating_sub(height).saturating_sub(top);
        self.at_top.set(false);
        self.up.set(up);
        self.anchor.set((up > 0).then_some(total));
    }
}

// ── the panel's view state ───────────────────────────────────────────

/// Which view the panel shows. Every tab reads the agent directory, so
/// each works while the agent runs and again after the archive is
/// reopened (design §5, decision 11). The default is the workflow log —
/// the one view that says what this agent is doing right now, with its
/// submitted steps and current activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    /// Chronological work log: submitted steps, current phase, correlated
    /// request/tool/reply lines — the default view.
    Workflow,
    /// One row per provider request: clock, elapsed, headers wait, first
    /// usable output, tries and status, with `d` opening the selected
    /// request's drill-down (`super::model_calls`).
    ModelCalls,
    /// The archived `brief.md` dispatch task plus the `plan.json` steps.
    Brief,
    /// The post-run timeline: reconciled wall clock, tools, jobs, top spans
    /// — one page, with the drill-down detail (batches, counts, failed
    /// tries, span identities) on the same page (todo-0.19.1 item 2).
    Timeline,
}

impl Tab {
    /// Every view of the panel, in cycle order — also the resident tab bar.
    pub const ALL: [Tab; 4] = [
        Self::Workflow,
        Self::ModelCalls,
        Self::Brief,
        Self::Timeline,
    ];

    /// `workflow → requests → brief → timeline → workflow`: Tab opens
    /// this agent's work log, then its per-request page, then the
    /// original views. There is no separate timeline detail page
    /// (todo-0.19.1 item 2): its content lives on `Timeline`.
    fn next(self) -> Self {
        match self {
            Self::Workflow => Self::ModelCalls,
            Self::ModelCalls => Self::Brief,
            Self::Brief => Self::Timeline,
            Self::Timeline => Self::Workflow,
        }
    }

    /// The reverse of [`Self::next`]: ← (the panel's previous page).
    fn prev(self) -> Self {
        match self {
            Self::Workflow => Self::Timeline,
            Self::Timeline => Self::Brief,
            Self::Brief => Self::ModelCalls,
            Self::ModelCalls => Self::Workflow,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Workflow => "workflow",
            Self::ModelCalls => "requests",
            Self::Brief => "brief",
            Self::Timeline => "timeline",
        }
    }

    /// The label used by the tab bar when the panel is too narrow for the
    /// full names (no wrapping; the current tab keeps its brackets).
    fn short_label(self) -> &'static str {
        match self {
            Self::Workflow => "work",
            Self::ModelCalls => "req",
            Self::Brief => "br",
            Self::Timeline => "time",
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
    routing: Option<(u64, Option<SystemTime>)>,
    /// `plan.json`, read by the brief and model-calls tabs.
    plan: Option<(u64, Option<SystemTime>)>,
    /// File stamps also catch edits to existing submissions.
    steps: Option<[(u64, Option<SystemTime>); crate::agent::brief::PLAN_MAX_STEPS]>,
    /// The brief drops its current-step highlight at terminal state;
    /// model calls also rebuild then, even without a `run_end` event.
    worker_ended: bool,
    tab: Tab,
    /// Timeline tab only: the drill-down level (`d`, todo-0.19.1 #2);
    /// always `false` on the other tabs, so toggling never rebuilds them.
    detail: bool,
}

impl TimelineKey {
    fn of(
        dir: &std::path::Path,
        transcript: &std::path::Path,
        tab: Tab,
        worker_ended: bool,
        detail: bool,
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
                routing: stamp(&dir.join(crate::agent::brief::ROUTE_META_FILE)),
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
                detail: false,
            },
            Tab::Workflow => Self {
                journal: journal(),
                transcript: stamp(transcript),
                brief: None,
                routing: None,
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
                detail: false,
            },
            Tab::ModelCalls => Self {
                journal: journal(),
                transcript: stamp(transcript),
                brief: stamp(&dir.join("brief.md")),
                routing: None,
                plan: stamp(&dir.join(crate::agent::brief::PLAN_FILE)),
                steps: None,
                worker_ended,
                tab,
                detail: false,
            },
            _ => Self {
                journal: journal(),
                transcript: stamp(transcript),
                brief: None,
                routing: None,
                plan: None,
                steps: None,
                worker_ended: false,
                tab,
                detail: detail && tab == Tab::Timeline,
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
    /// Requests in the last Model Requests build: the `n`/`p` selection
    /// clamps against it without a read (set by the build; tests).
    requests: std::sync::Arc<std::sync::atomic::AtomicU64>,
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
    dir: PathBuf,
    tab: Tab,
    /// Timeline tab: show the drill-down detail (request numbers, batches,
    /// critical spans, counts). Off by default; `d` toggles it.
    timeline_detail: bool,
    /// Model Requests tab: `#` of the selected request; `0` follows the
    /// newest (the default until `n`/`p` picks one).
    selected_request: std::cell::Cell<u32>,
    /// Model Requests tab: show the selected request's drill-down.
    /// Off by default; `d` toggles it.
    request_detail: bool,
    /// Timeline tab loader: change check and background rebuild (finding 8).
    timeline: TimelineLoad,
    lines: Vec<CardLine>,
    /// Brief and Workflow open at their heading, even if the content
    /// loads after the first draw.
    scroll: Scroll,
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
            dir: entry.dir.clone(),
            tab: Tab::Workflow,
            timeline_detail: false,
            selected_request: std::cell::Cell::new(0),
            request_detail: false,
            timeline: TimelineLoad::default(),
            lines: Vec::new(),
            scroll: Scroll::default(),
            state: entry.state,
            started: entry.started,
            finished: entry.finished,
            watch_note: None,
            tool_expect: None,
        };
        v.scroll.to_top();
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
        changed |= self.refresh_timeline(Instant::now());
        changed
    }

    /// A tab on one UI tick (design §2.4 "UI tick: no file I/O",
    /// finding 8). The tab is built from the agent directory (brief,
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
        let detail = self.timeline_detail;
        let key = TimelineKey::of(&self.dir, &self.transcript, self.tab, worker_ended, detail);
        if t.built.as_ref() == Some(&key) {
            return changed;
        }
        let dir = self.dir.clone();
        let tab = self.tab;
        let loads = t.loads.clone();
        let requests_total = t.requests.clone();
        // The workflow header names this agent (panel state, not disk);
        // field-disjoint from `t`'s borrow of `self.timeline`.
        let who = (tab == Tab::Workflow).then(|| {
            self.label
                .as_deref()
                .map(|l| format!("{} {}", super::agents_strip::sanitize(l), self.id))
                .unwrap_or_else(|| self.id.clone())
        });
        let selected = self.request_detail.then(|| self.selected_request.get());
        let build = move || {
            loads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            match tab {
                Tab::Workflow => super::workflow::lines(&dir, worker_ended, who.as_deref()),
                Tab::Brief => brief_lines(&dir, worker_ended),
                Tab::ModelCalls => {
                    let (lines, total) = super::model_calls::load(&dir, worker_ended, selected);
                    requests_total.store(total as u64, std::sync::atomic::Ordering::Relaxed);
                    lines
                }
                // One timeline page (todo-0.19.1 item 2): request numbers,
                // batches, critical spans and counts only on demand (`d`).
                _ => super::agent_detail::timeline_lines(&dir, detail, TIMELINE_WIDTH),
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

    /// Cycle the panel forward: workflow → requests → brief → timeline →
    /// workflow (design §5, decision 11; the separate timeline-detail page
    /// is merged into timeline, the dialog view into the workflow log).
    /// From the default work log the first press opens this agent's
    /// per-request page. Returns the tab now shown.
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

    /// Show `tab` (Brief and Workflow start at their heading; others at
    /// the tail). Content is reloaded on the next `refresh`. Used by
    /// `switch_tab`, `cycle_tab` and when the panel moves to another
    /// agent while keeping the tab (design §4.12).
    pub fn show_tab(&mut self, tab: Tab) -> Tab {
        self.tab = tab;
        // The view is rebuilt from disk on the next `refresh`; a build for
        // the old tab is dropped when it lands.
        self.timeline.checked = None;
        self.timeline.built = None;
        self.scroll_to_bottom();
        if tab == Tab::Brief || tab == Tab::Workflow {
            self.scroll.to_top();
        }
        let what = match self.tab {
            Tab::Brief => "brief",
            Tab::Workflow => "workflow",
            Tab::ModelCalls => "requests",
            Tab::Timeline => "timeline",
        };
        self.lines = vec![CardLine {
            kind: LineKind::Dim,
            text: format!("  loading {what}…"),
        }];
        self.refresh(None);
        self.tab
    }

    /// `d` with the panel focused: on the Timeline tab the drill-down
    /// detail (todo-0.19.1 #2), on the Model Requests tab the selected
    /// request's drill-down; the other tabs keep their content. Returns
    /// whether a detail is now shown.
    pub fn toggle_detail(&mut self) -> bool {
        match self.tab {
            Tab::ModelCalls => {
                self.request_detail = !self.request_detail;
                self.request_detail
            }
            Tab::Timeline => self.toggle_timeline_detail(),
            _ => false,
        }
    }

    /// `n` / `p` on the Model Requests tab: move the selection to the
    /// newer (`delta > 0`) / older request. Selection `0` means "the
    /// newest"; a real number sticks as requests arrive. No-op on another
    /// tab or before any request was built.
    pub fn select_request(&mut self, delta: i32) {
        if self.tab != Tab::ModelCalls {
            return;
        }
        let total = self
            .timeline
            .requests
            .load(std::sync::atomic::Ordering::Relaxed) as u32;
        if total == 0 {
            return;
        }
        let cur = self.selected_request.get();
        let cur = if cur == 0 { total } else { cur.min(total) };
        let next = if delta < 0 {
            cur.max(2) - 1
        } else {
            (cur + 1).min(total)
        };
        self.selected_request.set(next);
    }

    /// `d` with the panel focused: show / hide the Timeline drill-down
    /// detail (todo-0.19.1 #2). Only the Timeline tab reacts; the other
    /// tabs keep their content. Returns whether the detail is now shown.
    pub fn toggle_timeline_detail(&mut self) -> bool {
        if self.tab != Tab::Timeline {
            return self.timeline_detail;
        }
        self.timeline_detail = !self.timeline_detail;
        // Rebuilt now; a build in flight for the old level is detached
        // (dropping its handle) so it can never replace the new lines.
        self.timeline.pending = None;
        self.timeline.checked = None;
        self.timeline.built = None;
        self.refresh(None);
        self.timeline_detail
    }

    /// Whether the Timeline drill-down detail is shown.
    pub fn timeline_detail(&self) -> bool {
        self.timeline_detail
    }

    /// The tab currently shown.
    pub fn tab(&self) -> Tab {
        self.tab
    }

    /// Scroll by whole pages (positive = up).
    pub fn scroll(&mut self, pages: i32) {
        self.scroll.page(pages);
    }

    /// Scroll by single content rows (positive = up), never past the top.
    pub fn scroll_rows(&mut self, rows: i32) {
        self.scroll.by(rows);
    }

    /// Jump to the top of what is shown (`Home`).
    pub fn scroll_to_top(&mut self) {
        self.scroll.to_top();
    }

    /// Back to the live tail (`End`).
    pub fn scroll_to_bottom(&mut self) {
        self.scroll.to_bottom();
    }

    /// Content rows the view is scrolled up, as of the last draw.
    pub fn rows_up(&self) -> usize {
        self.scroll.rows_up()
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
pub(crate) fn brief_line(raw: &str) -> String {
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

/// Why a candidate ranks where it does.
const ROUTE_COLUMNS: [&str; 7] = [
    "#",
    "Candidate",
    "Success",
    "Sample",
    "Gate",
    "Utility",
    "Tag match",
];
/// What went into each utility; rows are matched by `#`.
const COST_COLUMNS: [&str; 6] = [
    "#",
    "Model",
    "Est. cost",
    "Latency 1h/7d",
    "Penalty",
    "Idle (+bonus)",
];

fn routing_lines(dir: &Path, content: Option<&str>) -> Vec<CardLine> {
    use crate::agent::brief::front_matter_get;
    use LineKind::*;
    let field = |key| {
        front_matter_get(content?, key)
            .map(|value| brief_line(value.trim()))
            .filter(|value| !value.trim().is_empty())
    };
    let reason = field("route_reason");
    // Evidence has its own read cap, independent of the task text.
    let path = dir.join(crate::agent::brief::ROUTE_META_FILE);
    let evidence = super::agent_detail::read_head(&path, 4 * 1024 * 1024);
    let (model, account) = (field("model"), field("account"));
    let (policy, source) = (field("route_policy"), field("route_source"));
    let eligible = field("route_eligible");
    let estimate =
        field("route_success").zip(field("route_samples").and_then(|n| n.parse::<u64>().ok()));
    let stats_unavailable = field("route_stats").as_deref() == Some("unavailable");
    let mut out = vec![CardLine {
        kind: Section,
        text: "Routing".into(),
    }];
    let body = |text: String| CardLine { kind: Body, text };
    let dim = |text: &str| CardLine {
        kind: Dim,
        text: text.into(),
    };
    let any_route = [&policy, &source, &eligible, &reason]
        .iter()
        .any(|v| v.is_some())
        || estimate.is_some()
        || evidence.is_some();
    for t in crate::tool::agent::transfer_records(dir) {
        out.push(body(format!("  Transferred: {}", t.summary())));
    }
    if !any_route && model.is_none() && account.is_none() {
        out.push(dim("  not recorded"));
        return out;
    }
    let meta = evidence
        .as_ref()
        .and_then(|(body, cut)| {
            if *cut {
                return None;
            }
            serde_json::from_str::<serde_json::Value>(body).ok()
        })
        .filter(|m| m["chosen"].is_string() && m["candidates"].is_array());
    let retried = field("route_attempt")
        .and_then(|n| n.parse::<u32>().ok())
        .is_some_and(|n| n > 1)
        || source.as_deref() == Some("fallback");
    // Scored archives have their own renderer; the rest below explains the
    // sampling and utility records of earlier versions.
    let scored = meta.as_ref().filter(|m| score_view::is_scored(m));
    // The plain answer leads; the recorded numbers follow.
    let mut explained = false;
    let mut counted = false;
    if let Some(meta) = scored {
        explained = !retried;
        let lead = if retried {
            "Why the first pick (a retry or fallback followed)"
        } else {
            "Why"
        };
        for (i, text) in score_view::decision(meta).into_iter().enumerate() {
            out.push(body(if i == 0 {
                format!("  {lead}: {text}")
            } else {
                format!("  {text}")
            }));
        }
    } else if let Some(decision) = meta.as_ref().and_then(|meta| {
        let eligible = eligible.as_ref().and_then(|n| n.parse().ok());
        routing_decision(meta, policy.as_deref(), eligible)
    }) {
        explained = decision.complete;
        counted = decision.counted;
        let lead = if retried {
            "Why the first pick (a retry or fallback followed)"
        } else {
            "Why"
        };
        for (i, text) in decision.lines.into_iter().enumerate() {
            out.push(body(if i == 0 {
                format!("  {lead}: {text}")
            } else {
                format!("  {text}")
            }));
        }
    }
    // Only fields the archive actually holds; the rest say "not recorded".
    let mut selected = format!(
        "  Selected model: {}",
        model.as_deref().unwrap_or("not recorded")
    );
    if let Some(account) = &account {
        selected.push_str(&format!(" · account: {account}"));
    }
    out.push(body(selected));
    match (&policy, &source) {
        (Some(policy), _) => out.push(body(format!("  Policy: {policy}"))),
        (None, Some(source)) => out.push(body(format!("  Source: {source} (policy not recorded)"))),
        (None, None) => out.push(body("  Policy: not recorded".into())),
    }
    // Not repeated when the explanation already gave the count.
    if let Some(n) = eligible.as_ref().filter(|_| !counted) {
        out.push(body(format!(
            "  Eligible candidates: {n} (qualified models incl. the selected one; not requests)"
        )));
    }
    // A legacy brief can label its recorded estimate, not reconstruct a pair.
    if !retried && evidence.is_none() {
        if let Some((mean, n)) = &estimate {
            if stats_unavailable {
                out.push(body(format!(
                    "  Selected model's success estimate: stats unavailable; prior {mean} used"
                )));
            } else {
                let kind = if *n == 0 { "prior " } else { "" };
                out.push(body(format!(
                    "  Selected model's success estimate: {kind}{mean} (n={n})"
                )));
            }
        }
    }
    match &reason {
        // The explanation above replaces the router's terser wording.
        Some(_) if explained => {}
        Some(reason) => {
            out.push(body(format!("  Router's note (as recorded): {reason}")));
            let lower = reason.to_lowercase();
            if [
                "slower",
                "faster",
                "less reliable",
                "more reliable",
                "cheaper",
                "costlier",
            ]
            .iter()
            .any(|label| lower.contains(label))
            {
                out.push(dim(
                    "  labels such as \"slower\" or \"less reliable\" compare one pair of candidates; none is the sole deciding factor",
                ));
            }
        }
        None => out.push(dim("  Reason: not recorded in this archive")),
    }
    if evidence.is_none() {
        out.push(dim(
            "  Candidate comparison: not recorded in this archive (nothing is inferred)",
        ));
    }
    if let Some(meta) = scored {
        out.extend(score_view::table(meta, retried));
    } else if let Some(meta) = &meta {
        let mut lines = routing_evidence_lines(meta, retried, policy.as_deref());
        // "Selected model" above already names this pick.
        if let (false, Some(chosen), Some(model)) = (retried, meta["chosen"].as_str(), &model) {
            let same = chosen == model
                || account
                    .as_ref()
                    .is_some_and(|a| chosen == format!("{a}/{model}"));
            if same {
                lines.retain(|l| !l.text.starts_with("  Selected: "));
            }
        }
        out.extend(lines);
    } else if evidence.is_some() {
        out.push(dim("  archived routing evidence unreadable"));
    }
    if out
        .iter()
        .any(|l| l.text.contains("(n=") || (l.kind == RouteRow && l.text.contains(" n=")))
    {
        out.extend([
            dim("  How to read the numbers: an estimate is a smoothed success guess from past dispatches, not a measured ratio;"),
            dim("  n = past outcomes it rests on (not retries or tokens); \"prior\" = the default guess used while n is 0."),
        ]);
    }
    out
}

/// Plain-English account of one archived pick; `complete` when the
/// recorded numbers show what decided it.
struct Decision {
    lines: Vec<String>,
    complete: bool,
    /// The lines already give the eligible count.
    counted: bool,
}

/// Explain the pick from the archived policy, flags and rounded numbers.
/// Nothing is re-routed: gate membership is the recorded `close` flag, and
/// anything the record does not show is said to be missing. `None` without
/// a policy this view knows.
fn routing_decision(
    meta: &serde_json::Value,
    policy: Option<&str>,
    eligible: Option<usize>,
) -> Option<Decision> {
    use crate::config::WorkPreference as P;
    use crate::worker_routing::{QUALIFIED_MIN_SUCCESS, RELIABILITY_GROUP_MARGIN as MARGIN};
    use serde_json::Value;
    let policy = policy?;
    let auto = policy == P::Auto.label();
    let high = policy == P::HighQuality.label();
    let economy = policy == P::Economy.label();
    if !(auto || high || economy) {
        return None;
    }
    let rows = meta["candidates"].as_array()?;
    // The gates below only exist in legacy archives; versioned rows leave
    // the recorded router's note to explain the pick.
    if rows.iter().any(|s| !s["score_version"].is_null()) {
        return None;
    }
    let chosen = meta["chosen"].as_str()?;
    let name = |s: &Value| {
        let id = super::agents_strip::sanitize(s["id"].as_str().unwrap_or("—"));
        // Prose uses the short name; the tables below keep the full id.
        let short = id.rsplit('/').next().unwrap_or_default();
        short.strip_prefix("claude-").unwrap_or(short).to_string()
    };
    let partial = || {
        Some(Decision {
            lines: vec!["not fully recorded; the archive lacks what decided this pick.".into()],
            complete: false,
            counted: false,
        })
    };
    let Some(ci) = rows.iter().position(|s| s["id"] == chosen) else {
        return partial();
    };
    let c = &rows[ci];
    let winner = name(c);
    let p = |s: &Value| s["p"].as_f64();
    let utility = |s: &Value| s["utility"].as_f64();
    let explored = |s: &Value| s["sample_kind"] == "exploration";
    let total = meta["scored_count"]
        .as_u64()
        .map_or(rows.len(), |n| n as usize);
    let mut lines = Vec::new();
    if total == 1 && rows.len() == 1 && ci == 0 {
        lines.push(format!("{winner} was the only scored candidate."));
    } else if economy {
        if rows.iter().any(|s| p(s).is_none()) {
            return partial();
        }
        let qualified = |s: &Value| p(s).is_some_and(|v| v >= QUALIFIED_MIN_SUCCESS);
        let value = p(c)?;
        if explored(c) {
            lines.push(format!(
                "{winner} won an exploration turn: Economy sometimes tries another qualified model instead of the best utility."
            ));
        } else if qualified(c) {
            let u = utility(c)?;
            let rivals = rows.iter().skip(ci + 1).filter(|s| qualified(s));
            let mut tied = false;
            for s in rivals {
                let other = utility(s)?;
                if other > u {
                    return partial();
                }
                tied |= other == u;
            }
            let how = if tied {
                "tied for the best"
            } else {
                "had the best"
            };
            lines.push(format!(
                "{winner} qualified (success {value:.3}, at least {QUALIFIED_MIN_SUCCESS:.2}) and {how} utility ({u:.3}) among qualified candidates."
            ));
            if tied {
                lines.push("Ties go to higher success, then model name.".into());
            }
        } else if rows.iter().any(qualified) || rows.iter().skip(ci + 1).any(|s| p(s) > p(c)) {
            return partial();
        } else {
            lines.push(format!(
                "none reached success {QUALIFIED_MIN_SUCCESS:.2}, so the highest, {winner} ({value:.3}), won."
            ));
        }
    } else {
        let complete = rows
            .iter()
            .all(|s| p(s).is_some() && s["close"].is_boolean());
        // Auto's `p` is a per-dispatch draw only when a sample kind says so.
        if !complete || (auto && !c["sample_kind"].is_string()) {
            return partial();
        }
        // A chosen row outside the group means higher ones were skipped.
        let inside = |s: &Value| s["close"] == true;
        let cutoff = rows.iter().filter_map(p).fold(f64::NEG_INFINITY, f64::max) - MARGIN;
        let (noun, value) = if auto {
            ("draw this time", p(c)?)
        } else {
            ("success estimate", p(c)?)
        };
        if inside(c) {
            let random = if explored(c) {
                " (a random exploration draw)"
            } else {
                ""
            };
            lines.push(format!(
                "{winner} won: its {noun}, {value:.3}{random}, cleared the cutoff {cutoff:.3} (best − {MARGIN:.2})."
            ));
        } else {
            lines.push(format!(
                "{winner} was used although its {noun}, {value:.3}, missed the cutoff {cutoff:.3}."
            ));
        }
        if auto {
            lines.push(
                "The cutoff comes from this dispatch's draws, not historical averages.".into(),
            );
        }
        let missed: Vec<String> = rows
            .iter()
            .enumerate()
            .filter(|(i, s)| *i != ci && !inside(s))
            .map(|(_, s)| {
                let random = if auto && explored(s) {
                    " (random exploration draw)"
                } else {
                    ""
                };
                format!("{} {:.3}{random}", name(s), p(s).unwrap_or_default())
            })
            .collect();
        if !missed.is_empty() {
            let more = match missed.len().saturating_sub(3) {
                0 => String::new(),
                n => format!(", +{n} more"),
            };
            let shown = missed[..missed.len().min(3)].join(", ");
            lines.push(format!("Missed it: {shown}{more}."));
        }
        let rivals: Vec<&Value> = rows.iter().skip(ci + 1).filter(|s| inside(s)).collect();
        if inside(c) && !rivals.is_empty() {
            let u = utility(c)?;
            // High Quality puts a tag match ahead of utility.
            let tag = |s: &Value| high && s["preferred"] == true;
            if rivals.iter().any(|s| tag(s) && !tag(c)) {
                return partial();
            }
            if rivals.iter().any(|s| !tag(s) && tag(c)) {
                lines.push("Its tag match ranks it ahead of others that also cleared.".into());
            }
            let peers: Vec<&&Value> = rivals.iter().filter(|s| tag(s) == tag(c)).collect();
            let mut best: Option<(&Value, f64)> = None;
            for s in peers {
                let other = utility(s)?;
                if best.is_none_or(|(_, b)| other > b) {
                    best = Some((s, other));
                }
            }
            if let Some((s, other)) = best {
                let rival = name(s);
                if u > other {
                    lines.push(format!(
                        "Among those that cleared, its utility {u:.3} beat {rival}'s {other:.3}."
                    ));
                } else if u == other && p(c) >= p(s) {
                    let next = if p(c) > p(s) {
                        "the higher number above decided"
                    } else {
                        "the recorded numbers cannot separate them"
                    };
                    lines.push(format!("Utility tied with {rival} at {u:.3}; {next}."));
                } else {
                    return partial();
                }
            }
        }
        if !missed.is_empty() {
            lines.push("Utility only compares candidates within the cutoff.".into());
        }
    }
    if ci > 0 && !explored(c) {
        let above: Vec<String> = rows[..ci].iter().map(name).collect();
        lines.push(format!(
            "Ranked higher but not dispatched (unavailable then): {}.",
            above.join(", ")
        ));
    }
    if meta["stats_unavailable"]
        .as_array()
        .is_some_and(|items| items.iter().any(|item| item == "outcomes"))
    {
        lines.push("Outcome history was unavailable; default priors were used.".into());
    }
    // A ceiling below the task is why a model was never scored. An id that
    // also has a score row, or repeats, is not counted a second time.
    let level = |v: &Value| match v.as_str() {
        Some("easy") => Some((0, "Easy")),
        Some("medium") => Some((1, "Medium")),
        Some("hard") => Some((2, "Hard")),
        _ => None,
    };
    let task = level(&meta["difficulty"]);
    let mut seen: std::collections::HashSet<&str> =
        rows.iter().filter_map(|s| s["id"].as_str()).collect();
    let mut excluded = Vec::new();
    for s in meta["difficulty_excluded"].as_array().into_iter().flatten() {
        let (Some(id), Some((rank, ceiling))) = (s["id"].as_str(), level(&s["max_difficulty"]))
        else {
            continue;
        };
        if task.is_some_and(|(needed, _)| rank >= needed) || !seen.insert(id) {
            continue;
        }
        let needed = task.map_or_else(String::new, |(_, t)| format!(", {t} task"));
        excluded.push(format!("{} excluded ({ceiling} ceiling{needed})", name(s)));
    }
    let known = excluded.len();
    let more = match known.saturating_sub(3) {
        0 => String::new(),
        n => format!(", +{n} more excluded by difficulty"),
    };
    excluded.truncate(3);
    let excluded = format!("{}{more}", excluded.join(", "));
    let unscored = eligible.map_or(0, |n| n.saturating_sub(total.max(rows.len())));
    let mut counted = false;
    if let Some(n) = eligible.filter(|_| unscored > 0 && known <= unscored) {
        counted = true;
        let scored = n - unscored;
        lines.push(match unscored - known {
            _ if known == 0 => format!(
                "{n} were eligible but only {scored} have recorded scores; the rest are unknown here."
            ),
            0 => format!("{n} considered, {scored} scored; {excluded}."),
            rest => format!(
                "{n} considered, {scored} scored; {excluded}; {rest} unscored, reason not recorded."
            ),
        });
    } else if known > 0 {
        // More exclusions than the count leaves room for: the archive does
        // not say which of them it covers, so no sum is claimed.
        lines.push(format!("Not scored: {excluded}."));
    }
    Some(Decision {
        lines,
        complete: true,
        counted,
    })
}

/// The rule that turned the recorded numbers into the recorded order.
/// Only policies nanopi knows are described; the gate itself is the
/// archived `close` flag, never recomputed from rounded numbers.
fn routing_rule(policy: Option<&str>, candidates: &[serde_json::Value]) -> Option<String> {
    use crate::config::WorkPreference as P;
    use crate::worker_routing::{QUALIFIED_MIN_SUCCESS, RELIABILITY_GROUP_MARGIN as MARGIN};
    let policy = policy?;
    if candidates.iter().any(|c| !c["score_version"].is_null()) {
        return None;
    }
    if policy == P::Auto.label() {
        if !candidates.iter().any(|c| c["sample_kind"].is_string()) {
            return Some("  Auto gate: no sample recorded; threshold unknown".into());
        }
        let samples: Option<Vec<f64>> = candidates.iter().map(|c| c["p"].as_f64()).collect();
        let threshold = samples.map_or_else(
            || "threshold not recorded".to_string(),
            |p| {
                let best = p.into_iter().fold(f64::NEG_INFINITY, f64::max);
                format!(
                    "best sample {best:.3}, threshold {:.3} (best − {MARGIN:.2})",
                    best - MARGIN
                )
            },
        );
        Some(format!(
            "  Auto gate: {threshold}; utility ranks candidates inside it, the sample outside"
        ))
    } else if policy == P::HighQuality.label() {
        Some(format!(
            "  High Quality gate: success within {MARGIN:.2} of the best; inside it tag, then utility"
        ))
    } else if policy == P::Economy.label() {
        Some(format!(
            "  Economy: success ≥ {QUALIFIED_MIN_SUCCESS:.2} qualifies; utility ranks the qualified"
        ))
    } else {
        None
    }
}

fn routing_evidence_lines(
    meta: &serde_json::Value,
    retried: bool,
    policy: Option<&str>,
) -> Vec<CardLine> {
    use serde_json::Value;
    use LineKind::*;
    let line = |kind, text| CardLine { kind, text };
    let safe = |value: &Value| {
        value
            .as_str()
            // These fields (chosen id, task tag, candidate id, layer) are
            // generated by nanopi from its own model list, never free text
            // or secrets. sanitize only, for terminal safety; redacting
            // here would mask long model ids (e.g. tencent/deepseek-v4.1-
            // flash-1214) as ***. Task/plan text keeps redact (brief_line).
            .map(|s| super::agents_strip::sanitize(s))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "—".into())
    };
    let unavailable = |kind: &str| {
        meta["stats_unavailable"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item == kind))
    };
    let outcomes_unavailable = unavailable("outcomes");
    let chosen = &meta["chosen"];
    let label = if retried {
        "Initially selected"
    } else {
        "Selected"
    };
    let mut out = vec![line(Body, format!("  {label}: {}", safe(chosen)))];
    let candidates = meta["candidates"].as_array().unwrap();
    let tagged = meta["task_tag"].is_string();
    if tagged {
        out.push(line(
            Body,
            format!("  Task tag: {}", safe(&meta["task_tag"])),
        ));
    }
    if !candidates.is_empty() {
        let heading = match meta["scored_count"].as_u64() {
            Some(n) if n > candidates.len() as u64 => {
                format!("  Candidates ({}/{n} scored shown)", candidates.len())
            }
            _ => "  Candidates".into(),
        };
        out.push(line(Section, heading));
        if let Some(rule) = routing_rule(policy, candidates) {
            out.push(line(Body, rule));
        }
    }
    use crate::config::WorkPreference as P;
    let auto = policy == Some(P::Auto.label());
    let gated = auto || policy == Some(P::HighQuality.label());
    // Two compact rows per candidate, in the archived (policy) order. A
    // field the archive does not carry reads "—".
    let mut costs = Vec::new();
    for (rank, s) in candidates.iter().enumerate() {
        let rank = (rank + 1).to_string();
        let id = safe(&s["id"]);
        let model = id.rsplit('/').next().unwrap_or_default().to_string();
        let candidate = if &s["id"] == chosen {
            format!("{id} [{label}]")
        } else {
            id.clone()
        };
        let success = if outcomes_unavailable {
            s["mean"].as_f64().map_or_else(
                || "stats unavailable".to_string(),
                |mean| format!("stats unavailable (prior {mean:.3})"),
            )
        } else {
            match (s["mean"].as_f64(), s["n"].as_u64()) {
                (Some(mean), Some(n)) if n > 0 => {
                    let layer = match s["layer"].as_str() {
                        Some("account/model/difficulty") => "a/m/d".to_string(),
                        Some("model/difficulty") => "m/d".to_string(),
                        Some("account/model") => "a/m".to_string(),
                        _ => safe(&s["layer"]),
                    };
                    format!("{mean:.3} n={n} {layer}")
                }
                (Some(mean), _) => format!("prior {mean:.3}"),
                _ => "—".to_string(),
            }
        };
        let sample = match (s["p"].as_f64(), s["sample_kind"].as_str()) {
            (Some(p), Some("exploration")) if auto => format!("{p:.3} explore"),
            (Some(p), Some(_)) if auto => format!("{p:.3}"),
            _ => "—".to_string(),
        };
        let gate = match s["close"].as_bool() {
            Some(true) if gated => "in",
            Some(false) if gated => "out",
            _ => "—",
        };
        let utility = s["utility"]
            .as_f64()
            .map_or_else(|| "—".to_string(), |v| format!("{v:.3}"));
        let tag = match (tagged, s["preferred"].as_bool()) {
            (true, Some(true)) => "yes",
            (true, Some(false)) => "no",
            _ => "—",
        };
        out.push(line(
            RouteRow,
            [&rank, &candidate, &success, &sample, gate, &utility, tag].join("\t"),
        ));
        // "unknown" only behind the explicit `cost_known: false` marker;
        // an old archive without the field keeps reading "—".
        let est_cost = s["est_cost"].as_f64().map_or_else(
            || {
                if s["cost_known"].as_bool() == Some(false) {
                    "unknown".to_string()
                } else {
                    "—".to_string()
                }
            },
            |v| format!("${v:.4}"),
        );
        let ms = |v: &Value| v.as_u64().map(|v| format!("{v}ms"));
        let latency = match (ms(&s["latency_1h"]), ms(&s["latency_7d"])) {
            (Some(h), Some(d)) => format!("{h}/{d}"),
            (h, d) => h.or(d).unwrap_or_else(|| "—".into()),
        };
        let penalty = |key: &str| s[key].as_f64();
        let penalty = [
            ("cost", penalty("cost_penalty")),
            ("time", penalty("time_penalty")),
            ("net", penalty("net_penalty")),
            ("load", penalty("pressure")),
        ]
        .into_iter()
        .filter_map(|(name, v)| v.filter(|v| *v > 1e-9).map(|v| format!("{name} {v:.2}")))
        .collect::<Vec<_>>();
        let penalty = if penalty.is_empty() {
            "—".to_string()
        } else {
            penalty.join("+")
        };
        let idle = match (s["idle_ms"].as_u64(), s["idle_bonus"].as_f64()) {
            (Some(ms), Some(bonus)) => format!("{}m (+{bonus:.2})", ms / 60_000),
            (None, Some(bonus)) if bonus > 0.0 => format!("no history (+{bonus:.2})"),
            _ => "—".to_string(),
        };
        costs.push(line(
            RouteCostRow,
            [rank, model, est_cost, latency, penalty, idle].join("\t"),
        ));
    }
    if !costs.is_empty() {
        out.push(line(
            Dim,
            "  # = policy order · data: a/m/d account/model/difficulty, m/d, a/m".into(),
        ));
        out.push(line(Section, "  Cost and latency".into()));
        out.extend(costs);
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
        dir,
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
            if let Some(a) = &plan.assessment {
                let (level, computed) = (plan.difficulty(), a.result.difficulty);
                let raised = if level > computed {
                    format!(" (raised from {})", computed.as_str())
                } else {
                    String::new()
                };
                out.push(l(
                    Section,
                    format!(
                        "  difficulty: {}{raised} · score {} (rubric v{})",
                        level.as_str(),
                        a.result.score,
                        a.rubric
                    ),
                ));
                let yes = a.yes_points();
                let yes = if yes.is_empty() {
                    "none".to_string()
                } else {
                    crate::agent::difficulty::points_label(&yes)
                };
                out.push(l(Dim, format!("    yes: {}", brief_line(&yes))));
                out.push(l(
                    Dim,
                    format!(
                        "    files changed: {} (+{}) · plan steps: {} (+{})",
                        a.given.files_changed,
                        a.result.files_points,
                        plan.steps.len(),
                        a.result.step_points
                    ),
                ));
                out.push(l(Dim, format!("    reason: {}", brief_line(&a.reason))));
            }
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
                    let text = brief_line(&plan.steps[i].action);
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

/// If the columns cannot fit without clipping, draw labelled rows instead.
fn routing_table(
    lines: &[CardLine],
    kind: LineKind,
    columns: &[&str],
    width: usize,
) -> Option<Vec<usize>> {
    use unicode_width::UnicodeWidthStr;
    let mut widths: Vec<usize> = columns.iter().map(|c| c.width()).collect();
    for row in lines.iter().filter(|l| l.kind == kind) {
        for (w, cell) in widths.iter_mut().zip(row.text.split('\t')) {
            *w = (*w).max(cell.width());
        }
    }
    (2 + 3 * (widths.len() - 1) + widths.iter().sum::<usize>() <= width).then_some(widths)
}

fn routing_table_row<'a>(cells: impl Iterator<Item = &'a str>, widths: &[usize]) -> String {
    use unicode_width::UnicodeWidthStr;
    let cells: Vec<_> = cells
        .zip(widths)
        .map(|(cell, w)| format!("{cell}{}", " ".repeat(w.saturating_sub(cell.width()))))
        .collect();
    format!("  {}", cells.join(" │ ").trim_end())
}

fn style_of(kind: LineKind, state: AgentState) -> Style {
    match kind {
        LineKind::Header => Style::default().fg(Color::Cyan),
        LineKind::Section => Style::default().fg(SECTION),
        LineKind::Body | LineKind::RouteRow | LineKind::RouteCostRow | LineKind::ScoreRow => {
            Style::default()
        }
        LineKind::Dim => Style::default().fg(Color::DarkGray),
        LineKind::Error => Style::default().fg(match state {
            AgentState::Failed => Color::Red,
            _ => Color::Yellow,
        }),
    }
}

/// The chip style for a task tag value (design §6.1): black on cyan,
/// bold, with one padding space on each side — ` coding `.
fn tag_chip_style() -> Style {
    Style::default()
        .fg(Color::Black)
        .bg(Color::Cyan)
        .add_modifier(Modifier::BOLD)
}

/// `Tag: <tag>` / `Task tag: <tag>` recognition for the chip. The brief's
/// per-goal line is indented (`   Tag: coding`), routing's is not
/// (`  Task tag: coding`).
fn split_tag_line(text: &str) -> Option<(&str, &str)> {
    let t = text.trim_start();
    let rest = t.strip_prefix("Task tag: ").or(t.strip_prefix("Tag: "))?;
    let tag = rest.trim();
    (!tag.is_empty())
        .then_some(())
        .map(|()| (&text[..text.len() - rest.len()], rest))
}

/// One wrapped panel row as `Line`. A row carrying a task tag — the
/// brief's `   Tag: <tag>` per goal or routing's `  Task tag: <tag>` —
/// splits into prefix and value spans, the value drawn as a coloured
/// chip. When the tag is split across wrapped pieces the chip appears
/// on the piece where the value starts, continuing as plain text if the
/// chip does not fit the rest of that row; a row narrower than the chip
/// keeps the old single-span rendering.
fn tag_chip_line(piece: String, kind: LineKind, state: AgentState, width: usize) -> Line<'static> {
    let base = style_of(kind, state);
    let Some((head, rest)) = split_tag_line(&piece) else {
        return Line::from(Span::styled(piece, base));
    };
    let chip = format!(" {} ", rest.trim());
    if UnicodeWidthStr::width(chip.as_str()) + 1 > width {
        // Too narrow for ` value ` plus the separating space: no chip.
        return Line::from(Span::styled(piece, base));
    }
    Line::from(vec![
        Span::styled(head.to_string(), base),
        Span::styled(chip, tag_chip_style()),
    ])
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
    let mut rows: Vec<Line> = Vec::new();
    let mut top = 0usize;
    let mut bottom = 0usize;
    if height == 0 || width == 0 {
        v.scroll.window(0, height);
    }
    if width > 0 && height > 0 {
        let mut push = |text: &str, kind| {
            for piece in wrap(text, width) {
                rows.push(tag_chip_line(piece, kind, v.state, width));
            }
        };
        let tables = [
            (LineKind::RouteRow, ROUTE_COLUMNS.as_slice()),
            (LineKind::RouteCostRow, COST_COLUMNS.as_slice()),
        ]
        .map(|(kind, columns)| {
            let widths = routing_table(&v.lines, kind, columns, width);
            (kind, columns, widths)
        });
        let mut started = [false; 2];
        // Live durations: the build writes "\u{2}live=<unix ms>" markers; they
        // are substituted here, BEFORE wrapping, so the STX byte never reaches
        // the renderer (see model_calls::render_live). Lines without a marker
        // pass through untouched.
        let live_now = chrono::Utc::now().timestamp_millis() as u64;
        let live: Option<Vec<String>> =
            v.lines.iter().any(|l| l.text.contains('\u{2}')).then(|| {
                v.lines
                    .iter()
                    .map(|l| super::model_calls::render_live(&l.text, live_now))
                    .collect()
            });
        for (i, l) in v.lines.iter().enumerate() {
            let text: &str = live.as_ref().map_or(&l.text, |v| &v[i]);
            if l.kind == LineKind::ScoreRow {
                for row in score_view::draw_row(text, width) {
                    push(&row, l.kind);
                }
                continue;
            }
            let Some(t) = tables.iter().position(|(kind, ..)| *kind == l.kind) else {
                push(text, l.kind);
                continue;
            };
            let (_, columns, widths) = &tables[t];
            if let Some(widths) = widths {
                if !started[t] {
                    push(
                        &routing_table_row(columns.iter().copied(), widths),
                        LineKind::Dim,
                    );
                    started[t] = true;
                }
                push(&routing_table_row(l.text.split('\t'), widths), l.kind);
            } else {
                let mut cells = l.text.split('\t');
                let rank = cells.next().unwrap_or_default();
                let name = cells.next().unwrap_or_default();
                push(&format!("  {rank}. {name}"), LineKind::Section);
                for (label, cell) in columns.iter().skip(2).zip(cells) {
                    // Columns that only some policies or tasks fill stay
                    // hidden when empty; measured columns always show.
                    if !matches!(*label, "Sample" | "Gate" | "Tag match") || cell != "—" {
                        push(&format!("    {label}: {cell}"), l.kind);
                    }
                }
            }
        }
        if rows.is_empty() {
            rows.push(Line::from(Span::styled(
                "(no content yet)",
                Style::default().fg(Color::DarkGray),
            )));
        }
        (top, bottom) = v.scroll.window(rows.len(), height);
    }
    // The tab name lives here as well as in the tab bar: the title is
    // already tight at the narrowest supported width and "read-only" must
    // stay visible, so the tab stays first in the hint (it must survive
    // truncation on a narrow panel). The arrow navigation of the bar is
    // spelled out next, then the paging keys — for Mac keyboards, where
    // PageUp/PageDown are Fn+↑/↓.
    let key = &ctx.focus_key;
    // `d` only acts on the tabs that have a drill-down, so only those
    // name it (and only the requests tab names the `n`/`p` selection).
    let detail = match v.tab {
        Tab::Timeline => {
            if v.timeline_detail {
                "d hide details · "
            } else {
                "d details · "
            }
        }
        Tab::ModelCalls => {
            if v.request_detail {
                "d hide detail · n/p request · "
            } else {
                "d detail · n/p request · "
            }
        }
        _ => "",
    };
    let hint = if !focused {
        format!(" Tab: {} · {key} focus panel ", v.tab.label())
    } else if v.rows_up() > 0 {
        format!(
            " Tab: {} · ←/→ tab · {detail}↑{} row(s) · Shift+↓/PgDn live · Home top · [ ] agent · {key} console · Esc close ",
            v.tab.label(),
            v.rows_up()
        )
    } else {
        format!(
            " Tab: {} · ←/→ tab · {detail}PgUp/PgDn (Fn+↑/↓) · Shift+↑/↓ · Cmd+↑/↓ (needs a terminal that reports it) · Home/End · [ ] agent · {key} console · Esc close ",
            v.tab.label()
        )
    };
    draw_frame(
        buf,
        area,
        focused,
        border,
        &panel_title(v, now, ctx.pos),
        hint,
    );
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

/// The right column's border, title, focus marker and bottom hint.
/// Returns the inner area.
pub fn draw_frame(
    buf: &mut Buffer,
    area: Rect,
    focused: bool,
    border: Color,
    title: &str,
    hint: String,
) -> Rect {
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
        .title(Span::styled(truncate_to_width(title, title_w), title_style))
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
    let inner = block.inner(area);
    block.render(area, buf);
    inner
}

/// The resident tab bar: every view of the panel named on one row, the
/// current one bracketed and bold — brackets as well as colour, so it
/// reads on a monochrome terminal. Narrow panels abbreviate the names,
/// then fall back to the current tab alone; the row never wraps (a
/// `Paragraph` without a wrap config clips instead).
fn tab_spans(v: &PanelView, width: usize) -> Vec<Span<'static>> {
    let names: Vec<_> = Tab::ALL
        .iter()
        .map(|t| (t.label(), t.short_label()))
        .collect();
    let current = Tab::ALL.iter().position(|t| *t == v.tab).unwrap_or(0);
    tab_bar(&names, current, width)
}

/// A tab bar over `(name, short name)` pairs.
pub fn tab_bar(
    names: &[(&'static str, &'static str)],
    current: usize,
    width: usize,
) -> Vec<Span<'static>> {
    let active = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD);
    let build = |short: bool| {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut sep = "";
        for (i, (long, brief)) in names.iter().enumerate() {
            if !sep.is_empty() {
                spans.push(Span::raw(sep));
            }
            let name = if short { brief } else { long };
            if i == current {
                spans.push(Span::styled(format!("[{name}]"), active));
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
    vec![Span::styled(format!("[{}]", names[current].0), active)]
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

mod score_view;

#[cfg(test)]
mod routing_tests;
#[cfg(test)]
mod tests;
