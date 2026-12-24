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
    active_baseline_key, active_tool, lookup_expect, repo_name, submit_samples, RecordedCalls,
    RunKey, ToolExpect, TranscriptDurations,
};
use super::evidence::edits::EditWatch;
use super::evidence::{
    deterministic_warning, failure_runs, read_timeline, retry_counters, snapshot,
    timeline_scan_due, tool_has_output, unknown_share, warning_scan_due, UnknownCache,
};
use super::notifier::{claim_marker, report_kind, Notice, WatchdogNotifier};
use super::rules::{
    evaluate, format_hms, stream_silence_threshold, Evidence, Finding, Severity, Thresholds, Unit,
};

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
    /// The `no_edits` counter; travels with the read like `recorded`.
    edits: EditWatch,
    /// Tool calls without a file change (`None`: the rule does not apply).
    pub calls_without_edit: Option<u64>,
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
    (EditWatch, Option<u64>),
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
        Some(if notes.len() > 1 {
            format!("{} +{}", first.short, notes.len() - 1)
        } else {
            first.short.clone()
        })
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
        Some(format!(
            "{} · {} / expected ~{}",
            crate::mode::agents_strip::display_safe(&expect.class),
            format_hms(ms),
            format_hms(expect.avg_ms)
        ))
    }

    /// Strip-row hint for agent `id`'s running tool: `expected ~45s`.
    pub fn expect_hint(&self, id: &str) -> Option<String> {
        self.tool_expect(id)
            .map(|x| format!("expected ~{}", format_hms(x.avg_ms)))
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
        let mut ids: Vec<&String> = self
            .info
            .iter()
            .filter(|(_, n)| !n.is_empty())
            .map(|(id, _)| id)
            .collect();
        ids.sort();
        let id = ids.first()?;
        let short = &self.info[*id][0].short;
        Some(format!(
            "{id}: {}",
            short.strip_prefix("⊙ ").unwrap_or(short)
        ))
    }

    /// Panel line for agent `id`: every current info message, joined.
    pub fn info_line(&self, id: &str) -> Option<String> {
        let notes = self.info_notes(id);
        if notes.is_empty() {
            return None;
        }
        Some(format!(
            "⊙ {}",
            notes
                .iter()
                .map(|n| n.message.as_str())
                .collect::<Vec<_>>()
                .join(" · ")
        ))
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
    let Ok(file) = std::fs::File::open(dir.join("report.md")) else {
        return false;
    };
    let mut head = String::new();
    if file.take(4096).read_to_string(&mut head).is_err() {
        // A cut UTF-8 sequence at the 4 KiB edge: retry lossily.
        let mut bytes = Vec::new();
        let Ok(file) = std::fs::File::open(dir.join("report.md")) else {
            return false;
        };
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
    snap.iter()
        .find(|e| e.id == agent)
        .and_then(|e| e.dir.parent())
        .map(std::path::Path::to_path_buf)
}

/// Drop queued watchdog lines whose agent is no longer live. Each item is
/// `(text, colour, agent)`; a line with an empty agent belongs to nobody and
/// stays. The TUI holds lines until the prompt is idle, so an agent may end
/// before its old notice is printed.
pub fn drop_ended_lines<C>(lines: &mut Vec<(String, C, String)>, snap: &[AgentEntry]) {
    let live: HashSet<&str> = snap
        .iter()
        .filter(|e| !e.state.is_terminal())
        .map(|e| e.id.as_str())
        .collect();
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
pub fn poll_timelines(
    state: &mut WatchdogState,
    snapshot: &[AgentEntry],
    visible: &HashSet<String>,
) {
    let now = Instant::now();
    state
        .timelines
        .retain(|id, _| snapshot.iter().any(|e| &e.id == id));
    for entry in snapshot {
        let live = !entry.state.is_terminal();
        let is_visible = visible.contains(&entry.id);
        let cache = state
            .timelines
            .entry(entry.id.clone())
            .or_insert_with(|| AgentTimelineCache {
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
                edits: EditWatch::default(),
                calls_without_edit: None,
            });
        // Collect a finished read first: it hands back the reader and lines.
        if cache.pending.as_ref().is_some_and(|h| h.is_finished()) {
            if let Some(handle) = cache.pending.take() {
                match futures_util::FutureExt::now_or_never(handle) {
                    Some(Ok((
                        reader,
                        lines,
                        view,
                        counters,
                        runs,
                        expect,
                        unknown,
                        seen,
                        durations,
                        unknown_cache,
                        planned,
                        terminal_steps,
                        (edits, calls_without_edit),
                    ))) => {
                        cache.edits = edits;
                        cache.calls_without_edit = calls_without_edit;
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
        let due = if live {
            timeline_scan_due(cache.last_read, now, is_visible, true)
        } else {
            !cache.final_read
        };
        if cache.pending.is_some() || !due {
            continue;
        }
        let Some((mut reader, mut lines)) = cache.state.take() else {
            continue;
        };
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
        let mut edits = std::mem::take(&mut cache.edits);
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
            let calls_without_edit = edits.poll(&dir);
            (
                reader,
                lines,
                view,
                counters,
                runs,
                expect,
                unknown,
                seen,
                durations,
                unknown_cache,
                planned,
                terminal_steps,
                (edits, calls_without_edit),
            )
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
pub fn scan(
    state: &mut WatchdogState,
    snap: &[AgentEntry],
    now: Instant,
    idle_secs: Option<u64>,
) -> ScanOutput {
    let mut out = ScanOutput::default();
    let live = snap.iter().filter(|e| !e.state.is_terminal()).count();
    // An agent that is no longer live (ended, or gone from the registry)
    // gets no repeat and no `cleared` line: its keys are dropped silently,
    // even when no other agent is live to trigger a full scan.
    let live_ids: HashSet<&str> = snap
        .iter()
        .filter(|e| !e.state.is_terminal())
        .map(|e| e.id.as_str())
        .collect();
    state.notifier.retain_agents(&live_ids);
    let terminal = state.cfg.enabled
        && snap.iter().any(|e| {
            e.state.is_terminal()
                && state
                    .timelines
                    .get(&e.id)
                    .is_some_and(|c| c.terminal_steps.is_some())
        });
    if live == 0 && !terminal {
        state.info.clear();
    }
    if !warning_scan_due(state.scan_at, now, live + usize::from(terminal)) {
        return out;
    }
    state.scan_at = Some(now);
    let statuses = if live > 0 {
        snapshot(snap, now)
    } else {
        Vec::new()
    };
    let mut thresholds = Thresholds::from_config(&state.cfg);
    // stream_silence: max(floor, 0.5 x the adapter's idle timeout) (design §3.2).
    thresholds.stream_silence_ms =
        stream_silence_threshold(thresholds.stream_silence_ms, idle_secs);
    let mut findings = Vec::new();
    for st in &statuses {
        // A queued agent has not started: nothing to judge, nothing to say.
        if snap
            .iter()
            .any(|e| e.id == st.id && e.state == crate::agent_registry::AgentState::Queued)
        {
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
                        && snap
                            .iter()
                            .find(|e| e.id == st.id)
                            .is_some_and(|e| report_is_terminal(&e.dir)),
                    planned_steps: cache.and_then(|c| c.planned_steps.flatten()),
                    calls_without_edit: cache.and_then(|c| c.calls_without_edit),
                    // Same: only a dead process can be mistaken for a lost one.
                    auto_continuing: view_dead
                        && snap.iter().find(|e| e.id == st.id).is_some_and(|e| {
                            super::evidence::auto_continue_pending(
                                &e.dir,
                                crate::provider::health::now(),
                            )
                        }),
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
            let Some(cache) = state.timelines.get(&entry.id) else {
                continue;
            };
            let Some((done, total)) = cache.terminal_steps else {
                continue;
            };
            findings.extend(super::rules::steps_unreported(
                &entry.id,
                cache.view.as_ref(),
                done,
                total,
            ));
        }
    }
    // Info findings are shown in place only: rebuilt every scan, so a
    // condition that went away disappears with no line anywhere.
    state.info.clear();
    for f in findings.iter().filter(|f| f.severity == Severity::Info) {
        let notes = state.info.entry(f.agent.clone()).or_default();
        let note = InfoNote {
            short: short_note(f),
            message: f.message.clone(),
        };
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
            Notice::Report {
                message,
                severity,
                first,
                escalated,
                agent,
                key,
                observed,
            } => {
                // Several nanopi processes may watch this run: only the one
                // that claims the marker says it.
                let wall = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                if let Some(dir) = run_dir_of(snap, &agent) {
                    if !claim_marker(
                        &dir,
                        &key,
                        &report_kind(
                            first,
                            observed,
                            wall,
                            state.occurrences.get(&key).copied().unwrap_or(0),
                        ),
                    ) {
                        continue;
                    }
                }
                let tone = if severity == Severity::Warn {
                    Tone::Warn
                } else {
                    Tone::Info
                };
                out.lines.push((format!("⊙ {message}"), tone));
                out.line_agents.push(agent);
                if (first || escalated) && severity == Severity::Warn {
                    out.registry.push(format!("[watchdog] {message}"));
                }
            }
            Notice::Cleared {
                message,
                agent,
                key,
            } => {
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
mod tests;
