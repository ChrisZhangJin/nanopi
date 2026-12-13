//! Deterministic watchdog for background agents (design §3).
//!
//! While agents dispatched from the TUI are live, the watchdog reads only
//! local state (each worker's timeline journal, its transcript tail and its
//! provider events) and applies fixed rules with configurable thresholds
//! (`[watchdog]`). It never calls a model and never stops, steers or
//! messages an agent: findings are printed to the scrollback and, deduplicated,
//! sent to the orchestrator as notes. The user (or the orchestrator) decides.
//!
//! - [`rules`]: the rule catalog, thresholds and the pure `evaluate`.
//! - [`notifier`]: per-`(dispatch, rule, scope)` dedup of warnings and their
//!   `cleared` lines; info findings stay silent there.
//! - [`baseline`]: in-memory argument fingerprints and the tool duration
//!   baseline (`tool_durations` in `crate::stats`, `/stats tools`).
//! - [`evidence`]: reading timelines, transcripts and provider events, and
//!   the legacy provider-failure warning for workers without a timeline.
//! - [`runner`]: per-tick driver state and entry points for the TUI.

pub mod baseline;
pub mod evidence;
pub mod notifier;
pub mod rules;
pub mod runner;

pub use baseline::{
    canonical_json, command_class, lookup_expect, repo_name, submit_samples, RecordedCalls, RunKey,
    ToolExpect, BASELINE_MIN_CALLS,
};
pub use evidence::{
    auto_continue_pending, deterministic_warning, failure_runs, provider_line, read_timeline,
    retry_counters, snapshot, timeline_scan_due, tool_has_output, unknown_share, warning_scan_due,
    AgentStatus, UnknownCache, PROLONGED_CONTINUATIONS, REPEATED_FAILURES, TIMELINE_SCAN_HIDDEN,
    TIMELINE_SCAN_VISIBLE, UNKNOWN_EVERY, WARNING_SCAN_INTERVAL,
};
pub use notifier::{DedupKey, Notice, WatchdogNotifier, WATCHDOG_COOLDOWN};
pub use rules::{
    evaluate, format_hms, overrun_limits, stream_silence_threshold, Evidence, Finding, Rule,
    Severity, Thresholds, Unit, PROCESS_DEAD_GRACE_MS,
};
pub use runner::{
    drop_ended_lines, poll_timelines, repo_label, report_is_terminal, scan, ActiveSpan,
    AgentTimelineCache, InfoNote, ScanOutput, Tone, WatchdogState,
};
