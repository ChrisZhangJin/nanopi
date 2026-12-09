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
//! Nothing here touches the agent: the panel only reads its transcript
//! file (bounded tail, re-read only when the file changes) and the
//! registry's state.

use std::path::PathBuf;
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

/// Narrowest terminal that gets the split; below it the card is printed.
pub const MIN_SPLIT_WIDTH: u16 = 90;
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
/// (design §5, decision 11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    /// The transcript activity (the original panel).
    Activity,
    /// The post-run timeline: reconciled wall clock, tools, jobs, top spans.
    Timeline,
    /// The same, with the drill-down level expanded (groups → spans).
    TimelineDetail,
    /// One entry per provider request: tries, timing, linked tools, plan
    /// estimate vs actual (`super::model_calls`).
    ModelCalls,
}

impl Tab {
    /// `activity → timeline → timeline (detail) → model calls → activity`.
    fn next(self) -> Self {
        match self {
            Self::Activity => Self::Timeline,
            Self::Timeline => Self::TimelineDetail,
            Self::TimelineDetail => Self::ModelCalls,
            Self::ModelCalls => Self::Activity,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Activity => "activity",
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

/// Cheap change stamp for the Timeline tab: `metadata` only (length, mtime
/// and, for the journal, its identity), never a file read.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TimelineKey {
    journal: Option<(u64, Option<SystemTime>)>,
    transcript: Option<(u64, Option<SystemTime>)>,
    tab: Tab,
}

impl TimelineKey {
    fn of(dir: &std::path::Path, transcript: &std::path::Path, tab: Tab) -> Self {
        let stamp = |p: &std::path::Path| std::fs::metadata(p).ok().map(|m| (m.len(), m.modified().ok()));
        Self {
            journal: stamp(&dir.join(crate::agent::worker_timeline::FILE)),
            transcript: stamp(transcript),
            tab,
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
    /// Stamp checks performed (each costs two `metadata` calls; tests).
    stats: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Full rebuilds started (each reads the directory; tests).
    loads: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

pub struct PanelView {
    pub id: String,
    pub label: Option<String>,
    model: Option<String>,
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
}

impl PanelView {
    pub fn new(entry: &AgentEntry, label: Option<String>) -> Self {
        let mut v = Self {
            id: entry.id.clone(),
            label,
            model: entry.route.short_model().map(super::agents_strip::sanitize),
            transcript: entry.dir.join("transcript.jsonl"),
            seen: None,
            dir: entry.dir.clone(),
            tab: Tab::Activity,
            timeline: TimelineLoad::default(),
            lines: Vec::new(),
            pages_up: std::cell::Cell::new(0),
            max_pages: std::cell::Cell::new(usize::MAX),
            anchor: std::cell::Cell::new(None),
            state: entry.state,
            started: entry.started,
            finished: entry.finished,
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

    /// The Timeline tab on one UI tick (design §2.4 "UI tick: no file I/O",
    /// finding 8). The tab is built from the agent directory (journal,
    /// summary, transcript labels), which can mean reading up to 20 MiB, so:
    /// - a finished background build is collected (memory only);
    /// - the journal/transcript stamp — two `metadata` calls, no read — is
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
        let key = TimelineKey::of(&self.dir, &self.transcript, self.tab);
        if t.built.as_ref() == Some(&key) {
            return changed;
        }
        let dir = self.dir.clone();
        let tab = self.tab;
        let loads = t.loads.clone();
        let build = move || {
            loads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            match tab {
                Tab::ModelCalls => super::model_calls::lines(&dir),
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

    /// Cycle the panel between the transcript activity and the timeline
    /// (design §5, decision 11). Returns the tab now shown.
    pub fn switch_tab(&mut self) -> Tab {
        self.tab = self.tab.next();
        // Both views are rebuilt from disk on the next `refresh`; a build for
        // the old tab is dropped when it lands.
        self.timeline.checked = None;
        self.timeline.built = None;
        if self.tab != Tab::Activity {
            let what = if self.tab == Tab::ModelCalls { "model calls" } else { "timeline" };
            self.lines = vec![CardLine { kind: LineKind::Dim, text: format!("  loading {what}…") }];
        }
        self.seen = None;
        self.pages_up.set(0);
        self.anchor.set(None);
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

    pub fn pages_up(&self) -> usize {
        self.pages_up.get()
    }

    /// Whether the clock in the title is still moving.
    pub fn live(&self) -> bool {
        matches!(self.state, AgentState::Queued | AgentState::Running)
    }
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
        LineKind::Dim | LineKind::Path => Style::default().fg(Color::DarkGray),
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
    format!(" {}{}{model} · {} · {} · read-only ", v.id, label, v.state.as_str(), format_elapsed(secs))
}

/// Draw the panel into `area` (border included).
pub fn draw_panel(buf: &mut Buffer, area: Rect, v: &PanelView, now: Instant) {
    let border = match v.state {
        AgentState::Running | AgentState::Queued => Color::Cyan,
        AgentState::Failed => Color::Red,
        AgentState::Completed => Color::Green,
        _ => Color::DarkGray,
    };
    // The tab name lives here, not in the title: the title is already tight at
    // the narrowest supported width and "read-only" must stay visible.
    let hint = if v.pages_up() > 0 {
        format!(" ↑{} page(s) · PgDn back to live · Tab: {} ", v.pages_up(), v.tab.label())
    } else {
        format!(" PgUp/PgDn scroll · Tab: {} · Esc (empty prompt) closes ", v.tab.label())
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border))
        .title(Span::styled(
            truncate_to_width(&title(v, now), area.width.saturating_sub(2) as usize),
            Style::default().fg(border).add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Span::styled(hint, Style::default().fg(Color::DarkGray)));
    let inner = block.inner(area);
    block.render(area, buf);
    let width = inner.width as usize;
    let height = inner.height as usize;
    if width == 0 || height == 0 {
        return;
    }
    let mut rows: Vec<Line> = Vec::new();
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
    let bottom = base.saturating_sub(pages * height).max(height.min(total));
    let top = bottom.saturating_sub(height);
    Paragraph::new(rows[top..bottom].to_vec()).render(inner, buf);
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

    /// Finding 8: the Timeline tab does no file I/O on the 120 ms UI tick.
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
        v.switch_tab();
        let loads = v.timeline.loads.clone();
        let checks = v.timeline.stats.clone();
        assert_eq!(loads.load(Relaxed), 1, "the tab is built once when opened");
        let checked = checks.load(Relaxed);

        // Many UI ticks inside one check interval: no metadata, no read.
        let t0 = v.timeline.checked.unwrap();
        for i in 1..8 {
            v.refresh_timeline(t0 + std::time::Duration::from_millis(120 * i));
        }
        assert_eq!(checks.load(Relaxed), checked, "no stamp check inside the interval");
        assert_eq!(loads.load(Relaxed), 1, "no rebuild");

        // A check after the interval with the journal unchanged: stamp only.
        v.refresh_timeline(t0 + TIMELINE_CHECK);
        assert_eq!(checks.load(Relaxed), checked + 1);
        assert_eq!(loads.load(Relaxed), 1, "unchanged stamp: nothing is read");

        // The journal grows: the next check rebuilds once.
        writer.end_run(dispatch, tl::Outcome::Ok);
        assert!(writer.flush());
        v.refresh_timeline(t0 + TIMELINE_CHECK * 2);
        assert_eq!(loads.load(Relaxed), 2, "a changed journal rebuilds");
        v.refresh_timeline(t0 + TIMELINE_CHECK * 3);
        assert_eq!(loads.load(Relaxed), 2);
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
        v.switch_tab();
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

    /// Decision 11: the timeline is a tab of this panel, not a second view.
    /// It reads the agent directory, so it works for a finished agent whose
    /// archive was reopened, and switching back restores the transcript.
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
        assert_eq!(v.tab(), Tab::Activity);
        let mut buf = Buffer::empty(area);
        draw_panel(&mut buf, area, &v, Instant::now());
        let activity = text(&buf, area);
        assert!(activity.contains("step 2") && activity.contains("Tab: activity"), "{activity}");

        assert_eq!(v.switch_tab(), Tab::Timeline);
        let mut buf = Buffer::empty(area);
        draw_panel(&mut buf, area, &v, Instant::now());
        let timeline = text(&buf, area);
        assert!(timeline.contains("where the time went"), "{timeline}");
        assert!(timeline.contains("reconciled"), "{timeline}");
        assert!(timeline.contains("tools"), "{timeline}");
        assert!(timeline.contains("Tab: timeline"), "{timeline}");
        assert!(!timeline.contains("step 2"), "the transcript is not shown here: {timeline}");

        // The drill-down level lists the tool groups and the longest spans.
        assert_eq!(v.switch_tab(), Tab::TimelineDetail);
        let mut buf = Buffer::empty(area);
        draw_panel(&mut buf, area, &v, Instant::now());
        let detail = text(&buf, area);
        assert!(detail.contains("longest spans") && detail.contains("bash #1"), "{detail}");

        // The model calls tab (no requests in this fixture).
        assert_eq!(v.switch_tab(), Tab::ModelCalls);
        let mut buf = Buffer::empty(area);
        draw_panel(&mut buf, area, &v, Instant::now());
        let calls = text(&buf, area);
        assert!(calls.contains("model calls") && calls.contains("no provider requests recorded"), "{calls}");
        assert!(calls.contains("Tab: model calls"), "{calls}");

        // ... and the cycle returns to the transcript.
        assert_eq!(v.switch_tab(), Tab::Activity);
        let mut buf = Buffer::empty(area);
        draw_panel(&mut buf, area, &v, Instant::now());
        assert!(text(&buf, area).contains("step 2"));
    }

    #[test]
    fn panel_follows_the_transcript_and_says_it_is_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("transcript.jsonl");
        std::fs::write(&t, "").unwrap();
        let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), Some("migrate".into()));
        let area = Rect::new(0, 0, 50, 8);
        let mut buf = Buffer::empty(area);
        draw_panel(&mut buf, area, &v, Instant::now());
        let s = text(&buf, area);
        assert!(s.contains("a1 migrate") && s.contains("running") && s.contains("read-only"), "{s}");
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
        write_steps(&t, 30);
        let mut v = PanelView::new(&entry(dir.path(), AgentState::Running), None);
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

    #[test]
    fn split_and_wrap() {
        let (l, r) = split(Rect::new(0, 0, 120, 40));
        assert_eq!(l.width + r.width, 120);
        assert!(r.width >= 40 && l.width >= 40);
        assert_eq!(wrap("abcdef", 4), ["abcd", "ef"]);
        assert_eq!(wrap("你好世界", 4), ["你好", "世界"]);
        assert_eq!(wrap("a👩\u{200d}💻你", 3), ["a👩\u{200d}💻", "你"]);
    }
}
