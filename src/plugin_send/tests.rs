use super::*;

/// The state is process-wide, so these must not interleave.
fn guard() -> std::sync::MutexGuard<'static, ()> {
    static L: Mutex<()> = Mutex::new(());
    let g = L.lock().unwrap_or_else(|e| e.into_inner());
    reset_all();
    g
}

/// Install a sink with a live channel and hand back the receiver,
/// which the caller must HOLD — dropping it is what makes a send
/// fall through to the overflow queue.
fn live() -> mpsc::Receiver<SteerMessage> {
    let (tx, rx) = mpsc::channel(32);
    install(Sink { steer_tx: Some(tx) });
    rx
}

/// Invariant 9, and Q4's headless case: `-p` never installs a sink,
/// so the call must be REFUSED rather than silently dropped.
#[test]
fn without_a_sink_the_call_is_refused_in_band() {
    let _g = guard();
    let err =
        send("p", "hi").expect_err("a plugin must never believe it sent something it did not");
    assert_eq!(err, NOT_AVAILABLE, "{err}");
    assert!(take_echoes().is_empty(), "and nothing was echoed either");
    assert!(take_pending().is_none());
}

#[test]
fn a_message_with_a_live_turn_steers_it_and_is_echoed() {
    let _g = guard();
    let mut rx = live();
    send("p", "hello").expect("granted, unguarded, first message");
    match rx.try_recv().expect("it must reach the RUNNING turn") {
        SteerMessage::Steering { text } => assert_eq!(text, "hello"),
        other => panic!(
            "a mid-stream message steers rather than queueing behind \
                 the turn: {other:?}"
        ),
    }
    let echoes = take_echoes();
    assert_eq!(echoes.len(), 1, "{echoes:?}");
    assert_eq!(echoes[0].text, "hello", "verbatim");
    assert_eq!(echoes[0].plugin, "p", "attributed to the caller");
    assert!(
        take_pending().is_none(),
        "a steered message must not ALSO queue as a follow-up"
    );
}

/// The biconditional's second half. With the receiver gone the send
/// did not happen, so no echo may be owed — the text goes to the
/// overflow queue, where `StartTurn` echoes it exactly once.
#[test]
fn a_dead_receiver_queues_the_text_and_owes_no_echo() {
    let _g = guard();
    let rx = live();
    drop(rx);
    send("p", "hello").expect("queued, not refused");
    assert!(
        take_echoes().is_empty(),
        "NO ECHO WITHOUT A SEND — echoing here and then queueing is \
             the double echo, and echoing here without queueing is \
             `b90b27f`'s phantom exactly"
    );
    let p = take_pending().expect("and the text is not dropped");
    assert_eq!(p.text, "hello");
}

/// §2.4 rule 1, verbatim, and it must not clear when `send`
/// returns.
#[test]
fn a_second_message_while_one_is_pending_is_refused() {
    let _g = guard();
    let _rx = live();
    send("p", "first").expect("first is fine");
    let err = send("p", "second").expect_err("rule 1");
    assert_eq!(
        err, "a message from this plugin is already pending",
        "{err}"
    );
}

/// …and it clears at HAND-OFF, so the plugin is not wedged.
#[test]
fn the_pending_flag_clears_once_the_text_is_handed_to_a_turn() {
    let _g = guard();
    let _rx = live();
    send("p", "first").expect("first");
    assert!(send("p", "second").is_err(), "still pending");
    let _ = take_echoes();
    send("p", "second").expect("hand-off released rule 1");
}

/// The overflow half of the same rule.
#[test]
fn the_pending_flag_clears_when_an_overflow_message_starts_its_turn() {
    let _g = guard();
    install(Sink { steer_tx: None });
    send("p", "first").expect("queued");
    assert!(send("p", "second").is_err(), "still pending");
    take_pending().expect("drained");
    send("p", "second").expect("hand-off released rule 1");
}

/// §2.4 rule 2.
#[test]
fn a_plugin_cannot_send_during_a_turn_its_own_message_started() {
    let _g = guard();
    let _rx = live();
    mark_turn_origin(Some("p"));
    reset_turn();
    let err = send("p", "again").expect_err("rule 2");
    assert_eq!(
        err, "this plugin cannot send during a turn its own message started",
        "{err}"
    );
}

/// THE THING A CARELESS IMPLEMENTATION GETS WRONG. The guard is per
/// plugin, not global: an auditing plugin must still be able to
/// speak during a turn the rules plugin started.
#[test]
fn another_plugin_may_still_send_during_that_turn() {
    let _g = guard();
    let _rx = live();
    mark_turn_origin(Some("a"));
    reset_turn();
    assert!(send("a", "x").is_err(), "A is inside its own turn");
    send("b", "y").expect(
        "the guard is PER PLUGIN — a global flag would silence every \
             other plugin for the whole turn",
    );
}

/// A human turn clears the origin, so the plugin may speak again.
#[test]
fn a_human_turn_releases_rule_2() {
    let _g = guard();
    let _rx = live();
    mark_turn_origin(Some("p"));
    reset_turn();
    assert!(send("p", "x").is_err());
    mark_turn_origin(None);
    reset_turn();
    send("p", "x").expect("a human turn is not this plugin's turn");
}

/// The bound §2.4's two rules do not provide: a `turn_end`
/// subscriber that sends once per turn satisfies both of them
/// forever.
#[test]
fn a_turn_end_subscriber_that_sends_every_turn_is_stopped_at_the_cap() {
    let _g = guard();
    let _rx = live();
    for i in 0..MAX_PLUGIN_TURNS_PER_SESSION {
        // Each iteration is a fresh turn started by someone else,
        // and each message is consumed before the next — so rule 1
        // and rule 2 are both satisfied every single time.
        mark_turn_origin(None);
        reset_turn();
        send("looper", &format!("turn {i}"))
            .unwrap_or_else(|e| panic!("iteration {i} is within the cap: {e}"));
        let _ = take_echoes();
    }
    mark_turn_origin(None);
    reset_turn();
    let err = send("looper", "one more")
        .expect_err("§2.4's two rules do not bound this loop; the session cap does");
    assert_eq!(
        err,
        format!(
            "this plugin has started too many turns in this session \
                 ({MAX_PLUGIN_TURNS_PER_SESSION})"
        ),
        "{err}"
    );
    // And it is the LOOPER that is stopped, not the capability.
    send("innocent", "hello").expect("the cap is per plugin");
}

/// A refused message costs nothing: it must not consume a turn from
/// the cap, or a plugin could be locked out by its own refusals.
#[test]
fn a_refused_message_does_not_spend_the_session_budget() {
    let _g = guard();
    let _rx = live();
    for _ in 0..MAX_PLUGIN_TURNS_PER_SESSION + 5 {
        // Every one of these is refused by rule 1 after the first.
        let _ = send("p", "x");
    }
    let _ = take_echoes();
    send("p", "still allowed").expect("only accepted messages count");
}

/// **The biconditional itself, pinned as one property rather than
/// as two anecdotes.**
///
/// Q3 replaced §Required tests' wall-clock ordering ("echoed BEFORE
/// it is sent") with a pair of implications, because ordering is
/// unobservable to the user and `b90b27f` proved the ordering the
/// spec asked for is the one that loses text. The pair is:
///
///   * no send without an echo — every accepted message is owed
///     exactly one rendering, either `take_echoes` (steered) or
///     `take_pending` → `StartTurn`'s `render_user_echo` (queued);
///   * no echo without a send — nothing is owed a rendering that is
///     not also going to reach a turn.
///
/// Both directions collapse to one countable invariant: across any
/// mixture of live and dead channels, `echoes + overflow` equals the
/// number of `Ok` sends, EXACTLY — never fewer (a lost message) and
/// never more (a double echo). Asserting it over an interleaving is
/// what makes this a pin and not a restatement of the two
/// single-case tests above.
#[test]
fn every_accepted_message_is_owed_exactly_one_rendering_and_no_other_is() {
    let _g = guard();
    let mut accepted = 0usize;
    let mut alive: Vec<mpsc::Receiver<SteerMessage>> = Vec::new();

    for i in 0..6 {
        // Alternate the two branches without draining in between,
        // so echoes and overflow accumulate side by side and a
        // mix-up between the queues cannot cancel itself out.
        if i % 2 == 0 {
            alive.push(live());
        } else {
            drop(live()); // installed, receiver already gone
        }
        if send(&format!("p{i}"), &format!("m{i}")).is_ok() {
            accepted += 1;
        }
    }
    assert_eq!(accepted, 6, "each plugin sends once, so none is refused");

    let echoes = take_echoes();
    let mut queued = Vec::new();
    while let Some(p) = take_pending() {
        queued.push(p);
    }

    assert_eq!(
        echoes.len() + queued.len(),
        accepted,
        "NO SEND WITHOUT AN ECHO and NO ECHO WITHOUT A SEND. Fewer \
             renderings than accepted sends is `b90b27f` inverted — the \
             text runs and the user never sees it. More is a double \
             echo, which means one message would be rendered twice and \
             possibly run twice. echoes={echoes:?} queued={queued:?}"
    );
    // …and it is a partition, not merely the right total: no text
    // may appear on both sides.
    for e in &echoes {
        assert!(
            !queued.iter().any(|q| q.text == e.text),
            "{} is owed an echo AND queued to be echoed again by \
                 StartTurn — the same message rendered twice",
            e.text
        );
    }
}

/// The stale-sender bug the per-turn refresh exists to prevent.
#[test]
fn installing_a_fresh_sink_replaces_the_previous_turns_sender() {
    let _g = guard();
    let rx_a = live();
    drop(rx_a);
    let mut rx_b = live();
    send("p", "second turn").expect("accepted");
    assert!(
        rx_b.try_recv().is_ok(),
        "install must REPLACE — a sink kept from the first turn holds a \
             sender whose receiver is already gone, and every later message \
             would queue instead of steering"
    );
}
