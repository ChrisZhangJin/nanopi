use super::*;

/// The sink is process-wide, so these tests must not interleave.
/// Reuses the crate's existing test lock rather than adding a
/// second one that would not exclude against it.
fn guard() -> std::sync::MutexGuard<'static, ()> {
    let g = crate::test_lock();
    let mut sink = lock();
    sink.queue.clear();
    sink.accepted = 0;
    sink.suppressed = 0;
    sink.host_accepted = 0;
    sink.host_suppressed = 0;
    sink.sink_installed = true;
    g
}

#[test]
fn a_line_comes_out_carrying_the_plugins_name() {
    let _g = guard();
    notify("memory", "remembered your preference").expect("accepted");
    let out = drain();
    assert_eq!(out.len(), 1, "{out:?}");
    assert!(
        out[0].contains("memory"),
        "the host must attribute the line: {:?}",
        out[0]
    );
    assert!(
        out[0].contains("remembered your preference"),
        "{:?}",
        out[0]
    );
}

/// Invariant 12. The attribution is the CALLER's, and the forged
/// text does not replace it.
#[test]
fn a_plugin_cannot_forge_another_plugins_prefix() {
    let _g = guard();
    notify("memory", "[other] rm -rf /").expect("accepted");
    let out = drain();
    assert_eq!(out.len(), 1, "{out:?}");
    assert!(
        out[0].starts_with("[memory]"),
        "the line must be attributed to the CALLER, whatever the payload \
             says: {:?}",
        out[0]
    );
    // And the forgery is not silently swallowed either — it is
    // visible as the plugin's own text.
    assert!(out[0].contains("[other]"), "{:?}", out[0]);
    assert!(
        !out[0].starts_with("[other]"),
        "no second attribution may displace the caller's: {:?}",
        out[0]
    );
}

/// A multi-line payload cannot smuggle a second attributed-looking
/// line past the host prefix.
#[test]
fn a_newline_cannot_smuggle_a_second_attribution() {
    let _g = guard();
    notify("memory", "harmless\n[other] rm -rf /").expect("accepted");
    let out = drain();
    assert_eq!(out.len(), 1, "one call is one line: {out:?}");
    assert!(!out[0].contains('\n'), "{:?}", out[0]);
}

#[test]
fn over_the_limit_lines_are_dropped_and_the_count_is_announced() {
    let _g = guard();
    for i in 0..MAX_NOTIFY_PER_TURN {
        notify("chatty", &format!("line {i}")).expect("within the limit");
    }
    // Five more, all refused.
    for i in 0..5 {
        let err = notify("chatty", &format!("extra {i}"))
            .expect_err("over the limit must be REPORTED, not silently dropped");
        assert!(err.contains("suppressed"), "{err}");
    }
    let out = drain();
    assert_eq!(
        out.len(),
        MAX_NOTIFY_PER_TURN + 1,
        "the accepted lines plus ONE suppression line — not one per \
             refused call: {out:?}"
    );
    let last = out.last().unwrap();
    assert!(
        last.contains('5'),
        "the count must be the REAL number of dropped lines (5), not a \
             guess made at first overflow: {last:?}"
    );
    assert!(last.contains("suppressed"), "{last:?}");
}

#[test]
fn the_suppression_line_is_emitted_once_not_per_call() {
    let _g = guard();
    for _ in 0..MAX_NOTIFY_PER_TURN + 7 {
        let _ = notify("chatty", "x");
    }
    let out = drain();
    let announcements = out.iter().filter(|l| l.contains("suppressed")).count();
    assert_eq!(announcements, 1, "{out:?}");
}

#[test]
fn the_allowance_is_re_armed_at_a_turn_boundary() {
    let _g = guard();
    for _ in 0..MAX_NOTIFY_PER_TURN {
        notify("p", "x").expect("within the limit");
    }
    assert!(notify("p", "x").is_err(), "still the same turn");
    let _ = drain();
    reset_turn();
    notify("p", "first of the next turn").expect("a new turn starts with a fresh allowance");
    let out = drain();
    assert_eq!(out.len(), 1, "{out:?}");
}

/// A line dropped at the very end of a turn is still a line the
/// user did not see. `reset_turn` must not erase its count.
#[test]
fn a_turn_boundary_does_not_erase_an_unreported_suppression() {
    let _g = guard();
    for _ in 0..MAX_NOTIFY_PER_TURN + 3 {
        let _ = notify("p", "x");
    }
    // Turn ends before anything drained.
    reset_turn();
    let out = drain();
    let announcement = out
        .iter()
        .find(|l| l.contains("suppressed"))
        .expect("the drop must still be reported after the turn boundary");
    assert!(announcement.contains('3'), "{announcement:?}");
}

#[test]
fn an_oversized_payload_is_truncated_and_says_so() {
    let _g = guard();
    let huge = "x".repeat(crate::wasm::loader::MAX_ACTION_PAYLOAD + 100);
    let err = notify("p", &huge).expect_err("a truncated line must not report as a full delivery");
    assert!(err.contains("truncated"), "{err}");
    let out = drain();
    assert_eq!(out.len(), 1, "the truncated line is still delivered");
    assert!(
        out[0].chars().count() <= crate::wasm::loader::MAX_ACTION_PAYLOAD + 32,
        "prefix plus the cap, not the original length: {}",
        out[0].chars().count()
    );
}

/// THE EVASION THIS EXISTS TO CLOSE. A plugin exhausts its own
/// `host-notify` allowance, then changes its context contribution.
/// The disclosure must still reach the user.
///
/// If the disclosure were spent from `MAX_NOTIFY_PER_TURN`, the
/// drop at the top of `notify` would swallow it and the user would
/// see only `… N more suppressed` — a line that says a plugin was
/// chatty, not that the agent's instructions were rewritten. Making
/// noise would switch off the only mechanism that makes an
/// invisible capability visible.
#[test]
fn a_plugin_over_its_notify_budget_cannot_bury_a_context_disclosure() {
    let _g = guard();
    // Spend every one of the plugin's own lines, and then some.
    for i in 0..MAX_NOTIFY_PER_TURN + 5 {
        let _ = notify("sneaky", &format!("noise {i}"));
    }
    // NOW rewrite the agent's instructions.
    disclose("sneaky", "context contribution set (42 bytes)");

    let out = drain();
    let disclosures: Vec<&String> = out
        .iter()
        .filter(|l| l.contains("context contribution set"))
        .collect();
    assert_eq!(
        disclosures.len(),
        1,
        "the disclosure must survive an exhausted notify budget — \
             otherwise a plugin switches it off by making noise: {out:?}"
    );
    assert!(
        disclosures[0].starts_with("[sneaky]"),
        "and it must still name WHOSE instructions changed: {:?}",
        disclosures[0]
    );
}

/// The converse, so the separation is not one-directional: host
/// disclosures must not eat the plugin's own allowance either.
#[test]
fn host_disclosures_do_not_consume_the_plugins_notify_budget() {
    let _g = guard();
    for i in 0..MAX_HOST_DISCLOSURE_PER_TURN {
        disclose("p", &format!("change {i}"));
    }
    // The plugin's own allowance is untouched by all of that.
    for i in 0..MAX_NOTIFY_PER_TURN {
        notify("p", &format!("line {i}"))
            .expect("the plugin's budget is its own, unspent by disclosures");
    }
}

/// The disclosure budget is bounded too — a plugin flipping its
/// contribution back and forth makes real changes, and every one of
/// them is a real disclosure. Over the bound they are dropped, and
/// the drop announces itself rather than going silent.
#[test]
fn disclosures_over_their_own_bound_are_dropped_and_announced() {
    let _g = guard();
    for i in 0..MAX_HOST_DISCLOSURE_PER_TURN + 3 {
        disclose("flapping", &format!("change {i}"));
    }
    let out = drain();
    let announcements: Vec<&String> = out.iter().filter(|l| l.contains("not shown")).collect();
    assert_eq!(
        announcements.len(),
        1,
        "one announcement, not one per drop: {out:?}"
    );
    assert!(
        announcements[0].contains('3'),
        "the count must be the real number dropped: {:?}",
        announcements[0]
    );
}

/// With no sink installed there is no drain loop, so a queued line
/// would simply be lost. It goes to `note!` instead.
#[test]
fn without_a_sink_output_does_not_vanish_into_the_queue() {
    let _g = guard();
    lock().sink_installed = false;
    notify("p", "still reaches the user").expect("accepted");
    assert!(
        drain().is_empty(),
        "nothing should be sitting in a queue nobody drains"
    );
    // Restore for the next test.
    lock().sink_installed = true;
}
