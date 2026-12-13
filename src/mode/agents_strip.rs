//! Agents-strip data model and pure renderer (Phase 5, D-02/D-03/D-07/D-08).
//!
//! Isolated from `tui.rs` so it is unit-testable on a bare [`Buffer`] and so
//! the render path is provably IO-free (UI-04): `refresh()` is the only
//! function that touches the filesystem; `draw_agents_strip`,
//! `collapsed_rows` and `strip_height` read only in-memory cached data.
//!
//! Display-only (UI-03): this module has no function that takes
//! `&AgentRegistry` mutably or calls `stop`/`set_state`/`reactivate`.

use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::time::Instant;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};

use crate::agent::brief::front_matter_get;
use crate::agent_registry::{AgentEntry, AgentState};

/// Re-read the transcript tail for a `Running` agent at most this often.
const TRANSCRIPT_THROTTLE_SECS: u64 = 1;
/// Read at most the last 64 KiB of `transcript.jsonl` (T-05-02).
const TRANSCRIPT_TAIL_BYTES: u64 = 64 * 1024;
/// How long an agent that just ended stays on the strip, showing how it
/// ended, before it leaves.
pub const LINGER_SECS: u64 = 30;

/// How an agent ended, for people: `done`, `stopped: hit the turn limit
/// · /agents continue a1 · or raise [agent] max_turns`, `failed: timed
/// out after 10800s · /agents continue a1 · or raise [agent]
/// timeout_secs`. Built from its state and `report.md`
/// (which records the `limit:` that stopped it). Pure.
pub fn outcome_from_report(state: AgentState, report: Option<&str>) -> String {
    let fm = |key: &str| report.and_then(|r| front_matter_get(r, key)).map(|v| sanitize(&v));
    // How to pick it up again, when the report names the agent.
    let resume = fm("id").map(|id| format!(" · /agents continue {id}")).unwrap_or_default();
    match state {
        AgentState::Completed => "done".to_string(),
        AgentState::LimitReached => match fm("limit").as_deref() {
            // The report's `turns` counts differently from `max_turns`,
            // so no number here: it read as the limit itself.
            Some("max_turns") => format!("stopped: hit the turn limit{resume} · or raise [agent] max_turns"),
            Some("token_budget") => format!(
                "stopped: token budget ({} tokens){resume} · set by [agent] token_budget (or account [budget]): raise or remove it",
                fm("tokens").unwrap_or_else(|| "?".into())
            ),
            _ => format!("stopped: hit a limit{resume} · see [agent] in config.toml"),
        },
        AgentState::Failed => {
            // The first line of the report's summary says why.
            let why = report
                .and_then(|r| r.split_once("\n## Summary\n"))
                .and_then(|(_, rest)| rest.lines().map(str::trim).find(|l| !l.is_empty()))
                .map(|l| truncate_to_width(&sanitize(l), 80))
                .unwrap_or_else(|| "see its report".to_string());
            let hint = if why.contains("timed out") { " · or raise [agent] timeout_secs" } else { "" };
            format!("failed: {why}{resume}{hint}")
        }
        AgentState::Stopped => "stopped".to_string(),
        AgentState::Interrupted => "interrupted".to_string(),
        AgentState::Running | AgentState::Queued => state.as_str().to_string(),
    }
}

/// How long the progress bar takes to glide to a newly reported step.
const EASE_MS: f64 = 700.0;
/// Progress bar width in the live strip.
const BAR_W: usize = 12;
/// Keep the last N tool_call entries as the activity log.
const ACTIVITY_LINES: usize = 3;

/// Glyph table (D-03). `Interrupted`/`waiting-for-permission` has no
/// dedicated glyph since the current revision never prompts.
pub fn glyph_for(state: AgentState) -> &'static str {
    match state {
        AgentState::Running => "●",
        AgentState::Queued => "◐",
        AgentState::Completed => "✓",
        AgentState::Failed => "✗",
        AgentState::Stopped => "■",
        AgentState::LimitReached => "⏱",
        AgentState::Interrupted => "?",
    }
}

/// Strip control characters from model-influenced text before it ever
/// reaches layout (T-05-01): escape sequences in brief/report/transcript
/// text must not reach the terminal.
///
/// Uses the same per-character rule as `clean_line`: every control char
/// (C0, C1, DEL) and the invisible format chars that reorder or hide text
/// (bidi overrides/isolates, zero-width chars, BOM) are dropped, and a tab
/// becomes one space. Line/paragraph separators are dropped too, so the
/// result is always one line. Ordinary text, including its spacing, is
/// left untouched.
pub(crate) fn sanitize(s: &str) -> String {
    s.chars()
        .filter_map(|c| match c {
            '\t' => Some(' '),
            '\u{2028}' | '\u{2029}' => None,
            c if unsafe_display_char(c) => None,
            c => Some(c),
        })
        .collect()
}

/// Characters that must never reach the terminal: controls (Cc) and the
/// Cf chars that can visually reorder or hide text (Trojan Source).
fn unsafe_display_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

/// Width-aware truncation (CJK-safe) using display columns, not chars.
pub(crate) fn truncate_to_width(s: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > width {
            break;
        }
        used += w;
        out.push(ch);
    }
    out
}

pub(crate) fn display_width(s: &str) -> usize {
    use unicode_width::UnicodeWidthChar;
    s.chars().map(|c| UnicodeWidthChar::width(c).unwrap_or(0)).sum()
}

/// Format an elapsed [`std::time::Duration`] as "Ns" / "MmSSs" / "HhMMm".
pub(crate) use crate::util::duration::hms as format_elapsed;

/// Cached, display-ready state for one agent. All fields are populated by
/// [`AgentsView::refresh`]; nothing here is read from disk by draw code.
#[derive(Debug, Clone)]
pub struct AgentInfo {
    pub id: String,
    pub state: AgentState,
    pub started: Instant,
    /// Set the first time `state.is_terminal()` becomes true; used for
    /// "most recently finished" ordering.
    pub finished_seen: Option<Instant>,
    pub role: Option<String>,
    pub model: Option<String>,
    pub description: String,
    /// The brief's `name:` (`agent::names`): who the user knows it as.
    pub codename: Option<String>,
    /// How it ended ([`outcome_from_report`]); `None` while live.
    pub outcome: Option<String>,
    pub activity: Vec<String>,
    /// Last [`ACTIVITY_LINES`] completed tool calls, oldest first, with
    /// `true` when the result was not an error.
    pub recent: Vec<(String, bool)>,
    pub turns: Option<String>,
    pub tokens: Option<String>,
    /// Prompt-cache sample: final `cache-sample.json`, else the running
    /// `cache-live.json` ([`crate::agent::brief::read_cache_sample`]).
    pub cache: Option<crate::event::CacheSample>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub report_path: PathBuf,
    pub report_exists: bool,
    pub dir: PathBuf,
    steps: Vec<String>,
    submitted: u16,
    /// Fraction shown when the submitted count last changed, and when.
    ease_from: f64,
    ease_at: Option<Instant>,
    pid: Option<u32>,
    last_activity_read: Option<Instant>,
    transcript_start: Option<u64>,
    pending_tool: Option<PendingTool>,
    /// What the newest live transcript entry says the run is doing.
    phase: Phase,
    /// Provider-failure state for the current attempt (from the worker's event file).
    provider: Option<ProviderState>,
    last_state_for_reread: AgentState,
    /// The attempt's working directory (its transcript `session` line);
    /// tool paths under it are shown relative.
    cwd: Option<String>,
    /// `tool_call` entries counted so far in this attempt, and the byte
    /// offset in the transcript up to which they were counted: each
    /// refresh scans only the newly appended bytes.
    tool_calls: usize,
    calls_scanned: u64,
    /// Live projection of the worker's timeline (design §2.2), refreshed by
    /// the background timeline poll. `None` for legacy workers (no journal),
    /// which keep the `Phase`/`ProviderState` display (T20).
    pub live: Option<crate::agent::worker_timeline::LiveView>,
    /// Current watchdog `info` marker (`⊙ headers_slow 47s`), set by the
    /// TUI from `watchdog::WatchdogState::info_marker` each tick and shown at
    /// the end of the running status. `None` as soon as the condition is gone.
    pub watch_note: Option<String>,
    /// The running tool's usual duration from the watchdog baseline
    /// (`expected ~45s`), set by the TUI each tick from
    /// `watchdog::WatchdogState::expect_hint`. `None` without a baseline.
    pub tool_expect: Option<String>,
}

fn display_model(entry: &AgentEntry) -> Option<String> {
    entry.route.short_model().map(sanitize).filter(|model| !model.trim().is_empty() && model != "(inherit)")
}

fn clip_label(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        text.to_owned()
    } else if width > 0 {
        format!("{}…", truncate_to_width(text, width - 1))
    } else {
        String::new()
    }
}

impl AgentInfo {
    fn attempt_events(&self, _now: Instant) -> Option<ProviderState> {
        // `from_events` restarts at each attempt_start, so only the current
        // attempt's failures can contribute.
        let events = crate::agent::worker_events::tail(&self.dir, 200);
        ProviderState::from_events(&events, crate::provider::health::now())
    }

    fn new(entry: &AgentEntry, now: Instant) -> Self {
        let mut info = AgentInfo {
            id: entry.id.clone(),
            state: entry.state,
            started: entry.started,
            finished_seen: if entry.state.is_terminal() { Some(now) } else { None },
            role: None,
            model: display_model(entry),
            description: String::new(),
            codename: None,
            outcome: None,
            activity: Vec::new(),
            recent: Vec::new(),
            turns: None,
            tokens: None,
            cache: None,
            worktree: None,
            branch: None,
            report_path: entry.dir.join("report.md"),
            report_exists: false,
            dir: entry.dir.clone(),
            steps: Vec::new(),
            submitted: 0,
            ease_from: 0.0,
            ease_at: None,
            pid: entry.pid,
            last_activity_read: None,
            transcript_start: entry.transcript_start,
            pending_tool: None,
            phase: Phase::Starting,
            provider: None,
            last_state_for_reread: entry.state,
            cwd: None,
            tool_calls: 0,
            calls_scanned: 0,
            live: None,
            watch_note: None,
            tool_expect: None,
        };
        info.reread_brief_and_report();
        info
    }

    fn reread_brief_and_report(&mut self) {
        let brief = std::fs::read_to_string(self.dir.join("brief.md")).unwrap_or_default();
        self.steps = crate::agent::brief::load_plan(&self.dir)
            .map(|p| p.step_texts()).unwrap_or_default();
        self.role = front_matter_get(&brief, "role").map(|s| sanitize(&s));
        let label = front_matter_get(&brief, "label")
            .filter(|s| !s.trim().is_empty() && s != "(none)");
        let description = label.unwrap_or_else(|| {
            // Fall back to the first non-empty line of the brief body, then role.
            body_first_line(&brief)
                .unwrap_or_else(|| self.role.clone().unwrap_or_default())
        });
        self.description = sanitize(&description);
        self.codename = front_matter_get(&brief, "name")
            .map(|s| sanitize(&s))
            .filter(|s| !s.trim().is_empty() && s != "(none)");

        self.report_path = self.dir.join("report.md");
        let report = std::fs::read_to_string(&self.report_path).ok();
        self.report_exists = report.is_some();
        self.cache = crate::agent::brief::read_cache_sample(&self.dir);
        self.outcome = self
            .state
            .is_terminal()
            .then(|| outcome_from_report(self.state, report.as_deref()));
        match &report {
            Some(r) => {
                self.turns = front_matter_get(r, "turns");
                self.tokens = front_matter_get(r, "tokens");
                self.worktree = front_matter_get(r, "worktree").map(|s| sanitize(&s));
                self.branch = front_matter_get(r, "branch").map(|s| sanitize(&s));
            }
            None => {
                self.worktree = front_matter_get(&brief, "worktree").map(|s| sanitize(&s));
                self.branch = front_matter_get(&brief, "branch").map(|s| sanitize(&s));
            }
        }
    }

    /// Number of archived plan steps; 0 when this dispatch has no plan.
    pub fn total_steps(&self) -> usize {
        self.steps.len()
    }

    fn steps_done(&self) -> usize {
        self.submitted.count_ones() as usize
    }

    fn reread_submissions(&mut self, now: Instant) {
        let submitted = crate::agent::brief::submitted_steps(&self.dir, self.total_steps());
        if submitted.count_ones() != self.submitted.count_ones() {
            self.ease_from = self.shown_fraction(now).unwrap_or(0.0);
            self.ease_at = Some(now);
        }
        self.submitted = submitted;
    }

    /// The bar's fill at `now`: the reported fraction, eased (cubic out,
    /// [`EASE_MS`]) from where it stood when the last step was reported.
    /// `None` while there is no step count to measure against.
    pub fn shown_fraction(&self, now: Instant) -> Option<f64> {
        let total = self.total_steps();
        if total == 0 {
            return None;
        }
        let target = self.steps_done().min(total) as f64 / total as f64;
        let Some(at) = self.ease_at else {
            return Some(target);
        };
        let t = (now.saturating_duration_since(at).as_millis() as f64 / EASE_MS).min(1.0);
        let e = 1.0 - (1.0 - t).powi(3);
        Some(self.ease_from + (target - self.ease_from) * e)
    }

    /// A planned worker has determinate progress, starting at 0/N.
    pub fn has_progress(&self) -> bool {
        self.total_steps() > 0
    }

    /// Honest busy counts for an agent without a plan: `12 calls · 4m12s`.
    fn busy_counts(&self, now: Instant) -> String {
        format!("{} · {}", self.calls_label(), format_elapsed(elapsed_secs_for(self, now)))
    }

    fn calls_label(&self) -> String {
        let n = self.tool_calls;
        format!("{n} call{}", if n == 1 { "" } else { "s" })
    }

    /// Tool calls made so far in the current attempt.
    pub fn tool_calls(&self) -> usize {
        self.tool_calls
    }

    fn reread_activity(&mut self, now: Instant) {
        let transcript = self.dir.join("transcript.jsonl");
        if self.cwd.is_none() {
            self.cwd = session_cwd(&transcript, self.transcript_start.unwrap_or(0));
        }
        let start = self.transcript_start.unwrap_or(0).max(self.calls_scanned);
        let (added, scanned) = count_tool_calls(&transcript, start);
        self.tool_calls += added;
        self.calls_scanned = scanned;
        let (activity, recent, phase) = tail_activity(
            &transcript, self.transcript_start, self.cwd.as_deref(), now,
        );
        self.activity = activity;
        self.recent = recent;
        self.pending_tool = match &phase { Phase::InFlight(tool) => Some(tool.clone()), _ => None };
        self.phase = phase;
        // Events before the latest attempt_start are discarded by from_events.
        self.provider = self.attempt_events(now);
        self.cache = crate::agent::brief::read_cache_sample(&self.dir);
        self.reread_submissions(now);
        self.last_activity_read = Some(now);
    }
}

/// Body text after the front-matter block: the first non-blank line.
fn body_first_line(brief: &str) -> Option<String> {
    let mut lines = brief.lines();
    let first = lines.next()?;
    if first.trim_end() != "---" {
        // No front matter block; treat whole content as body.
        return brief.lines().map(str::trim).find(|l| !l.is_empty()).map(String::from);
    }
    for line in lines.by_ref() {
        if line.trim_end() == "---" {
            break;
        }
    }
    for line in lines {
        let t = line.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    None
}

/// The complete lines in the last [`TRANSCRIPT_TAIL_BYTES`] of `path`
/// (T-05-02: never reads more than the capped tail), plus whether the file
/// was longer than that window. A missing or unreadable file yields no
/// lines. The first line is dropped when the window starts mid-file (it is
/// a fragment) and a final line without its newline is dropped (it may be
/// half-written); invalid UTF-8 (a window that split a multi-byte char, a
/// garbled file) is replaced rather than discarding everything.
pub(crate) fn read_tail_lines(path: &std::path::Path) -> (Vec<String>, bool) {
    let (lines, cut) = tail_with_offsets(path);
    (lines.into_iter().map(|(_, text)| text).collect(), cut)
}

fn tail_with_offsets(path: &std::path::Path) -> (Vec<(u64, String)>, bool) {
    let Ok(mut file) = std::fs::File::open(path) else { return (Vec::new(), false); };
    let Ok(len) = file.metadata().map(|m| m.len()) else { return (Vec::new(), false); };
    let start = len.saturating_sub(TRANSCRIPT_TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() { return (Vec::new(), false); }
    let mut bytes = Vec::new();
    if file.take(TRANSCRIPT_TAIL_BYTES).read_to_end(&mut bytes).is_err() && bytes.is_empty() {
        return (Vec::new(), false);
    }
    let mut offset = start;
    let lines = bytes.split_inclusive(|b| *b == b'\n').enumerate().filter_map(|(i, line)| {
        let pos = offset;
        offset += line.len() as u64;
        if (i == 0 && start > 0) || !line.ends_with(b"\n") { return None; }
        let text = String::from_utf8_lossy(line);
        let text = text.trim();
        (!text.is_empty()).then(|| (pos, text.to_owned()))
    }).collect();
    (lines, start > 0)
}

/// Most bytes [`count_tool_calls`] reads per refresh; a backlog (an agent
/// first seen mid-run) is caught up over a few refreshes.
const CALL_SCAN_CHUNK: u64 = 1024 * 1024;

/// Count `tool_call` lines in the complete lines appended after byte
/// `from`; returns the count and the offset just past the last complete
/// line scanned (a half-written last line is left for the next scan).
fn count_tool_calls(path: &std::path::Path, from: u64) -> (usize, u64) {
    let Ok(mut file) = std::fs::File::open(path) else { return (0, from); };
    let Ok(len) = file.metadata().map(|m| m.len()) else { return (0, from); };
    if len <= from || file.seek(SeekFrom::Start(from)).is_err() { return (0, from); }
    let mut bytes = Vec::new();
    if file.take(CALL_SCAN_CHUNK).read_to_end(&mut bytes).is_err() { return (0, from); }
    let Some(end) = bytes.iter().rposition(|b| *b == b'\n') else {
        // One line longer than the chunk: skip it rather than stall.
        return (0, if bytes.len() as u64 >= CALL_SCAN_CHUNK { from + bytes.len() as u64 } else { from });
    };
    let calls = bytes[..end].split(|b| *b == b'\n')
        .filter(|line| line.windows(18).any(|w| w == b"\"type\":\"tool_call\""))
        .count();
    (calls, from + end as u64 + 1)
}

/// The `cwd` of the transcript `session` line starting at byte `at`.
/// The worker's working directory from its transcript `session` line, for
/// the watchdog baseline's repo scope (design §3.2). `None` when absent.
pub(crate) fn worker_cwd(path: &std::path::Path) -> Option<String> {
    session_cwd(path, 0)
}

fn session_cwd(path: &std::path::Path, at: u64) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(at)).ok()?;
    let mut bytes = Vec::new();
    file.take(16 * 1024).read_to_end(&mut bytes).ok()?;
    let line = bytes.split(|b| *b == b'\n').next()?;
    let v: serde_json::Value = serde_json::from_slice(line).ok()?;
    (v["type"] == "session").then(|| v["cwd"].as_str().map(display_safe)).flatten().filter(|c| !c.is_empty())
}

#[derive(Debug, Clone)]
struct PendingTool {
    label: String,
    started: Option<Instant>,
}

/// The run's live phase, derived from the newest meaningful transcript
/// entry of the current attempt.
#[derive(Debug, Clone, Default)]
enum Phase {
    /// A tool call is in flight.
    InFlight(PendingTool),
    /// Nothing pending; the newest entry is a tool result, so the model is
    /// thinking about its next step. `label` summarizes the finished call.
    AfterResult { label: String, at: Option<Instant> },
    /// The newest entry is an assistant message.
    Replying,
    /// No live entries yet.
    #[default]
    Starting,
}

/// Display-safe one-line text: drops escape sequences (CSI/OSC/other ESC
/// forms), every control char (C0, C1, DEL), bidi overrides and zero-width
/// format chars, collapses whitespace, and keeps only the first non-blank
/// line (with ` …` when more lines followed). Nothing left can move the
/// cursor or restyle the terminal.
pub(crate) fn display_safe(s: &str) -> String {
    let mut lines = s.split(['\n', '\r', '\u{2028}', '\u{2029}', '\u{0b}', '\u{0c}', '\u{85}'])
        .map(clean_line)
        .filter(|l| !l.is_empty());
    let first = lines.next().unwrap_or_default();
    if lines.next().is_some() { format!("{first} …") } else { first }
}

fn clean_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' || c == '\u{9b}' || c == '\u{9d}' {
            let kind = if c == '\u{9b}' { Some('[') } else if c == '\u{9d}' { Some(']') } else { chars.next() };
            match kind {
                // CSI: parameters/intermediates up to a final byte 0x40..=0x7e.
                Some('[') => { for n in chars.by_ref() { if ('\u{40}'..='\u{7e}').contains(&n) { break; } } }
                // OSC/DCS/PM/APC/SOS: up to BEL or ST (ESC \).
                Some(']' | 'P' | '^' | '_' | 'X') => {
                    while let Some(n) = chars.next() {
                        if n == '\u{07}' || n == '\u{9c}' { break; }
                        if n == '\u{1b}' { chars.next(); break; }
                    }
                }
                _ => {}
            }
            continue;
        }
        if c == '\t' { out.push(' '); continue; }
        if unsafe_display_char(c) {
            continue;
        }
        out.push(c);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

const SENSITIVE: [&str; 6] = ["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL"];

fn sensitive_name(name: &str) -> bool {
    let name = name.trim_start_matches('-').to_ascii_uppercase();
    !name.is_empty() && SENSITIVE.iter().any(|s| name.contains(s))
}

fn quote_open(value: &str) -> Option<char> {
    let q = value.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    (value.len() < 2 || !value[1..].ends_with(q)).then_some(q)
}

/// Words up to and including the one closing quote `q` are redacted.
fn skip_quoted(words: &[&str], mut i: usize, q: char) -> usize {
    while i < words.len() {
        let done = words[i].ends_with(q);
        i += 1;
        if done { break; }
    }
    i
}

fn redact_url_userinfo(word: &str) -> String {
    let mut out = String::new();
    let mut rest = word;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        let auth_end = tail.find(['/', '?', '#', ' ', '"', '\'']).unwrap_or(tail.len());
        if let Some(userinfo) = tail[..auth_end].rfind('@') {
            out.push_str("***");
            rest = &tail[userinfo..];
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

fn looks_secret(run: &str) -> bool {
    const PREFIXES: [&str; 10] = ["sk-", "sk_", "ghp_", "gho_", "ghs_", "ghu_", "github_pat_", "glpat-", "xoxb-", "xoxp-"];
    if run.len() >= 12 && (PREFIXES.iter().any(|p| run.starts_with(p)) || (run.starts_with("AKIA") && run.len() >= 16)) {
        return true;
    }
    if run.len() < 32 { return false; }
    let digits = run.bytes().filter(u8::is_ascii_digit).count();
    let letters = run.bytes().filter(u8::is_ascii_alphabetic).count();
    let seps = run.bytes().filter(|b| matches!(b, b'_' | b'-')).count();
    digits >= 3 && letters >= 3 && seps * 8 < run.len()
}

/// Replace high-entropy runs (API keys, tokens, long hex/base64) and the
/// values of embedded sensitive `name=value` pairs (URL query strings,
/// `a=1,api_key=x`) with `***`.
fn redact_entropy(word: &str) -> String {
    let mut out = String::new();
    let mut run = String::new();
    let mut hide_next = false;
    let flush = |run: &mut String, out: &mut String, hide: bool| {
        out.push_str(if !run.is_empty() && (hide || looks_secret(run)) { "***" } else { run });
        run.clear();
    };
    for c in word.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/' | '.') {
            run.push(c);
        } else {
            let hide = std::mem::take(&mut hide_next);
            let name_is_secret = c == '=' && !hide && sensitive_name(&run);
            flush(&mut run, &mut out, hide);
            out.push(c);
            hide_next = name_is_secret;
        }
    }
    flush(&mut run, &mut out, hide_next);
    out
}

/// Redact secrets in display-safe, whitespace-collapsed text.
pub(crate) fn redact(text: &str) -> String {
    let words: Vec<&str> = text.split(' ').filter(|w| !w.is_empty()).collect();
    let mut out: Vec<String> = Vec::with_capacity(words.len());
    let mut i = 0;
    while i < words.len() {
        let word = words[i];
        i += 1;
        let bare = word.trim_start_matches(['"', '\'']);
        let lower = bare.to_ascii_lowercase();
        // Authorization header: everything after the colon is redacted (the
        // rest of the quoted string, else the next word or `Bearer <word>`).
        if let Some(pos) = lower.find("authorization:") {
            let cut = word.len() - bare.len() + pos + "authorization:".len();
            let inline = &word[cut..];
            let quote = word.chars().next().filter(|c| *c == '"' || *c == '\'');
            out.push(format!("{}***", &word[..cut]));
            match quote {
                Some(q) if !inline.ends_with(q) => i = skip_quoted(&words, i, q),
                _ if inline.is_empty() => {
                    if words.get(i).is_some_and(|n| matches!(n.to_ascii_lowercase().as_str(), "bearer" | "basic" | "token")) {
                        i += 1;
                    }
                    i = (i + 1).min(words.len());
                }
                _ => {}
            }
            if let Some(q) = quote { out.last_mut().unwrap().push(q); }
            continue;
        }
        if lower == "bearer" {
            out.push(word.to_owned());
            if let Some(next) = words.get(i) {
                let q = next.chars().last().filter(|c| *c == '"' || *c == '\'');
                out.push(format!("***{}", q.map(String::from).unwrap_or_default()));
                i += 1;
            }
            continue;
        }
        // NAME=value / --name=value with a sensitive name.
        if let Some((name, value)) = bare.split_once('=') {
            if sensitive_name(name) && !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                out.push(format!("{}{name}=***", &word[..word.len() - bare.len()]));
                if let Some(q) = quote_open(value) { i = skip_quoted(&words, i, q); }
                continue;
            }
        }
        // --token value / -password value.
        if word.starts_with('-') && !word.contains('=') && sensitive_name(word) {
            out.push(word.to_owned());
            if let Some(next) = words.get(i) {
                if !next.starts_with('-') {
                    i += 1;
                    if let Some(q) = quote_open(next) { i = skip_quoted(&words, i, q); }
                    out.push("***".into());
                }
            }
            continue;
        }
        out.push(redact_entropy(&redact_url_userinfo(word)));
    }
    out.join(" ")
}

/// Drop leading `cd <dir> &&` / `cd <dir>;` and `export X=… &&` prefixes.
fn strip_command_prefixes(mut cmd: &str) -> &str {
    loop {
        let t = cmd.trim_start();
        let first = t.split(|c: char| c.is_whitespace() || c == ';' || c == '&').next().unwrap_or("");
        if !matches!(first, "cd" | "pushd" | "export" | "set" | "source" | ".") { return t; }
        let amp = t.find("&&").map(|p| (p, 2));
        let semi = t.find(';').map(|p| (p, 1));
        let Some((pos, len)) = [amp, semi].into_iter().flatten().min_by_key(|(p, _)| *p) else { return t; };
        let rest = t[pos + len..].trim_start();
        if rest.is_empty() { return t; }
        cmd = rest;
    }
}

/// Sanitized + redacted one-line form of a shell command.
fn command_summary(command: &str) -> String {
    redact(strip_command_prefixes(&display_safe(command)))
}

fn arg_str<'a>(args: Option<&'a serde_json::Value>, key: &str) -> Option<&'a str> {
    args?.get(key)?.as_str().filter(|s| !s.trim().is_empty())
}

/// `path` relative to `cwd` when it lies under it.
fn relative_path(path: &str, cwd: Option<&str>) -> String {
    if let Some(cwd) = cwd.map(|c| c.trim_end_matches('/')).filter(|c| !c.is_empty()) {
        if path == cwd { return ".".into(); }
        if let Some(rest) = path.strip_prefix(cwd).and_then(|r| r.strip_prefix('/')) {
            if !rest.is_empty() { return rest.to_owned(); }
        }
    }
    path.to_owned()
}

/// Upper bound on the label length kept in memory; callers clip to width.
const SUMMARY_MAX_WIDTH: usize = 200;

/// One helper for both live status and scrollback history: the tool and
/// its most useful argument, sanitized and redacted.
fn tool_summary(tool: &str, args: Option<&serde_json::Value>, cwd: Option<&str>) -> String {
    let safe = |s: &str| redact(&display_safe(s));
    let name = truncate_to_width(&display_safe(tool), 40);
    let name = if name.is_empty() { "tool".to_owned() } else { name };
    let path = |key: &str| arg_str(args, key).map(|p| safe(&relative_path(&display_safe(p), cwd)));
    let text = match tool {
        "bash" => match arg_str(args, "command").map(command_summary).filter(|c| !c.is_empty()) {
            Some(cmd) => format!("$ {cmd}"),
            None => "bash".to_owned(),
        },
        "read" | "edit" | "write" | "ls" => match path("path") {
            Some(p) => format!("{name} {p}"),
            None => name,
        },
        "grep" | "find" => {
            let mut s = name;
            if let Some(pattern) = arg_str(args, "pattern").map(safe) { s.push_str(&format!(" {pattern}")); }
            if let Some(p) = path("path").filter(|p| p != ".") { s.push_str(&format!(" in {p}")); }
            s
        }
        _ => match ["description", "label"].iter().find_map(|k| arg_str(args, k)).map(safe) {
            Some(d) => format!("{name} · {d}"),
            None => name,
        },
    };
    clip_label(&text, SUMMARY_MAX_WIDTH)
}

/// Read at most the last [`TRANSCRIPT_TAIL_BYTES`] of `path` and return the
/// last [`ACTIVITY_LINES`] formatted `tool_call` entries. Malformed or
/// partial trailing lines are ignored; a missing file yields no activity.
/// Also returns the last [`ACTIVITY_LINES`] completed calls (a `tool_call`
/// paired by id with its `tool_result`), oldest first, with `ok = false`
/// when the result has `is_error: true`.
type Recent = Vec<(String, bool)>;
fn tail_activity(path: &std::path::Path, attempt: Option<u64>, cwd: Option<&str>, now: Instant) -> (Vec<String>, Recent, Phase) {
    let (lines, _) = tail_with_offsets(path);
    let wall_now = chrono::Utc::now();
    let stamp_of = |v: &serde_json::Value| v["timestamp"].as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .and_then(|stamp| wall_now.signed_duration_since(stamp).to_std().ok()).and_then(|age| now.checked_sub(age));
    let mut pending = Vec::<(String, PendingTool)>::new();
    // Every live call seen so far (id → summary), to label a later result.
    let mut calls = Vec::<(String, String)>::new();
    let mut last = Phase::Starting;
    let mut out = Vec::new();
    // Every call seen (id → summary), live or not, for the completed trail.
    let mut seen = Vec::<(String, String)>::new();
    let mut done: Recent = Vec::new();
    for (pos, line) in lines {
        let live = attempt.is_some_and(|start| pos >= start);
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
            if live { pending.clear(); }
            continue;
        };
        let typ = v["type"].as_str();
        if typ == Some("tool_result") {
            let found = v["tool_call_id"].as_str()
                .and_then(|id| seen.iter().rposition(|(c, _)| c == id));
            if let Some(i) = found {
                let (_, label) = seen.remove(i);
                done.push((label, v["is_error"].as_bool() != Some(true)));
                if done.len() > ACTIVITY_LINES { done.remove(0); }
            }
        }
        if live && typ == Some("tool_result") {
            let id = v["tool_call_id"].as_str();
            if let Some(id) = id { pending.retain(|(p, _)| *p != id); }
            let label = id.and_then(|id| calls.iter().rev().find(|(c, _)| c == id)).map(|(_, l)| l.clone())
                .or_else(|| v["tool_name"].as_str().map(|n| tool_summary(n, None, cwd)))
                .unwrap_or_else(|| "tool".to_string());
            last = Phase::AfterResult { label, at: stamp_of(&v) };
        }
        if live && matches!(typ, Some("message" | "session" | "compaction")) {
            pending.clear();
            match typ {
                Some("message") => {
                    let role = v["role"].as_str().or_else(|| v["message"]["role"].as_str());
                    if role != Some("user") { last = Phase::Replying; }
                }
                Some("session") => last = Phase::Starting,
                _ => {}
            }
        }
        if typ != Some("tool_call") { continue; }
        let tool_name = v["tool_name"].as_str().unwrap_or("tool");
        let summary = tool_summary(tool_name, v.get("arguments"), cwd);
        if let Some(id) = v["id"].as_str().filter(|id| !id.is_empty()) {
            seen.retain(|(c, _)| c != id);
            seen.push((id.to_owned(), summary.clone()));
            if seen.len() > 256 { seen.remove(0); }
        }
        if live {
            if let Some(id) = v["id"].as_str().filter(|id| !id.is_empty()) {
                let started = stamp_of(&v);
                pending.retain(|(p, _)| *p != id);
                pending.push((id.to_owned(), PendingTool { label: summary.clone(), started }));
                calls.push((id.to_owned(), summary.clone()));
                if calls.len() > 256 { calls.remove(0); }
            }
        }
        out.push(summary);
    }

    let n = out.len();
    if n > ACTIVITY_LINES { out = out.split_off(n - ACTIVITY_LINES); }
    let phase = match pending.pop() {
        Some((_, tool)) => Phase::InFlight(tool),
        None => last,
    };
    (out, done, phase)
}

/// Cache of all agents observed this run, in last-seen-snapshot order.
#[derive(Debug, Default, Clone)]
pub struct AgentsView {
    agents: Vec<AgentInfo>,
    /// Width of the last detailed draw, so `detailed_strip_height` can
    /// count the activity's continuation rows without a width argument.
    /// 0 until the first draw (no continuation rows yet).
    wrap_width: std::cell::Cell<u16>,
    /// Terminal rows at the last detailed draw; caps the wrapped rows.
    wrap_term_rows: std::cell::Cell<u16>,
    /// Latest watchdog result or heartbeat, for the strip's bottom row.
    watch: WatchStatus,
}

/// How long a scan's own line (a warning or a `cleared`) stays on the
/// watchdog row before a current info finding or the heartbeat may
/// replace it. A newer line always replaces it at once.
pub const WATCH_EVENT_HOLD: std::time::Duration = std::time::Duration::from_secs(60);

/// The strip's bottom row: the most recent watchdog result
/// (`watchdog 11:04 · a1: headers_slow 62s`) or, with nothing found, a
/// heartbeat (`watchdog ✓ 11:04 · checked 1 agent`). Fed by the TUI after
/// each real scan; display only — notifications are unaffected.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchStatus {
    /// Latest result text, whether it is a warning, and its local HH:MM.
    finding: Option<(String, bool, String)>,
    /// When `finding` came from a scan line (warning or `cleared`).
    event_at: Option<Instant>,
    /// Last real check: local HH:MM and how many agents it covered.
    checked: Option<(String, usize)>,
}

impl WatchStatus {
    /// Record one real scan. `lines` are the scan's own lines (warnings,
    /// `cleared`), `info` the current info finding if any, `active` whether
    /// any finding (info or warning) is still current, `checked` how many
    /// live agents the scan covered and `clock` the local `HH:MM`.
    pub fn record(
        &mut self,
        lines: &[(String, crate::watchdog::Tone)],
        info: Option<String>,
        active: bool,
        checked: usize,
        now: Instant,
        clock: &str,
    ) {
        use crate::watchdog::Tone;
        self.checked = Some((clock.to_string(), checked));
        let newest = lines.iter().rev().find(|(_, t)| *t == Tone::Warn).or(lines.last());
        if let Some((text, tone)) = newest {
            let text = text.trim_start_matches(['⊙', '⚠']).trim_start();
            self.finding = Some((sanitize(text), *tone == Tone::Warn, clock.to_string()));
            self.event_at = Some(now);
            return;
        }
        if self.event_at.is_some_and(|t| now.saturating_duration_since(t) < WATCH_EVENT_HOLD) {
            return;
        }
        if let Some(info) = info {
            self.finding = Some((sanitize(&info), false, clock.to_string()));
            self.event_at = None;
        } else if !active {
            self.finding = None;
            self.event_at = None;
        }
        // Otherwise a warning is still current: it stays shown.
    }

    /// The row's text and whether it is a warning (yellow; else grey).
    /// `None` before the first scan.
    pub fn line(&self) -> Option<(String, bool)> {
        if let Some((text, warn, at)) = &self.finding {
            return Some((format!("watchdog {at} · {text}"), *warn));
        }
        let (at, n) = self.checked.as_ref()?;
        Some((format!("watchdog ✓ {at} · checked {n} agent{}", if *n == 1 { "" } else { "s" }), false))
    }
}

impl AgentsView {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.agents.is_empty()
    }

    pub fn len(&self) -> usize {
        self.agents.len()
    }

    pub fn agents(&self) -> &[AgentInfo] {
        &self.agents
    }

    /// Mutable access for the timeline poll, which publishes each worker's
    /// last `LiveView` into its `AgentInfo`. Only `live` is written there.
    pub fn agents_mut(&mut self) -> &mut [AgentInfo] {
        &mut self.agents
    }

    /// Latest watchdog result for the strip's bottom row.
    pub fn watch(&self) -> &WatchStatus {
        &self.watch
    }

    pub fn watch_mut(&mut self) -> &mut WatchStatus {
        &mut self.watch
    }

    /// Rows the watchdog line adds under the agent rows: one when there is
    /// something to show and an agent is running, else none. Callers that
    /// lack room (short terminal, small area) drop it before anything else.
    pub fn watch_rows(&self) -> u16 {
        let running = self.agents.iter().any(|a| a.state == AgentState::Running);
        u16::from(running && self.watch.line().is_some())
    }

    /// Agents still queued or running (the rest are lingering after
    /// they ended).
    pub fn live_count(&self) -> usize {
        self.agents.iter().filter(|a| !a.state.is_terminal()).count()
    }

    /// Column width of the last draw (`0` before the first one). The agent
    /// panel's split draws the strip in a narrower column than the full
    /// terminal, so heights measured between draws have to be told the
    /// width they will actually be drawn at — see [`AgentsView::note_draw_area`].
    pub fn draw_width(&self) -> u16 {
        self.wrap_width.get()
    }

    /// Record the area the strip is drawn (or about to be measured) in, so
    /// `detailed_strip_height` counts continuation rows at the real width.
    pub fn note_draw_area(&self, width: u16, term_rows: u16) {
        self.wrap_width.set(width);
        self.wrap_term_rows.set(term_rows);
    }

    /// Update the cache from a fresh registry snapshot (UI-03: read-only
    /// w.r.t. the registry — only ever called with a `&[AgentEntry]` that
    /// was already snapshotted elsewhere).
    ///
    /// IO (brief.md/report.md reads) happens only when an id is first seen
    /// or its state changes; the transcript tail is re-read for `Running`
    /// agents at most once per second (T-05-02).
    pub fn refresh(&mut self, snapshot: &[AgentEntry], now: Instant) {
        use std::collections::HashSet;
        // Live agents are shown. One that ends stays for LINGER_SECS with
        // how it ended (a limit, a failure), so it does not simply vanish;
        // one already finished when first seen is not shown at all.
        let linger = std::time::Duration::from_secs(LINGER_SECS);
        let live: Vec<&AgentEntry> = snapshot
            .iter()
            .filter(|e| {
                !e.state.is_terminal()
                    || self.agents.iter().any(|a| {
                        a.id == e.id
                            && a.finished_seen.is_none_or(|t| now.saturating_duration_since(t) < linger)
                    })
            })
            .collect();
        let seen: HashSet<&str> = live.iter().map(|e| e.id.as_str()).collect();
        self.agents.retain(|a| seen.contains(a.id.as_str()));

        for entry in live {
            if let Some(info) = self.agents.iter_mut().find(|a| a.id == entry.id) {
                let state_changed = info.last_state_for_reread != entry.state;
                info.state = entry.state;
                info.model = display_model(entry);
                if info.pid != entry.pid || info.transcript_start != entry.transcript_start {
                    info.pid = entry.pid;
                    info.transcript_start = entry.transcript_start;
                    info.pending_tool = None;
                    info.phase = Phase::Starting;
                    info.last_activity_read = None;
                    info.cwd = None;
                    info.tool_calls = 0;
                    info.calls_scanned = 0;
                }
                if state_changed {
                    if entry.state.is_terminal() && info.finished_seen.is_none() {
                        info.finished_seen = Some(now);
                    }
                    info.last_state_for_reread = entry.state;
                    info.reread_brief_and_report();
                    if entry.state != AgentState::Running {
                        info.reread_submissions(now);
                    }
                }
                if entry.state != AgentState::Running {
                    info.pending_tool = None;
                    info.phase = Phase::Starting;
                } else {
                    let stale = match info.last_activity_read {
                        None => true,
                        Some(t) => now.duration_since(t).as_secs() >= TRANSCRIPT_THROTTLE_SECS,
                    };
                    if stale {
                        info.reread_activity(now);
                    }
                }
            } else {
                let mut info = AgentInfo::new(entry, now);
                if entry.state == AgentState::Running {
                    info.reread_activity(now);
                } else {
                    info.reread_submissions(now);
                }
                self.agents.push(info);
            }
        }
    }
}

/// One rendered, ordered row: either a real agent line or the collapsed
/// "+K more" summary row.
#[derive(Debug, Clone)]
pub enum StripRow<'a> {
    Agent(&'a AgentInfo),
    More { count: usize, running: usize },
}

/// Order agents failed -> running -> queued -> most-recently-finished
/// (D-02), then cap to at most 3 rows, collapsing the remainder into a
/// "+K more (R running)" row.
pub fn collapsed_rows(view: &AgentsView) -> Vec<StripRow<'_>> {
    let ordered = ordered_agents(view);
    if ordered.len() <= 3 {
        return ordered.into_iter().map(StripRow::Agent).collect();
    }
    let shown = &ordered[..2];
    let rest = &ordered[2..];
    let running = rest.iter().filter(|a| a.state == AgentState::Running).count();
    let mut rows: Vec<StripRow> = shown.iter().map(|a| StripRow::Agent(a)).collect();
    rows.push(StripRow::More { count: rest.len(), running });
    rows
}

fn rank(state: AgentState) -> u8 {
    match state {
        AgentState::Failed => 0,
        AgentState::Running => 1,
        AgentState::Queued => 2,
        // Terminal-but-not-failed states sort by recency within this bucket.
        _ => 3,
    }
}

fn ordered_agents(view: &AgentsView) -> Vec<&AgentInfo> {
    let mut v: Vec<&AgentInfo> = view.agents.iter().collect();
    v.sort_by(|a, b| {
        let ra = rank(a.state);
        let rb = rank(b.state);
        if ra != rb {
            return ra.cmp(&rb);
        }
        if ra == 3 {
            // Most recently finished first.
            let fa = a.finished_seen.unwrap_or(a.started);
            let fb = b.finished_seen.unwrap_or(b.started);
            return fb.cmp(&fa);
        }
        // Stable-ish fallback: started order.
        a.started.cmp(&b.started)
    });
    v
}

/// Strip height depends only on agent count, expanded flag (currently
/// unused, see 05-03) and terminal rows — never on text length (D-08).
pub fn strip_height(view: &AgentsView, term_rows: u16, _expanded: bool) -> u16 {
    if view.is_empty() {
        return 0;
    }
    if term_rows < 15 {
        return 1;
    }
    1 + (view.len().min(3) as u16)
}

/// Only a small roster gets a second row per running worker. This fits
/// into the old spacing budget without adding rows for queued/finished workers.
///
/// A running worker whose activity label does not fit on its detail row
/// adds up to [`MAX_WRAP_ROWS`] continuation rows, measured at the width
/// of the last draw.
#[cfg(test)]
pub fn detailed_strip_height(view: &AgentsView) -> u16 {
    detailed_strip_height_at(view, view.wrap_width.get())
}

/// `detailed_strip_height` measured at an explicit column width. The
/// agent panel draws the strip in the narrower left column of its split,
/// so the dock height must be derived from that width rather than from
/// the previous full-width draw.
///
/// On a detailed-size terminal this includes the watchdog row
/// ([`AgentsView::watch_rows`]); `draw_agents_strip` draws it only when
/// the area has a row left over after everything this counts above it.
pub fn detailed_strip_height_at(view: &AgentsView, width: u16) -> u16 {
    agent_rows_height_at(view, width, Instant::now()) + view.watch_rows()
}

/// [`detailed_strip_height_at`] without the watchdog row.
fn agent_rows_height_at(view: &AgentsView, width: u16, now: Instant) -> u16 {
    let base = detailed_base_height(view);
    if view.len() > 3 { return base; }
    let cap = view.wrap_term_rows.get() / WRAP_ROWS_TERM_DIVISOR;
    base + detail_wrap_rows(view, width as usize, now).min(cap)
}

/// Wrapped activity rows never take more than 1/N of the terminal, so a
/// long command cannot push the conversation off a short screen.
const WRAP_ROWS_TERM_DIVISOR: u16 = 6;

/// Detailed height without any wrapped activity rows.
fn detailed_base_height(view: &AgentsView) -> u16 {
    let compact = strip_height(view, DETAIL_TERM_ROWS, false);
    if view.len() > 3 { return compact; }
    compact + view.agents.iter().filter(|a| a.state == AgentState::Running).count() as u16
}

/// Continuation rows the running workers' activity labels need at `width`.
fn detail_wrap_rows(view: &AgentsView, width: usize, now: Instant) -> u16 {
    if width == 0 || view.len() > 3 { return 0; }
    let rows = collapsed_rows(view);
    let agents: Vec<&AgentInfo> = rows.iter().filter_map(|r| match r {
        StripRow::Agent(info) => Some(*info),
        StripRow::More { .. } => None,
    }).collect();
    let name_w = name_column_width(agents.iter().copied());
    agents.iter().enumerate()
        .filter(|(_, info)| info.state == AgentState::Running)
        .map(|(i, info)| {
            let (_, col) = worker_row(info, name_w, width, now, i, true);
            (running_detail_rows(info, width, col, now, MAX_WRAP_ROWS).len() - 1) as u16
        })
        .sum()
}

/// Most continuation rows one running worker's activity may wrap onto.
const MAX_WRAP_ROWS: usize = 2;
/// Narrowest activity column worth wrapping into; below it the label is
/// clipped on the detail row as before.
const MIN_WRAP_W: usize = 8;

/// Split `text` after at most `width` display columns, never inside a
/// character, preferring the last space when it is not too early.
fn split_at_width(text: &str, width: usize) -> (String, String) {
    let head = truncate_to_width(text, width);
    if head.len() == text.len() {
        return (head, String::new());
    }
    let rest = &text[head.len()..];
    if !rest.starts_with(' ') {
        if let Some(i) = head.rfind(' ') {
            if display_width(&head[..i]) >= width / 2 {
                return (head[..i].trim_end().to_owned(), text[i..].trim_start().to_owned());
            }
        }
    }
    (head.trim_end().to_owned(), rest.trim_start().to_owned())
}

pub const DETAIL_TERM_ROWS: u16 = 24;

/// Rendering options independent of the cached data itself.
#[derive(Debug, Clone)]
pub struct StripOpts {
    pub expanded: bool,
    pub term_rows: u16,
    pub toggle_key_label: String,
    pub now: Instant,
}

fn style_for_state(state: AgentState) -> Style {
    match state {
        AgentState::Running => Style::default().fg(Color::Cyan),
        AgentState::Failed => Style::default().fg(Color::Red),
        AgentState::Completed => Style::default().fg(Color::Green),
        _ => Style::default().fg(Color::DarkGray),
    }
}

fn elapsed_secs_for(info: &AgentInfo, now: Instant) -> u64 {
    let end = info.finished_seen.unwrap_or(now);
    end.saturating_duration_since(info.started).as_secs()
}

/// Glyph shown in front of every worker row (Claude Code style); the
/// row's colour carries the state instead.
const WORKER_GLYPH: &str = "○";
/// Glyph for the orchestrator's own `main` row.
const MAIN_GLYPH: &str = "●";
/// Widest the name column may get before names are truncated.
const MAX_NAME_WIDTH: usize = 24;

/// The name shown for an agent: its label/description, else `#id`.
fn display_name(info: &AgentInfo) -> String {
    if info.description.trim().is_empty() {
        format!("#{}", info.id)
    } else {
        info.description.clone()
    }
}

/// What the provider-failure events of the current attempt say. Derived
/// from the worker's `events.jsonl`; never contains provider text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderState {
    /// Provider failures in this attempt that have not yet recovered.
    pub failures: u32,
    /// Auto-continuations (same-transcript retries) so far.
    pub continuations: u32,
    /// Fixed category of the last failure.
    pub category: String,
    /// HTTP status / network cause of the last failure, when the adapter
    /// reported one. Shown as recorded evidence, never as provider text.
    pub diag: crate::provider::Diagnostic,
    /// Unix ms when the current cooldown ends, if one is running.
    pub cooldown_until: Option<u64>,
    /// Unix ms of the most recent failure event.
    pub last_failure_at: Option<u64>,
}

/// A failure streak with no later event for this long is treated as over:
/// the worker is probably running again, and a stuck display would mislead.
pub const STALE_STREAK_MS: u64 = 10 * 60 * 1000;

impl ProviderState {
    /// Derive the provider state from an attempt's events at Unix time `now_ms`.
    ///
    /// The streak (failures, continuations) survives `Resume` restarts on the
    /// same route. It ends at `Recovered`, at a fresh-route `AttemptStart`, or
    /// when the last failure is older than `STALE_STREAK_MS` with no later
    /// event (decay, so one absorbed failure cannot read as an outage for an
    /// hour).
    pub fn from_events(events: &[crate::agent::worker_events::Event], now_ms: u64) -> Option<Self> {
        use crate::agent::worker_events::Kind;
        let mut state: Option<Self> = None;
        let fresh = || Self { failures: 0, continuations: 0, category: "other".into(), diag: Default::default(), cooldown_until: None, last_failure_at: None };
        for e in events {
            match e.kind {
                Kind::ProviderFailure => {
                    let s = state.get_or_insert_with(fresh);
                    s.failures += 1;
                    s.category = e.category.clone().unwrap_or_else(|| "other".into());
                    if !e.diag.is_empty() { s.diag = e.diag; }
                    s.last_failure_at = Some(e.at);
                }
                Kind::RetryWait => {
                    // A provider-internal retry is a failure the worker absorbed.
                    let s = state.get_or_insert_with(fresh);
                    s.failures += 1;
                    s.category = e.category.clone().unwrap_or_else(|| "other".into());
                    if !e.diag.is_empty() { s.diag = e.diag; }
                    s.last_failure_at = Some(e.at);
                    s.cooldown_until = e.wait_secs.map(|w| e.at.saturating_add(w.saturating_mul(1000)));
                }
                Kind::AutoContinue => {
                    let s = state.get_or_insert_with(fresh);
                    s.continuations = e.count.unwrap_or(s.continuations + 1);
                    s.cooldown_until = e.wait_secs.map(|w| e.at.saturating_add(w.saturating_mul(1000)));
                }
                // Same-route restart: the streak carries over.
                Kind::Resume => {}
                Kind::Recovered | Kind::AttemptStart => state = None,
            }
        }
        let s = state?;
        // Decay: no event since the last failure for too long.
        let last = s.last_failure_at.unwrap_or(0);
        if now_ms.saturating_sub(last) > STALE_STREAK_MS && s.cooldown_until.is_none_or(|t| t <= now_ms) {
            return None;
        }
        let mut s = s;
        // A cooldown that has already passed is no longer a wait.
        if s.cooldown_until.is_some_and(|t| t <= now_ms) { s.cooldown_until = None; }
        Some(s)
    }

    /// Single status line for the worker row. `last:` is the recorded HTTP
    /// status / network cause (never provider text); this line is built from
    /// the worker's event file, not from the cooldown cache, so the
    /// parsable `(retry in Ns)` token of `provider::health` does not apply.
    pub fn describe(&self, _now: Instant) -> String {
        let mut text = format!("provider unavailable · {}", self.category);
        if !self.diag.is_empty() {
            text.push_str(&format!(" · last: {}", self.diag.text()));
        }
        if self.continuations > 0 {
            text.push_str(&format!(" · continuation {}", self.continuations));
        }
        if self.failures > 1 {
            text.push_str(&format!(" · {} failures", self.failures));
        }
        if let Some(until) = self.cooldown_until {
            let left = until.saturating_sub(crate::provider::health::now()) / 1000;
            text.push_str(&format!(" · retry in {left}s"));
        } else {
            text.push_str(" · retrying");
        }
        text
    }
}

/// `quiet` is appended to a running tool only at or above this (design §2.3).
pub const QUIET_SHOW_MS: u64 = 60_000;

/// Below this many columns the short variants of §2.3 are used.
pub const NARROW_COLS: usize = 60;

/// Duration for the narrow variants: the largest unit only (`42s`, `3m`, `1h`).
fn narrow_elapsed(ms: u64) -> String {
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
    let t = |ms: u64| if narrow { narrow_elapsed(ms) } else { format_elapsed(ms / 1000) };
    let span_ms = |ph: Phase| view.active.iter().find(|s| s.ph == ph).map(|s| s.ms);
    let retry = view.retry;
    match view.state {
        LiveState::Finished | LiveState::Failed | LiveState::Stopped | LiveState::Interrupted => {
            view.state.label().to_string()
        }
        LiveState::Queued => format!("queued {}", t(view.elapsed_ms)),
        LiveState::Starting => {
            let ms = span_ms(Phase::Startup).unwrap_or(view.elapsed_ms);
            if narrow { format!("start {}", t(ms)) } else { format!("starting… {}", t(ms)) }
        }
        LiveState::Paused => format!("paused {}", t(span_ms(Phase::Pause).unwrap_or(0))),
        LiveState::RetryWait => {
            let Some(r) = retry else { return format!("retry in {}", t(0)) };
            let left = r.wait_ms.unwrap_or(0).saturating_sub(span_ms(Phase::RetryWait).unwrap_or(0));
            if narrow {
                format!("retry in {}", t(left))
            } else {
                format!("provider unavailable · last: {} · retry in {} (try {})", recorded(&retry), t(left), r.try_ + 1)
            }
        }
        LiveState::Continuing => {
            let cont = view.cont.unwrap_or(1);
            if narrow { format!("cont#{cont}") } else { format!("continuing (continuation {cont})") }
        }
        LiveState::Compacting => {
            let ms = span_ms(Phase::Compact).unwrap_or(0);
            if narrow { format!("compact {}", t(ms)) } else { format!("compacting context {}", t(ms)) }
        }
        LiveState::Tool => {
            let mut tools: Vec<&crate::agent::worker_timeline::LiveSpan> =
                view.active.iter().filter(|s| matches!(s.ph, Phase::Tool | Phase::Job)).collect();
            tools.sort_by(|a, b| b.ms.cmp(&a.ms));
            let Some(top) = tools.first() else { return "running".into() };
            let name = top.tool.map_or("tool", |k| k.label());
            let extra = tools.len() - 1;
            let quiet = view.quiet_ms >= QUIET_SHOW_MS;
            if narrow {
                let more = if extra > 0 { format!(" +{extra}") } else { String::new() };
                let q = if quiet { format!(" quiet {}", narrow_elapsed(view.quiet_ms)) } else { String::new() };
                format!("▶ {name}{more} {}{q}", narrow_elapsed(top.ms))
            } else {
                let more = if extra > 0 { format!(" · +{extra} more") } else { String::new() };
                let q = if quiet { format!(" · quiet {}", t(view.quiet_ms)) } else { String::new() };
                format!("▶ {name} · {}{more}{q}", t(top.ms))
            }
        }
        LiveState::Receiving => {
            let body = view.active.iter().find(|s| s.ph == Phase::Body);
            let ms = body.map_or(0, |s| s.ms);
            // The live view carries no body byte count (`LiveSpan.out_bytes` is
            // tool output only), so the byte figure of §2.3 is omitted rather
            // than shown from the wrong counter.
            if narrow { format!("recv {}", t(ms)) } else { format!("receiving {}", t(ms)) }
        }
        LiveState::Headers => {
            let ms = span_ms(Phase::Headers).unwrap_or(0);
            match (retry, narrow) {
                (Some(r), true) => format!("retry#{} hdr {}", r.try_ + 1, t(ms)),
                (Some(r), false) => format!(
                    "provider unavailable · {} · try {} · waiting for response headers {}",
                    recorded(&retry), r.try_ + 1, t(ms)
                ),
                (None, true) => format!("wait hdr {}", t(ms)),
                (None, false) => format!("waiting for response headers {}", t(ms)),
            }
        }
        LiveState::Local => {
            let ms = view.progress_age_ms.min(view.elapsed_ms);
            if narrow { format!("local {}", t(ms)) } else { format!("working (local) {}", t(ms)) }
        }
        LiveState::NoData => if narrow { "running".into() } else { "running · no live data".into() },
    }
}

/// The recorded HTTP status or network cause of an open retry, as fixed text.
/// Never provider text. Falls back to `network error` without either.
fn recorded(retry: &Option<crate::agent::worker_timeline::RetryInfo>) -> String {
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
fn status_text(info: &AgentInfo, now: Instant) -> String {
    status_text_at(info, now, usize::MAX)
}

/// [`status_text`] for a known column width. With a live timeline view the
/// §2.2 state machine decides; legacy workers keep the old `Phase` text.
fn status_text_at(info: &AgentInfo, now: Instant, cols: usize) -> String {
    let mut text = status_text_core(info, now, cols);
    // The running tool's usual duration follows its elapsed time (wide
    // rows only; the strip is tight below `NARROW_COLS`).
    let running_tool = info.live.as_ref().is_some_and(|v| v.state == crate::agent::worker_timeline::LiveState::Tool);
    if let (Some(hint), AgentState::Running, true, true) = (&info.tool_expect, info.state, running_tool, cols >= NARROW_COLS) {
        text = format!("{text} / {hint}");
    }
    // A current watchdog info finding rides at the end of a running row.
    match (&info.watch_note, info.state) {
        (Some(note), AgentState::Running) => format!("{text} · {note}"),
        _ => text,
    }
}

fn status_text_core(info: &AgentInfo, now: Instant, cols: usize) -> String {
    if let Some(view) = &info.live {
        // A live view for a non-running agent: the registry state (queued,
        // finished, …) still wins, as before.
        match info.state {
            AgentState::Running => return live_status_text(view, cols),
            AgentState::Queued => return "queued".to_string(),
            other => return info.outcome.clone().unwrap_or_else(|| other.as_str().to_string()),
        }
    }
    match info.state {
        AgentState::Running => match (&info.provider, &info.phase) {
            (Some(p), _) => p.describe(now),
            (None, Phase::InFlight(tool)) => format!("▶ {}", tool.label),
            (None, Phase::AfterResult { label, at }) => match at {
                Some(at) => format!("thinking · after {label} ({}s ago)", now.saturating_duration_since(*at).as_secs()),
                None => format!("thinking · after {label}"),
            },
            (None, Phase::Replying) => "replying".to_string(),
            (None, Phase::Starting) => "starting…".to_string(),
        },
        AgentState::Queued => "queued".to_string(),
        other => info.outcome.clone().unwrap_or_else(|| other.as_str().to_string()),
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
fn name_column_width<'a>(agents: impl Iterator<Item = &'a AgentInfo>) -> usize {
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
fn agent_line(info: &AgentInfo, name_w: usize, width: usize, now: Instant) -> String {
    let elapsed = format_elapsed(elapsed_secs_for(info, now));
    let name = truncate_to_width(&display_name(info), name_w);
    let name_pad = " ".repeat(name_w.saturating_sub(display_width(&name)));
    let who = info.codename.as_deref().map(|c| format!("{c} ({}) ", info.id)).unwrap_or_default();
    let left = if width < 40 {
        format!("{WORKER_GLYPH} {who}{name}")
    } else {
        let text = if info.live.is_some() { status_text_at(info, now, width) } else { info.activity.last().cloned().unwrap_or_else(|| status_text(info, now)) };
        format!("{WORKER_GLYPH} {who}{name}{name_pad}  {text}")
    };
    let total = info.total_steps();
    let busy = info.state == AgentState::Running && !info.has_progress();
    let meter = if busy {
        if width < 45 {
            String::new()
        } else {
            let ms = now.saturating_duration_since(info.started).as_millis();
            let bar: String = crate::mode::compact_bar::bar_cells(8, None, false, ms).into_iter().map(|(c, _)| c).collect();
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
        format!(" {bar}{} {}/{total}", "░".repeat(8 - cells), info.steps_done())
    };
    pad_line(&left, &format!("{meter} {elapsed}"), width)
}

/// The orchestrator's own row: `● agents` plus a dim summary of how many
/// agents it is waiting on and the details key.
/// The header row: what the rows below are, how many are working, and the
/// details key.
fn main_line(view: &AgentsView, opts: &StripOpts) -> (String, String) {
    let live = view.live_count();
    let ended = view.len() - live;
    let working = if live > 0 { format!("{live} working") } else { "none working".to_string() };
    let just = if ended > 0 { format!(" · {ended} just ended") } else { String::new() };
    let hint = format!("  {working}{just} · {} details", opts.toggle_key_label);
    (format!("{MAIN_GLYPH} agents"), hint)
}

fn pad_line(left: &str, right: &str, width: usize) -> String {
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
            let elapsed = tool.started.map(|t| {
                format!(" · {}", format_elapsed(now.saturating_duration_since(t).as_secs()))
            }).unwrap_or_default();
            out.push(clip_label(&format!("  current: {}{elapsed}", tool.label), width));
        }
        // Recent completed calls, oldest first, under the current one.
        for (label, ok) in &info.recent {
            let mark = if *ok { "✓" } else { "✗" };
            out.push(clip_label(&format!("  {mark} {label}"), width));
        }
        for (index, step) in info.steps.iter().enumerate() {
            let mark = if info.submitted & (1 << index) != 0 { "✓" } else { "○" };
            out.push(truncate_to_width(&format!("  {mark} {}. {}", index + 1, sanitize(step)), width));
        }
        if info.state == AgentState::Running && !info.has_progress() {
            out.push(truncate_to_width(&format!("  busy · {} (no dispatch plan)", info.busy_counts(now)), width));
        }
        let cache = crate::agent::brief::cache_label(info.cache);
        if info.turns.is_some() || info.tokens.is_some() {
            let turns = info.turns.clone().unwrap_or_else(|| "?".to_string());
            let tokens = info.tokens.clone().unwrap_or_else(|| "?".to_string());
            let cache = cache.map(|c| format!(" · {c}")).unwrap_or_default();
            out.push(truncate_to_width(&format!("  turns {turns} · tokens {tokens}{cache}"), width));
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
        out.push(truncate_to_width(&format!("  report {}", info.report_path.display()), width));
    }
    out
}

/// Each agent row's name colour, by position, so names are told apart
/// at a glance.
fn name_color(index: usize) -> Color {
    const NAMES: [u8; 6] = [117, 183, 150, 216, 152, 225];
    Color::Indexed(NAMES[index % NAMES.len()])
}

fn spinner_color(phase: usize) -> Color {
    const RAMP: [u8; 8] = [51, 45, 39, 33, 63, 99, 135, 171];
    Color::Indexed(RAMP[phase % RAMP.len()])
}

/// One worker row, with its elapsed time beside the name and id. The
/// task and progress fields are secondary when the terminal is narrow.
fn agent_row(info: &AgentInfo, name_w: usize, width: usize, now: Instant, index: usize) -> ratatui::text::Line<'static> {
    worker_row(info, name_w, width, now, index, false).0
}

/// Return the rendered row and the display column where its name or ID starts.
fn worker_row(info: &AgentInfo, name_w: usize, width: usize, now: Instant, index: usize, identity_only: bool) -> (ratatui::text::Line<'static>, usize) {
    use ratatui::style::Modifier;
    use ratatui::text::Span;
    let ms = now.saturating_duration_since(info.started).as_millis();
    let dim = Style::default().fg(Color::DarkGray);
    let (glyph, glyph_style) = match info.state {
        AgentState::Running => {
            const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let f = (ms / 80) as usize + index * 3;
            (FRAMES[f % FRAMES.len()], Style::default().fg(spinner_color((ms / 160) as usize + index)).add_modifier(Modifier::BOLD))
        }
        AgentState::Queued => ("◌", Style::default().fg(if (ms / 600) % 2 == 0 { Color::Gray } else { Color::DarkGray })),
        AgentState::Failed => ("✗", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
        AgentState::LimitReached => ("⏱", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
        AgentState::Completed => ("✓", Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)),
        other => (glyph_for(other), style_for_state(other)),
    };
    let elapsed = format_elapsed(elapsed_secs_for(info, now));
    // Appended last, and only when the whole segment fits: never clips or
    // displaces anything already on the row. `cache 0%` is a warning.
    let cache_span = crate::agent::brief::cache_label(info.cache).map(|label| {
        let colour = if label == "cache 0%" { Color::Yellow } else { Color::DarkGray };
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
    let who_style = Style::default().fg(name_color(index)).add_modifier(Modifier::BOLD);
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
    let reserved = if identity_only && spare >= clock_w { clock_w + model_min }
        else if model_min > 0 { model_min } else { clock_w };
    let who_room = who_w.min(spare.saturating_sub(reserved + 1));
    let who_room = if who_room < 3 && who_room < who_w { 0 } else { who_room };
    if who_room > 0 {
        push(Span::styled(clip_label(who, who_room), who_style));
        push(Span::raw(" "));
        spare -= who_room + 1;
    }
    push(Span::styled(info.id.clone(), if who_room > 0 { dim } else { who_style }));
    let clock_budget = if identity_only { clock_w } else { clock_w + if model_w > 0 { model_w + 2 } else { 0 } };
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
        room = push(Span::styled(format!("  {label}{pad}"), Style::default().fg(Color::White)));
    }
    if identity_only {
        if let Some(span) = cache_span { push(span); }
        return (ratatui::text::Line::from(spans), content_col);
    }
    if info.state.is_terminal() {
        let outcome = info.outcome.as_deref().unwrap_or_else(|| info.state.as_str());
        let colour = match info.state {
            AgentState::Completed => Color::Green,
            AgentState::LimitReached => Color::Yellow,
            AgentState::Failed => Color::Red,
            _ => Color::Gray,
        };
        if room > 2 {
            push(Span::styled(format!("  {}", truncate_to_width(outcome, room - 2)), Style::default().fg(colour)));
        }
        if let Some(span) = cache_span { push(span); }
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
        let st = if total > 0 && !busy { Style::default().fg(Color::White).add_modifier(Modifier::BOLD) } else { dim };
        room = push(Span::styled(count, st));
    }
    let mut cache_span = cache_span;
    if width >= 40 && info.state != AgentState::Queued && room >= 8 {
        // Reserve room for the cache rate only when the status text still
        // keeps its minimum; otherwise the status wins and cache is dropped.
        let cache_w = cache_span.as_ref().map_or(0, |s| display_width(&s.content));
        let reserve = if cache_w > 0 && room >= 8 + cache_w { cache_w } else { 0 };
        push(Span::styled(
            format!("  {}", truncate_to_width(&status_text_at(info, now, width), room - 2 - reserve)),
            Style::default().fg(Color::Gray),
        ));
        let cache = cache_span.take();
        if reserve > 0 {
            if let Some(span) = cache { push(span); }
        }
    }
    if let Some(span) = cache_span { push(span); }
    (ratatui::text::Line::from(spans), content_col)
}

#[cfg(test)]
fn running_detail(info: &AgentInfo, width: usize, content_col: usize, now: Instant) -> ratatui::text::Line<'static> {
    running_detail_rows(info, width, content_col, now, 0).swap_remove(0)
}

/// The detail row (`bar k/N  activity · Ns`), plus up to `max_extra`
/// continuation rows, indented to the activity column, for an activity
/// label too long for it. The last continuation row ends in `…` if the
/// label is longer still. With `max_extra == 0` the label is clipped.
fn running_detail_rows(info: &AgentInfo, width: usize, content_col: usize, now: Instant, max_extra: usize) -> Vec<ratatui::text::Line<'static>> {
    use ratatui::text::{Line, Span};
    use ratatui::style::Modifier;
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
    let count = if busy { info.busy_counts(now) } else { format!("{}/{total}", info.steps_done().min(total)) };
    let count_w = display_width(&count);
    if width.saturating_sub(content_col) < count_w { return vec![Line::default()]; }
    if content_col > 0 { push(Span::raw(" ".repeat(content_col))); }
    let dim = Style::default().fg(Color::DarkGray);
    if width >= content_col + BAR_W + 3 + count_w + 12 {
        let phase = now.saturating_duration_since(info.started).as_millis();
        push(Span::styled("▕", dim));
        for (sym, st) in crate::mode::compact_bar::bar_cells(BAR_W, info.shown_fraction(now), false, phase) {
            push(Span::styled(sym, st));
        }
        push(Span::styled("▏ ", dim));
    }
    let count_style = if busy { Style::default().fg(Color::Gray) } else { Style::default().fg(Color::White).add_modifier(Modifier::BOLD) };
    let remaining = push(Span::styled(count, count_style));
    let mut extra = Vec::new();
    if remaining >= 5 {
        push(Span::raw("  "));
        let activity = status_text_at(info, now, width);
        let in_flight = match &info.phase { Phase::InFlight(tool) => Some(tool), _ => None };
        let clock = in_flight.and_then(|t| t.started)
            .map(|t| format!(" · {}s", now.saturating_duration_since(t).as_secs())).unwrap_or_default();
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
            if show_clock { push(Span::styled(clock, dim)); }
            for k in 0..max_extra {
                if rest.is_empty() { break; }
                let text = if k + 1 == max_extra {
                    clip_label(&std::mem::take(&mut rest), remaining)
                } else {
                    let (h, r) = split_at_width(&rest, remaining);
                    rest = r;
                    h
                };
                extra.push(Line::from(vec![Span::raw(" ".repeat(act_col)), Span::styled(text, gray)]));
            }
        } else {
            push(Span::styled(clip_label(&activity, first_w), gray));
            if show_clock { push(Span::styled(clock, dim)); }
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
        view.watch_rows() > 0 && opts.term_rows >= DETAIL_TERM_ROWS
            && area.height > agent_rows_height_at(view, area.width, opts.now)
    });
    if let Some((text, warn)) = &watch {
        let y = area.y + area.height - 1;
        let style = Style::default().fg(if *warn { Color::Yellow } else { Color::DarkGray });
        buf.set_string(area.x, y, truncate_to_width(text, width), style);
    }
    let area = if watch.is_some() { Rect { height: area.height - 1, ..area } } else { area };
    let detailed = opts.term_rows >= DETAIL_TERM_ROWS && view.len() <= 3
        && area.height >= detailed_base_height(view);
    // Rows left for wrapped activity labels; any beyond the area are dropped.
    let mut wrap_budget = (area.height - if detailed { detailed_base_height(view) } else { area.height }) as usize;
    let top = area.y;

    let (main, hint) = main_line(view, opts);
    let main = truncate_to_width(&main, width);
    buf.set_string(
        area.x,
        top,
        &main,
        Style::default().fg(Color::White).add_modifier(ratatui::style::Modifier::BOLD),
    );
    let hint_x = display_width(&main);
    let hint = truncate_to_width(&hint, width.saturating_sub(hint_x));
    buf.set_string(area.x + hint_x as u16, top, &hint, Style::default().fg(Color::DarkGray));

    if opts.term_rows < 15 || area.height < 2 {
        return;
    }

    // Measure only the agents that actually get a row — see
    // `name_column_width`.
    let rows = collapsed_rows(view);
    let drawn = || rows.iter().filter_map(|r| match r {
        StripRow::Agent(info) => Some(*info),
        StripRow::More { .. } => None,
    });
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
                    let lines = running_detail_rows(info, width, content_col, opts.now, wrap_budget.min(MAX_WRAP_ROWS));
                    wrap_budget -= lines.len() - 1;
                    for line in &lines {
                        y += 1;
                        if y >= area.y + area.height { break; }
                        buf.set_line(area.x, y, line, area.width);
                    }
                } else {
                    buf.set_line(area.x, y, &agent_row(info, name_w, width, opts.now, i), area.width);
                }
            }
            StripRow::More { count, running } => {
                let text = truncate_to_width(&format!(" {WORKER_GLYPH} +{count} more ({running} running)"), width);
                buf.set_string(area.x, y, &text, Style::default().fg(Color::DarkGray));
            }
        }
        y += 1;
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod provider_state_tests;

#[cfg(test)]
mod live_strip_tests;
