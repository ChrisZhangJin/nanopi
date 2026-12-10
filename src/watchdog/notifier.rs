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
}

/// What the notifier wants printed this tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// A new or escalated `warn` finding: a scrollback line. `first` marks
    /// the key's first warn report, the only one sent to the orchestrator
    /// (one note per anomaly); repeats on doubling or cooldown are
    /// scrollback only.
    Report { key: DedupKey, severity: Severity, message: String, first: bool },
    /// A reported warning has cleared: one scrollback line, nothing more.
    Cleared { key: DedupKey, message: String },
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
}

impl WatchdogNotifier {
    /// Feed the findings of one complete scan. `group` names the scan (the
    /// TUI's watchdog pass); a finding's own `dispatch` and `scope` form the
    /// key, and `group` stands in for an unknown dispatch. Keys of this group
    /// that are not found again clear. Returns the notices, in a stable order.
    pub fn observe(&mut self, group: &str, findings: &[Finding], now: Instant) -> Vec<Notice> {
        let mut notices = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for f in findings {
            let dispatch = if f.dispatch.is_empty() { group.to_string() } else { f.dispatch.clone() };
            let scope = if f.scope.is_empty() { f.agent.clone() } else { f.scope.clone() };
            let key = DedupKey { dispatch, rule: f.rule, scope };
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
                });
                continue;
            }
            let (report, first) = match self.active.get(&key) {
                None => (true, true),
                Some(prev) if !prev.warned => (true, true),
                Some(prev) => {
                    let grew = f.observed > prev.observed && f.observed >= prev.observed.saturating_mul(2);
                    (grew || now.saturating_duration_since(prev.at) >= WATCHDOG_COOLDOWN, false)
                }
            };
            if report {
                self.active.insert(
                    key.clone(),
                    Reported { observed: f.observed, at: now, group: group.to_string(), agent: f.agent.clone(), warned: true },
                );
                notices.push(Notice::Report { key, severity: f.severity, message: f.message.clone(), first });
            }
        }
        // A key that was active and is no longer found has cleared. Only a
        // reported warning says so; an info key just goes away.
        let mut cleared: Vec<(DedupKey, String, bool)> = self
            .active
            .iter()
            .filter(|(k, r)| r.group == group && !seen.contains(*k))
            .map(|(k, r)| (k.clone(), r.agent.clone(), r.warned))
            .collect();
        cleared.sort_by(|a, b| a.0.scope.cmp(&b.0.scope).then(a.0.rule.label().cmp(b.0.rule.label())));
        for (key, agent, warned) in cleared {
            self.active.remove(&key);
            if warned {
                let message = format!("{agent}: {} cleared", key.rule.label());
                notices.push(Notice::Cleared { key, message });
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
mod tests {
    //! Design §3: T22 dedup, T26 notify-only.
    use super::*;
    use crate::agent::worker_timeline::{live_view, Kind, Outcome, Phase, TimelineLine, ToolKind};
    use crate::watchdog::rules::tests::{ev, id, open_span};
    use crate::watchdog::rules::{evaluate, Thresholds, Unit};

    fn finding(rule: Rule, observed: u64) -> Finding {
        Finding {
            rule,
            severity: Severity::Warn,
            agent: "a3".into(),
            dispatch: String::new(),
            scope: String::new(),
            observed,
            threshold: 1,
            unit: Unit::Ms,
            message: format!("a3: {}", rule.label()),
        }
    }

    /// Same finding for 30 min: one report, one more at doubling, one after
    /// cooldown, then one info when it clears. Never a flood.
    #[test]
    fn dedup_reports_on_first_doubling_and_cooldown_then_clears_once() {
        let t0 = Instant::now();
        let mut n = WatchdogNotifier::default();
        let mut reports = 0;
        let mut clears = 0;
        let step = |n: &mut WatchdogNotifier, f: &[Finding], at: Instant| -> (usize, usize) {
            let out = n.observe("d1", f, at);
            let r = out.iter().filter(|x| matches!(x, Notice::Report { .. })).count();
            let c = out.iter().filter(|x| matches!(x, Notice::Cleared { .. })).count();
            (r, c)
        };
        // t=0: first report.
        let (r, _) = step(&mut n, &[finding(Rule::StreamSilence, 60_000)], t0);
        reports += r;
        // Same value a minute later: silent.
        let (r, _) = step(&mut n, &[finding(Rule::StreamSilence, 60_000)], t0 + Duration::from_secs(60));
        reports += r;
        assert_eq!(reports, 1, "no repeat at the same value");
        // Value doubles: one report.
        let (r, _) = step(&mut n, &[finding(Rule::StreamSilence, 120_000)], t0 + Duration::from_secs(120));
        reports += r;
        assert_eq!(reports, 2, "doubling reports once");
        // Cooldown elapses at the same value: one report.
        let (r, _) = step(&mut n, &[finding(Rule::StreamSilence, 120_000)], t0 + Duration::from_secs(120) + WATCHDOG_COOLDOWN);
        reports += r;
        assert_eq!(reports, 3, "cooldown reports once");
        // Cleared: exactly one info line, then nothing.
        let (_, c) = step(&mut n, &[], t0 + Duration::from_secs(1900));
        clears += c;
        let (_, c) = step(&mut n, &[], t0 + Duration::from_secs(1910));
        clears += c;
        assert_eq!(clears, 1, "one clear notice");
        assert_eq!(n.active(), 0);
    }

    #[test]
    fn dedup_keys_include_the_dispatch_and_scope() {
        let t0 = Instant::now();
        let mut n = WatchdogNotifier::default();
        let f = finding(Rule::HeadersSlow, 200_000);
        assert_eq!(n.observe("d1", &[f.clone()], t0).len(), 1);
        assert_eq!(n.observe("d2", &[f.clone()], t0).len(), 1, "a new dispatch is a new key");
        assert_eq!(n.observe("d1", &[f], t0).len(), 0);
    }

    /// Rule 1/6: info findings produce no notice at all — no report, and no
    /// `cleared` when they go away.
    #[test]
    fn info_findings_are_silent_and_never_cleared() {
        let t0 = Instant::now();
        let mut n = WatchdogNotifier::default();
        let info = Finding { severity: Severity::Info, ..finding(Rule::HeadersSlow, 50_000) };
        assert!(n.observe("watchdog", &[info.clone()], t0).is_empty(), "info is not reported");
        assert!(n.observe("watchdog", &[Finding { observed: 500_000, ..info.clone() }], t0 + WATCHDOG_COOLDOWN).is_empty());
        assert!(n.observe("watchdog", &[], t0 + WATCHDOG_COOLDOWN * 2).is_empty(), "info goes away silently");
        assert_eq!(n.active(), 0);
    }

    /// Rule 1/6: a warn key reports once with `first`, repeats (doubling,
    /// cooldown) are not `first`, and only it gets a `cleared`. An info key
    /// that escalates to warn reports then, as its first warning.
    #[test]
    fn warn_reports_first_once_and_only_warned_keys_clear() {
        let t0 = Instant::now();
        let mut n = WatchdogNotifier::default();
        let firsts = |out: &[Notice]| out.iter().filter(|x| matches!(x, Notice::Report { first: true, .. })).count();
        let warn = finding(Rule::StreamSilence, 120_000);
        let info = Finding { severity: Severity::Info, ..finding(Rule::StreamSilence, 60_000) };
        assert!(n.observe("watchdog", &[info], t0).is_empty());
        let out = n.observe("watchdog", &[warn.clone()], t0 + Duration::from_secs(1));
        assert_eq!(firsts(&out), 1, "escalation to warn is the first report: {out:?}");
        let out = n.observe("watchdog", &[Finding { observed: 240_000, ..warn.clone() }], t0 + Duration::from_secs(2));
        assert_eq!(out.len(), 1);
        assert_eq!(firsts(&out), 0, "a doubling repeat is not a new anomaly");
        let out = n.observe("watchdog", &[], t0 + Duration::from_secs(3));
        assert!(matches!(out.as_slice(), [Notice::Cleared { .. }]), "{out:?}");
    }

    // ---- T26 notify-only ----

    /// The rule catalog is observational: evaluating and deduplicating never
    /// returns an action, and no `Notice` variant can cancel, kill or steer.
    #[test]
    fn t26_findings_and_notices_carry_no_action() {
        let lines = open_span(Phase::Tool, Some(ToolKind::Bash), 0);
        let e = ev(live_view(&lines, 3 * 60 * 60_000));
        let findings = evaluate(&e, &Thresholds::default());
        assert!(!findings.is_empty());
        let mut n = WatchdogNotifier::default();
        for notice in n.observe("d1", &findings, Instant::now()) {
            match notice {
                Notice::Report { .. } | Notice::Cleared { .. } => {}
            }
        }
        // The defaults never automate anything (design §3.1).
        let t = Thresholds::default();
        assert_eq!(t.tool_silent_ms, 600_000);
    }

    /// Finding 20: a zero-observed finding (process_dead) reports once, not
    /// on every 1 Hz scan; it reports again only after the cooldown.
    #[test]
    fn zero_observed_findings_report_once_until_the_cooldown() {
        let t0 = Instant::now();
        let mut n = WatchdogNotifier::default();
        let dead = finding(Rule::ProcessDead, 0);
        let reports = |out: Vec<Notice>| out.iter().filter(|x| matches!(x, Notice::Report { .. })).count();
        assert_eq!(reports(n.observe("watchdog", &[dead.clone()], t0)), 1);
        for s in 1..=120u64 {
            assert_eq!(reports(n.observe("watchdog", &[dead.clone()], t0 + Duration::from_secs(s))), 0, "scan {s}");
        }
        assert_eq!(reports(n.observe("watchdog", &[dead], t0 + WATCHDOG_COOLDOWN)), 1, "cooldown re-reports");
        // A non-zero value that does not strictly grow and double stays quiet.
        let mut n = WatchdogNotifier::default();
        assert_eq!(reports(n.observe("watchdog", &[finding(Rule::StreamSilence, 60_000)], t0)), 1);
        assert_eq!(reports(n.observe("watchdog", &[finding(Rule::StreamSilence, 119_999)], t0)), 0);
        assert_eq!(reports(n.observe("watchdog", &[finding(Rule::StreamSilence, 120_000)], t0)), 1);
    }

    /// Finding 21: the key is `(dispatch, rule, scope)` with the real dispatch
    /// and a per-span scope: two overrunning tools of one agent are two keys,
    /// and the same tool in a new dispatch is a new key.
    #[test]
    fn dedup_key_uses_the_real_dispatch_and_span_scope() {
        let p = id(1);
        let sup = id(9);
        let d = id(7);
        let mut lines = vec![
            TimelineLine::new(Kind::RunStart, sup, 0, 0).dispatch(d),
            TimelineLine::new(Kind::ProcStart, sup, 1, 0).dispatch(d).target(p),
            TimelineLine::new(Kind::Boot, p, 0, 0),
            TimelineLine::new(Kind::Begin, p, 1, 0).span(4, Phase::Tool).tool(ToolKind::Bash),
        ];
        let f1 = evaluate(&ev(live_view(&lines, 3 * 60 * 60_000)), &Thresholds::default());
        let over1 = f1.iter().find(|f| f.rule == Rule::ToolOverrun).expect("overrun").clone();
        assert_eq!(over1.dispatch, d.to_hex(), "the real dispatch id");
        assert!(over1.scope.contains("tool:4"), "{}", over1.scope);
        lines.push(TimelineLine::new(Kind::End, p, 2, 3 * 60 * 60_000).span(4, Phase::Tool).tool(ToolKind::Bash).outcome(Outcome::Ok));
        lines.push(TimelineLine::new(Kind::Begin, p, 3, 3 * 60 * 60_000).span(5, Phase::Tool).tool(ToolKind::Bash));
        let f2 = evaluate(&ev(live_view(&lines, 6 * 60 * 60_000)), &Thresholds::default());
        let over2 = f2.iter().find(|f| f.rule == Rule::ToolOverrun).expect("overrun").clone();
        assert_ne!(over1.scope, over2.scope, "a different tool span is a different scope");

        let t0 = Instant::now();
        let mut n = WatchdogNotifier::default();
        let reports = |out: &[Notice]| out.iter().filter(|x| matches!(x, Notice::Report { .. })).count();
        assert_eq!(reports(&n.observe("watchdog", &[over1.clone()], t0)), 1);
        // The second tool is reported, not swallowed by the first key …
        let out = n.observe("watchdog", &[over2.clone()], t0 + Duration::from_secs(1));
        assert_eq!(reports(&out), 1, "{out:?}");
        // … and the first one clears.
        assert!(out.iter().any(|x| matches!(x, Notice::Cleared { key, message } if key.scope == over1.scope && message == "a3: tool_overrun cleared")));
        if let Some(Notice::Report { key, .. }) = out.iter().find(|x| matches!(x, Notice::Report { .. })) {
            assert_eq!(key.dispatch, d.to_hex());
            assert_eq!(key.scope, over2.scope);
        }
    }
}
