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
        let r = out
            .iter()
            .filter(|x| matches!(x, Notice::Report { .. }))
            .count();
        let c = out
            .iter()
            .filter(|x| matches!(x, Notice::Cleared { .. }))
            .count();
        (r, c)
    };
    // t=0: first report.
    let (r, _) = step(&mut n, &[finding(Rule::StreamSilence, 60_000)], t0);
    reports += r;
    // Same value a minute later: silent.
    let (r, _) = step(
        &mut n,
        &[finding(Rule::StreamSilence, 60_000)],
        t0 + Duration::from_secs(60),
    );
    reports += r;
    assert_eq!(reports, 1, "no repeat at the same value");
    // Value doubles: one report.
    let (r, _) = step(
        &mut n,
        &[finding(Rule::StreamSilence, 120_000)],
        t0 + Duration::from_secs(120),
    );
    reports += r;
    assert_eq!(reports, 2, "doubling reports once");
    // Cooldown elapses at the same value: one report.
    let (r, _) = step(
        &mut n,
        &[finding(Rule::StreamSilence, 120_000)],
        t0 + Duration::from_secs(120) + WATCHDOG_COOLDOWN,
    );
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
    assert_eq!(
        n.observe("d2", &[f.clone()], t0).len(),
        1,
        "a new dispatch is a new key"
    );
    assert_eq!(n.observe("d1", &[f], t0).len(), 0);
}

/// Rule 1/6: info findings produce no notice at all — no report, and no
/// `cleared` when they go away.
#[test]
fn info_findings_are_silent_and_never_cleared() {
    let t0 = Instant::now();
    let mut n = WatchdogNotifier::default();
    let info = Finding {
        severity: Severity::Info,
        ..finding(Rule::HeadersSlow, 50_000)
    };
    assert!(
        n.observe("watchdog", &[info.clone()], t0).is_empty(),
        "info is not reported"
    );
    assert!(n
        .observe(
            "watchdog",
            &[Finding {
                observed: 500_000,
                ..info.clone()
            }],
            t0 + WATCHDOG_COOLDOWN
        )
        .is_empty());
    assert!(
        n.observe("watchdog", &[], t0 + WATCHDOG_COOLDOWN * 2)
            .is_empty(),
        "info goes away silently"
    );
    assert_eq!(n.active(), 0);
}

/// Rule 1/6: a warn key reports once with `first`, repeats (doubling,
/// cooldown) are not `first`, and only it gets a `cleared`. An info key
/// that escalates to warn reports then, as its first warning.
#[test]
fn warn_reports_first_once_and_only_warned_keys_clear() {
    let t0 = Instant::now();
    let mut n = WatchdogNotifier::default();
    let firsts = |out: &[Notice]| {
        out.iter()
            .filter(|x| matches!(x, Notice::Report { first: true, .. }))
            .count()
    };
    let warn = finding(Rule::StreamSilence, 120_000);
    let info = Finding {
        severity: Severity::Info,
        ..finding(Rule::StreamSilence, 60_000)
    };
    assert!(n.observe("watchdog", &[info], t0).is_empty());
    let out = n.observe("watchdog", &[warn.clone()], t0 + Duration::from_secs(1));
    assert_eq!(
        firsts(&out),
        1,
        "escalation to warn is the first report: {out:?}"
    );
    let out = n.observe(
        "watchdog",
        &[Finding {
            observed: 240_000,
            ..warn.clone()
        }],
        t0 + Duration::from_secs(2),
    );
    assert_eq!(out.len(), 1);
    assert_eq!(firsts(&out), 0, "a doubling repeat is not a new anomaly");
    let out = n.observe("watchdog", &[], t0 + Duration::from_secs(3));
    assert!(
        matches!(out.as_slice(), [Notice::Cleared { .. }]),
        "{out:?}"
    );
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
    let reports = |out: Vec<Notice>| {
        out.iter()
            .filter(|x| matches!(x, Notice::Report { .. }))
            .count()
    };
    assert_eq!(reports(n.observe("watchdog", &[dead.clone()], t0)), 1);
    for s in 1..=120u64 {
        assert_eq!(
            reports(n.observe("watchdog", &[dead.clone()], t0 + Duration::from_secs(s))),
            0,
            "scan {s}"
        );
    }
    assert_eq!(
        reports(n.observe("watchdog", &[dead], t0 + WATCHDOG_COOLDOWN)),
        1,
        "cooldown re-reports"
    );
    // A non-zero value that does not strictly grow and double stays quiet.
    let mut n = WatchdogNotifier::default();
    assert_eq!(
        reports(n.observe("watchdog", &[finding(Rule::StreamSilence, 60_000)], t0)),
        1
    );
    assert_eq!(
        reports(n.observe("watchdog", &[finding(Rule::StreamSilence, 119_999)], t0)),
        0
    );
    assert_eq!(
        reports(n.observe("watchdog", &[finding(Rule::StreamSilence, 120_000)], t0)),
        1
    );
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
        TimelineLine::new(Kind::ProcStart, sup, 1, 0)
            .dispatch(d)
            .target(p),
        TimelineLine::new(Kind::Boot, p, 0, 0),
        TimelineLine::new(Kind::Begin, p, 1, 0)
            .span(4, Phase::Tool)
            .tool(ToolKind::Bash),
    ];
    let f1 = evaluate(
        &ev(live_view(&lines, 3 * 60 * 60_000)),
        &Thresholds::default(),
    );
    let over1 = f1
        .iter()
        .find(|f| f.rule == Rule::ToolOverrun)
        .expect("overrun")
        .clone();
    assert_eq!(over1.dispatch, d.to_hex(), "the real dispatch id");
    assert!(over1.scope.contains("tool:4"), "{}", over1.scope);
    lines.push(
        TimelineLine::new(Kind::End, p, 2, 3 * 60 * 60_000)
            .span(4, Phase::Tool)
            .tool(ToolKind::Bash)
            .outcome(Outcome::Ok),
    );
    lines.push(
        TimelineLine::new(Kind::Begin, p, 3, 3 * 60 * 60_000)
            .span(5, Phase::Tool)
            .tool(ToolKind::Bash),
    );
    let f2 = evaluate(
        &ev(live_view(&lines, 6 * 60 * 60_000)),
        &Thresholds::default(),
    );
    let over2 = f2
        .iter()
        .find(|f| f.rule == Rule::ToolOverrun)
        .expect("overrun")
        .clone();
    assert_ne!(
        over1.scope, over2.scope,
        "a different tool span is a different scope"
    );

    let t0 = Instant::now();
    let mut n = WatchdogNotifier::default();
    let reports = |out: &[Notice]| {
        out.iter()
            .filter(|x| matches!(x, Notice::Report { .. }))
            .count()
    };
    assert_eq!(reports(&n.observe("watchdog", &[over1.clone()], t0)), 1);
    // The second tool is reported, not swallowed by the first key …
    let out = n.observe(
        "watchdog",
        &[over2.clone()],
        t0 + WATCHDOG_REPEAT_WINDOW + Duration::from_secs(1),
    );
    assert_eq!(reports(&out), 1, "{out:?}");
    // … and the first one clears.
    assert!(out.iter().any(|x| matches!(x, Notice::Cleared { key, agent, message } if key.scope == over1.scope && message == "a3: tool_overrun cleared")));
    if let Some(Notice::Report { key, .. }) =
        out.iter().find(|x| matches!(x, Notice::Report { .. }))
    {
        assert_eq!(key.dispatch, d.to_hex());
        assert_eq!(key.scope, over2.scope);
    }
}

/// Two scopes of one agent and rule inside the repeat window are one
/// report (and one clear); after the window the second scope reports.
#[test]
fn same_agent_and_rule_inside_the_window_reports_once() {
    let t0 = Instant::now();
    let mut n = WatchdogNotifier::default();
    let at = |scope: &str| Finding {
        scope: scope.into(),
        ..finding(Rule::ToolOverrun, 1_800_000)
    };
    let reports = |o: &[Notice]| {
        o.iter()
            .filter(|x| matches!(x, Notice::Report { .. }))
            .count()
    };
    let clears = |o: &[Notice]| {
        o.iter()
            .filter(|x| matches!(x, Notice::Cleared { .. }))
            .count()
    };
    assert_eq!(reports(&n.observe("w", &[at("s1")], t0)), 1);
    // Another span of the same agent a few seconds later: folded.
    let o = n.observe("w", &[at("s1"), at("s2")], t0 + Duration::from_secs(5));
    assert_eq!(reports(&o), 0, "{o:?}");
    // The folded key stays quiet while it holds, and clears silently.
    assert_eq!(
        reports(&n.observe("w", &[at("s1"), at("s2")], t0 + Duration::from_secs(6))),
        0
    );
    let o = n.observe("w", &[at("s1")], t0 + Duration::from_secs(7));
    assert_eq!(clears(&o), 0, "a folded key was never announced: {o:?}");
    // A different rule of the same agent is not folded.
    let o = n.observe(
        "w",
        &[at("s1"), finding(Rule::ToolSilent, 700_000)],
        t0 + Duration::from_secs(8),
    );
    assert_eq!(reports(&o), 1);
    // Outside the window a new scope reports.
    let o = n.observe(
        "w",
        &[at("s1"), at("s3"), finding(Rule::ToolSilent, 700_000)],
        t0 + WATCHDOG_REPEAT_WINDOW + Duration::from_secs(1),
    );
    assert_eq!(reports(&o), 1, "{o:?}");
}

/// An agent that ended: its keys vanish with no cleared line and no
/// later repeat.
#[test]
fn retain_agents_drops_an_ended_agents_state_silently() {
    let t0 = Instant::now();
    let mut n = WatchdogNotifier::default();
    n.observe("w", &[finding(Rule::StreamSilence, 120_000)], t0);
    assert_eq!(n.active(), 1);
    let live: std::collections::HashSet<&str> = ["a9"].into_iter().collect();
    assert_eq!(n.retain_agents(&live), vec!["a3".to_string()]);
    assert_eq!(n.active(), 0);
    assert!(
        n.observe("w", &[], t0 + Duration::from_secs(1)).is_empty(),
        "no cleared for an ended agent"
    );
}

/// The cross-process claim: one `create_new` winner per marker, fail-open
/// outside a run directory, a new kind is a new claim.
#[test]
fn claim_marker_has_exactly_one_winner_per_notice() {
    let dir = tempfile::tempdir().unwrap();
    let key = DedupKey {
        dispatch: "d1".into(),
        rule: Rule::ProcessDead,
        scope: "a3/p".into(),
    };
    // Not a run directory (no run.pid): never blocks the notice.
    assert!(claim_marker(dir.path(), &key, "first0"));
    assert!(claim_marker(dir.path(), &key, "first0"));
    std::fs::write(dir.path().join("run.pid"), "1").unwrap();
    assert!(
        claim_marker(dir.path(), &key, "first0"),
        "first process wins"
    );
    assert!(
        !claim_marker(dir.path(), &key, "first0"),
        "second process loses"
    );
    assert!(
        claim_marker(dir.path(), &key, "r0-17-3"),
        "a repeat is its own claim"
    );
    let other = DedupKey {
        scope: "a4/p".into(),
        ..key.clone()
    };
    assert!(
        claim_marker(dir.path(), &other, "first0"),
        "another scope is its own claim"
    );
    // Racing threads: exactly one wins.
    let wins = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                if claim_marker(dir.path(), &key, "race") {
                    wins.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            });
        }
    });
    assert_eq!(wins.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(report_kind(true, 5, 0, 0) != report_kind(false, 5, 0, 0));
    assert_ne!(
        report_kind(false, 5, 0, 0),
        report_kind(false, 5, 601, 0),
        "cooldown bucket"
    );
    assert_ne!(
        report_kind(true, 5, 0, 0),
        report_kind(true, 5, 0, 1),
        "a returning condition"
    );
}
