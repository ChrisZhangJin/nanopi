//! Watchdog notification dedup (design §3.1): one report per
//! `(dispatch, rule, scope)`, again only on doubling or after the cooldown,
//! and one `cleared` line when a reported warning goes away. Memory only.
//!
//! Only `warn` findings produce notices. An `info` finding is tracked (so a
//! later escalation of the same key is recognised) but never reported and
//! never cleared out loud: info is shown in place, on the agent's strip row
//! and panel, by the runner.

use std::time::{Duration, Instant};

use super::rules::{Finding, Rule, Severity};

/// Re-report cooldown for a finding that stays over threshold (design §3.1).
pub const WATCHDOG_COOLDOWN: Duration = Duration::from_secs(10 * 60);

/// Two reports of the same agent and rule closer than this are one: a second
/// scope (another tool span, a new process) of an anomaly already announced a
/// moment ago adds nothing for the reader.
pub const WATCHDOG_REPEAT_WINDOW: Duration = Duration::from_secs(30);

/// Claim the right to announce one notice of `key` across every nanopi
/// process watching the same run. `run_dir` is the run's archive directory
/// (the parent of the agent dirs); the claim is an atomic `create_new` of a
/// small marker file in it, so exactly one process wins. `kind` tells the
/// notice apart (`first`, `r<n>` for a repeat, `clr`). Returns `true` when
/// this process may print: it won, or the claim cannot be made (not a run
/// directory, I/O error), in which case the watchdog fails open.
pub fn claim_marker(run_dir: &std::path::Path, key: &DedupKey, kind: &str) -> bool {
    // Only a real run directory (it carries `run.pid`) gets markers.
    if !run_dir.join("run.pid").is_file() {
        return true;
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.dispatch.bytes().chain([0]).chain(key.scope.bytes()) {
        h = (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
    }
    let name = format!(".watchdog-{}-{h:016x}-{kind}", key.rule.label());
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(run_dir.join(name))
    {
        Ok(mut f) => {
            use std::io::Write;
            let _ = writeln!(f, "{}", std::process::id());
            true
        }
        Err(e) => e.kind() != std::io::ErrorKind::AlreadyExists,
    }
}

/// Marker kind of a report: the first one, or a repeat (doubling or
/// cooldown) told apart by the magnitude of the observed value and a
/// cooldown-sized time bucket, so two processes agree on it.
/// `occurrence` counts how often this key has cleared before, so a condition
/// that comes back later is announced again.
pub fn report_kind(first: bool, observed: u64, wall_secs: u64, occurrence: u32) -> String {
    if first {
        format!("first{occurrence}")
    } else {
        format!(
            "r{occurrence}-{}-{}",
            64 - observed.leading_zeros(),
            wall_secs / WATCHDOG_COOLDOWN.as_secs()
        )
    }
}

/// Dedup key `(dispatch, rule, scope)` (design §3.1). `scope` is the agent id
/// or the tool/job lane the finding is about.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DedupKey {
    pub dispatch: String,
    pub rule: Rule,
    pub scope: String,
}

#[derive(Debug, Clone)]
struct Reported {
    /// Observed value at the last report: the next report needs it doubled.
    observed: u64,
    at: Instant,
    /// Scan group that produced the key: only that group's scans clear it.
    group: String,
    /// Agent id, for the `cleared` line.
    agent: String,
    /// A `warn` report went out for this key: only such keys get a
    /// `cleared` line, and the first one is the one that reaches the
    /// orchestrator.
    warned: bool,
    /// The key was warned but its report was folded into a recent report of
    /// the same agent and rule: it never reached the reader, so it has no
    /// `cleared` line either.
    folded: bool,
}

/// What the notifier wants printed this tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// A new or escalated `warn` finding: a scrollback line. `first` marks
    /// the key's first warn report, the only one sent to the orchestrator
    /// (one note per anomaly); repeats on doubling or cooldown are
    /// scrollback only.
    Report {
        key: DedupKey,
        agent: String,
        severity: Severity,
        message: String,
        first: bool,
        /// `no_edits` reached its second stage, whose advice differs: the
        /// orchestrator is told again.
        escalated: bool,
        observed: u64,
    },
    /// A reported warning has cleared: one scrollback line, nothing more.
    Cleared {
        key: DedupKey,
        agent: String,
        message: String,
    },
}

/// Deduplicates findings across scans (design §3.1). Memory only.
///
/// A `warn` key reports once when first seen at warn. It reports again only
/// when its observed value strictly grows to at least double the last report
/// (a zero-observed finding such as `process_dead` therefore reports once),
/// or after [`WATCHDOG_COOLDOWN`] while the condition still holds. When it
/// stops holding, one `Cleared` is emitted — only for keys that were reported
/// at warn. `info` findings never produce a notice.
#[derive(Debug, Default)]
pub struct WatchdogNotifier {
    active: std::collections::HashMap<DedupKey, Reported>,
    /// When a report of `(dispatch, agent, rule)` last went out, whatever its scope.
    recent: std::collections::HashMap<(String, String, Rule), Instant>,
}

impl WatchdogNotifier {
    /// Silently drop every key of an agent that is not in `live` (it ended
    /// or left the registry): its old warnings are neither repeated nor
    /// cleared out loud, and its repeat window goes with it.
    /// Returns the agents that had any state dropped.
    pub fn retain_agents(&mut self, live: &std::collections::HashSet<&str>) -> Vec<String> {
        let mut gone: Vec<String> = self
            .active
            .values()
            .filter(|r| !live.contains(r.agent.as_str()))
            .map(|r| r.agent.clone())
            .chain(
                self.recent
                    .keys()
                    .filter(|(_, a, _)| !live.contains(a.as_str()))
                    .map(|(_, a, _)| a.clone()),
            )
            .collect();
        gone.sort();
        gone.dedup();
        self.active.retain(|_, r| live.contains(r.agent.as_str()));
        self.recent
            .retain(|(_, agent, _), _| live.contains(agent.as_str()));
        gone
    }

    /// Feed the findings of one complete scan. `group` names the scan (the
    /// TUI's watchdog pass); a finding's own `dispatch` and `scope` form the
    /// key, and `group` stands in for an unknown dispatch. Keys of this group
    /// that are not found again clear. Returns the notices, in a stable order.
    pub fn observe(&mut self, group: &str, findings: &[Finding], now: Instant) -> Vec<Notice> {
        let mut notices = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for f in findings {
            let dispatch = if f.dispatch.is_empty() {
                group.to_string()
            } else {
                f.dispatch.clone()
            };
            let scope = if f.scope.is_empty() {
                f.agent.clone()
            } else {
                f.scope.clone()
            };
            let key = DedupKey {
                dispatch,
                rule: f.rule,
                scope,
            };
            if !seen.insert(key.clone()) {
                continue;
            }
            if f.severity == Severity::Info {
                // Tracked, silent. A key already warned keeps its state.
                self.active.entry(key).or_insert_with(|| Reported {
                    observed: f.observed,
                    at: now,
                    group: group.to_string(),
                    agent: f.agent.clone(),
                    warned: false,
                    folded: false,
                });
                continue;
            }
            let escalated = f.rule == Rule::NoEdits
                && self
                    .active
                    .get(&key)
                    .is_some_and(|p| p.warned && f.observed > p.observed);
            let (report, first) = match self.active.get(&key) {
                None => (true, true),
                Some(prev) if !prev.warned => (true, true),
                Some(prev) => {
                    let grew =
                        f.observed > prev.observed && f.observed >= prev.observed.saturating_mul(2);
                    (
                        grew || now.saturating_duration_since(prev.at) >= WATCHDOG_COOLDOWN,
                        false,
                    )
                }
            };
            if report {
                // The same agent and rule a few seconds ago, under any scope:
                // one report is enough.
                let recent_key = (key.dispatch.clone(), f.agent.clone(), f.rule);
                // Only a key new to the reader is folded: a repeat of an
                // announced key is already paced by doubling and cooldown.
                let recent = first
                    && self.recent.get(&recent_key).is_some_and(|&at| {
                        now.saturating_duration_since(at) < WATCHDOG_REPEAT_WINDOW
                    });
                if recent {
                    // Tracked as folded: it never reached the reader, so it
                    // will not be cleared out loud either.
                    self.active.insert(
                        key,
                        Reported {
                            observed: f.observed,
                            at: now,
                            group: group.to_string(),
                            agent: f.agent.clone(),
                            warned: true,
                            folded: true,
                        },
                    );
                    continue;
                }
                self.recent.insert(recent_key, now);
                self.active.insert(
                    key.clone(),
                    Reported {
                        observed: f.observed,
                        at: now,
                        group: group.to_string(),
                        agent: f.agent.clone(),
                        warned: true,
                        folded: false,
                    },
                );
                notices.push(Notice::Report {
                    key,
                    agent: f.agent.clone(),
                    severity: f.severity,
                    message: f.message.clone(),
                    first,
                    escalated,
                    observed: f.observed,
                });
            }
        }
        // A key that was active and is no longer found has cleared. Only a
        // reported warning says so; an info key just goes away.
        let mut cleared: Vec<(DedupKey, String, bool)> = self
            .active
            .iter()
            .filter(|(k, r)| r.group == group && !seen.contains(*k))
            .map(|(k, r)| (k.clone(), r.agent.clone(), r.warned && !r.folded))
            .collect();
        cleared.sort_by(|a, b| {
            a.0.scope
                .cmp(&b.0.scope)
                .then(a.0.rule.label().cmp(b.0.rule.label()))
        });
        for (key, agent, warned) in cleared {
            self.active.remove(&key);
            if warned {
                let message = format!("{agent}: {} cleared", key.rule.label());
                notices.push(Notice::Cleared {
                    key,
                    agent,
                    message,
                });
            }
        }
        notices
    }

    /// Number of keys currently active (for tests and the cleanup path).
    pub fn active(&self) -> usize {
        self.active.len()
    }
}

#[cfg(test)]
mod tests;
