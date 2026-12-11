//! Drives the watchdog from the TUI tick without depending on the TUI.
//!
//! [`WatchdogState`] holds everything the watchdog keeps between ticks (the
//! per-agent timeline readers, the dedup notifier, the run key, the legacy
//! warning set and the scan clock). The TUI calls [`poll_timelines`] and
//! [`scan`] once per tick; [`scan`] returns the lines to print and the notes
//! to push to the agent registry, and the TUI only writes them out.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use crate::agent::worker_timeline::{LiveView, TimelineLine, TimelineReader};
use crate::agent_registry::AgentEntry;

use super::baseline::{
    active_baseline_key, active_tool, lookup_expect, repo_name, submit_samples,
    RecordedCalls, RunKey, ToolExpect, TranscriptDurations,
};
use super::evidence::{
    deterministic_warning, failure_runs, read_timeline, retry_counters, snapshot, timeline_scan_due, tool_has_output,
    unknown_share, warning_scan_due, UnknownCache,
};
use super::notifier::{claim_marker, report_kind, Notice, WatchdogNotifier};
use super::rules::{evaluate, format_hms, stream_silence_threshold, Evidence, Finding, Severity, Thresholds, Unit};

/// One worker's timeline reader and its last view (design §2.4). Memory only.
pub struct AgentTimelineCache {
    dir: std::path::PathBuf,
    /// Reader and line buffer. `None` while a read is running on the blocking
    /// pool; they come back with the result.
    state: Option<(TimelineReader, Vec<TimelineLine>)>,
    /// The read in flight, if any.
    pending: Option<tokio::task::JoinHandle<TimelineRead>>,
    /// When the journal was last read; gates the next read (1 s / 5 s).
    last_read: Option<Instant>,
    /// The last view. `None` for a legacy worker (no journal on disk).
    pub view: Option<LiveView>,
    /// Retry counters derived from the journal (`evidence::retry_counters`).
    pub counters: (u64, u64, u64),
    /// The baseline of the active tool/job's class, looked up once per tool
    /// call (keyed by `(proc, span)`) and reused while that call runs.
    pub expect: Option<(ActiveSpan, ToolExpect)>,
    /// Reconciled unknown share, unknown ms and coverage ms (`unknown_high`).
    pub unknown: Option<(Option<f64>, u64, u64)>,
    /// Calls already recorded to the baseline (call ids, memory only).
    pub recorded: RecordedCalls,
    durations: TranscriptDurations,
    /// Also collect once after the registry marks the agent terminal.
    final_read: bool,
    /// Consecutive edit/write failures and identical failing calls, read
    /// from the transcript tail (`evidence::failure_runs`). Memory only.
    pub failure_runs: (u64, u64),
    /// `unknown_high` share computed from the in-memory lines (finding 10).
    /// Travels with the read like `recorded`.
    unknown_cache: UnknownCache,
    /// Step count of `plan.json`, read once on the blocking pool.
    planned_steps: Option<Option<u64>>,
    terminal_steps: Option<(u64, u64)>,
}

/// What one blocking timeline read hands back to the UI tick.
type TimelineRead = (
    TimelineReader,
    Vec<TimelineLine>,
    LiveView,
    (u64, u64, u64),
    (u64, u64),
    Option<(ActiveSpan, ToolExpect)>,
    Option<(Option<f64>, u64, u64)>,
    RecordedCalls,
    TranscriptDurations,
    UnknownCache,
    Option<u64>,
    Option<(u64, u64)>,
);

/// `(process, span id)` of the active tool call a [`ToolExpect`] is for.
pub type ActiveSpan = (Option<crate::agent::worker_timeline::Id>, u32);

/// Everything the watchdog keeps between ticks. Memory only.
pub struct WatchdogState {
    /// Per-agent live timeline readers, filled by the background poll
    /// ([`poll_timelines`]); the UI tick only copies their last view.
    pub timelines: HashMap<String, AgentTimelineCache>,
    /// Deterministic watchdog dedup state (design §3.1).
    notifier: WatchdogNotifier,
    /// Per-process key for argument fingerprints (design §3.2).
    key: RunKey,
    /// Legacy deterministic warnings already printed (`agent:warning`), so none repeats.
    warned: HashSet<String>,
    /// When the warning scan last ran (file reads), so a 120 ms UI tick does
    /// at most one snapshot per interval.
    scan_at: Option<Instant>,
    /// Resolved `[watchdog]` policy, loaded at startup (`config::WatchdogConfig`).
    pub cfg: crate::config::WatchdogConfig,
    /// Current `info` findings per agent id, rebuilt by every scan. Shown in
    /// place (strip row marker, panel line) and gone when the condition is;
    /// never written to the scrollback or the registry.
    info: HashMap<String, Vec<InfoNote>>,
    /// How often each key has cleared in this process: part of the
    /// cross-process marker name, so a condition that returns is announced.
    occurrences: HashMap<super::notifier::DedupKey, u32>,
}

/// One current `info` finding, as shown on the agent's row and panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfoNote {
    /// Short marker for the strip row: `⊙ headers_slow 47s`.
    pub short: String,
    /// Full templated message for the panel: `a3: waiting 47s for …`.
    pub message: String,
}

impl WatchdogState {
    pub fn new(cfg: crate::config::WatchdogConfig) -> Self {
        Self {
            timelines: HashMap::new(),
            notifier: WatchdogNotifier::default(),
            key: RunKey::random(),
            warned: HashSet::new(),
            scan_at: None,
            cfg,
            info: HashMap::new(),
            occurrences: HashMap::new(),
        }
    }

    /// The last live view read for agent `id`, if any.
    pub fn view(&self, id: &str) -> Option<&LiveView> {
        self.timelines.get(id).and_then(|c| c.view.as_ref())
    }

    /// The current `info` findings of agent `id` (empty when none).
    pub fn info_notes(&self, id: &str) -> &[InfoNote] {
        self.info.get(id).map_or(&[], Vec::as_slice)
    }

    /// Strip-row marker for agent `id`: the first info finding's short form,
    /// plus `+N` when there are more. `None` when nothing is current.
    pub fn info_marker(&self, id: &str) -> Option<String> {
        let notes = self.info_notes(id);
        let first = notes.first()?;
        Some(if notes.len() > 1 { format!("{} +{}", first.short, notes.len() - 1) } else { first.short.clone() })
    }

    /// The baseline of agent `id`'s running tool, when its class has any
    /// recorded call and it is still the tool being run.
    pub fn tool_expect(&self, id: &str) -> Option<&ToolExpect> {
        let cache = self.timelines.get(id)?;
        let (span, expect) = cache.expect.as_ref()?;
        let view = cache.view.as_ref()?;
        let active = active_tool(view)?;
        ((view.proc, active.id) == *span && expect.known()).then_some(expect)
    }

    /// Panel line for agent `id`'s running tool with its usual duration:
    /// `cargo test · 1m12s / expected ~45s`. `None` without a baseline.
    pub fn expect_line(&self, id: &str) -> Option<String> {
        let expect = self.tool_expect(id)?;
        let ms = active_tool(self.view(id)?)?.ms;
        Some(format!("{} · {} / expected ~{}", crate::mode::agents_strip::display_safe(&expect.class), format_hms(ms), format_hms(expect.avg_ms)))
    }

    /// Strip-row hint for agent `id`'s running tool: `expected ~45s`.
    pub fn expect_hint(&self, id: &str) -> Option<String> {
        self.tool_expect(id).map(|x| format!("expected ~{}", format_hms(x.avg_ms)))
    }

    /// When the last warning scan ran (`None` before the first). The TUI
    /// compares it around [`scan`] to tell a real scan from a skipped tick.
    pub fn scan_at(&self) -> Option<Instant> {
        self.scan_at
    }

    /// Whether any finding (an info note or a tracked warning) is current.
    pub fn has_findings(&self) -> bool {
        self.notifier.active() > 0 || self.info.values().any(|n| !n.is_empty())
    }

    /// The current info finding to show on the strip's watchdog row:
    /// `a1: headers_slow 62s` for the lowest agent id that has one.
    pub fn first_info(&self) -> Option<String> {
        let mut ids: Vec<&String> = self.info.iter().filter(|(_, n)| !n.is_empty()).map(|(id, _)| id).collect();
        ids.sort();
        let id = ids.first()?;
        let short = &self.info[*id][0].short;
        Some(format!("{id}: {}", short.strip_prefix("⊙ ").unwrap_or(short)))
    }

    /// Panel line for agent `id`: every current info message, joined.
    pub fn info_line(&self, id: &str) -> Option<String> {
        let notes = self.info_notes(id);
        if notes.is_empty() {
            return None;
        }
        Some(format!("⊙ {}", notes.iter().map(|n| n.message.as_str()).collect::<Vec<_>>().join(" · ")))
    }
}

/// Short form of a finding for the strip row: the rule name and its value.
fn short_note(f: &Finding) -> String {
    let value = match f.unit {
        Unit::Ms => format_hms(f.observed),
        Unit::Count => format!("×{}", f.observed),
        Unit::Pct => format!("{}%", f.observed),
    };
    format!("⊙ {} {value}", f.rule.label())
}

/// Whether the archived `report.md` front matter already names a terminal
/// state. Reads at most the first 4 KiB (the front matter is at the top).
pub fn report_is_terminal(dir: &std::path::Path) -> bool {
    use std::io::Read;
    let Ok(file) = std::fs::File::open(dir.join("report.md")) else { return false };
    let mut head = String::new();
    if file.take(4096).read_to_string(&mut head).is_err() {
        // A cut UTF-8 sequence at the 4 KiB edge: retry lossily.
        let mut bytes = Vec::new();
        let Ok(file) = std::fs::File::open(dir.join("report.md")) else { return false };
        if file.take(4096).read_to_end(&mut bytes).is_err() {
            return false;
        }
        head = String::from_utf8_lossy(&bytes).into_owned();
    }
    crate::agent::brief::front_matter_get(&head, "state")
        .and_then(|s| crate::agent_registry::AgentState::from_disk_str(s.trim()))
        .is_some_and(|s| s.is_terminal())
}

/// The cached baseline of the agent's active tool, when it is for that span.
fn state_expect(cache: Option<&AgentTimelineCache>) -> Option<ToolExpect> {
    let cache = cache?;
    let (span, expect) = cache.expect.as_ref()?;
    let view = cache.view.as_ref()?;
    let active = active_tool(view)?;
    ((view.proc, active.id) == *span).then(|| expect.clone())
}

/// The run directory an agent belongs to: the parent of its agent dir.
fn run_dir_of(snap: &[AgentEntry], agent: &str) -> Option<std::path::PathBuf> {
    snap.iter().find(|e| e.id == agent).and_then(|e| e.dir.parent()).map(std::path::Path::to_path_buf)
}

/// Drop queued watchdog lines whose agent is no longer live. Each item is
/// `(text, colour, agent)`; a line with an empty agent belongs to nobody and
/// stays. The TUI holds lines until the prompt is idle, so an agent may end
/// before its old notice is printed.
pub fn drop_ended_lines<C>(lines: &mut Vec<(String, C, String)>, snap: &[AgentEntry]) {
    let live: HashSet<&str> = snap.iter().filter(|e| !e.state.is_terminal()).map(|e| e.id.as_str()).collect();
    lines.retain(|(_, _, agent)| agent.is_empty() || live.contains(agent.as_str()));
}

/// How a line is shown: `Warn` in yellow, `Info` dim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Warn,
    Info,
}

/// What one [`scan`] produced: scrollback lines, and notes for the
/// orchestrator's outbox (the agent-report channel).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ScanOutput {
    pub lines: Vec<(String, Tone)>,
    /// The agent each entry of `lines` is about (same length; empty for a
    /// line that belongs to no agent). Lets the caller drop a line still
    /// waiting to be printed when its agent has ended meanwhile.
    pub line_agents: Vec<String>,
    pub registry: Vec<String>,
}

/// Repo label for the baseline: the directory name of the repo root of the
/// worker's working directory (its transcript `session` line). `None`
/// without a session line, in which case nothing is recorded.
pub fn repo_label(dir: &std::path::Path) -> Option<String> {
    let cwd = crate::mode::agents_strip::worker_cwd(&dir.join("transcript.jsonl"))?;
    Some(repo_name(std::path::Path::new(&cwd))).filter(|r| !r.is_empty())
}

/// Refresh the per-agent timeline caches for this tick (design §2.4). The UI
/// tick never reads files here: reads run on the blocking pool, gated by
/// [`timeline_scan_due`], and their results are taken on a later tick.
/// `visible` is the set of live agent ids shown in the strip (read at 1 Hz;
/// hidden ones at 5 s). The caller copies [`WatchdogState::view`] into its rows.
pub fn poll_timelines(state: &mut WatchdogState, snapshot: &[AgentEntry], visible: &HashSet<String>) {
    let now = Instant::now();
    state.timelines.retain(|id, _| snapshot.iter().any(|e| &e.id == id));
    for entry in snapshot {
        let live = !entry.state.is_terminal();
        let is_visible = visible.contains(&entry.id);
        let cache = state.timelines.entry(entry.id.clone()).or_insert_with(|| AgentTimelineCache {
            dir: entry.dir.clone(),
            state: Some((TimelineReader::new(&entry.dir), Vec::new())),
            pending: None,
            last_read: None,
            view: None,
            counters: (0, 0, 0),
            failure_runs: (0, 0),
            expect: None,
            unknown: None,
            recorded: RecordedCalls::default(),
            durations: TranscriptDurations::default(),
            final_read: false,
            unknown_cache: UnknownCache::default(),
            planned_steps: None,
            terminal_steps: None,
        });
        // Collect a finished read first: it hands back the reader and lines.
        if cache.pending.as_ref().is_some_and(|h| h.is_finished()) {
            if let Some(handle) = cache.pending.take() {
                match futures_util::FutureExt::now_or_never(handle) {
                    Some(Ok((reader, lines, view, counters, runs, expect, unknown, seen, durations, unknown_cache, planned, terminal_steps))) => {
                        cache.planned_steps = Some(planned);
                        cache.terminal_steps = terminal_steps;
                        cache.recorded = seen;
                        cache.durations = durations;
                        cache.unknown_cache = unknown_cache;
                        cache.unknown = unknown;
                        cache.expect = expect;
                        cache.counters = counters;
                        cache.failure_runs = runs;
                        cache.state = Some((reader, lines));
                        cache.view = Some(view);
                    }
                    // A panicked read lost its reader; start again from byte 0.
                    // The journal's `(proc, seq)` keys keep a repeat harmless.
                    _ => cache.state = Some((TimelineReader::new(&cache.dir), Vec::new())),
                }
            }
        }
        if live {
            cache.final_read = false;
            cache.terminal_steps = None;
        }
        let due = if live { timeline_scan_due(cache.last_read, now, is_visible, true) } else { !cache.final_read };
        if cache.pending.is_some() || !due {
            continue;
        }
        let Some((mut reader, mut lines)) = cache.state.take() else { continue };
        cache.last_read = Some(now);
        cache.final_read = !live;
        let dir = cache.dir.clone();
        let now_mono = crate::agent::worker_timeline::mono_now();
        let key = state.key.clone_handle();
        let transcript = dir.join("transcript.jsonl");
        let mut seen = std::mem::take(&mut cache.recorded);
        let mut durations = std::mem::take(&mut cache.durations);
        let mut unknown_cache = std::mem::take(&mut cache.unknown_cache);
        let prev_expect = cache.expect.clone();
        let known_plan = cache.planned_steps;
        cache.pending = Some(tokio::task::spawn_blocking(move || {
            let view = read_timeline(&dir, &mut reader, &mut lines, now_mono);
            let counters = retry_counters(&lines, now_mono);
            let runs = failure_runs(&transcript, &key, 0);
            // Successful calls feed the baseline (design §3.2, §6.7):
            // foreground calls from the transcript and job lanes from the
            // journal, both under `tool = bash` for shell commands. Each call
            // once; written on the background writer thread.
            let repo = repo_label(&dir);
            if let Some(repo) = &repo {
                let mut samples = durations.poll(&transcript, &lines, repo);
                samples.extend(durations.completed_jobs(&lines, repo));
                submit_samples(seen.fresh(samples));
            }
            // The baseline of the span `tool_overrun` judges, looked up once
            // per tool call and reused while it runs.
            let expect = repo.as_ref().and_then(|repo| {
                let span = (view.proc, active_tool(&view)?.id);
                if let Some(previous) = prev_expect.filter(|(at, _)| *at == span) {
                    return Some(previous);
                }
                let (tool, class) = active_baseline_key(&view, &lines, &durations)?;
                lookup_expect(repo, &tool, &class).map(|x| (span, x))
            });
            // Reconciled unknown share (design §5.1, §3.2 unknown_high) from
            // the lines already in memory — never a full journal re-read
            // (finding 10).
            let unknown = unknown_share(&lines, &mut unknown_cache, Instant::now());
            let planned = known_plan.unwrap_or_else(|| {
                crate::agent::brief::load_plan(&dir).map(|p| p.steps.len() as u64)
            });
            // Terminal completeness follows durable submissions, not the
            // lossy journal (or just the latest continuation's records).
            let terminal_steps = planned.filter(|_| !live).map(|total| {
                let done = crate::agent::brief::submitted_steps(&dir, total as usize).count_ones();
                (u64::from(done), total)
            });
            (reader, lines, view, counters, runs, expect, unknown, seen, durations, unknown_cache, planned, terminal_steps)
        }));
    }
}

/// The deterministic scan for this tick. `snap` is the registry snapshot,
/// `idle_secs` the value of `NANOPI_STREAM_IDLE_TIMEOUT_SECS` when set.
///
/// Runs on every tick, but reads files at most once per
/// `WARNING_SCAN_INTERVAL` and only while an agent is live, so a failing
/// worker is reported within one interval. Agents with a live timeline go
/// through the rules and the dedup notifier; legacy workers (no timeline)
/// keep `deterministic_warning`, queued once per failure state
/// (`id:warning`). Notify only: nothing is cancelled, killed or steered.
pub fn scan(state: &mut WatchdogState, snap: &[AgentEntry], now: Instant, idle_secs: Option<u64>) -> ScanOutput {
    let mut out = ScanOutput::default();
    let live = snap.iter().filter(|e| !e.state.is_terminal()).count();
    // An agent that is no longer live (ended, or gone from the registry)
    // gets no repeat and no `cleared` line: its keys are dropped silently,
    // even when no other agent is live to trigger a full scan.
    let live_ids: HashSet<&str> = snap.iter().filter(|e| !e.state.is_terminal()).map(|e| e.id.as_str()).collect();
    state.notifier.retain_agents(&live_ids);
    let terminal = state.cfg.enabled && snap.iter().any(|e| e.state.is_terminal()
        && state.timelines.get(&e.id).is_some_and(|c| c.terminal_steps.is_some()));
    if live == 0 && !terminal {
        state.info.clear();
    }
    if !warning_scan_due(state.scan_at, now, live + usize::from(terminal)) {
        return out;
    }
    state.scan_at = Some(now);
    let statuses = if live > 0 { snapshot(snap, now) } else { Vec::new() };
    let mut thresholds = Thresholds::from_config(&state.cfg);
    // stream_silence: max(floor, 0.5 x the adapter's idle timeout) (design §3.2).
    thresholds.stream_silence_ms = stream_silence_threshold(thresholds.stream_silence_ms, idle_secs);
    let mut findings = Vec::new();
    for st in &statuses {
        // A queued agent has not started: nothing to judge, nothing to say.
        if snap.iter().any(|e| e.id == st.id && e.state == crate::agent_registry::AgentState::Queued) {
            continue;
        }
        // New rules supersede the legacy warning when a live view exists
        // (design §3.3); legacy workers keep `deterministic_warning`.
        let cache = state.timelines.get(&st.id);
        match cache.and_then(|c| c.view.clone()) {
            Some(view) if state.cfg.enabled => {
                let view_dead = view.liveness == crate::agent::worker_timeline::Liveness::Dead;
                let (retries, wait, cont) = cache.map_or((0, 0, 0), |c| c.counters);
                let (edit, same) = cache.map_or((0, 0), |c| c.failure_runs);
                let ev = Evidence {
                    agent: st.id.clone(),
                    // Suspend/resume or a wall-clock step in the live
                    // process: heartbeat rules hold off (design T25).
                    clock_jump: view.clock_jump,
                    tool_has_output: tool_has_output(&view),
                    view: Some(view),
                    retries_10m: retries,
                    retry_wait_ms: wait,
                    continuations: cont,
                    edit_failures: edit,
                    same_call_failures: same,
                    unknown_pct: cache.and_then(|c| c.unknown).and_then(|u| u.0),
                    unknown_ms: cache.and_then(|c| c.unknown).map_or(0, |u| u.1),
                    coverage_ms: cache.and_then(|c| c.unknown).map_or(0, |u| u.2),
                    // Only the expectation for the span still running.
                    tool_expect: state_expect(cache),
                    // Only worth a read once the process is gone.
                    report_terminal: view_dead
                        && snap.iter().find(|e| e.id == st.id).is_some_and(|e| report_is_terminal(&e.dir)),
                    planned_steps: cache.and_then(|c| c.planned_steps.flatten()),
                    // Same: only a dead process can be mistaken for a lost one.
                    auto_continuing: view_dead
                        && snap.iter().find(|e| e.id == st.id)
                            .is_some_and(|e| super::evidence::auto_continue_pending(&e.dir, crate::provider::health::now())),
                    ..Default::default()
                };
                findings.extend(evaluate(&ev, &thresholds));
            }
            Some(_) => {}
            None => {
                if let Some(w) = deterministic_warning(st) {
                    if state.warned.insert(format!("{}:{w}", st.id)) {
                        out.lines.push((format!("⚠ {} · {w}", st.id), Tone::Warn));
                        out.line_agents.push(st.id.clone());
                    }
                }
            }
        }
    }
    // steps_unreported: the final archive read found missing submissions.
    // Info, shown in place even when no other worker is live.
    if state.cfg.enabled {
        for entry in snap.iter().filter(|e| e.state.is_terminal()) {
            let Some(cache) = state.timelines.get(&entry.id) else { continue };
            let Some((done, total)) = cache.terminal_steps else { continue };
            findings.extend(super::rules::steps_unreported(&entry.id, cache.view.as_ref(), done, total));
        }
    }
    // Info findings are shown in place only: rebuilt every scan, so a
    // condition that went away disappears with no line anywhere.
    state.info.clear();
    for f in findings.iter().filter(|f| f.severity == Severity::Info) {
        let notes = state.info.entry(f.agent.clone()).or_default();
        let note = InfoNote { short: short_note(f), message: f.message.clone() };
        if !notes.contains(&note) {
            notes.push(note);
        }
    }
    // Dedup per `(dispatch, rule, scope)` (design §3.1): each finding
    // carries its real dispatch id and span/lane scope; "watchdog" only
    // names this scan group. A warning goes to the scrollback; its first
    // report also goes, as one note, to the orchestrator's outbox. A
    // `cleared` line (only for a reported warning) is scrollback only.
    for notice in state.notifier.observe("watchdog", &findings, now) {
        match notice {
            Notice::Report { message, severity, first, agent, key, observed } => {
                // Several nanopi processes may watch this run: only the one
                // that claims the marker says it.
                let wall = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                if let Some(dir) = run_dir_of(snap, &agent) {
                    if !claim_marker(&dir, &key, &report_kind(first, observed, wall, state.occurrences.get(&key).copied().unwrap_or(0))) {
                        continue;
                    }
                }
                let tone = if severity == Severity::Warn { Tone::Warn } else { Tone::Info };
                out.lines.push((format!("⊙ {message}"), tone));
                out.line_agents.push(agent);
                if first && severity == Severity::Warn {
                    out.registry.push(format!("[watchdog] {message}"));
                }
            }
            Notice::Cleared { message, agent, key } => {
                // One `clr<n>` marker per clearing of the key.
                let n = state.occurrences.entry(key.clone()).or_insert(0);
                let kind = format!("clr{n}");
                *n += 1;
                if let Some(dir) = run_dir_of(snap, &agent) {
                    if !claim_marker(&dir, &key, &kind) {
                        continue;
                    }
                }
                out.lines.push((format!("⊙ {message}"), Tone::Info));
                out.line_agents.push(agent);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// No live agent: the scan never reads files and returns nothing.
    #[test]
    fn scan_is_idle_without_live_agents() {
        let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
        let out = scan(&mut state, &[], Instant::now(), None);
        assert_eq!(out, ScanOutput::default());
        assert!(state.scan_at.is_none());
    }

    fn live_entry(dir: &std::path::Path, now: Instant) -> AgentEntry {
        AgentEntry {
            route: Default::default(),
            id: "a3".into(),
            pid: None,
            transcript_start: None,
            state: crate::agent_registry::AgentState::Running,
            started: now - Duration::from_secs(5),
            finished: None,
            dir: dir.to_path_buf(),
        }
    }

    /// Put a ready view into the state, as a finished background read would.
    fn with_view(state: &mut WatchdogState, entry: &AgentEntry, view: LiveView) {
        state.timelines.insert(
            entry.id.clone(),
            AgentTimelineCache {
                dir: entry.dir.clone(),
                state: None,
                pending: None,
                last_read: Some(Instant::now()),
                view: Some(view),
                counters: (0, 0, 0),
                expect: None,
                unknown: None,
                recorded: RecordedCalls::default(),
                durations: TranscriptDurations::default(),
                final_read: false,
                failure_runs: (0, 0),
                unknown_cache: UnknownCache::default(),
                planned_steps: None,
                terminal_steps: None,
            },
        );
    }

    #[test]
    fn terminal_info_is_visible_with_no_live_workers() {
        let dir = tempfile::tempdir().unwrap();
        let now = Instant::now();
        let mut entry = live_entry(dir.path(), now);
        entry.state = crate::agent_registry::AgentState::Stopped;
        let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
        with_view(&mut state, &entry, LiveView::default());
        state.timelines.get_mut(&entry.id).unwrap().terminal_steps = Some((1, 2));
        let out = scan(&mut state, std::slice::from_ref(&entry), now, None);
        assert!(out.lines.is_empty() && out.registry.is_empty());
        assert_eq!(state.info_line(&entry.id).as_deref(), Some("⊙ a3: steps_unreported: 1/2 planned steps submitted"));
    }

    fn headers_open(started: u64, req: u32, span: u32) -> Vec<TimelineLine> {
        use crate::agent::worker_timeline::{Id, Ids, Kind, Phase};
        let p = Id::from_hex("01000000000000000000000000000001").unwrap();
        vec![
            TimelineLine::new(Kind::Boot, p, 1, 0),
            TimelineLine::new(Kind::Begin, p, 2, started).span(span, Phase::Headers).ids(Ids { req: Some(req), ..Ids::default() }),
        ]
    }

    /// Rule 1/2/6: an info finding (headers_slow) never reaches the
    /// scrollback or the registry; it is the agent's info marker while it
    /// holds and vanishes, with no `cleared`, when it is gone. A second slow
    /// request of the same agent is the same key.
    #[test]
    fn info_stays_off_the_scrollback_and_registry_and_shows_in_place() {
        use crate::agent::worker_timeline::live_view;
        let dir = tempfile::tempdir().unwrap();
        let now = Instant::now();
        let entry = live_entry(dir.path(), now);
        let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
        with_view(&mut state, &entry, live_view(&headers_open(0, 1, 0), 50_000));
        let out = scan(&mut state, std::slice::from_ref(&entry), now, None);
        assert!(out.lines.is_empty() && out.registry.is_empty(), "{out:?}");
        assert_eq!(state.info_marker("a3").as_deref(), Some("⊙ headers_slow 50s"));
        assert!(state.info_line("a3").unwrap().contains("waiting 50s for response headers"));
        // Another slow request: still nothing out, still one marker.
        with_view(&mut state, &entry, live_view(&headers_open(0, 2, 5), 70_000));
        let out = scan(&mut state, std::slice::from_ref(&entry), now + Duration::from_secs(1), None);
        assert_eq!(out, ScanOutput::default());
        assert_eq!(state.info_notes("a3").len(), 1);
        // Condition gone: marker gone, no cleared line.
        with_view(&mut state, &entry, LiveView { liveness: crate::agent::worker_timeline::Liveness::Alive, has_worker: true, ..LiveView::default() });
        let out = scan(&mut state, std::slice::from_ref(&entry), now + Duration::from_secs(2), None);
        assert_eq!(out, ScanOutput::default(), "no cleared for info");
        assert!(state.info_marker("a3").is_none());
        assert!(state.info_line("a3").is_none());
    }

    /// Rule 1/6: a warning goes to the scrollback and to the registry once;
    /// its cooldown repeat is scrollback only; its `cleared` is scrollback only.
    #[test]
    fn warn_reaches_the_registry_exactly_once() {
        use crate::agent::worker_timeline::{live_view, Id, Kind};
        let dir = tempfile::tempdir().unwrap();
        let now = Instant::now();
        let entry = live_entry(dir.path(), now);
        let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
        let p = Id::from_hex("01000000000000000000000000000001").unwrap();
        let boot = vec![TimelineLine::new(Kind::Boot, p, 1, 0)];
        with_view(&mut state, &entry, live_view(&boot, 181_000));
        let out = scan(&mut state, std::slice::from_ref(&entry), now, None);
        assert_eq!(out.registry, vec!["[watchdog] a3: no heartbeat for 3m01s but the process is alive".to_string()]);
        assert_eq!(out.lines.len(), 1);
        assert_eq!(out.lines[0].1, Tone::Warn);
        assert!(state.info_marker("a3").is_none(), "a warning is not an info marker");
        for s in 1..=5u64 {
            let out = scan(&mut state, std::slice::from_ref(&entry), now + Duration::from_secs(s), None);
            assert_eq!(out, ScanOutput::default(), "scan {s}");
        }
        let later = now + crate::watchdog::WATCHDOG_COOLDOWN + Duration::from_secs(6);
        let out = scan(&mut state, std::slice::from_ref(&entry), later, None);
        assert_eq!(out.lines.len(), 1, "cooldown repeat in the scrollback");
        assert!(out.registry.is_empty(), "but not a second registry note");
        with_view(&mut state, &entry, live_view(&boot, 1_000));
        let out = scan(&mut state, std::slice::from_ref(&entry), later + Duration::from_secs(1), None);
        assert_eq!(out.lines, vec![("⊙ a3: heartbeat_lost_alive cleared".to_string(), Tone::Info)]);
        assert!(out.registry.is_empty(), "cleared is scrollback only");
    }

    /// The running tool's expected duration is shown only for the span it
    /// was looked up for and only with a baseline; `tool_overrun` uses the
    /// same expectation and names the class and the usual time.
    #[test]
    fn expected_duration_follows_the_running_span() {
        use crate::agent::worker_timeline::{live_view, Id, Kind, Phase, ToolKind};
        let dir = tempfile::tempdir().unwrap();
        let now = Instant::now();
        let entry = live_entry(dir.path(), now);
        let p = Id::from_hex("01000000000000000000000000000001").unwrap();
        let lines = vec![
            TimelineLine::new(Kind::Boot, p, 1, 0),
            TimelineLine::new(Kind::Begin, p, 2, 0).span(4, Phase::Tool).tool(ToolKind::Bash),
        ];
        let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
        with_view(&mut state, &entry, live_view(&lines, 72_000));
        assert!(state.expect_line("a3").is_none(), "no baseline: nothing shown");
        let x = |calls| ToolExpect { class: "cargo test".into(), calls, avg_ms: 45_000 };
        state.timelines.get_mut("a3").unwrap().expect = Some(((Some(p), 4), x(0)));
        assert!(state.expect_line("a3").is_none(), "a class with no calls shows nothing");
        state.timelines.get_mut("a3").unwrap().expect = Some(((Some(p), 4), x(7)));
        assert_eq!(state.expect_line("a3").as_deref(), Some("cargo test · 1m12s / expected ~45s"));
        assert_eq!(state.expect_hint("a3").as_deref(), Some("expected ~45s"));
        // Another span is running now: the cached expectation is stale.
        state.timelines.get_mut("a3").unwrap().expect = Some(((Some(p), 3), x(7)));
        assert!(state.expect_line("a3").is_none());

        // 6m10s against ~45s: past max(2m15s, 2m45s) = info, shown in place.
        state.timelines.get_mut("a3").unwrap().expect = Some(((Some(p), 4), x(7)));
        state.timelines.get_mut("a3").unwrap().view = Some(live_view(&lines, 370_000));
        let out = scan(&mut state, std::slice::from_ref(&entry), now, None);
        assert!(out.lines.iter().all(|(l, _)| !l.contains("cargo test")), "info stays off the scrollback: {out:?}");
        let line = state.info_line("a3").unwrap();
        assert!(line.contains("a3: cargo test running 6m10s, usually ~45s"), "{line}");
    }

    /// Rule 4: `report.md` front matter with a terminal state is read as such.
    #[test]
    fn report_front_matter_terminal_state_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!report_is_terminal(dir.path()), "no report yet");
        std::fs::write(dir.path().join("report.md"), "---\nid: a3\nstate: running\n---\n").unwrap();
        assert!(!report_is_terminal(dir.path()));
        std::fs::write(dir.path().join("report.md"), "---\nid: a3\nstate: done\nended: x\n---\n# Report\n").unwrap();
        assert!(report_is_terminal(dir.path()));
    }

    /// Rule 4 end to end: a dead worker whose report says done is not reported.
    #[test]
    fn dead_worker_with_a_done_report_is_not_reported() {
        use crate::agent::worker_timeline::{live_view, Id, Kind, Outcome};
        let dir = tempfile::tempdir().unwrap();
        let now = Instant::now();
        let entry = live_entry(dir.path(), now);
        let sup = Id::from_hex("09000000000000000000000000000009").unwrap();
        let child = Id::from_hex("01000000000000000000000000000001").unwrap();
        let d = Id::from_hex("07000000000000000000000000000007").unwrap();
        let lines = vec![
            TimelineLine::new(Kind::RunStart, sup, 0, 0).dispatch(d),
            TimelineLine::new(Kind::ProcStart, sup, 1, 0).dispatch(d).target(child),
            TimelineLine::new(Kind::Boot, child, 0, 0),
            TimelineLine::new(Kind::ProcExit, sup, 2, 1_000).dispatch(d).target(child).outcome(Outcome::Ok),
        ];
        std::fs::write(dir.path().join("report.md"), "---\nid: a3\nstate: done\n---\n").unwrap();
        let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
        with_view(&mut state, &entry, live_view(&lines, 120_000));
        assert_eq!(scan(&mut state, std::slice::from_ref(&entry), now, None), ScanOutput::default());
        // Without the report it would be reported.
        std::fs::remove_file(dir.path().join("report.md")).unwrap();
        let out = scan(&mut state, std::slice::from_ref(&entry), now + Duration::from_secs(1), None);
        assert_eq!(out.registry.len(), 1, "{out:?}");
    }

    /// A legacy worker (no timeline) with repeated provider failures warns
    /// once per failure state, inside the scan interval gate.
    #[test]
    fn legacy_worker_warns_once_through_the_scan() {
        let dir = tempfile::tempdir().unwrap();
        let ev = |at: u64, kind: &str| serde_json::json!({"at": at, "kind": kind, "category": "rate limited", "attempt": 1}).to_string();
        let now_ms = crate::provider::health::now();
        let body = [ev(now_ms - 3_000, "attempt_start"), ev(now_ms - 2_000, "provider_failure"), ev(now_ms - 1_000, "provider_failure")]
            .join("\n") + "\n";
        std::fs::write(dir.path().join(crate::agent::worker_events::FILE), body).unwrap();
        let now = Instant::now();
        let entry = AgentEntry {
            route: Default::default(),
            id: "a1".into(),
            pid: None,
            transcript_start: None,
            state: crate::agent_registry::AgentState::Running,
            started: now - Duration::from_secs(5),
            finished: None,
            dir: dir.path().to_path_buf(),
        };
        let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
        let out = scan(&mut state, std::slice::from_ref(&entry), now, None);
        assert_eq!(out.lines.len(), 1, "{out:?}");
        assert!(out.lines[0].0.starts_with("⚠ a1 · 2 provider failures"), "{out:?}");
        assert_eq!(out.lines[0].1, Tone::Warn);
        assert!(out.registry.is_empty(), "legacy warnings stay in the scrollback");
        // Inside the interval: no scan at all.
        assert_eq!(scan(&mut state, std::slice::from_ref(&entry), now + Duration::from_millis(120), None), ScanOutput::default());
        // Next interval, same state: not repeated.
        let later = now + super::super::evidence::WARNING_SCAN_INTERVAL;
        assert!(scan(&mut state, std::slice::from_ref(&entry), later, None).lines.is_empty());
    }

    /// A queued agent is not judged, however stale its (pre-queue) view is.
    #[test]
    fn queued_agent_is_not_reported() {
        use crate::agent::worker_timeline::{live_view, Id, Kind};
        let dir = tempfile::tempdir().unwrap();
        let now = Instant::now();
        let mut entry = live_entry(dir.path(), now);
        entry.state = crate::agent_registry::AgentState::Queued;
        let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
        let p = Id::from_hex("01000000000000000000000000000001").unwrap();
        with_view(&mut state, &entry, live_view(&[TimelineLine::new(Kind::Boot, p, 1, 0)], 181_000));
        assert_eq!(scan(&mut state, std::slice::from_ref(&entry), now, None), ScanOutput::default());
        entry.state = crate::agent_registry::AgentState::Running;
        let out = scan(&mut state, std::slice::from_ref(&entry), now + Duration::from_secs(1), None);
        assert_eq!(out.registry.len(), 1, "the same view is judged once it runs: {out:?}");
    }

    /// An agent that ended gets no `cleared` line and no later repeat, even
    /// with no other live agent to drive a scan.
    #[test]
    fn ended_agent_gets_no_cleared_or_repeat() {
        use crate::agent::worker_timeline::{live_view, Id, Kind};
        let dir = tempfile::tempdir().unwrap();
        let now = Instant::now();
        let mut entry = live_entry(dir.path(), now);
        let mut state = WatchdogState::new(crate::config::WatchdogConfig::default());
        let p = Id::from_hex("01000000000000000000000000000001").unwrap();
        with_view(&mut state, &entry, live_view(&[TimelineLine::new(Kind::Boot, p, 1, 0)], 181_000));
        let out = scan(&mut state, std::slice::from_ref(&entry), now, None);
        assert_eq!(out.line_agents, vec!["a3".to_string()]);
        assert_eq!(out.lines.len(), 1);
        entry.state = crate::agent_registry::AgentState::Completed;
        assert_eq!(scan(&mut state, std::slice::from_ref(&entry), now + Duration::from_secs(2), None), ScanOutput::default());
        assert_eq!(state.notifier.active(), 0);
        // Running again (a reactivation) is a fresh anomaly, not a repeat or clear.
        entry.state = crate::agent_registry::AgentState::Running;
        let out = scan(&mut state, std::slice::from_ref(&entry), now + crate::watchdog::WATCHDOG_COOLDOWN * 2, None);
        assert!(out.lines.iter().all(|(l, _)| !l.contains("cleared")), "{out:?}");
    }

    /// Two nanopi processes watching the same run print and send the
    /// warning once between them; a later cooldown repeat is also once.
    #[test]
    fn two_processes_on_one_run_report_once() {
        use crate::agent::worker_timeline::{live_view, Id, Kind};
        let run = tempfile::tempdir().unwrap();
        std::fs::write(run.path().join("run.pid"), std::process::id().to_string()).unwrap();
        let agent_dir = run.path().join("a3");
        std::fs::create_dir(&agent_dir).unwrap();
        let now = Instant::now();
        let entry = live_entry(&agent_dir, now);
        let p = Id::from_hex("01000000000000000000000000000001").unwrap();
        let view = live_view(&[TimelineLine::new(Kind::Boot, p, 1, 0)], 181_000);
        let mut a = WatchdogState::new(crate::config::WatchdogConfig::default());
        let mut b = WatchdogState::new(crate::config::WatchdogConfig::default());
        with_view(&mut a, &entry, view.clone());
        with_view(&mut b, &entry, view);
        let oa = scan(&mut a, std::slice::from_ref(&entry), now, None);
        let ob = scan(&mut b, std::slice::from_ref(&entry), now, None);
        assert_eq!(oa.registry.len() + ob.registry.len(), 1, "{oa:?} {ob:?}");
        assert_eq!(oa.lines.len() + ob.lines.len(), 1);
        // Cooldown repeat: one line between them, still no second registry note.
        let later = now + crate::watchdog::WATCHDOG_COOLDOWN + Duration::from_secs(6);
        let oa = scan(&mut a, std::slice::from_ref(&entry), later, None);
        let ob = scan(&mut b, std::slice::from_ref(&entry), later, None);
        assert_eq!(oa.lines.len() + ob.lines.len(), 1, "{oa:?} {ob:?}");
        assert!(oa.registry.is_empty() && ob.registry.is_empty());
        let markers = std::fs::read_dir(run.path()).unwrap().filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(".watchdog-")).count();
        assert_eq!(markers, 2, "first + one repeat");
    }

    /// A notice still queued for an idle prompt is dropped once its agent ended.
    #[test]
    fn queued_lines_of_an_ended_agent_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let now = Instant::now();
        let mut entry = live_entry(dir.path(), now);
        let mut lines = vec![
            ("⊙ a3: x".to_string(), 1u8, "a3".to_string()),
            ("legacy".to_string(), 2u8, String::new()),
            ("⊙ a9: y".to_string(), 3u8, "a9".to_string()),
        ];
        drop_ended_lines(&mut lines, std::slice::from_ref(&entry));
        assert_eq!(lines.iter().map(|l| l.2.as_str()).collect::<Vec<_>>(), ["a3", ""], "a9 is not in the registry, a3 is live");
        entry.state = crate::agent_registry::AgentState::Completed;
        drop_ended_lines(&mut lines, std::slice::from_ref(&entry));
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].0, "legacy");
    }
}
