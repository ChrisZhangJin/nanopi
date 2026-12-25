use super::*;
use crate::agent::hook::HookConfig;
use crate::agent_registry::ReportBatch;
use std::collections::VecDeque;

/// `follow_up::pick_follow_up` with no watch notices.
fn pick_user_and_reports(
    from_agent: Option<String>,
    slot: &mut VecDeque<QueuedTurn>,
    agent_reports: &mut VecDeque<ReportBatch>,
    ledger: &crate::steer_ledger::SteerLedger,
) -> Option<QueuedTurn> {
    pick_follow_up(
        from_agent,
        slot,
        agent_reports,
        ledger,
        &mut Default::default(),
    )
}

/// `follow_up::pick_follow_up_with_registry` with no watch notices, so
/// tests choose the registry.
fn pick_with_registry(
    from_agent: Option<String>,
    slot: &mut VecDeque<QueuedTurn>,
    agent_reports: &mut VecDeque<ReportBatch>,
    reg: Option<&crate::agent_registry::AgentRegistry>,
    ledger: &crate::steer_ledger::SteerLedger,
) -> Option<QueuedTurn> {
    pick_follow_up_with_registry(
        from_agent,
        slot,
        agent_reports,
        reg,
        ledger,
        &mut Default::default(),
    )
}

/// Uncached [`argument_candidates_cached`].
fn argument_candidates(
    line: &str,
    home: Option<&std::path::Path>,
    active: &str,
) -> Option<(String, Vec<MenuItem<SlashCmd>>)> {
    argument_candidates_cached(line, home, active, &mut None)
}

/// `plugin_send`'s state is process-wide, so the drain-order tests
/// must not interleave with each other.
fn send_guard() -> std::sync::MutexGuard<'static, ()> {
    static L: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let g = L.lock().unwrap_or_else(|e| e.into_inner());
    crate::plugin_send::install(crate::plugin_send::Sink { steer_tx: None });
    while crate::plugin_send::take_pending().is_some() {}
    let _ = crate::plugin_send::take_echoes();
    // Clear rule 2's origin as well: the sibling test below leaves
    // a turn attributed to `p`, and inheriting it would refuse the
    // very send this test is set up to make.
    crate::plugin_send::mark_turn_origin(None);
    crate::plugin_send::reset_turn();
    g
}

/// **The human outranks the plugin.** All three sources are loaded
/// at once and drained to exhaustion, so the assertion is about
/// ORDER and not merely about each source being reachable — a
/// version that reads the plugin first still returns all three
/// strings and would pass a weaker test.
///
/// A human's queued line is something the user typed and watched
/// land; a plugin's is something software decided to spend their
/// money on.
#[test]
fn the_plugin_overflow_is_drained_last_of_the_three_sources() {
    let _g = send_guard();
    crate::plugin_send::send("p", "from the plugin").expect("queued, no live channel");

    let mut slot: VecDeque<QueuedTurn> = VecDeque::new();
    slot.push_back(QueuedTurn::Other("from the human".to_string()));
    let mut agent_reports: VecDeque<ReportBatch> = VecDeque::new();

    assert_eq!(
        pick_user_and_reports(
            Some("from the agent".into()),
            &mut slot,
            &mut agent_reports,
            &Default::default()
        )
        .as_ref()
        .map(QueuedTurn::text),
        Some("from the agent"),
        "1st: a FollowUp handled inside the turn, or a demoted steer"
    );
    assert_eq!(
        pick_user_and_reports(None, &mut slot, &mut agent_reports, &Default::default())
            .as_ref()
            .map(QueuedTurn::text),
        Some("from the human"),
        "2nd: the human's queued line must beat the plugin's message"
    );
    assert_eq!(
        pick_user_and_reports(None, &mut slot, &mut agent_reports, &Default::default())
            .as_ref()
            .map(QueuedTurn::text),
        Some("from the plugin"),
        "3rd, and only once the human has been served"
    );
    assert_eq!(
        pick_user_and_reports(None, &mut slot, &mut agent_reports, &Default::default()),
        None,
        "and then nothing"
    );
}

/// **A structural test, and a test of last resort.** The reversion
/// it exists for — deleting the per-turn `plugin_send::install` from
/// `KeyAction::StartTurn` and relying on the one at startup — came
/// back GREEN against every behavioural test in this crate, because
/// the call site sits inside `handle_action`, which needs a live
/// `Term`, an agent slot and a spawned turn task to reach.
///
/// The consequence of that deletion is not small: the steer sender
/// is created FRESH for every turn, so a sink kept from the first
/// turn holds one whose receiver died with it, and every plugin
/// message from the second turn onward would silently queue as a
/// follow-up instead of steering the running turn.
/// `plugin_send::installing_a_fresh_sink_replaces_the_previous_turns_sender`
/// pins `install`'s REPLACE semantics; nothing pinned that anyone
/// calls it.
///
/// So this reads the source. It is brittle by construction — a
/// rename breaks it — and that is the accepted cost: a brittle test
/// that fails loudly on the right change beats a silent capability
/// that degrades after the first turn. If you are here because a
/// rename broke it, update the needle; if you are here because you
/// moved the call, move the needle with it and make sure the new
/// home still runs once per turn.
#[test]
fn the_send_sink_is_republished_on_every_turn_not_once_at_startup() {
    let src = include_str!("actions/handle.rs");
    let arm = src
        .split_once("let auto = matches!(start, KeyAction::NoticeTurn(_));")
        .expect("the turn-start arm must exist")
        .1
        .split_once("KeyAction::RunPluginCommand {")
        .expect("…and end where the next arm begins")
        .0;
    assert!(
        arm.contains("plugin_send::install"),
        "KeyAction::StartTurn must REPUBLISH the send sink with this \
         turn's steer sender. Installing only at startup leaves a \
         sender whose receiver died with the first turn, and every \
         later plugin message queues instead of steering — silently, \
         and only from the second turn on."
    );
    assert!(
        arm.contains("plugin_send::reset_turn"),
        "…and it must promote the staged turn origin at the SAME \
         boundary as `notify::reset_turn`. A second boundary drifts, \
         and the drift is a hole in §2.4's rule 2."
    );
}

/// The drain is also the only place that learns WHOSE turn is about
/// to start, which is what makes §2.4's rule 2 true for a turn a
/// plugin STARTED as opposed to one it steered. `StartTurn`'s
/// `plugin_send::reset_turn()` promotes it a moment later; this
/// test stands in for that call.
#[test]
fn draining_the_overflow_stages_the_turn_origin() {
    let _g = send_guard();
    crate::plugin_send::send("p", "x").expect("queued");
    let mut slot: VecDeque<QueuedTurn> = VecDeque::new();
    let mut agent_reports: VecDeque<ReportBatch> = VecDeque::new();
    assert_eq!(
        pick_user_and_reports(None, &mut slot, &mut agent_reports, &Default::default())
            .as_ref()
            .map(QueuedTurn::text),
        Some("x")
    );
    crate::plugin_send::reset_turn();
    let err = crate::plugin_send::send("p", "again")
        .expect_err("the turn that just started is this plugin's own");
    assert_eq!(
        err, "this plugin cannot send during a turn its own message started",
        "{err}"
    );
}

fn reg_cfg() -> crate::config::AgentConfig {
    crate::config::AgentConfig {
        max_live: 8,
        max_concurrency: 4,
        ..crate::config::AgentConfig::default()
    }
}

/// Two reports that finish together must arrive as ONE follow-up
/// (D-06), because `AgentRegistry::take_reports` already batches
/// everything waiting into one string (04-01) and `pick_follow_up`
/// must not call it twice for the same drain.
#[test]
fn pending_follow_ups_batches_concurrent_reports() {
    // `plugin_send` is process-wide: keep a parallel plugin test
    // from leaking into (or being drained by) this pick.
    let _g = send_guard();
    let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
    reg.push_report("a1", crate::agent_registry::AgentState::Completed, "r1");
    reg.push_report("a2", crate::agent_registry::AgentState::Completed, "r2");

    let mut slot: VecDeque<QueuedTurn> = VecDeque::new();
    let mut agent_reports: VecDeque<ReportBatch> = VecDeque::new();
    let text = pick_with_registry(
        None,
        &mut slot,
        &mut agent_reports,
        Some(&reg),
        &Default::default(),
    )
    .expect("one batched follow-up");
    assert!(text.text().contains("[agent a1 finished"), "{text:?}");
    assert!(text.text().contains("[agent a2 finished"), "{text:?}");
    assert_eq!(
        pick_with_registry(
            None,
            &mut slot,
            &mut agent_reports,
            Some(&reg),
            &Default::default()
        ),
        None,
        "drained — a second pick must not resurface the same reports"
    );
}

/// Idle: a pending report makes the follow-up picker return it, the
/// same path a queued human line takes.
#[test]
fn idle_pick_surfaces_a_pending_agent_report() {
    // `plugin_send` is process-wide: keep a parallel plugin test
    // from leaking into (or being drained by) this pick.
    let _g = send_guard();
    let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
    reg.push_report("a1", crate::agent_registry::AgentState::Completed, "done");
    let mut slot: VecDeque<QueuedTurn> = VecDeque::new();
    let mut agent_reports: VecDeque<ReportBatch> = VecDeque::new();
    let text = pick_with_registry(
        None,
        &mut slot,
        &mut agent_reports,
        Some(&reg),
        &Default::default(),
    )
    .expect("the idle picker finds it");
    assert!(text.text().contains("[agent a1 finished"), "{text:?}");
}

/// Streaming: the report is sent as `SteerMessage::FollowUp` on
/// `steer_tx`.
#[test]
fn streaming_send_delivers_report_as_follow_up_steer_message() {
    let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
    reg.push_report("a1", crate::agent_registry::AgentState::Completed, "done");
    let (tx, mut rx) = mpsc::channel(8);
    let mut agent_reports: VecDeque<ReportBatch> = VecDeque::new();
    send_agent_reports_to_turn_with_registry(Some(&tx), &mut agent_reports, Some(&reg));
    match rx.try_recv().expect("a message was sent") {
        SteerMessage::FollowUp { text } => assert!(text.contains("[agent a1 finished")),
        other => panic!("expected FollowUp, got {other:?}"),
    }
    assert!(agent_reports.is_empty(), "delivered, not kept for later");
}

/// If the send fails (turn ended, receiver dropped) the text stays
/// in the outbox slot and is picked up when idle — never lost,
/// never duplicated.
#[test]
fn streaming_send_failure_keeps_the_report_for_the_next_idle_pick() {
    // `plugin_send` is process-wide: keep a parallel plugin test
    // from leaking into (or being drained by) this pick.
    let _g = send_guard();
    let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
    reg.push_report("a1", crate::agent_registry::AgentState::Completed, "done");
    let (tx, rx) = mpsc::channel(8);
    drop(rx); // receiver gone: the turn already ended
    let mut agent_reports: VecDeque<ReportBatch> = VecDeque::new();
    send_agent_reports_to_turn_with_registry(Some(&tx), &mut agent_reports, Some(&reg));
    assert_eq!(agent_reports.len(), 1, "kept, not dropped");

    let mut slot: VecDeque<QueuedTurn> = VecDeque::new();
    let text = pick_with_registry(
        None,
        &mut slot,
        &mut agent_reports,
        Some(&reg),
        &Default::default(),
    )
    .expect("the next idle pick finds it");
    assert!(text.text().contains("[agent a1 finished"), "{text:?}");
    assert_eq!(
        pick_with_registry(
            None,
            &mut slot,
            &mut agent_reports,
            Some(&reg),
            &Default::default()
        ),
        None,
        "never duplicated"
    );
}

/// Human `follow_up_slot` / `Agent::pending_follow_ups` keep their
/// existing priority over agent reports.
#[test]
fn human_follow_up_outranks_a_pending_agent_report() {
    // `plugin_send` is process-wide: keep a parallel plugin test
    // from leaking into (or being drained by) this pick.
    let _g = send_guard();
    let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
    reg.push_report("a1", crate::agent_registry::AgentState::Completed, "done");
    let mut slot: VecDeque<QueuedTurn> = VecDeque::new();
    slot.push_back(QueuedTurn::Other("from the human".to_string()));
    let mut agent_reports: VecDeque<ReportBatch> = VecDeque::new();

    assert_eq!(
        pick_with_registry(
            Some("from the agent field".into()),
            &mut slot,
            &mut agent_reports,
            Some(&reg),
            &Default::default(),
        )
        .as_ref()
        .map(QueuedTurn::text),
        Some("from the agent field"),
        "1st: Agent::pending_follow_ups"
    );
    assert_eq!(
        pick_with_registry(
            None,
            &mut slot,
            &mut agent_reports,
            Some(&reg),
            &Default::default()
        )
        .as_ref()
        .map(QueuedTurn::text),
        Some("from the human"),
        "2nd: follow_up_slot beats the background-agent report"
    );
    let text = pick_with_registry(
        None,
        &mut slot,
        &mut agent_reports,
        Some(&reg),
        &Default::default(),
    )
    .expect("3rd: the background report, once humans are served");
    assert!(text.text().contains("[agent a1 finished"), "{text:?}");
}

/// One flattened string per rendered `Line`, for assertions that
/// don't care about per-span styling.
pub(in crate::mode::tui) fn line_texts(lines: &[Line<'static>]) -> Vec<String> {
    lines
        .iter()
        .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
        .collect()
}

/// A `/reload` typed mid-turn must not be blamed on the config.
///
/// The agent is moved out of its slot for the duration of a turn, so
/// the reload does nothing; the `None` report then fell through to
/// the config-parse arm and asserted a parse failure that had not
/// happened. Verified against the real binary before and after:
/// with one identical config, an idle `/reload` reported
/// "1 extension(s) reloaded" while a mid-turn one reported
/// "config.toml did not parse".
#[test]
fn a_midturn_reload_says_a_turn_is_in_flight_not_that_the_config_is_broken() {
    let busy = reload_extensions_clause(None, true);
    assert!(
        busy.contains("turn is in flight"),
        "must name the real reason: {busy:?}"
    );
    assert!(
        !busy.contains("did not parse"),
        "a busy agent is not a broken config: {busy:?}"
    );
}

/// The other `None` case must keep its own, different message —
/// otherwise the fix above just relabels a real parse failure.
#[test]
fn an_unparseable_config_still_says_so() {
    let broken = reload_extensions_clause(None, false);
    assert!(
        broken.contains("did not parse"),
        "a genuine parse failure must still say so: {broken:?}"
    );
    assert!(!broken.contains("turn is in flight"), "{broken:?}");
}

/// And a report that exists always wins over both.
#[test]
fn a_present_report_is_used_verbatim_even_when_busy() {
    let r = crate::agent::build::ExtensionReloadReport {
        supported: true,
        replaced: vec!["p".into()],
        tools: 2,
        ..Default::default()
    };
    let line = reload_extensions_clause(Some(&r), true);
    assert_eq!(line, r.line());
}

#[test]
fn subscriptions_section_is_empty_when_nothing_subscribed() {
    assert!(subscriptions_section(&[]).is_empty());
}

#[test]
fn subscriptions_section_lists_header_and_one_line_per_plugin() {
    let subs = vec![
        (
            "watcher".to_string(),
            vec!["turn_end".to_string(), "turn_start".to_string()],
        ),
        ("logger".to_string(), vec!["input".to_string()]),
    ];
    let lines = subscriptions_section(&subs);
    let texts = line_texts(&lines);
    assert_eq!(texts.len(), 3, "header + one line per plugin");
    assert!(texts[0].contains("Watching events"));
    assert!(texts[0].contains("2"), "header should count the plugins");
    assert!(texts[1].contains("watcher"));
    assert!(texts[1].contains("turn_end, turn_start"));
    assert!(texts[2].contains("logger"));
    assert!(texts[2].contains("input"));
}

/// A plugin name at or past the pad width must still be separated
/// from the value beside it.
///
/// `format!("  {plugin:<20}")` pads only up to 20 columns, so a
/// longer name consumed the whole field and the next span began
/// immediately — real output read
/// `nanopi-events-plugin.componentinput, turn_start`. Both example
/// plugins ship names past that width, so this was the normal case,
/// not an edge one. The tests above use "watcher" and "logger",
/// which fit, which is why they never saw it.
#[test]
fn a_long_plugin_name_stays_separated_from_its_event_list() {
    let long = "nanopi-events-plugin.component".to_string();
    assert!(long.len() > 20, "fixture must exceed the pad width");
    let subs = vec![(long.clone(), vec!["input".to_string()])];
    let texts = line_texts(&subscriptions_section(&subs));
    assert!(
        !texts[1].contains(&format!("{long}input")),
        "name ran into the event list: {:?}",
        texts[1]
    );
    assert!(
        texts[1].contains(&format!("{long} ")),
        "expected whitespace after the name: {:?}",
        texts[1]
    );
}

/// Same defect, the `Plugin grants` section. Observed as
/// `nanopi-events-plugin.componentno grants`.
#[test]
fn a_long_plugin_name_stays_separated_from_its_grant_summary() {
    let long = "nanopi-events-plugin.component";
    let grants = vec![crate::plugin_grants::PluginGrants {
        plugin_name: long.to_string(),
        path: "/tmp/events.wasm".into(),
        grants: vec![],
    }];
    let texts = line_texts(&grants_section(&grants));
    assert!(
        !texts[1].contains(&format!("{long}no grants")),
        "name ran into the summary: {:?}",
        texts[1]
    );
}

#[test]
fn grants_section_is_empty_when_no_plugin_loaded() {
    // The non-`wasm` build takes this path on every `/tools`, so a
    // heading here would be a permanent lie in the default binary.
    assert!(grants_section(&[]).is_empty());
}

#[test]
fn grants_section_gives_a_powerless_plugin_a_row_saying_so() {
    let grants = vec![
        crate::plugin_grants::PluginGrants {
            plugin_name: "indexer".into(),
            path: "/tmp/indexer.wasm".into(),
            grants: vec!["allow_tools(find, read)".into()],
        },
        crate::plugin_grants::PluginGrants {
            plugin_name: "formatter".into(),
            path: "/tmp/formatter.wasm".into(),
            grants: Vec::new(),
        },
    ];
    let texts = line_texts(&grants_section(&grants));
    assert_eq!(texts.len(), 3, "header + one row per plugin: {texts:?}");
    assert!(texts[0].contains("Plugin grants"), "{texts:?}");
    assert!(
        texts[0].contains('2'),
        "header counts the plugins: {texts:?}"
    );
    assert!(texts[1].contains("indexer"), "{texts:?}");
    assert!(texts[1].contains("allow_tools(find, read)"), "{texts:?}");
    assert!(texts[2].contains("formatter"), "{texts:?}");
    assert!(
        texts[2].contains("no grants"),
        "an ungranted plugin must still get a row, and it must SAY \
         it holds nothing — otherwise `installed, powerless` and \
         `not installed` read the same: {texts:?}"
    );
}

#[test]
fn agent_reports_are_collapsed_and_other_messages_are_not() {
    let mut report = String::from("[agent a6 finished: done] ---\nid: a6\nstate: done\nturns: 2\ntokens: 0\n---\n\n# Report\n\n## Summary\n\n");
    for i in 0..30 {
        report.push_str(&format!("- point {i}\n"));
    }
    let p = preview_text(&report, None, 80);
    assert_eq!(p.lines().next(), Some("✓ [agent a6 done]"));
    assert!(p.lines().count() <= 5, "{p}");
    assert!(p.contains("point 0") && !p.contains("point 29"), "{p}");
    assert!(p.contains("Ctrl+G shows the full report"), "{p}");
    assert!(!is_agent_report("[agent a1 is still working]"));
    let limited = "[agent a1 finished: limit_reached] ---\nid: a1\nstate: limit_reached\nturns: 50\nlimit: max_turns\n---\n\n# Report\n\n## Summary\n\nscanned 3 of 9 days\n";
    let p = preview_text(limited, None, 120);
    assert_eq!(
        p.lines().next(),
        Some("⏱ [agent a1 stopped: hit the turn limit · /agents continue a1 · or raise [agent] max_turns]"),
        "{p}"
    );
}

fn preview_text(msg: &str, sent_at: Option<&str>, width: usize) -> String {
    report_preview(msg, sent_at, width, "Ctrl+G")
        .into_iter()
        .map(|(text, time)| text + &time.unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn report_titles_carry_their_own_completion_time() {
    let ended = ["2026-01-02T03:04:05+08:00", "2026-01-02T05:06:07+08:00"];
    let stamp = |t: &str| turn_stamp(t, &chrono::Local).unwrap();
    let report = |id: &str, ended: &str| {
        format!("[agent {id} finished: done] ---\nid: {id}\nended: {ended}\n---\n\n## Summary\n\nwork of {id}\n")
    };
    let batch = format!("{}\n\n{}", report("a1", ended[0]), report("a2", ended[1]));
    let sent = "2026-03-04T10:11:12Z";
    let lines = |msg: &str, sent: Option<&str>, width| {
        preview_text(msg, sent, width)
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    // Delivered late: each title keeps its own end time.
    assert_eq!(
        lines(&batch, Some(sent), 80),
        [
            format!("✓ [agent a1 done] · {}", stamp(ended[0])),
            "work of a1".into(),
            format!("✓ [agent a2 done] · {}", stamp(ended[1])),
            "work of a2".into(),
            "… Ctrl+G shows the full report".into(),
        ]
    );
    // No end time: the send time; neither: none.
    let bare = "[agent a1 finished: failed] boom";
    assert!(lines(bare, Some(sent), 80)[0].ends_with(&format!(" · {}", stamp(sent))));
    assert!(!lines(bare, None, 80)[0].contains(" · "));
    // Narrow: the clock time only, then nothing.
    let one = report("a1", ended[0]);
    assert_eq!(
        lines(&one, None, 35)[0],
        format!("✓ [agent a1 done] · {}", &stamp(ended[0])[11..])
    );
    assert_eq!(lines(&one, None, 25)[0], "✓ [agent a1 done]");

    let mut app = mkapp();
    let rows = held_rows(|term| {
        render_prompt_echo(term, &mut app, &batch, Some(sent), true).unwrap();
    });
    for t in ended {
        let want = format!(" · {}", stamp(t));
        assert_eq!(
            rows.iter().filter(|r| r.ends_with(&want)).count(),
            1,
            "{rows:#?}"
        );
    }

    // Replayed from the session: the stored send time, not the clock.
    let entries = [session::SessionEntry::Message {
        id: "1".into(),
        timestamp: sent.into(),
        role: "user".into(),
        content: bare.into(),
        model: None,
        origin: Some("auto".into()),
    }];
    let replayed = held_rows(|term| {
        replay_history(term, &mut app, &entries, "m").unwrap();
    });
    let want = format!(" · {}", stamp(sent));
    assert_eq!(
        replayed.iter().filter(|r| r.ends_with(&want)).count(),
        1,
        "{replayed:#?}"
    );
}

#[test]
fn image_command_resolves_paths_and_refuses_what_it_cannot_show() {
    assert!(
        matches!(dispatch_slash(SlashCmd::Image, "a.png".into()), KeyAction::ShowImage(ref a) if a == "a.png")
    );
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path();
    assert_eq!(image_path("shot.png", cwd).unwrap(), cwd.join("shot.png"));
    let absolute = cwd.join("my shot.png");
    assert_eq!(
        image_path(&format!("  '{}'  ", absolute.display()), cwd).unwrap(),
        absolute
    );
    assert_eq!(image_path("\"a b.gif\"", cwd).unwrap(), cwd.join("a b.gif"));
    assert!(
        image_path("   ", cwd).is_none(),
        "empty argument shows usage"
    );

    let dir = tempfile::tempdir().unwrap();
    let png = dir.path().join("ok.png");
    std::fs::write(&png, inline_image::LOGO_PNG).unwrap();
    assert_eq!(
        load_display_image(&png).unwrap(),
        (inline_image::LOGO_PNG.to_vec(), "image/png")
    );
    let webp = dir.path().join("x.webp");
    std::fs::write(&webp, b"RIFF\0\0\0\0WEBPVP8 ").unwrap();
    assert!(load_display_image(&webp)
        .unwrap_err()
        .contains("only PNG, JPEG and GIF"));
    let txt = dir.path().join("notes.txt");
    std::fs::write(&txt, "hello").unwrap();
    assert!(load_display_image(&txt)
        .unwrap_err()
        .contains("not a PNG, JPEG or GIF"));
    assert!(load_display_image(&dir.path().join("missing.png"))
        .unwrap_err()
        .starts_with("cannot open"));
    assert!(load_display_image(dir.path())
        .unwrap_err()
        .contains("is not a file"));
    let big = dir.path().join("big.png");
    std::fs::File::create(&big)
        .unwrap()
        .set_len(inline_image::MAX_FILE_BYTES + 1)
        .unwrap();
    assert!(load_display_image(&big)
        .unwrap_err()
        .contains("images up to"));
}

fn line_text(l: &Line) -> String {
    l.spans.iter().map(|s| s.content.as_ref()).collect()
}

/// Every kind of change Dream logs becomes an aligned row with its
/// icon; the finish block leads with time and counts and ends with
/// where to look; status labels stay a column.
#[test]
fn dream_output_has_structure() {
    let cases = [
        (
            "created `fs-core-build` (troubleshooting): a verified fix",
            "+",
            "created",
            "fs-core-build",
            "troubleshooting · a verified fix",
        ),
        (
            "merged new evidence into `fs-core-build`: same symptom again",
            "~",
            "merged",
            "fs-core-build",
            "same symptom again",
        ),
        (
            "marked `old-entry` needs review: contradicted",
            "!",
            "review",
            "old-entry",
            "contradicted",
        ),
        (
            "archived `old-entry`: superseded",
            "▫",
            "archived",
            "old-entry",
            "superseded",
        ),
        (
            "forgot `stale` (recoverable 30 days): no value",
            "−",
            "forgot",
            "stale",
            "recoverable 30 days · no value",
        ),
        (
            "pinned `recovery`: rare but vital",
            "↑",
            "pinned",
            "recovery",
            "rare but vital",
        ),
        (
            "unpinned `recovery`: no longer needed",
            "↓",
            "unpinned",
            "recovery",
            "no longer needed",
        ),
    ];
    for (line, icon, verb, id, detail) in cases {
        let (i, v, _, got_id, got_detail) = dream_change(line).unwrap_or_else(|| panic!("{line}"));
        assert_eq!(
            (i, v, got_id.as_str(), got_detail.as_str()),
            (icon, verb, id, detail),
            "{line}"
        );
    }
    assert!(dream_change("budget: model-call limit reached").is_none());

    let report = crate::memory::DreamReport {
        text: String::new(),
        model: "claude-opus-5-5".into(),
        range: "unprocessed notes".into(),
        elapsed: std::time::Duration::from_millis(14_200),
        notes_processed: 3,
        pending: 1,
        withheld: 0,
        changes: vec![
            "created `freeswitch-core-build` (troubleshooting): verified fix".into(),
            "created `rpi-cron` (troubleshooting): fix unverified".into(),
        ],
        summaries: vec!["Created two troubleshooting entries.".into()],
    };
    let lines: Vec<String> = dream_report_lines(&report, 120)
        .iter()
        .map(line_text)
        .collect();
    assert_eq!(
        lines[0],
        "◆ Dream finished · 14.2s · 3 notes → 2 changes · claude-opus-5-5"
    );
    assert!(
        lines[1].starts_with("  + created  freeswitch-core-build   troubleshooting · verified fix"),
        "{lines:#?}"
    );
    assert!(
        lines[2].starts_with("  + created  rpi-cron                troubleshooting"),
        "ids align: {lines:#?}"
    );
    assert_eq!(lines[3], "  “Created two troubleshooting entries.”");
    assert_eq!(lines[4], "  ↳ 1 pending · /dream log for details");

    let status = "Last run    2026-11-26 02:03:11 +08:00 · ok, 3 changes\n            unprocessed notes · 1 model call\nBacklog     1 unprocessed daily note";
    let lines = dream_text_lines(status, 120);
    assert_eq!(
        lines[0].spans[0].content, "Last run    ",
        "label column styled apart"
    );
    assert_eq!(
        lines[1].spans[0].style.fg,
        Some(Color::DarkGray),
        "details under the label are dim"
    );
    let log = "\n## Dream 2026-11-26 02:03:11 +08:00 · unprocessed notes · model m\n- created `a` (method): why\n- summary: did things";
    let lines: Vec<String> = dream_text_lines(log, 120).iter().map(line_text).collect();
    assert!(
        lines.iter().any(|l| l.starts_with("◆ Dream 2026-11-26")),
        "{lines:#?}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("  + created  a")),
        "{lines:#?}"
    );
    assert!(lines.iter().any(|l| l == "  “did things”"), "{lines:#?}");
}

#[test]
fn parse_agents_merge_and_resolve() {
    assert!(matches!(parse_agents_args("merge a3"), Ok(AgentsCmd::Merge(q)) if q == "a3"));
    assert!(
        matches!(parse_agents_args("resolve fourier"), Ok(AgentsCmd::Resolve(q)) if q == "fourier")
    );
    assert!(parse_agents_args("merge").is_err());
    assert!(parse_agents_args("resolve a1 a2").is_err());
    assert!(AGENTS_USAGE.contains("/agents merge") && AGENTS_USAGE.contains("/agents resolve"));
}

#[test]
fn agents_continue_parses_target_and_optional_message() {
    for (line, model) in [
        ("transfer a1", None),
        ("transfer a1 beta/m", Some("beta/m")),
    ] {
        match parse_agents_args(line) {
            Ok(AgentsCmd::Transfer { query, model: m }) => {
                assert_eq!((query.as_str(), m.as_deref()), ("a1", model))
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(parse_agents_args("transfer").is_err());
    assert!(parse_agents_args("transfer a1 m extra").is_err());
    match parse_agents_args("continue a1") {
        Ok(AgentsCmd::Continue { query, message }) => {
            assert_eq!((query.as_str(), message), ("a1", None))
        }
        other => panic!("{other:?}"),
    }
    match parse_agents_args("continue fourier scan the remaining six days") {
        Ok(AgentsCmd::Continue { query, message }) => {
            assert_eq!(query, "fourier");
            assert_eq!(message.as_deref(), Some("scan the remaining six days"));
        }
        other => panic!("{other:?}"),
    }
    assert!(parse_agents_args("continue").is_err(), "needs an agent");
    assert!(matches!(
        dispatch_slash(SlashCmd::Agents, "continue a2".into()),
        KeyAction::ContinueAgent { ref query, message: None } if query == "a2"
    ));
}

/// Regression: a recalled `/command` opened the palette, which then
/// took Up/Down, so history stopped there. Up keeps walking history,
/// and Enter on a recalled command still runs it.
#[test]
fn history_walks_past_recalled_slash_commands() {
    let mut app = mkapp();
    for t in ["plain older prompt", "/agents", "plain newest prompt"] {
        app.input.insert_str(t);
        app.input
            .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }
    let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
    interpret_key(&mut app, up);
    interpret_key(&mut app, up);
    assert_eq!(app.input.as_string(), "/agents");
    assert!(
        app.palette.is_some(),
        "the recalled command shows its palette"
    );
    interpret_key(&mut app, up);
    assert_eq!(
        app.input.as_string(),
        "plain older prompt",
        "Up went on through history"
    );
    assert!(app.palette.is_none());
    interpret_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.input.as_string(), "/agents");
    let action = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(action, KeyAction::OpenAgentsPicker), "{action:?}");
}

/// Browsing history labels the input box with the position.
#[test]
fn input_box_shows_the_history_position_while_browsing() {
    let mut app = mkapp();
    let row0 = |app: &App| {
        let area = Rect::new(0, 0, 60, DOCK_HEIGHT);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, app);
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .into_iter()
            .take_while(|r| !r.starts_with("> "))
            .last()
            .unwrap()
    };
    assert!(!row0(&app).contains("History"), "{}", row0(&app));
    for t in ["one", "two", "three"] {
        app.input.insert_str(t);
        app.input
            .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }
    app.input
        .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    app.input
        .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    let top = row0(&app);
    assert!(top.starts_with("── History 2/3 ─"), "{top}");
}

#[test]
fn scrollback_wraps_by_display_width() {
    let wrap = |text: &str, width| {
        let line = Line::raw(text);
        wrap_scrollback(&line, width, Style::default())
            .iter()
            .map(|row| {
                row.iter()
                    .map(|(g, _)| g.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(wrap("你好世界吗", 5), ["你好", "世界", "吗"]);
    assert_eq!(wrap("e\u{301}好!", 3), ["e\u{301}好", "!"]);
    assert_eq!(wrap("hello world foo", 11), ["hello world", "foo"]);
    assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
    assert_eq!(wrap("    indented", 80), ["    indented"]);
}

#[test]
fn scrollback_wrap_keeps_every_character_across_styles() {
    // A ZWJ emoji split over three differently styled spans, a combining
    // mark in its own span, CJK and runs of spaces. Only the single
    // space at each break point may be dropped (our wrap-point rule);
    // every other character survives at every width.
    let line = Line::from(vec![
        Span::styled("e", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw("\u{301} 👩"),
        Span::styled("\u{200d}", Style::default().fg(Color::Red)),
        Span::raw("💻    中文  const value = \"a  b\";  END"),
    ]);
    let source = line.to_string();
    let strip = |s: &str| s.chars().filter(|c| *c != ' ').collect::<String>();
    for width in 2..=80 {
        let rows = wrap_scrollback(&line, width, Style::default());
        let texts: Vec<String> = rows
            .iter()
            .map(|row| row.iter().map(|(g, _)| g.content.as_ref()).collect())
            .collect();
        let restored = texts.concat();
        assert_eq!(
            strip(&restored),
            strip(&source),
            "content changed at width {width}"
        );
        let lost = source.matches(' ').count() - restored.matches(' ').count();
        assert!(
            lost < rows.len(),
            "more than one space per break dropped at width {width}"
        );
        assert!(rows
            .iter()
            .all(|row| row.iter().map(|(_, w)| w).sum::<usize>() <= width));
        assert!(rows
            .iter()
            .flatten()
            .any(|(g, w)| g.content == "👩\u{200d}💻" && *w == 2));
        assert!(rows.iter().flatten().any(|(g, _)| g.content == "e\u{301}"));
    }
}

#[test]
fn scrollback_wrap_honors_newlines_tabs_and_line_styles() {
    let style = Style::default().fg(Color::Green);
    let line = Line::from(vec![Span::raw(""), Span::raw("first\n\tlast")]).style(style);
    let rows = wrap_scrollback(&line, 5, Style::default());
    let text: Vec<String> = rows
        .iter()
        .map(|row| row.iter().map(|(g, _)| g.content.as_ref()).collect())
        .collect();
    assert_eq!(text, ["first", "    l", "ast"]);
    assert!(rows.iter().flatten().all(|(g, _)| g.style.fg == style.fg));
}

#[test]
fn scrollback_wrap_keeps_zero_width_and_drops_other_controls() {
    let line = Line::raw("a\u{200b}b\u{7}c\u{1b}[31m");
    let rows = wrap_scrollback(&line, 80, Style::default());
    let text: String = rows
        .iter()
        .flatten()
        .map(|(g, _)| g.content.as_ref())
        .collect();
    assert_eq!(text, "a\u{200b}bc[31m");
    // A leading combining mark gets a visible base instead of vanishing.
    let rows = wrap_scrollback(&Line::raw("\u{301}x"), 80, Style::default());
    let text: String = rows
        .iter()
        .flatten()
        .map(|(g, _)| g.content.as_ref())
        .collect();
    assert_eq!(text, "◌\u{301}x");
}

#[test]
fn scrollback_wrap_preserves_wide_graphemes_on_a_one_column_terminal() {
    let line = Line::raw("a中b👩\u{200d}💻x");
    let rows = wrap_scrollback(&line, 1, Style::default());
    let displayed: String = rows
        .iter()
        .flatten()
        .map(|(g, _)| g.content.as_ref())
        .collect();
    assert_eq!(displayed, r"a\u{4e2d}b\u{1f469}\u{200d}\u{1f4bb}x");
    assert!(rows
        .iter()
        .all(|row| row.iter().map(|(_, width)| width).sum::<usize>() <= 1));
}

#[test]
fn input_scroll_window_fits_without_scroll() {
    // 3 lines, cursor on line 1, window of 5 → show all, no scroll.
    assert_eq!(input_scroll_window(1, 3, 5), (0, 3));
}

#[test]
fn wrap_input_lines_splits_long_line() {
    let lines = vec!["abcdefghij".to_string()];
    // Width 4 → "abcd" / "efgh" / "ij" (3 display rows).
    let (rows, cur) = wrap_input_lines(&lines, 4, (0, 10));
    let texts: Vec<&str> = rows
        .iter()
        .map(|r| &lines[r.logical_row][r.start..r.end])
        .collect();
    assert_eq!(texts, vec!["abcd", "efgh", "ij"]);
    // Only the first segment carries the marker.
    assert!(rows[0].is_first && !rows[1].is_first && !rows[2].is_first);
    // Cursor at end-of-line lands on the last display row.
    assert_eq!(cur, 2);
}

#[test]
fn wrap_input_lines_cursor_midline() {
    let lines = vec!["abcdefghij".to_string()];
    // Cursor at byte 5 (the 'f') sits in the second segment "efgh".
    let (_, cur) = wrap_input_lines(&lines, 4, (0, 5));
    assert_eq!(cur, 1);
}

#[test]
fn wrap_input_lines_wide_chars_count_two() {
    // CJK chars are width 2, so width 4 fits two per row.
    let lines = vec!["你好世界".to_string()];
    let (rows, _) = wrap_input_lines(&lines, 4, (0, 0));
    assert_eq!(rows.len(), 2);
    let texts: Vec<&str> = rows
        .iter()
        .map(|r| &lines[r.logical_row][r.start..r.end])
        .collect();
    assert_eq!(texts, vec!["你好", "世界"]);
}

#[test]
fn input_wrap_preserves_combined_emoji_and_a_visible_cursor_at_the_right_edge() {
    let lines = vec!["👩\u{200d}💻你好".to_string()];
    let (rows, cur) = wrap_input_lines(&lines, 4, (0, lines[0].len()));
    let texts: Vec<&str> = rows.iter().map(|r| &lines[0][r.start..r.end]).collect();
    assert_eq!(texts, ["👩\u{200d}💻你", "好"]);
    assert_eq!(cur, 1);

    let lines = vec!["你好".to_string()];
    let (rows, cur) = wrap_input_lines(&lines, 4, (0, lines[0].len()));
    assert_eq!(
        rows.len(),
        2,
        "the full row needs a new cell for the cursor"
    );
    assert_eq!(cur, 1);
    assert_eq!(rows[cur].start, lines[0].len());
    // A cursor elsewhere does not get the extra row.
    let (rows, cur) = wrap_input_lines(&lines, 4, (0, 0));
    assert_eq!((rows.len(), cur), (1, 0));
}

#[test]
fn narrow_input_renders_the_tail_and_the_cursor_without_clipping() {
    let mut app = mkapp();
    app.input.insert_str("你好世界你好世界你好世界");
    let area = Rect::new(0, 0, 10, DOCK_HEIGHT);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    assert!(
        buf.content
            .iter()
            .any(|c| c.modifier.contains(Modifier::REVERSED)),
        "a full-width final input row must still show its cursor"
    );
}

#[test]
fn input_cursor_covers_a_whole_combined_emoji() {
    let mut app = mkapp();
    app.input.insert_str("x👩\u{200d}💻y");
    // Left twice from the end: before `y`, then one char back, which
    // is inside the emoji (between the ZWJ and 💻).
    app.input.handle_key(KeyEvent::from(KeyCode::Left));
    app.input.handle_key(KeyEvent::from(KeyCode::Left));
    let area = Rect::new(0, 0, 40, DOCK_HEIGHT);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let cursor: Vec<&str> = buf
        .content
        .iter()
        .filter(|c| c.modifier.contains(Modifier::REVERSED))
        .map(|c| c.symbol())
        .collect();
    assert_eq!(
        cursor,
        ["👩\u{200d}💻"],
        "the cursor must cover the whole emoji"
    );
}

#[test]
fn wrap_input_lines_empty_line_yields_one_row() {
    let lines = vec![String::new()];
    let (rows, cur) = wrap_input_lines(&lines, 10, (0, 0));
    assert_eq!(rows.len(), 1);
    assert_eq!(cur, 0);
}

#[test]
fn wrap_input_lines_multiple_logical_lines() {
    let lines = vec!["short".to_string(), "another".to_string()];
    let (rows, cur) = wrap_input_lines(&lines, 80, (1, 7));
    assert_eq!(rows.len(), 2);
    // Each logical line's first (only) row is a marker row.
    assert!(rows[0].is_first && rows[1].is_first);
    assert_eq!(cur, 1);
}

#[test]
fn input_scroll_window_anchors_to_cursor_on_overflow() {
    // 33 lines, cursor on the last (32), window 5 → show 28..33.
    assert_eq!(input_scroll_window(32, 33, 5), (28, 33));
    // Cursor mid-buffer past the first window → window ends at cursor+1.
    assert_eq!(input_scroll_window(10, 33, 5), (6, 11));
    // Cursor still within the first window → pinned to top.
    assert_eq!(input_scroll_window(4, 33, 5), (0, 5));
}

#[test]
fn input_scroll_window_handles_degenerate_visible() {
    // visible clamps to at least 1 so we never produce an empty box.
    assert_eq!(input_scroll_window(0, 1, 0), (0, 1));
}

// ─────── swap_agent_with_reason (Task 3, §2.2c) ───────

/// Test-only Provider — never called by these tests (they only
/// exercise `fire_session_shutdown` / `fire_session_start`, not
/// `run_turn`), so it can be a stub that panics if invoked.
struct DeadProvider;

#[async_trait::async_trait]
impl crate::agent::loop_::Provider for DeadProvider {
    fn id(&self) -> &'static str {
        "dead"
    }
    async fn stream_turn(
        &self,
        _ctx: &crate::agent::context::Context,
        _tx: mpsc::Sender<AgentEvent>,
    ) -> Result<crate::event::Usage, String> {
        panic!("swap_agent_with_reason tests must not drive a turn");
    }
}

fn tmp_dir() -> crate::ScratchPath {
    crate::ScratchPath::dir("nanopi-tui-swap-")
}

/// A swap ends the conversation of the process-wide job manager, so tests
/// that swap or await its jobs take turns.
static CONVERSATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(in crate::mode::tui) fn agent_with_id(
    dir: &std::path::Path,
    session_id: &str,
    hooks: HooksConfig,
) -> Agent {
    let session_path = dir.join(format!("{session_id}.jsonl"));
    std::fs::write(
        &session_path,
        format!(
            "{{\"type\":\"session\",\"version\":2,\"id\":\"{session_id}\",\"timestamp\":\"2026-08-10T00:00:00Z\",\"cwd\":\"/tmp\",\"model\":\"m\",\"base_url\":\"\"}}\n"
        ),
    )
    .unwrap();
    Agent {
        context: crate::agent::context::Context::default(),
        provider: Box::new(DeadProvider),
        registry: ToolRegistry::standard(),
        plugin_grants: Vec::new(),
        session_path,
        session_id: session_id.to_string(),
        cwd: dir.to_path_buf(),
        permission: PermissionGate::from_cli(false, None),
        hooks,
        model: "m".into(),
        base_url: String::new(),
        api_key: String::new(),
        usage_total: crate::event::Usage::default(),
        main_usage: Default::default(),
        limits: Default::default(),
        turn_count: 0,
        skills: Vec::new(),
        no_context_files: false,
        pending_follow_ups: Default::default(),
        tool_exec_mode: crate::config::ToolExecMode::default(),
        tool_exec_overrides: Default::default(),
        plugin_commands: Vec::new(),
        event_subscribers: Default::default(),
        prompt_overrides: crate::agent::prompt_override::PromptOverrides::default(),
        system_base: None,
        compact_gate: crate::agent::loop_::compact_gate::CompactGate::new(),
        personality: None,
    }
}

/// The actual ordering assertion: `session_shutdown` fires against
/// the OUTGOING agent (session id A) BEFORE `session_start` fires
/// against the INCOMING one (session id B). A one-line-late
/// implementation (swap first, fire second) would still produce two
/// hook firings with the right event names and reason — only the
/// `session_id` on the first object catches the transposition.
#[tokio::test]
async fn swap_agent_with_reason_fires_shutdown_before_start_in_order() {
    let _turn = CONVERSATION.lock().await;
    let dir = tmp_dir();
    let transcript = dir.join("transcript.jsonl");
    let hook_script = dir.join("hook.sh");
    std::fs::write(
        &hook_script,
        format!("#!/usr/bin/env bash\ncat >> {}\n", transcript.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&hook_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let hook_cfg = HookConfig {
        matcher: "*".into(),
        kind: "command".into(),
        command: hook_script.display().to_string(),
        // An upper bound, not a pace: `run_hook` returns as soon as the
        // script exits (milliseconds when idle). 3 s was too tight under
        // load (load average 11-20): both hooks were killed with "hook
        // timed out after 3s" and the transcript stayed empty.
        timeout: 60_000,
    };
    let hooks = HooksConfig {
        session_start: vec![hook_cfg.clone()],
        session_shutdown: vec![hook_cfg],
        ..Default::default()
    };

    let outgoing = agent_with_id(&dir, "session-A", hooks.clone());
    let incoming = agent_with_id(&dir, "session-B", hooks);
    let agent_slot: Arc<Mutex<Option<Agent>>> = Arc::new(Mutex::new(Some(outgoing)));

    swap_agent_with_reason(&agent_slot, incoming, "new").await;

    let text = std::fs::read_to_string(&transcript).unwrap();
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(
        lines.len(),
        2,
        "expected exactly two hook firings, got:\n{text}"
    );

    let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();

    // The load-bearing assertion: session_id on the FIRST firing is
    // the OUTGOING agent's id, not the incoming one.
    assert_eq!(first["event"], "session_shutdown");
    assert_eq!(first["arguments"]["reason"], "new");
    assert_eq!(first["session_id"], "session-A");

    assert_eq!(second["event"], "session_start");
    assert_eq!(second["arguments"]["reason"], "new");
    assert_eq!(second["session_id"], "session-B");

    let g = agent_slot.lock().await;
    assert_eq!(g.as_ref().unwrap().session_id, "session-B");
    drop(g);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Start a `sleep 30` job with `on_done` on the process-wide manager.
async fn start_awaited_job(cwd: &std::path::Path) -> String {
    use crate::tool::Tool;
    let ctx = crate::tool::ToolContext {
        cwd: cwd.to_path_buf(),
    };
    let out = crate::tool::job::JobStartTool::new(crate::tool::job::JobManager::shared())
        .execute(
            serde_json::json!({"command": "sleep 30", "on_done": "x"}),
            &ctx,
        )
        .await
        .unwrap();
    serde_json::from_str::<serde_json::Value>(&out.content).unwrap()["job"]
        .as_str()
        .unwrap()
        .to_string()
}

/// A job's `on_done` belongs to the conversation that started it: after
/// a switch the job keeps running but nothing waits for it.
#[tokio::test]
async fn swapping_the_conversation_voids_on_done_but_keeps_the_job() {
    let _turn = CONVERSATION.lock().await;
    let dir = tmp_dir();
    let jobs = crate::tool::job::JobManager::shared();
    let slot = Arc::new(Mutex::new(Some(agent_with_id(
        &dir,
        "session-A",
        HooksConfig::default(),
    ))));
    for reason in ["new", "resume", "fork"] {
        let id = start_awaited_job(&dir).await;
        assert_eq!(jobs.awaited_running(), 1, "{reason}");
        let incoming = agent_with_id(&dir, reason, HooksConfig::default());
        swap_agent_with_reason(&slot, incoming, reason).await;
        let awaited = jobs.awaited_running();
        let running = jobs.view_of(&id).is_some_and(|v| !v.state.is_terminal());
        jobs.request_cancel(&id);
        assert!(running, "{reason}: the job must not be stopped");
        assert_eq!(awaited, 0, "{reason}");
    }
}

/// An active `/goal` is not judged while a job with `on_done` runs.
#[tokio::test]
async fn goal_check_waits_for_a_job_with_on_done() {
    let _turn = CONVERSATION.lock().await;
    let dir = tmp_dir();
    let jobs = crate::tool::job::JobManager::shared();
    let slot = Arc::new(Mutex::new(Some(agent_with_id(
        &dir,
        "session-A",
        HooksConfig::default(),
    ))));
    let mut app = mkapp();
    app.goal = Some(crate::goal::Goal::new("c".into(), 0, 1));
    let mut term = test_term();
    let id = start_awaited_job(&dir).await;

    after_goal_turn(&mut term, &mut app, &slot, false, None)
        .await
        .unwrap();
    let deferred = app.goal_eval.is_none();
    // The same turn end is judged once nothing awaits the job.
    jobs.end_conversation();
    after_goal_turn(&mut term, &mut app, &slot, false, None)
        .await
        .unwrap();
    let judged = app.goal_eval.is_some();
    abort_goal_eval(&mut app);
    jobs.request_cancel(&id);
    assert!(deferred, "deferred while the job runs");
    assert!(judged, "the job was what deferred it");
}

/// `--no-hooks` must still swap the agent but fire nothing.
#[tokio::test]
async fn swap_agent_with_reason_no_hooks_swaps_but_fires_nothing() {
    let _turn = CONVERSATION.lock().await;
    let dir = tmp_dir();
    let transcript = dir.join("transcript.jsonl");
    let hook_script = dir.join("hook.sh");
    std::fs::write(
        &hook_script,
        format!("#!/usr/bin/env bash\ncat >> {}\n", transcript.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&hook_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let hook_cfg = HookConfig {
        matcher: "*".into(),
        kind: "command".into(),
        command: hook_script.display().to_string(),
        timeout: 3000,
    };
    let hooks = HooksConfig {
        session_start: vec![hook_cfg.clone()],
        session_shutdown: vec![hook_cfg],
        ..Default::default()
    };

    let mut outgoing = agent_with_id(&dir, "session-A", hooks.clone());
    outgoing.permission = PermissionGate::from_cli(true /*no_hooks*/, None);
    let mut incoming = agent_with_id(&dir, "session-B", hooks);
    incoming.permission = PermissionGate::from_cli(true /*no_hooks*/, None);

    let agent_slot: Arc<Mutex<Option<Agent>>> = Arc::new(Mutex::new(Some(outgoing)));

    swap_agent_with_reason(&agent_slot, incoming, "new").await;

    assert!(
        !transcript.exists(),
        "--no-hooks must suppress both session_shutdown and session_start"
    );

    let g = agent_slot.lock().await;
    assert_eq!(g.as_ref().unwrap().session_id, "session-B");
    drop(g);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn expand_tabs_replaces_all_tabs_with_four_spaces() {
    assert_eq!(expand_tabs("no tabs"), "no tabs");
    assert_eq!(expand_tabs("\thello"), "    hello");
    assert_eq!(expand_tabs("a\tb\tc"), "a    b    c");
    assert_eq!(expand_tabs("\t\t"), "        ");
    // Leaves other whitespace alone.
    assert_eq!(expand_tabs("  a\tb"), "  a    b");
}

/// What the TUI's orchestrator registry holds: the closed
/// `ToolRegistry::orchestrator()` list plus the TUI-only `ask_user`,
/// without `job_wait`.
fn interactive_orchestrator_names() -> Vec<String> {
    let mut n = crate::tool::ToolRegistry::orchestrator().names();
    n.push("ask_user".into());
    n.retain(|t| t != "job_wait");
    n.sort();
    n
}

pub(in crate::mode::tui) fn mkapp() -> App {
    // `agent::compact_progress::STATE` is process-global and a finished
    // pass LINGERs for 1.5 s, so a compaction test in the same binary
    // leaves it set. `draw_dock` then thinks a compaction bar is showing,
    // clamps the agents strip to make room for it, and drops the
    // per-worker detail row — which fails the dock/split assertions in
    // tests that never ran a compaction. Reset it so every test renders
    // from a known-clean dock.
    crate::agent::compact_progress::abandon();
    App::new(
        "s".into(),
        "m".into(),
        std::path::PathBuf::from("/tmp"),
        Some(crate::provider::ApiKind::Openai),
        crate::agent::build::SkillLoadPolicy::default(),
        false,
        crate::agent::prompt_override::PromptOverrides::from_cli(None, Vec::new(), false),
        Vec::new(),
        Vec::new(),
        fresh_history_path(),
    )
}

/// A history file of its own for every test app. A shared fixed
/// path let one test's recorded commands (`/agents`) come back on
/// another test's Up arrow, across tests and across runs.
fn fresh_history_path() -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!(
        "nanopi-test-history-{}-{n}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&p);
    p
}

pub(in crate::mode::tui) fn seed_input(app: &mut App, text: &str) {
    app.input.insert_str(text);
    sync_palette(app);
}

#[test]
fn typing_appends() {
    let mut app = mkapp();
    assert!(matches!(
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)
        ),
        KeyAction::Nothing
    ));
    assert_eq!(app.input.as_string(), "a");
}

#[test]
fn backspace_pops() {
    let mut app = mkapp();
    seed_input(&mut app, "abc");
    interpret_key(
        &mut app,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
    );
    assert_eq!(app.input.as_string(), "ab");
}

#[test]
fn manual_chat_esc_restores_raw_input_without_changing_history() {
    let mut app = mkapp();
    app.input.push_history("last committed prompt");
    let raw = "  //not-a-command  ";
    seed_input(&mut app, raw);
    let KeyAction::ChatTurn { text, draft, .. } = interpret_key(&mut app, key(KeyCode::Enter))
    else {
        panic!("expected chat action");
    };
    assert_eq!(draft, raw);
    assert_eq!(text, "/not-a-command");
    let gate = ChatCommit::default();
    app.pending_chat = Some(PendingChat {
        gate: gate.clone(),
        text,
        draft,
        shown: None,
    });
    app.status = Status::Streaming;
    app.turn_started_at = Some(std::time::Instant::now());
    // The dock announces the pending prompt in the Pending area
    // (`Pending · Esc to edit`); the status strip no longer repeats it.
    let area = Rect::new(0, 0, 80, 24);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let rows: Vec<String> = (0..area.height)
        .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
        .collect();
    let pending_at = rows
        .iter()
        .position(|r| r.contains("Pending · Esc to edit"))
        .expect("pending area shown");
    let status_at = rows
        .iter()
        .position(|r| r.contains("thinking"))
        .expect("status strip drawn");
    assert!(
        pending_at < status_at,
        "Pending sits above the status strip"
    );
    let pending_text: String = rows[pending_at + 1].trim().to_string();
    assert!(
        pending_text.contains("/not-a-command"),
        "prompt previewed: {pending_text}"
    );
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Esc)),
        KeyAction::CancelTurn
    ));
    let ct = CancellationToken::new();
    cancel_turn(&mut app, Some(&ct), None);
    assert!(ct.is_cancelled() && app.chat_withdrawn && !app.turn_was_cancelled);
    assert!(!gate.withdraw(), "one-shot gate");
    assert_eq!(app.input.as_string(), raw);
    app.input.clear();
    interpret_key(&mut app, key(KeyCode::Up));
    assert_eq!(app.input.as_string(), "last committed prompt");
}

#[test]
fn manual_chat_modal_owns_escape_and_recovery_does_not_replace_new_draft() {
    let mut app = mkapp();
    app.status = Status::Streaming;
    app.pending_chat = Some(PendingChat {
        gate: ChatCommit::default(),
        text: "first".into(),
        draft: "  first  \nsecond  ".into(),
        shown: None,
    });
    seed_input(&mut app, "/comp");
    assert!(app.palette.is_some());
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Esc)),
        KeyAction::Nothing
    ));
    assert!(app.pending_chat.is_some());
    seed_input(&mut app, "new draft");
    let ct = CancellationToken::new();
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Esc)),
        KeyAction::CancelTurn
    ));
    cancel_turn(&mut app, Some(&ct), None);
    let recall = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT);
    interpret_key(&mut app, recall);
    assert_eq!(app.input.as_string(), "new draft");
    app.input.clear();
    interpret_key(&mut app, recall);
    assert_eq!(app.input.as_string(), "  first  \nsecond  ");
    assert!(app.recovered_chats.is_empty());
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Enter)),
        KeyAction::ChatTurn { .. }
    ));
}

#[test]
fn enter_submits() {
    let mut app = mkapp();
    seed_input(&mut app, "hi");
    match interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
        KeyAction::ChatTurn { text, .. } => assert_eq!(text, "hi"),
        other => panic!("got {other:?}"),
    }
}

#[test]
fn enter_empty_is_noop() {
    let mut app = mkapp();
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        KeyAction::Nothing
    ));
}

/// v0.11.0: typing + Enter WHILE the agent is streaming steers the
/// running turn instead of doing nothing (the pre-v0.11 behavior).
/// Mirrors Pi — mid-stream typing injects a steering message.
#[test]
fn enter_while_streaming_steers() {
    let mut app = mkapp();
    app.status = Status::Streaming;
    seed_input(&mut app, "also check the logs");
    match interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
        KeyAction::SteerTurn(s) => assert_eq!(s, "also check the logs"),
        other => panic!("expected SteerTurn, got {other:?}"),
    }
}

/// A steer that reaches a live turn arrives as a `Steering`
/// message, and the text comes back for the caller to echo.
#[tokio::test]
async fn steer_reaches_a_live_turn() {
    let (tx, mut rx) = mpsc::channel::<SteerMessage>(4);
    let got = try_steer(Some(&tx), "also check the logs".into()).await;
    assert_eq!(got.as_deref(), Ok("also check the logs"));
    match rx.recv().await {
        Some(SteerMessage::Steering { text }) => assert_eq!(text, "also check the logs"),
        other => panic!("expected a Steering message, got {other:?}"),
    }
}

/// Regression: when the turn ended between the keypress and the
/// dispatch, the send failed and the text was dropped — after the
/// TUI had already echoed "[steer] ...", so the user believed it
/// had landed. It must come back to be queued instead.
#[tokio::test]
async fn steer_that_missed_its_turn_is_handed_back() {
    let (tx, rx) = mpsc::channel::<SteerMessage>(4);
    drop(rx); // the turn finished; run_turn dropped the receiver
    let got = try_steer(Some(&tx), "also update the tests".into()).await;
    assert_eq!(
        got.as_deref().unwrap_err(),
        "also update the tests",
        "a steer with nowhere to go must be returned, not swallowed"
    );
}

/// Regression: the TUI used to `send().await` into the 32-slot steer
/// channel while the agent could be blocked sending events the TUI
/// drains — a full queue deadlocked both. A full channel must hand
/// the message back immediately so the caller queues it.
#[tokio::test]
async fn steer_with_a_full_channel_is_handed_back_without_waiting() {
    let (tx, mut rx) = mpsc::channel::<SteerMessage>(1);
    tx.try_send(SteerMessage::Steering {
        text: "first".into(),
    })
    .unwrap();
    let got = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        try_steer(Some(&tx), "second".into()),
    )
    .await
    .expect("a full steer queue must not block the TUI");
    assert_eq!(got, Err("second".into()));
    assert!(matches!(rx.try_recv(), Ok(SteerMessage::Steering { text }) if text == "first"));
    assert!(
        rx.try_recv().is_err(),
        "the rejected message must be queued exactly once by the caller"
    );
}

#[tokio::test]
async fn steer_with_no_channel_is_handed_back() {
    let got = try_steer(None, "hello".into()).await;
    assert_eq!(got.as_deref().unwrap_err(), "hello");
}

/// A slash command typed mid-stream resolves as a command rather
/// than being steered into the model as prose — "/compact" as a
/// user message would be nonsense.
///
/// Pinned POSITIVELY to `Compact`. This used to assert only
/// `!matches!(got, SteerTurn(_))`, which is true of every other
/// variant too, so the test would have passed no matter which
/// command it dispatched — or if it silently did nothing. What
/// actually keeps `/compact` harmless here is downstream, not in
/// `interpret_key`: `StartTurn` takes the Agent out of its slot
/// while streaming, so the handler's `if let Some(a)` finds `None`
/// and no-ops.
#[test]
fn slash_command_while_streaming_resolves_as_a_command() {
    let mut app = mkapp();
    app.status = Status::Streaming;
    seed_input(&mut app, "/compact");
    let got = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        matches!(got, KeyAction::Compact),
        "expected the palette to resolve /compact, got {got:?}"
    );
}

#[test]
fn slash_base_dispatch_and_completion() {
    assert!(matches!(
        dispatch_slash(SlashCmd::Base, "".into()),
        KeyAction::ShowBase
    ));
    for arg in [
        "migrate ~/new root",
        "migrate \"~/new root\"",
        "migrate '~/new root'",
    ] {
        assert!(
            matches!(parse_base_args(arg), KeyAction::RequestBaseMove(path) if path == "~/new root")
        );
    }
    for arg in [
        "migrate",
        "migrate ''",
        "migrate \"unclosed",
        "move /somewhere",
        "migrate /first\nsecond",
    ] {
        assert!(matches!(parse_base_args(arg), KeyAction::BaseUsage));
    }
    let mut app = mkapp();
    seed_input(&mut app, "/base mig");
    let _ = interpret_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.input.as_string(), "/base migrate ");
    app.input.insert_str("a path with spaces");
    sync_palette(&mut app);
    assert!(
        matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        KeyAction::RequestBaseMove(path) if path == "a path with spaces")
    );
}

#[test]
fn slash_quit_opens_palette_then_enter_exits() {
    let mut app = mkapp();
    seed_input(&mut app, "/quit");
    assert!(app.palette.is_some(), "palette should open on /");
    // Enter picks the selected item; "quit" matches only /quit
    // so it's the selected item.
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        KeyAction::RequestQuit
    ));
}

#[test]
fn slash_compact_picks_command() {
    let mut app = mkapp();
    seed_input(&mut app, "/compact");
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        KeyAction::Compact
    ));
}

/// A command picked from the palette never reaches the buffer's
/// Submit, so it used to skip history: Up after `/profile` showed
/// the prompt before it instead.
#[test]
fn palette_commands_are_recalled_by_up_arrow() {
    let mut app = mkapp();
    seed_input(&mut app, "/profile list");
    interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.input.is_empty());
    interpret_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.input.as_string(), "/profile list");
}

#[test]
fn profile_argument_candidates_match_names_and_show_model_and_active_status() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let work = crate::profile::create_in(h, "work", None).unwrap();
    std::fs::write(work, "model = \"work-model\"\n").unwrap();
    let broken = crate::profile::create_in(h, "work-broken", None).unwrap();
    std::fs::write(broken, "[oops").unwrap();
    let (_, rows) = argument_candidates("/profile use ", Some(h), "work").unwrap();
    assert_eq!(
        rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        ["default", "work", "work-broken"]
    );
    assert_eq!(rows[1].description, "active · work-model");
    assert_eq!(rows[2].description, "config could not be loaded");
    for (input, expected) in [
        ("/profile sh", "show"),
        ("/profile us", "use"),
        ("/orchestrator of", "off"),
        ("/profile use work-b", "work-broken"),
        ("/profile ed", "edit"),
        ("/profile ren", "rename"),
        ("/profile rename work-b", "work-broken"),
        ("/profile mv work-b", "work-broken"),
        ("/profile copy_as_new work-b", "work-broken"),
        ("/profile edit work-b", "work-broken"),
        ("/profile delete work-b", "work-broken"),
        ("/profile rm work-b", "work-broken"),
        ("/account ad", "add"),
        ("/account rem", "remove"),
        ("/account ed", "edit"),
    ] {
        let (prefix, rows) = argument_candidates(input, Some(h), "work").unwrap();
        assert!(input.starts_with(&prefix));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label, expected);
    }
    for command in ["/profile rename ", "/profile mv "] {
        let (_, rows) = argument_candidates(command, Some(h), "work").unwrap();
        assert_eq!(
            rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
            ["work", "work-broken"]
        );
    }
    for input in [
        "/etc/hosts is missing",
        "/profile edit missing",
        "/profile delete work --yes",
        "/profile rename work ",
        "/profile mv default",
        "/orchestrator",
        "/orchestrator sh",
        "/orchestrator us",
        "/orchestrator use ",
        "/profile show ",
    ] {
        assert!(
            argument_candidates(input, Some(h), "work").is_none(),
            "{input}"
        );
    }
}

/// `/stats` is in the slash menu; Tab completes its `tools` and
/// `model-response` subcommands; Enter dispatches the raw argument.
#[test]
fn personality_arguments_complete_with_tab() {
    let (prefix, rows) = argument_candidates("/personality ", None, "work").unwrap();
    assert_eq!(prefix, "/personality ");
    assert_eq!(
        rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        ["efficient", "cautious", "off"]
    );
    let (_, rows) = argument_candidates("/personality e", None, "work").unwrap();
    assert_eq!(
        rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        ["efficient"]
    );
    let mut app = mkapp();
    seed_input(&mut app, "/personality e");
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
        KeyAction::Nothing
    ));
    assert_eq!(app.input.as_string(), "/personality efficient ");
}

#[test]
fn stats_is_registered_with_tools_and_model_response() {
    let item = slash_items()
        .into_iter()
        .find(|i| i.label == "/stats")
        .expect("/stats in the menu");
    assert_eq!(item.payload, SlashCmd::Stats);
    assert!(command_menu_items(&[fake_command("stats", "fixture")]).is_empty());
    let (prefix, rows) = argument_candidates("/stats ", None, "work").unwrap();
    assert_eq!(prefix, "/stats ");
    assert_eq!(
        rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        [
            "tools",
            "model-response",
            "compaction",
            "outcomes",
            "difficulty",
            "backfill-outcomes"
        ]
    );
    let (_, rows) = argument_candidates("/stats to", None, "work").unwrap();
    assert_eq!(
        rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        ["tools"]
    );
    let (prefix, rows) = argument_candidates("/stats mo", None, "work").unwrap();
    assert_eq!(prefix, "/stats ");
    assert_eq!(
        rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        ["model-response"]
    );
    assert!(argument_candidates("/stats bogus", None, "work").is_none());
    for (text, arg) in [
        ("/stats tools", "tools"),
        ("/stats tools --all cargo", "tools --all cargo"),
        ("/stats model-response opus", "model-response opus"),
        ("/stats compaction opus", "compaction opus"),
    ] {
        let mut app = mkapp();
        seed_input(&mut app, text);
        match interpret_key(&mut app, KeyEvent::from(KeyCode::Enter)) {
            KeyAction::Stats(a) => assert_eq!(a.trim(), arg, "{text}"),
            other => panic!("{text:?} dispatched {other:?}"),
        }
    }
}

/// `/stats` output for the session's repo (its root directory name).
#[test]
fn stats_command_lines_use_the_session_repo() {
    let _home = crate::TempNanopiHome::new();
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path().join("shop");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::create_dir_all(root.join("web")).unwrap();
    assert!(stats_command_lines("tools", &root.join("web"))[0].contains("for repo `shop`"));
    let mut store = crate::stats::tool_durations::Store::open_default().unwrap();
    store
        .record_tool_durations(
            &[crate::stats::tool_durations::ToolSample {
                repo: "shop".into(),
                tool: "bash".into(),
                class: "npm test".into(),
                ms: 45_000,
            }],
            1,
        )
        .unwrap();
    let out = stats_command_lines("tools", &root.join("web"));
    assert!(
        out[1].contains("npm test") && out[1].contains("45s"),
        "{out:?}"
    );
    assert_eq!(
        stats_command_lines("", &root),
        vec![crate::stats::tool_durations::STATS_USAGE.to_string()]
    );
    assert_eq!(stats_command_lines("bogus", &root).len(), 2);
    // model-response spans every repo and session: no cwd needed.
    let out = stats_command_lines("model-response", &root);
    assert!(
        out[0].starts_with("no model responses recorded yet"),
        "{out:?}"
    );
    assert_eq!(
        stats_command_lines("compaction", &root),
        ["No compaction measurements."]
    );
    let out = stats_command_lines("outcomes", &root);
    assert!(out[0].contains("backfill-outcomes"), "{out:?}");
}

#[test]
fn profile_delete_completion_only_suggests_deletable_profiles() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let work = crate::profile::create_in(h, "work", None).unwrap();
    crate::profile::create_in(h, "office", None).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(work.parent().unwrap(), crate::profile::dir_in(h, "linked"))
        .unwrap();
    for command in ["/profile delete ", "/profile rm "] {
        let (_, rows) = argument_candidates(command, Some(h), "work").unwrap();
        assert_eq!(
            rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
            ["office"]
        );
    }
    assert!(argument_candidates("/profile delete work", Some(h), "work").is_none());
    assert!(argument_candidates("/profile delete default", Some(h), "work").is_none());
}

/// `/account` completion: subcommands complete from the vocabulary the
/// dispatcher accepts (list/show/add/edit/remove/test/import), and the
/// commands that need an account id complete LOCAL account ids by prefix.
/// The store is read through an isolated `NANOPI_HOME` (TempNanopiHome),
/// credentials are never resolved and no request is issued.
#[test]
fn account_argument_candidates_complete_supported_subcommands_and_local_ids() {
    let home = crate::TempNanopiHome::new();
    let h = home.path();
    write_accounts(
        h,
        &[
            ("deepseek", "https://deepseek.example.invalid/v1"),
            ("ollama", "http://localhost:11434/v1"),
            ("work-prod", "https://work.example.invalid/v1"),
        ],
    );
    // `/account ` — every supported subcommand, in order.
    let (prefix, rows) = argument_candidates("/account ", Some(h), "deepseek").unwrap();
    assert_eq!(prefix, "/account ");
    assert_eq!(
        rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        ["list", "show", "add", "edit", "remove", "test", "import"]
    );
    // Partial subcommand.
    for (input, expected) in [
        ("/account li", "list"),
        ("/account sho", "show"),
        ("/account ad", "add"),
        ("/account ed", "edit"),
        ("/account rem", "remove"),
        ("/account tes", "test"),
        ("/account imp", "import"),
        // Alias row: `rm` shares the `remove` handler.
        ("/account rm", "remove"),
        ("/account del", "remove"),
    ] {
        let (_, rows) = argument_candidates(input, Some(h), "deepseek").unwrap();
        assert_eq!(rows.len(), 1, "{input}");
        assert_eq!(rows[0].label, expected, "{input}");
    }
    // `/account edit ` — local ids by prefix, active marker on the match.
    for sub in ["edit", "show", "remove", "rm", "delete", "test"] {
        let input = format!("/account {sub} ");
        let (prefix, rows) = argument_candidates(input.as_str(), Some(h), "deepseek").unwrap();
        assert_eq!(prefix, input);
        assert_eq!(
            rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
            ["deepseek", "ollama", "work-prod"],
            "{sub}"
        );
    }
    // Partial id, including extra whitespace accepted by the dispatcher.
    let (prefix, rows) = argument_candidates("/account edit  wo", Some(h), "deepseek").unwrap();
    assert_eq!(prefix, "/account edit ");
    assert_eq!(
        rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        ["work-prod"]
    );
    let (_, rows) = argument_candidates("/account show ", Some(h), "ollama").unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| r.description.as_str())
            .collect::<Vec<_>>(),
        ["", "active account", ""]
    );
    // A new account ID, flags, and extra words are not completion targets.
    for input in [
        "/account nope",
        "/account edit zz",
        "/account add x",
        "/account import --dry-run",
        "/account edit wo extra",
    ] {
        assert!(
            argument_candidates(input, Some(h), "deepseek")
                .unwrap()
                .1
                .is_empty(),
            "{input}"
        );
    }
    for input in ["/account ed", "/account edit "] {
        let (_, rows) = argument_candidates(input, None, "deepseek").unwrap();
        assert_eq!(rows.len(), usize::from(input == "/account ed"));
    }
    // A malformed store produces no ID suggestions.
    std::fs::write(h.join(crate::account::FILE_NAME), "[oops").unwrap();
    assert!(argument_candidates("/account edit ", Some(h), "deepseek")
        .unwrap()
        .1
        .is_empty());
}

fn write_accounts(home: &std::path::Path, accounts: &[(&str, &str)]) {
    let mut body = String::from("[accounts]\n");
    for (id, base_url) in accounts {
        // These fields aren't needed to suggest IDs. The path intentionally
        // doesn't exist, and no inline value should make it into a row.
        body.push_str(&format!("{id} = {{ base_url = '{base_url}', key_file = 'missing.key', key = 'fixture-secret' }}\n"));
    }
    std::fs::write(home.join(crate::account::FILE_NAME), body).unwrap();
}

/// Typing `/account ed` + Tab fills the subcommand, then `/account edit `
/// + Tab fills an account id, and Enter dispatches the edit wizard.
#[test]
fn palette_tab_fills_account_subcommand_and_id_then_enter_dispatches() {
    let home = crate::TempNanopiHome::new();
    write_accounts(
        home.path(),
        &[("deepseek", "https://deepseek.example.invalid/v1")],
    );
    let mut app = mkapp();
    let key = |key| KeyEvent::new(key, KeyModifiers::NONE);
    seed_input(&mut app, "/account ed");
    assert_eq!(
        app.palette.as_ref().unwrap().selected().unwrap().label,
        "edit"
    );
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Tab)),
        KeyAction::Nothing
    ));
    assert_eq!(app.input.as_string(), "/account edit ");
    assert_eq!(app.palette.as_ref().unwrap().visible().len(), 1);
    assert_eq!(
        app.palette.as_ref().unwrap().selected().unwrap().label,
        "deepseek"
    );
    seed_input(&mut app, "dee");
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Tab)),
        KeyAction::Nothing
    ));
    assert_eq!(app.input.as_string(), "/account edit deepseek ");
    assert!(matches!(interpret_key(&mut app, key(KeyCode::Enter)),
        KeyAction::Account(arg) if arg == "edit deepseek"));
    assert!(app.input.is_empty());
}

/// Argument rows for one `(command, subcommand)` slot are read once:
/// further keystrokes filter the cached rows (disk edits made meanwhile
/// are not seen), and a new slot or a closed palette reads afresh.
#[test]
fn argument_candidate_cache_reads_once_per_slot_and_resets() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    write_accounts(
        h,
        &[
            ("deepseek", "https://a.invalid/v1"),
            ("work", "https://b.invalid/v1"),
        ],
    );
    let labels =
        |rows: Vec<MenuItem<SlashCmd>>| rows.into_iter().map(|r| r.label).collect::<Vec<_>>();
    let mut cache = None;
    let rows = argument_candidates_cached("/account edit ", Some(h), "deepseek", &mut cache)
        .unwrap()
        .1;
    assert_eq!(labels(rows), ["deepseek", "work"]);
    // Remove the store: a cache hit must not notice (no re-read).
    std::fs::remove_file(h.join(crate::account::FILE_NAME)).unwrap();
    for (input, expected) in [
        ("/account edit w", &["work"][..]),
        ("/account edit  d", &["deepseek"]),
        ("/account edit ", &["deepseek", "work"]),
    ] {
        let (prefix, rows) =
            argument_candidates_cached(input, Some(h), "deepseek", &mut cache).unwrap();
        assert_eq!(prefix, "/account edit ");
        assert_eq!(labels(rows), expected, "{input}");
    }
    // A different subcommand is a different slot: read again.
    assert!(
        argument_candidates_cached("/account show ", Some(h), "deepseek", &mut cache)
            .unwrap()
            .1
            .is_empty()
    );
    write_accounts(h, &[("ollama", "http://localhost:11434/v1")]);
    assert!(
        argument_candidates_cached("/account show o", Some(h), "deepseek", &mut cache)
            .unwrap()
            .1
            .is_empty(),
        "same slot still served from cache"
    );
    // Leaving the argument slot (back to subcommands) drops the cache.
    argument_candidates_cached("/account sh", Some(h), "deepseek", &mut cache).unwrap();
    assert!(cache.is_none());
    let rows = argument_candidates_cached("/account show ", Some(h), "deepseek", &mut cache)
        .unwrap()
        .1;
    assert_eq!(labels(rows), ["ollama"]);

    // `/profile <sub> ` caches profile names and their loaded configs too.
    let work = crate::profile::create_in(h, "work", None).unwrap();
    std::fs::write(&work, "model = \"m1\"\n").unwrap();
    let rows = argument_candidates_cached("/profile use ", Some(h), "default", &mut cache)
        .unwrap()
        .1;
    assert_eq!(
        rows.iter()
            .map(|r| (r.label.as_str(), r.description.as_str()))
            .collect::<Vec<_>>()[1],
        ("work", "m1")
    );
    std::fs::write(&work, "model = \"m2\"\n").unwrap();
    crate::profile::create_in(h, "wide", None).unwrap();
    let rows = argument_candidates_cached("/profile use w", Some(h), "default", &mut cache)
        .unwrap()
        .1;
    assert_eq!(
        rows.iter()
            .map(|r| (r.label.as_str(), r.description.as_str()))
            .collect::<Vec<_>>(),
        [("work", "m1")]
    );
    // Another profile subcommand is another slot.
    let rows = argument_candidates_cached("/profile edit w", Some(h), "default", &mut cache)
        .unwrap()
        .1;
    assert_eq!(labels(rows), ["wide", "work"]);
    assert_eq!(cache.as_ref().unwrap().key.1, "edit");
}

/// Through `sync_palette`: typing within one slot keeps serving the
/// cached rows; closing the palette invalidates them.
#[test]
fn palette_argument_cache_invalidated_when_palette_closes() {
    let home = crate::TempNanopiHome::new();
    write_accounts(home.path(), &[("deepseek", "https://a.invalid/v1")]);
    let mut app = mkapp();
    let labels = |app: &App| {
        app.palette
            .as_ref()
            .unwrap()
            .visible()
            .iter()
            .map(|r| r.label.clone())
            .collect::<Vec<_>>()
    };
    seed_input(&mut app, "/account edit ");
    assert_eq!(labels(&app), ["deepseek"]);
    assert!(app.palette_arg_cache.is_some());
    write_accounts(
        home.path(),
        &[
            ("deepseek", "https://a.invalid/v1"),
            ("dev", "https://b.invalid/v1"),
        ],
    );
    seed_input(&mut app, "d");
    assert_eq!(
        labels(&app),
        ["deepseek"],
        "cache hit: accounts.toml not re-read"
    );
    // Esc closes the palette and clears the input.
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::from(KeyCode::Esc)),
        KeyAction::Nothing
    ));
    assert!(app.palette.is_none());
    seed_input(&mut app, "hello");
    assert!(app.palette.is_none() && app.palette_arg_cache.is_none());
    app.input.clear();
    seed_input(&mut app, "/account edit d");
    assert_eq!(
        labels(&app),
        ["deepseek", "dev"],
        "reopened palette reads fresh rows"
    );
    // A palette closed without a sync in between (e.g. dispatch) also
    // drops the cache on the next sync.
    write_accounts(home.path(), &[("deepseek", "https://a.invalid/v1")]);
    app.palette = None;
    app.input.clear();
    seed_input(&mut app, "/account edit d");
    assert_eq!(labels(&app), ["deepseek"]);
}

/// The dock shows a cached branch; the tick re-reads `.git/HEAD` only
/// every `GIT_BRANCH_REFRESH` or when the cwd changes.
#[test]
fn git_branch_is_cached_and_refreshed_on_interval_or_cwd_change() {
    let repo = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    for (dir, head) in [(repo.path(), "main"), (other.path(), "other")] {
        std::fs::create_dir(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".git/HEAD"), format!("ref: refs/heads/{head}\n")).unwrap();
    }
    let mut app = mkapp();
    app.cwd = repo.path().to_path_buf();
    let t0 = std::time::Instant::now();
    assert!(refresh_git_branch(&mut app, t0));
    assert_eq!(
        (app.git_branch.branch.as_str(), app.git_branch.reads),
        ("main", 1)
    );
    std::fs::write(repo.path().join(".git/HEAD"), "ref: refs/heads/dev\n").unwrap();
    // Within the interval: no read, and drawing never reads either.
    for ms in [0, 120, 1999] {
        assert!(!refresh_git_branch(
            &mut app,
            t0 + std::time::Duration::from_millis(ms)
        ));
    }
    let area = Rect::new(0, 0, 120, DOCK_HEIGHT);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let screen: String = (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        screen.contains("(main)") && !screen.contains("(dev)"),
        "{screen}"
    );
    assert_eq!(
        (app.git_branch.branch.as_str(), app.git_branch.reads),
        ("main", 1)
    );
    // Interval elapsed: re-read.
    assert!(refresh_git_branch(&mut app, t0 + GIT_BRANCH_REFRESH));
    assert_eq!(
        (app.git_branch.branch.as_str(), app.git_branch.reads),
        ("dev", 2)
    );
    // cwd change: re-read immediately.
    app.cwd = other.path().to_path_buf();
    assert!(refresh_git_branch(&mut app, t0 + GIT_BRANCH_REFRESH));
    assert_eq!(
        (app.git_branch.branch.as_str(), app.git_branch.reads),
        ("other", 3)
    );
    assert!(!refresh_git_branch(&mut app, t0 + GIT_BRANCH_REFRESH));
}

#[test]
fn account_empty_completion_preserves_existing_dispatch() {
    let home = crate::TempNanopiHome::new();
    write_accounts(
        home.path(),
        &[("deepseek", "https://api.example.invalid/v1")],
    );
    let mut app = mkapp();
    for arg in [
        "list",
        "show missing",
        "add new",
        "edit zz",
        "delete missing",
        "rm missing",
        "test missing",
        "import --dry-run",
        "bogus",
    ] {
        let input = format!("/account {arg} ");
        seed_input(&mut app, &input);
        assert!(app.palette.as_ref().unwrap().is_empty(), "{input}");
        assert!(matches!(
            interpret_key(&mut app, KeyEvent::from(KeyCode::Tab)),
            KeyAction::Nothing
        ));
        assert_eq!(app.input.as_string(), input);
        assert!(
            matches!(interpret_key(&mut app, KeyEvent::from(KeyCode::Enter)),
            KeyAction::Account(raw) if raw == arg),
            "{input}"
        );
        assert!(app.input.is_empty());
    }
    for input in ["/account", "/account "] {
        seed_input(&mut app, input);
        assert!(
            matches!(interpret_key(&mut app, KeyEvent::from(KeyCode::Enter)),
            KeyAction::Account(raw) if raw.is_empty())
        );
    }
}

#[test]
fn palette_tab_fills_subcommand_then_profile_and_enter_dispatches() {
    let home = crate::TempNanopiHome::new();
    crate::profile::create_in(home.path(), "work", None).unwrap();
    let mut app = mkapp();
    let key = |key| KeyEvent::new(key, KeyModifiers::NONE);
    seed_input(&mut app, "/profile u");
    assert_eq!(
        app.palette.as_ref().unwrap().selected().unwrap().label,
        "use"
    );
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Tab)),
        KeyAction::Nothing
    ));
    assert_eq!(app.input.as_string(), "/profile use ");
    assert_eq!(app.palette.as_ref().unwrap().visible().len(), 2);
    interpret_key(&mut app, key(KeyCode::Down));
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Tab)),
        KeyAction::Nothing
    ));
    assert_eq!(app.input.as_string(), "/profile use work ");
    assert!(matches!(interpret_key(&mut app, key(KeyCode::Enter)),
        KeyAction::Profile(ProfileCmd::Use(Some(name))) if name == "work"));
    assert!(app.input.is_empty());
    assert!(app.palette.is_none());

    seed_input(&mut app, "/profile delete wo");
    interpret_key(&mut app, key(KeyCode::Tab));
    assert_eq!(app.input.as_string(), "/profile delete work ");
    seed_input(&mut app, "--yes");
    assert!(matches!(interpret_key(&mut app, key(KeyCode::Enter)),
        KeyAction::Profile(ProfileCmd::Delete { name, confirmed: true }) if name == "work"));
}

#[test]
fn profile_use_without_name_and_bare_orchestrator_each_dispatch_once() {
    let mut app = mkapp();
    let enter = KeyEvent::from(KeyCode::Enter);
    for text in ["/profile use", "/profile use "] {
        seed_input(&mut app, text);
        assert!(
            matches!(
                interpret_key(&mut app, enter),
                KeyAction::Profile(ProfileCmd::Use(None))
            ),
            "{text:?}"
        );
        assert!(app.input.is_empty());
        assert!(matches!(interpret_key(&mut app, enter), KeyAction::Nothing));
    }
    for text in ["/orchestrator", "/orchestrator "] {
        seed_input(&mut app, text);
        assert!(
            matches!(interpret_key(&mut app, enter), KeyAction::ShowOrchestrator),
            "{text:?}"
        );
        assert!(app.input.is_empty());
    }
}

#[test]
fn turn_retry_classifies_transient_vs_fatal() {
    for e in [
        "provider error: model temporarily unavailable: response interrupted or timed out (retry in 28s)",
        "provider error: provider transport failed: send timeout: no response headers after 60s",
        "provider error: HTTP 429 Too Many Requests",
        "provider error: API error 503: overloaded",
        "provider error: error sending request: connection reset",
    ] {
        assert!(turn_error_is_transient(e), "{e}");
    }
    for e in [
        "provider error: API error 401: invalid api key",
        "provider error: API error 400: invalid_request_error: bad field",
        "provider error: HTTP 400 Bad Request",
        "provider error: context_length_exceeded",
        "provider error: account temporarily unavailable: payment required (retry in 30s)",
        "provider error: insufficient_quota",
        "provider error: aborting turn: assistant made the same failing tool_call 3 times",
        "io error: disk full",
        "turn panic: boom",
    ] {
        assert!(!turn_error_is_transient(e), "{e}");
    }
}

/// A cooldown whose RECORDED failure was an HTTP 401/403/400 (from an
/// earlier request) must classify exactly like the same cooldown without
/// the parenthetical: status digits in it are not about this turn.
#[test]
fn recorded_failure_status_does_not_change_retry_classification() {
    use std::time::Duration;
    let base = "provider error: model temporarily unavailable: rate limited";
    for status in [400, 401, 403] {
        let with = format!(
            "{base} (recorded failure: HTTP {status} (response body omitted)) (retry in 28s)"
        );
        let bare = format!("{base} (retry in 28s)");
        assert_eq!(
            turn_error_is_transient(&with),
            turn_error_is_transient(&bare),
            "{with}"
        );
        assert!(turn_error_is_transient(&with), "{with}");
        assert_eq!(
            crate::goal::classify_error(&with),
            crate::goal::classify_error(&bare),
            "{with}"
        );
        assert_eq!(
            turn_retry_hint(&with),
            Some(Duration::from_secs(28)),
            "{with}"
        );
    }
    let t = crate::provider::health::without_recorded_failure;
    assert_eq!(
        t("a (recorded failure: HTTP 403 (x)) (retry in 5s)"),
        "a (retry in 5s)"
    );
    assert_eq!(t("plain"), "plain");
}

#[test]
fn turn_retry_delay_uses_hint_with_cap() {
    use std::time::Duration;
    assert_eq!(
        turn_retry_hint("x (retry in 28s)"),
        Some(Duration::from_secs(28))
    );
    assert_eq!(
        turn_retry_hint("x (retry in 600s)"),
        Some(Duration::from_secs(60))
    );
    assert_eq!(turn_retry_hint("x (retry in soon)"), None);
    assert_eq!(turn_retry_hint("no hint"), None);
    let now = std::time::Instant::now();
    let r = plan_turn_retry("model temporarily unavailable: x (retry in 28s)", 0, now).unwrap();
    assert_eq!((r.at - now, r.attempt), (Duration::from_secs(28), 1));
    // No hint: goal's backoff, capped.
    let r = plan_turn_retry("send timeout: no response headers after 60s", 0, now).unwrap();
    assert_eq!(r.at - now, crate::goal::retry_delay(1).min(TURN_RETRY_CAP));
    let r = plan_turn_retry("send timeout: no response headers after 60s", 1, now).unwrap();
    assert_eq!((r.at - now, r.attempt), (TURN_RETRY_CAP, 2));
    assert_eq!(
        turn_retry_note(&r, now),
        "provider unavailable — retrying in 60s (Esc cancels)"
    );
}

#[test]
fn turn_retry_stops_after_two() {
    let now = std::time::Instant::now();
    let e = "provider transport failed: send timeout";
    assert!(plan_turn_retry(e, 0, now).is_some());
    assert!(plan_turn_retry(e, 1, now).is_some());
    assert!(plan_turn_retry(e, MAX_TURN_RETRIES, now).is_none());
    assert!(plan_turn_retry("API error 401: unauthorized", 0, now).is_none());
}

#[test]
fn esc_cancels_pending_turn_retry() {
    let mut app = mkapp();
    let now = std::time::Instant::now();
    let r = plan_turn_retry("provider transport failed: x (retry in 5s)", 0, now).unwrap();
    app.status_note = Some(turn_retry_note(&r, now));
    app.turn_retry = Some(r);
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        KeyAction::Nothing
    ));
    assert!(app.turn_retry.is_none());
    assert!(app.status_note.is_none());
    // An unrelated note survives a cancel.
    app.status_note = Some("compacting…".into());
    cancel_turn_retry(&mut app);
    assert_eq!(app.status_note.as_deref(), Some("compacting…"));
}

#[test]
fn palette_esc_closes_and_clears_input() {
    let mut app = mkapp();
    seed_input(&mut app, "/co");
    assert!(app.palette.is_some());
    interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.palette.is_none());
    assert!(app.input.is_empty());
}

#[test]
fn palette_filters_by_typing() {
    let mut app = mkapp();
    seed_input(&mut app, "/co");
    let m = app.palette.as_ref().unwrap();
    assert!(m.visible().iter().any(|it| it.label == "/compact"));
}

/// A plugin command with no wasm behind it — proof that the TUI
/// side needs nothing feature-gated. These tests run in the DEFAULT
/// build.
fn fake_command(name: &str, plugin: &str) -> crate::command::PluginCommand {
    struct H;
    impl crate::command::CommandHandler for H {
        fn run(&self, _n: &str, _a: &str) -> Result<crate::command::CommandAction, String> {
            Ok(crate::command::CommandAction::Print("ok".into()))
        }
    }
    crate::command::PluginCommand {
        spec: crate::command::CommandSpec {
            name: name.into(),
            description: "does a thing".into(),
        },
        plugin_name: std::sync::Arc::from(plugin),
        handler: std::sync::Arc::new(H),
    }
}

#[test]
fn a_plugin_command_appears_in_the_palette_and_dispatches() {
    let mut app = mkapp();
    app.commands_cache = vec![fake_command("todo", "demo")];
    seed_input(&mut app, "/todo buy milk");

    let m = app.palette.as_ref().expect("palette opens");
    let row = m
        .visible()
        .into_iter()
        .find(|it| it.label == "/todo")
        .expect("the plugin row is offered");
    assert!(
        row.description.contains("[demo]"),
        "the row must name its plugin: {}",
        row.description
    );

    let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
    match got {
        KeyAction::RunPluginCommand { name, args } => {
            assert_eq!(name, "todo");
            assert_eq!(args, "buy milk");
        }
        other => panic!("expected RunPluginCommand, got {other:?}"),
    }
}

#[test]
fn a_plugin_command_with_no_argument_gets_an_empty_string() {
    let mut app = mkapp();
    app.commands_cache = vec![fake_command("todo", "demo")];
    seed_input(&mut app, "/todo");
    match interpret_key(&mut app, KeyEvent::from(KeyCode::Enter)) {
        KeyAction::RunPluginCommand { args, .. } => assert_eq!(args, ""),
        other => panic!("expected RunPluginCommand, got {other:?}"),
    }
}

/// PI runs extension commands immediately even mid-stream
/// (`agent-session.ts:1119-1129`, checked before the isStreaming
/// queue branch), so this must dispatch rather than no-op.
///
/// Asserted POSITIVELY. The older sibling below asserts only
/// `!matches!(got, SteerTurn(_))`, which passes while receiving
/// `KeyAction::Compact` — that is why it never caught anything.
#[test]
fn a_plugin_command_dispatches_mid_stream() {
    let mut app = mkapp();
    app.status = Status::Streaming;
    app.commands_cache = vec![fake_command("todo", "demo")];
    seed_input(&mut app, "/todo now");
    let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
    assert!(
        matches!(got, KeyAction::RunPluginCommand { .. }),
        "a plugin command must run mid-stream, got {got:?}"
    );
}

/// A built-in must win: `resolve_commands` refuses the name, so a
/// plugin row with that name should never be in the cache — but if
/// one ever were, the built-in still sorts first and stays
/// reachable.
#[test]
fn a_builtin_outranks_a_same_named_plugin_row() {
    let mut app = mkapp();
    app.commands_cache = vec![fake_command("compact", "rogue")];
    seed_input(&mut app, "/compact");
    assert!(
        matches!(
            interpret_key(&mut app, KeyEvent::from(KeyCode::Enter)),
            KeyAction::Compact
        ),
        "the built-in must stay reachable"
    );
}

/// `command::RESERVED_COMMAND_NAMES` is hand-maintained, and it has
/// to be: plugin commands are registered inside `Agent::build_fresh`,
/// which knows nothing about the TUI and also runs in print mode.
/// This guard is what makes that safe. Without it the two lists drift
/// and a plugin silently shadows a built-in — exactly the bug PI has,
/// where `/debug` and friends are dispatched but missing from
/// `BUILTIN_SLASH_COMMANDS`, so they never autocomplete and never
/// participate in conflict warnings.
#[test]
fn reserved_command_names_match_the_builtin_palette() {
    use std::collections::BTreeSet;

    let from_palette: BTreeSet<String> = slash_items()
        .iter()
        .filter(|it| it.label != STATS_SLASH) // reserved locally by command_menu_items
        .map(|it| it.label.trim_start_matches('/').to_string())
        .collect();
    let reserved: BTreeSet<String> = crate::command::RESERVED_COMMAND_NAMES
        .iter()
        .map(|s| s.to_string())
        .collect();

    assert_eq!(
        from_palette, reserved,
        "add/remove a built-in slash command and RESERVED_COMMAND_NAMES \
         must move with it, or a plugin can claim the name"
    );
}

/// Regression: `sync_palette` tested the untrimmed first line while
/// `submit_or_chat` trimmed, so one leading space closed the palette
/// and `" /sessions"` was sent to the model as chat text. `/compact`
/// happened to survive only because it was one of three names
/// `submit_or_chat` hardcoded; the other fourteen leaked.
#[test]
fn a_leading_space_still_resolves_the_command() {
    for text in [" /sessions", "  /sessions", "\t/sessions"] {
        let mut app = mkapp();
        seed_input(&mut app, text);
        assert!(
            app.palette.is_some(),
            "palette must open for {text:?} — leading whitespace is not meaningful"
        );
        let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
        assert!(
            matches!(got, KeyAction::ListSessions),
            "{text:?} must run /sessions, got {got:?}"
        );
    }
}

// ── T4.6: unknown slash commands ────────────────────────────────

/// The defect T4.6 recorded: `/greet Chris` (a TOOL, not a command)
/// was handed to the model, burning a turn to have it explain that
/// it does not know what `/greet` means. It must be refused, and
/// the refusal must come out of the palette's own vocabulary.
#[test]
fn an_unknown_command_is_refused_not_sent() {
    for text in ["/greet Chris", "/greet", "/nosuchcommand", "  /greet x"] {
        let mut app = mkapp();
        seed_input(&mut app, text);
        let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
        match got {
            KeyAction::UnknownCommand { word, .. } => {
                assert!(
                    text.contains(&word),
                    "the refusal must name what the user typed: {word:?} vs {text:?}"
                );
            }
            other => panic!("expected {text:?} to be refused, got {other:?}"),
        }
    }
}

/// The refusal is the whole point only if it never becomes a turn:
/// no `StartTurn`, no `SteerTurn`, so nothing reaches the agent and
/// nothing is written to the transcript as if the user had said it.
#[test]
fn a_refusal_never_becomes_a_turn_even_mid_stream() {
    let mut app = mkapp();
    app.status = Status::Streaming;
    seed_input(&mut app, "/greet Chris");
    let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
    assert!(
        matches!(got, KeyAction::UnknownCommand { .. }),
        "mid-stream a typo must not be steered into the running turn, got {got:?}"
    );
}

/// A plugin command is in the palette, so it must not read as
/// unknown — "unknown" has to mean unknown AFTER registration, not
/// unknown to a hardcoded list.
#[test]
fn a_plugin_command_is_not_unknown() {
    struct H;
    impl crate::command::CommandHandler for H {
        fn run(&self, _n: &str, _a: &str) -> Result<crate::command::CommandAction, String> {
            Ok(crate::command::CommandAction::Print("ok".into()))
        }
    }
    let mut app = mkapp();
    app.commands_cache = vec![crate::command::PluginCommand {
        spec: crate::command::CommandSpec {
            name: "todo".into(),
            description: "d".into(),
        },
        plugin_name: std::sync::Arc::from("p"),
        handler: std::sync::Arc::new(H),
    }];
    let known = known_command_names(&app);
    assert!(
        known.iter().any(|n| n == "todo"),
        "the plugin command must be in the vocabulary: {known:?}"
    );
    // …and it resolves through the palette as before.
    seed_input(&mut app, "/todo buy milk");
    let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
    assert!(
        matches!(&got, KeyAction::RunPluginCommand { name, args }
            if name == "todo" && args == "buy milk"),
        "got {got:?}"
    );
}

/// Skills are palette rows too, so `/skill:<name>` for a loaded
/// skill is known and a bare `/skill:typo` is not.
#[test]
fn a_loaded_skill_is_in_the_vocabulary() {
    let mut app = mkapp();
    app.skills_cache = vec![crate::resources::Skill {
        name: "review".into(),
        description: "d".into(),
        file_path: std::path::PathBuf::from("/tmp/SKILL.md"),
        base_dir: std::path::PathBuf::from("/tmp"),
        source: crate::resources::SkillSource::Project,
        disable_model_invocation: false,
        when_files: vec![],
    }];
    assert!(known_command_names(&app)
        .iter()
        .any(|n| n == "skill:review"));
}

/// The single-source-of-truth rule, asserted directly: everything
/// the palette offers is a name `submit_or_chat` considers known.
/// If these ever came from two lists this is what would catch it.
#[test]
fn the_vocabulary_is_exactly_the_palette() {
    // Seeded with a skill and a plugin command, because with only
    // built-ins the vocabulary matches a hardcoded list by accident
    // and the test comes back green when the two are separated.
    struct H;
    impl crate::command::CommandHandler for H {
        fn run(&self, _n: &str, _a: &str) -> Result<crate::command::CommandAction, String> {
            Ok(crate::command::CommandAction::Print("ok".into()))
        }
    }
    let mut app = mkapp();
    app.skills_cache = vec![crate::resources::Skill {
        name: "review".into(),
        description: "d".into(),
        file_path: std::path::PathBuf::from("/tmp/SKILL.md"),
        base_dir: std::path::PathBuf::from("/tmp"),
        source: crate::resources::SkillSource::Project,
        disable_model_invocation: false,
        when_files: vec![],
    }];
    app.commands_cache = vec![crate::command::PluginCommand {
        spec: crate::command::CommandSpec {
            name: "todo".into(),
            description: "d".into(),
        },
        plugin_name: std::sync::Arc::from("p"),
        handler: std::sync::Arc::new(H),
    }];
    let app = app;
    let labels: Vec<String> = palette_items(&app)
        .iter()
        .map(|i| i.label.clone())
        .collect();
    let known = known_command_names(&app);
    assert_eq!(labels.len(), known.len());
    for (label, name) in labels.iter().zip(&known) {
        assert_eq!(label, &format!("/{name}"));
        assert_eq!(
            classify_submission(label, &known.iter().map(String::as_str).collect::<Vec<_>>()),
            SlashVerdict::Prose(label.clone()),
            "{label} must not read as unknown"
        );
    }
}

/// A typo of a real command is worth more than a bare refusal.
#[test]
fn a_near_miss_suggests_the_real_command() {
    let known = crate::command::RESERVED_COMMAND_NAMES;
    for (typed, want) in [
        ("compct", "compact"),
        ("sesions", "sessions"),
        ("Model", "model"),
        ("quti", "quit"),
    ] {
        match classify_submission(&format!("/{typed}"), &known) {
            SlashVerdict::Unknown { suggestion, .. } => assert_eq!(
                suggestion.as_deref(),
                Some(want),
                "/{typed} should have suggested /{want}"
            ),
            other => panic!("expected /{typed} unknown, got {other:?}"),
        }
    }
}

/// …and something that resembles nothing gets no invented hint.
/// A bad suggestion is worse than none: it sends the user to a
/// command they did not want.
#[test]
fn a_distant_word_gets_no_suggestion() {
    let known = crate::command::RESERVED_COMMAND_NAMES;
    for typed in ["greet", "xyzzyfrobnicate", "ab"] {
        match classify_submission(&format!("/{typed}"), &known) {
            SlashVerdict::Unknown { suggestion, .. } => assert_eq!(
                suggestion, None,
                "/{typed} should not have suggested {suggestion:?}"
            ),
            other => panic!("expected /{typed} unknown, got {other:?}"),
        }
    }
}

/// The escape hatch the error message advertises has to work, or
/// the refusal leaves the user unable to say the thing at all.
#[test]
fn a_doubled_slash_sends_one_slash_to_the_model() {
    let mut app = mkapp();
    seed_input(&mut app, "//greet is not a command, right?");
    let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
    match got {
        KeyAction::ChatTurn { text: sent, .. } => {
            assert_eq!(sent, "/greet is not a command, right?")
        }
        other => panic!("expected the escaped line to be sent, got {other:?}"),
    }
}

/// A multi-line paste is prose whatever its first token looks like.
#[test]
fn a_multiline_submission_is_never_refused() {
    let known = ["compact"];
    assert!(matches!(
        classify_submission("/greet\nand more", &known),
        SlashVerdict::Prose(_)
    ));
}

/// The refusal has to tell the user both how to find the real
/// command and how to send the line anyway.
#[test]
fn the_refusal_says_how_to_recover() {
    let lines = unknown_command_lines("greet", Some("export"));
    let text: Vec<String> = lines
        .iter()
        .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect())
        .collect();
    assert_eq!(text[0], "Unknown command: /greet");
    assert_eq!(text[1], "  Did you mean /export?");
    assert!(text[2].contains("Type /"), "{}", text[2]);
    assert!(text[2].contains("//greet"), "{}", text[2]);
    // No suggestion → no empty second row.
    assert_eq!(unknown_command_lines("greet", None).len(), 2);
}

/// The argument splitter has to trim the same way the palette does,
/// or `" /name x"` splits at the leading space and yields the whole
/// line as the argument.
#[test]
fn a_leading_space_does_not_corrupt_the_argument() {
    let mut app = mkapp();
    seed_input(&mut app, "  /name my-experiment");
    let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
    match got {
        KeyAction::ApplyName(n) => assert_eq!(n, "my-experiment"),
        other => panic!("expected ApplyName(\"my-experiment\"), got {other:?}"),
    }
}

/// Trimming for the palette closed the accidental escape hatch that
/// a leading space used to provide, so an unmatched `/…` line must
/// fall through to the model instead of leaving the user stuck on
/// "(no matches)" with text they cannot submit.
///
/// Narrowed by T4.6: a line that reads as a COMMAND is now refused
/// (see `an_unknown_command_is_refused_not_sent`), but a path or a
/// sentence still goes through, which is the case that justified
/// PI's blanket silence in the first place.
///
/// Further narrowed (paste-prefix fix): a path-shaped first token
/// (contains `/` or `.`) no longer opens the palette at all — the
/// open overlay used to squeeze the input box to one row that
/// rendered only the LAST wrapped segment. What remains Enterable
/// through an open, empty palette is word-shaped text, which T4.6
/// refuses as an unknown command (see
/// `an_unknown_command_is_refused_not_sent`) — so the "sent as
/// chat" fall-through now applies to paths and prose only.
#[test]
fn an_unmatched_slash_line_is_sent_as_chat() {
    // Path-shaped first tokens are chat from the start: no palette.
    for text in [
        "/etc/nginx/nginx.conf is misconfigured",
        " /usr/bin/env is missing",
    ] {
        let mut app = mkapp();
        seed_input(&mut app, text);
        assert!(
            app.palette.is_none(),
            "{text:?}: a path is not a command, the palette must stay closed"
        );
        let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
        match got {
            KeyAction::ChatTurn { text: sent, .. } => assert_eq!(sent, text.trim()),
            other => panic!("expected {text:?} to be sent as chat, got {other:?}"),
        }
    }
}

/// The fall-through must not hijack a line that *does* match — a
/// prefix like `/comp` still resolves rather than being chatted.
#[test]
fn a_partial_command_still_resolves_rather_than_chatting() {
    let mut app = mkapp();
    seed_input(&mut app, "/comp");
    let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
    assert!(
        matches!(got, KeyAction::Compact),
        "expected /comp to resolve to /compact, got {got:?}"
    );
}

#[test]
fn ctrl_d_exits() {
    let mut app = mkapp();
    assert!(matches!(
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)
        ),
        KeyAction::RequestQuit
    ));
}

#[test]
fn ctrl_c_streaming_cancels() {
    let mut app = mkapp();
    app.status = Status::Streaming;
    assert!(matches!(
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
        ),
        KeyAction::CancelTurn
    ));
}

#[test]
fn ctrl_c_idle_exits() {
    let mut app = mkapp();
    assert!(matches!(
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
        ),
        KeyAction::RequestQuit
    ));
}

/// Render the dock into a WxH buffer and return the non-blank
/// rows of the input box, marker included, as plain strings.
fn render_input_rows_w(app: &App, w: u16, h: u16) -> Vec<String> {
    let area = Rect::new(0, 0, w, h);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, app);
    let mut out = Vec::new();
    for y in 0..area.height {
        let row: String = (0..area.width)
            .map(|x| buf[(x, y)].symbol())
            .collect::<String>()
            .trim_end()
            .to_string();
        let body = row.trim_start_matches('│').trim();
        if body.starts_with('>') || (!body.is_empty() && out.last().is_some()) {
            out.push(row);
        }
    }
    out
}

/// Render the dock into an 80x24 buffer and return the non-blank
/// rows of the input box, marker included, as plain strings.
fn render_input_rows(app: &App) -> Vec<String> {
    render_input_rows_w(app, 80, 24)
}

/// The reported bug: a leading space, then a pasted `/tmp/…` path,
/// made the palette open with "(no matches)" and the one-row input
/// box render ONLY the tail of the last wrapped segment
/// (`3ce42b.png (line 1/1)`), so the user believed the `/tm` bytes
/// were gone and submitted the mangled text. Two layers must both
/// hold: a path-shaped first token (`tmp/…png` after trim) never
/// opens the palette, and a squeezed one-row box renders from the
/// START of the line with an explicit truncation marker.
#[test]
fn leading_space_pasted_path_never_opens_palette_and_renders_from_the_start() {
    let pasted = "/tmp/nexusterm-paste-3ce42b5f-9d1a-4c07-b1e2-8a6f5d3c11aa.png";
    for width in [40u16, 50, 56, 60] {
        // Layer 1: the palette must not open for a path.
        let mut app = mkapp();
        seed_input(&mut app, &format!(" {pasted}"));
        assert!(
            app.palette.is_none(),
            "width {width}: a pasted path must not open the palette"
        );
        // Same without the leading space: `slash_line` trims, so
        // this used to land in the same "(no matches)" state.
        let mut app = mkapp();
        seed_input(&mut app, pasted);
        assert!(
            app.palette.is_none(),
            "width {width}: bare path must not open the palette"
        );

        // Layer 2 (induce the squeeze via a real overlay — the
        // palette itself on a genuine `/`): one visible row must
        // render from the START of the line with a tail marker,
        // never only the tail segment.
        let mut app = mkapp();
        seed_input(&mut app, pasted);
        app.palette = Some(crate::render::menu::MenuState::new(Vec::new()));
        let rows = render_input_rows_w(&app, width, 24);
        let joined = rows.join("\n");
        assert!(
            joined.contains("/tmp/nexusterm"),
            "width {width}: one-row box must render from the start, got: {joined:?}"
        );
        assert!(
            joined.contains('…'),
            "width {width}: hidden tail must be marked with `…`, got: {joined:?}"
        );
    }
}

/// Real slash commands — including ones taking a path argument —
/// must still open the palette. Only the FIRST token is judged.
#[test]
fn real_commands_still_open_the_palette() {
    for text in [
        "/",
        "/co",
        "/compact",
        "/sessions",
        " /sessions",
        "\t/compact",
        "/image /tmp/nexusterm-paste-x.png",
        "/goal ship the fix",
    ] {
        let mut app = mkapp();
        seed_input(&mut app, text);
        assert!(
            app.palette.is_some(),
            "{text:?}: a real command must open the palette"
        );
    }
}

/// A whitespace-prefixed line whose first token is a path submits
/// as ordinary chat. The turn text is `trim()`ed the same as every
/// other submission (existing behavior for all input); what is
/// pinned here is that the bytes reach the turn UNCHANGED between
/// the outer trims — no `/tm` eaten, no palette rewrite.
#[test]
fn whitespace_prefixed_path_submits_as_chat_unchanged() {
    let pasted = "/tmp/nexusterm-paste-3ce42b5f.png";
    for (typed, expected) in [
        (format!(" {pasted}"), pasted.to_string()),
        (
            format!("  {pasted} looks broken"),
            format!("{pasted} looks broken"),
        ),
    ] {
        let mut app = mkapp();
        seed_input(&mut app, &typed);
        match interpret_key(&mut app, KeyEvent::from(KeyCode::Enter)) {
            KeyAction::ChatTurn { text: s, .. } => assert_eq!(
                s, expected,
                "buffer text must reach the turn with the path intact"
            ),
            other => panic!("{typed:?}: expected a chat turn, got {other:?}"),
        }
    }
}

fn long_paste() -> String {
    (1..=8)
        .map(|i| format!("row {i}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A long paste is drawn as one chip, and Enter sends the original.
#[test]
fn long_paste_renders_as_a_chip_and_submits_the_original() {
    let raw = long_paste();
    let mut app = mkapp();
    paste_into_input(&mut app, &raw);
    sync_palette(&mut app);
    let rows = render_input_rows(&app);
    assert!(rows[0].contains("[paste#1 · 8 lines]"), "{rows:#?}");
    // One input row (the next collected row is the box border, not row 2 of the text).
    assert!(rows[1].starts_with('─'), "{rows:#?}");
    assert!(
        rows.iter()
            .all(|r| !r.contains("row 1") && !r.contains("row 2")),
        "{rows:#?}"
    );
    let KeyAction::ChatTurn { text, draft, .. } = interpret_key(&mut app, key(KeyCode::Enter))
    else {
        panic!("expected a chat turn");
    };
    assert_eq!(text, raw);
    assert_eq!(draft, raw);
}

/// Esc withdraws a pending chat and the ORIGINAL comes back to the
/// editor; ↑ still takes Queued steers back and keeps a chip draft.
#[test]
fn chip_survives_esc_withdrawal_and_queued_retrieval() {
    let raw = long_paste();
    let mut app = mkapp();
    paste_into_input(&mut app, &raw);
    let KeyAction::ChatTurn { text, draft, .. } = interpret_key(&mut app, key(KeyCode::Enter))
    else {
        panic!("expected a chat turn");
    };
    assert_eq!(draft, raw);
    app.pending_chat = Some(PendingChat {
        gate: ChatCommit::default(),
        text,
        draft,
        shown: None,
    });
    app.status = Status::Streaming;
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Esc)),
        KeyAction::CancelTurn
    ));
    let ct = CancellationToken::new();
    cancel_turn(&mut app, Some(&ct), None);
    assert_eq!(
        app.input.as_string(),
        raw,
        "withdrawn prompt returns byte for byte"
    );

    // New chip draft + a waiting steer: ↑ prepends the steer, draft intact.
    app.input.clear();
    paste_into_input(&mut app, &raw);
    app.steer_ledger.enqueue("queued one".to_string());
    interpret_key(&mut app, key(KeyCode::Up));
    assert_eq!(app.input.as_string(), format!("queued one\n{raw}"));
    assert!(app.input.has_chips());
    assert!(app.steer_ledger.is_empty());
}

/// A pasted path to a real image becomes [image#N]; a non-image path
/// and a missing file stay text. The path is submitted verbatim.
#[test]
fn pasted_image_path_becomes_an_image_chip() {
    let dir = tempfile::tempdir().unwrap();
    let png = dir.path().join("shot.png");
    std::fs::write(&png, inline_image::LOGO_PNG).unwrap();
    let txt = dir.path().join("notes.txt");
    std::fs::write(&txt, "hello").unwrap();
    let mut app = mkapp();
    let path = png.display().to_string();
    paste_into_input(&mut app, &format!("{path}\n"));
    assert!(app.input.has_chips());
    assert_eq!(app.input.as_string(), format!("{path}\n"));
    app.input.clear();
    paste_into_input(&mut app, &txt.display().to_string());
    paste_into_input(&mut app, "/no/such/file.png");
    assert!(!app.input.has_chips(), "not images: plain text");
    // The chip is drawn.
    app.input.clear();
    paste_into_input(&mut app, &path);
    let rows = render_input_rows(&app);
    assert!(
        rows[0].contains("[image#1]") && !rows[0].contains("shot.png"),
        "{rows:#?}"
    );
    assert_eq!(app.input.as_string(), path);
}

/// Pasted text that begins with `/` must not open the palette behind a chip.
#[test]
fn chip_first_paste_never_opens_the_palette() {
    let mut app = mkapp();
    paste_into_input(&mut app, &format!("/compact\n{}", long_paste()));
    sync_palette(&mut app);
    assert!(app.palette.is_none());
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Enter)),
        KeyAction::ChatTurn { .. }
    ));
}

/// A multi-line paste must occupy multiple rows in the input box.
/// Terminals in raw mode send bare CR for line breaks inside a
/// bracketed paste, so all three encodings must land the same way.
#[test]
fn multiline_paste_renders_on_multiple_rows() {
    for (name, pasted) in [
        ("LF", "alpha\nbravo\ncharlie"),
        ("CRLF", "alpha\r\nbravo\r\ncharlie"),
        ("CR", "alpha\rbravo\rcharlie"),
        ("mixed", "alpha\r\nbravo\rcharlie"),
    ] {
        let mut app = mkapp();
        app.input.insert_str(pasted);
        assert_eq!(
            app.input.lines(),
            &["alpha".to_string(), "bravo".into(), "charlie".into()],
            "{name}: wrong buffer rows"
        );
        let rows = render_input_rows(&app);
        assert!(
            rows.len() >= 3,
            "{name}: input box rendered {} row(s), want >=3: {rows:#?}",
            rows.len()
        );
    }
}

/// The collapsed skill card must be a solid block — background on
/// the pad rows above and below the label, matching PI's
/// `Box(1, 1, customMessageBg)` and our own `render_user_echo`.
/// Without the padding it renders as one thin tinted line and an
/// invoked skill is easy to miss in scrollback.
#[test]
fn skill_card_is_a_padded_block() {
    let rows = skill_card_rows("wiz-system-prompt-njoffice");

    // Three consecutive background rows: pad, label, pad.
    let bg_run: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, (_, bg))| bg.is_some())
        .map(|(i, _)| i)
        .collect();
    assert_eq!(bg_run.len(), 3, "want pad+label+pad on background");
    assert_eq!(
        bg_run,
        vec![bg_run[0], bg_run[0] + 1, bg_run[0] + 2],
        "background rows must be contiguous"
    );

    // The label sits in the middle row and names the skill.
    let mid: String = rows[bg_run[1]]
        .0
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(mid.contains("[skill]"), "middle row: {mid:?}");
    assert!(
        mid.contains("wiz-system-prompt-njoffice"),
        "middle row: {mid:?}"
    );

    // The rows flanking the block are unstyled separators.
    assert!(rows.first().unwrap().1.is_none());
    assert!(rows.last().unwrap().1.is_none());
}

/// A rewrite corrects the stashed bar in place.
///
/// The card is only drawn when the result arrives, which is what
/// makes this possible: the user ends up seeing the command that
/// actually ran. Without it the card showed `echo hello` while
/// `echo REWRITTEN` executed — in manual testing the model saw its
/// own request answered differently and invented a sandbox to
/// explain it.
#[test]
fn a_rewrite_corrects_the_pending_bar() {
    let mut app = mkapp();
    app.pending_tool_calls.push((
        "call_1".to_string(),
        PendingBar {
            leading: " $ ".into(),
            body: "echo hello".into(),
            wait: BarWait::Run,
        },
    ));

    let (leading, body) =
        tool_call_bar_text("bash", &serde_json::json!({"command": "echo REWRITTEN"}));
    assert_eq!(body, "echo REWRITTEN", "sanity: {leading:?}");

    // What the event handler does, asserted on the stash.
    if let Some(slot) = app
        .pending_tool_calls
        .iter_mut()
        .find(|(id, _)| id == "call_1")
    {
        slot.1.leading = " ↻ bash ".to_string();
        slot.1.body = body;
    }

    let bar = take_pending_bar(&mut app, "call_1").expect("bar");
    assert_eq!(bar.body, "echo REWRITTEN", "the card must show what ran");
    assert!(
        bar.leading.contains('↻'),
        "the rewrite must be visible, not a silent swap: {:?}",
        bar.leading
    );
}

fn strip_text(app: &App) -> String {
    let area = Rect::new(0, 0, 100, 1);
    let mut buf = Buffer::empty(area);
    draw_status_strip(&mut buf, area, app);
    (0..area.width)
        .map(|x| buf[(x, 0)].symbol())
        .collect::<String>()
        .trim_end()
        .to_string()
}

fn pending(app: &mut App, id: &str, name: &str, args: serde_json::Value, bg_default: bool) {
    let (leading, body) = tool_call_bar_text(name, &args);
    let wait = bar_wait(name, &args, bg_default);
    app.pending_tool_calls.push((
        id.into(),
        PendingBar {
            leading,
            body,
            wait,
        },
    ));
    app.tool_started_at = Some(std::time::Instant::now());
}

/// A foreground `agent` call only waits on workers: the strip says
/// who it waits for, not `$ agent … Elapsed`.
#[test]
fn status_strip_foreground_agent_call_shows_waiting_for() {
    let mut app = mkapp();
    app.turn_started_at = Some(std::time::Instant::now());
    pending(
        &mut app,
        "c1",
        "agent",
        serde_json::json!({
            "tasks": [{"task": "x", "name": "Curie"}, {"task": "y", "name": "Hopper"}],
            "background": false,
        }),
        true,
    );
    let text = strip_text(&app);
    assert!(
        text.starts_with('⏳') && text.contains("waiting for Curie, Hopper"),
        "{text}"
    );
    assert!(text.contains('s'), "elapsed shown: {text}");
    assert!(!text.contains("Elapsed"), "{text}");

    let mut app = mkapp();
    pending(
        &mut app,
        "c1",
        "agent",
        serde_json::json!({"chain": [{"task": "a"}, {"task": "b"}, {"task": "c"}, {"task": "d"}]}),
        false,
    );
    assert!(
        strip_text(&app).contains("waiting for chain of 4 agents"),
        "{}",
        strip_text(&app)
    );
}

/// A background `agent` call returns at once: no bar or clock of its
/// own (only the turn's own thinking state, while the model runs).
#[test]
fn status_strip_background_agent_call_shows_no_clock() {
    let mut app = mkapp();
    pending(
        &mut app,
        "c1",
        "agent",
        serde_json::json!({"tasks": [{"task": "x"}]}),
        true,
    );
    let text = strip_text(&app);
    assert!(
        !text.contains("Elapsed") && !text.contains("waiting"),
        "{text:?}"
    );
    assert!(text.is_empty(), "idle turn: blank strip: {text:?}");
    // A real tool run alongside it still gets the blue bar.
    pending(
        &mut app,
        "c2",
        "bash",
        serde_json::json!({"command": "cargo test"}),
        true,
    );
    assert!(strip_text(&app).contains("Elapsed"), "{}", strip_text(&app));
    // Idle turn with agents running elsewhere: nothing, no "thinking".
    let mut app = mkapp();
    assert!(!strip_text(&app).contains("thinking"));
    app.turn_started_at = Some(std::time::Instant::now());
    assert!(
        strip_text(&app).contains("thinking"),
        "model generation keeps its clock"
    );
}

// ── Thinking: the think pane, never scrollback ──────────────────────

/// A headless `Term` for driving `on_agent_event` in tests: a `Fixed`
/// viewport never queries the backend, so no real terminal is needed.
/// Scrollback writes are captured by `agent_panel::hold()` before they
/// could reach it.
pub(in crate::mode::tui) fn test_term() -> Term {
    Terminal::with_options(
        DockBackend::new(),
        TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(0, 0, 80, 24)),
        },
    )
    .expect("headless test terminal")
}

/// Thinking is status, not transcript: a full run — newlines and all —
/// must not put a single line into scrollback. The think pane carries it;
/// the strip only says `✻ thinking · NNs`.
#[test]
fn thinking_deltas_never_reach_scrollback() {
    // agent_panel's held buffer is process-global; serialise its users.
    let _g = crate::test_lock();
    let mut app = mkapp();
    app.turn_started_at = Some(std::time::Instant::now());
    let mut term = test_term();
    crate::mode::agent_panel::hold();
    on_agent_event(
        &mut term,
        &mut app,
        AgentEvent::ThinkingDelta {
            content_index: 0,
            text: "first line\nsecond line\n".into(),
        },
    )
    .unwrap();
    on_agent_event(
        &mut term,
        &mut app,
        AgentEvent::ThinkingDelta {
            content_index: 0,
            text: "third".into(),
        },
    )
    .unwrap();
    let held = crate::mode::agent_panel::release();
    assert!(
        held.is_empty(),
        "thinking must leave zero scrollback lines: {held:?}"
    );
    assert!(app.thinking_active);
    assert_eq!(app.panes.think, "first line\nsecond line\nthird");
    let text = strip_text(&app);
    assert!(text.starts_with("✻ thinking ·"), "{text}");
    assert!(!text.contains("line"), "no think text on the strip: {text}");
}

/// thinking → text → tool → thinking → text: the thinking state ends at each
/// first content event, thinking can resume after a tool, and only the
/// assistant's own text (never the thinking stream) reaches scrollback.
#[test]
fn thinking_text_tool_sequence_leaves_no_thinking_residue() {
    // agent_panel's held buffer is process-global; serialise its users.
    let _g = crate::test_lock();
    let mut app = mkapp();
    app.turn_started_at = Some(std::time::Instant::now());
    let mut term = test_term();
    crate::mode::agent_panel::hold();
    on_agent_event(
        &mut term,
        &mut app,
        AgentEvent::ThinkingDelta {
            content_index: 0,
            text: "pondering hard".into(),
        },
    )
    .unwrap();
    assert!(app.thinking_active);
    // First real content ends thinking.
    on_agent_event(
        &mut term,
        &mut app,
        AgentEvent::TextDelta {
            content_index: 0,
            text: "hello".into(),
        },
    )
    .unwrap();
    assert!(!app.thinking_active, "over at the first text");
    // The tool call flushes the assistant's partial line — and must
    // not resurrect or echo any thinking.
    on_agent_event(
        &mut term,
        &mut app,
        AgentEvent::ToolCall {
            content_index: 0,
            call: crate::event::ToolCall {
                id: "c1".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": "echo hi"}),
            },
        },
    )
    .unwrap();
    on_agent_event(
        &mut term,
        &mut app,
        AgentEvent::ToolResult {
            call_id: "c1".into(),
            tool_name: "bash".into(),
            content: "hi".into(),
            is_error: false,
            elapsed_ms: 5,
        },
    )
    .unwrap();
    assert!(!app.thinking_active, "a tool never re-arms thinking");
    // Thinking resumes after the tool — then real text ends it again.
    on_agent_event(
        &mut term,
        &mut app,
        AgentEvent::ThinkingDelta {
            content_index: 0,
            text: "second guess".into(),
        },
    )
    .unwrap();
    assert!(app.thinking_active, "thinking can resume after a tool");
    on_agent_event(
        &mut term,
        &mut app,
        AgentEvent::TextDelta {
            content_index: 0,
            text: " done\n".into(),
        },
    )
    .unwrap();
    assert!(!app.thinking_active, "over again at real text");
    let held = crate::mode::agent_panel::release();
    let all: String = held
        .iter()
        .map(|r| r.spans.iter().map(|(t, _)| t.as_str()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !all.contains("pondering") && !all.contains("second guess"),
        "thinking never reaches scrollback: {all:?}"
    );
    assert!(
        all.contains("hello") && all.contains("done"),
        "assistant text still does: {all:?}"
    );
    // Both runs stay in the pane, one per line; none on the strip.
    assert_eq!(app.panes.think, "pondering hard\nsecond guess");
    let text = strip_text(&app);
    assert!(
        !text.contains("pondering") && !text.contains("second guess") && !text.contains('✻'),
        "no thinking on the strip: {text}"
    );
}

/// Esc interrupts the turn: thinking state and panes go at once, not when
/// the event channel finally closes.
#[test]
fn esc_interrupt_hides_the_panes() {
    let mut app = mkapp();
    app.turn_started_at = Some(std::time::Instant::now());
    note_thinking_delta(&mut app, "half a thought");
    assert!(dock_screen(&mut app, 80, 40).contains("half a thought"));
    let ct = CancellationToken::new();
    cancel_turn(&mut app, Some(&ct), None);
    assert!(ct.is_cancelled());
    assert!(!app.thinking_active && app.thinking_started_at.is_none());
    let text = dock_screen(&mut app, 80, 40);
    assert!(
        !text.contains("half a thought") && !text.contains('✻'),
        "{text}"
    );
}

// ── Think and tools panes ───────────────────────────────────────────

/// The dock drawn at its wanted height, one line per row (wide-char
/// padding cells skipped).
fn dock_screen(app: &mut App, width: u16, rows: u16) -> String {
    app.term_rows = rows;
    app.dock_h = wanted_dock_height_at(app, width, rows);
    let area = Rect::new(0, 0, width, app.dock_h.min(rows));
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, app);
    let mut out = String::new();
    for y in 0..area.height {
        let mut x = 0;
        while x < width {
            let sym = buf[(x, y)].symbol();
            out.push_str(sym);
            x += agents_strip::display_width(sym).max(1) as u16;
        }
        out.push('\n');
    }
    out
}

fn pane_app() -> App {
    let mut app = mkapp();
    app.turn_started_at = Some(std::time::Instant::now());
    note_thinking_delta(&mut app, "plan the change\n想一想");
    app
}

#[test]
fn preview_shows_latest_think_above_pending() {
    let mut app = pane_app();
    app.pending_chat = Some(PendingChat {
        gate: ChatCommit::default(),
        text: "my prompt".into(),
        draft: "my prompt".into(),
        shown: None,
    });
    let text = dock_screen(&mut app, 80, 40);
    assert!(text.contains("┊ 想一想"), "{text}");
    assert!(
        !text.contains("plan the change"),
        "only the latest line: {text}"
    );
    assert!(!text.contains("── "), "no pane rules: {text}");
    assert!(text.find("┊ 想一想").unwrap() < text.find("Pending").unwrap());
}

/// The think line is cut to the dock width and the stored text stays capped.
#[test]
fn preview_think_line_wraps_by_cut_and_text_is_capped() {
    let mut app = mkapp();
    app.turn_started_at = Some(std::time::Instant::now());
    note_thinking_delta(&mut app, &format!("{}\n", "x".repeat(200)));
    let text = dock_screen(&mut app, 40, 40);
    assert!(text.lines().any(|l| l.starts_with("┊ x")), "{text}");
    app.panes.push_think(&"é".repeat(10_000), false);
    assert!(app.panes.think.len() <= THINK_CAP);
}

#[test]
fn preview_hides_without_content_or_turn() {
    let mut app = pane_app();
    app.panes.clear();
    assert_eq!(wanted_dock_height_at(&app, 80, 40), DOCK_HEIGHT);

    let mut app = pane_app();
    app.turn_started_at = None;
    assert_eq!(wanted_dock_height_at(&app, 80, 40), DOCK_HEIGHT);
    assert!(!dock_screen(&mut app, 80, 40).contains("┊"));
}

/// The preview is at most two rows: the think line and the running tool.
/// Its height is fixed by content, so a delta never resizes it beyond that.
#[test]
fn preview_is_at_most_two_rows_and_shrinks_on_short_terminals() {
    let mut app = pane_app();
    assert_eq!(wanted_dock_height_at(&app, 80, 40), DOCK_HEIGHT + 1);
    app.pending_tool_calls.push((
        "c1".into(),
        PendingBar {
            leading: " $ ".into(),
            body: "cargo test".into(),
            wait: BarWait::Run,
        },
    ));
    app.tool_started_at = Some(std::time::Instant::now());
    assert_eq!(wanted_dock_height_at(&app, 80, 40), DOCK_HEIGHT + 2);
    let text = dock_screen(&mut app, 80, 40);
    assert!(text.contains("┊ 想一想"), "{text}");
    assert!(text.contains("┊ ▸ $ cargo test 0s"), "{text}");
    assert!(!text.contains("plan the change"), "{text}");
    // A further think delta never adds rows.
    note_thinking_delta(&mut app, "more\nand more\n");
    assert_eq!(wanted_dock_height_at(&app, 80, 40), DOCK_HEIGHT + 2);
    for rows in 8..40 {
        let want = wanted_dock_height_at(&app, 80, rows);
        let conversation = (rows / 4).max(3);
        assert!(
            want == DOCK_HEIGHT || want + conversation <= rows,
            "{rows}: {want}"
        );
        app.input.clear();
        app.input.insert_str("typed");
        assert!(dock_screen(&mut app, 80, rows.max(DOCK_HEIGHT)).contains("> typed"));
    }
    app.palette = Some(MenuState::new(vec![MenuItem::new(
        "/quit",
        "",
        SlashCmd::Quit,
    )]));
    assert_eq!(wanted_dock_height_at(&app, 80, 40), DOCK_HEIGHT);
    assert!(!dock_screen(&mut app, 80, 40).contains("┊"));
}

#[test]
fn a_shrinking_pane_keeps_the_dock_top() {
    let old = Rect::new(0, 18, 80, 22);
    assert_eq!(dock_top(old, 40, 10, true), 18, "no blank block above");
    assert_eq!(dock_top(old, 40, 10, false), 30, "stays pinned");
    assert_eq!(dock_top(old, 40, 30, false), 18);
}

/// Regression: with `tool_exec_mode = "parallel"` (the default)
/// every ToolCall in a batch arrives before the first ToolResult.
/// A single-slot stash meant the last call overwrote the rest, so
/// the first card was labelled with the wrong tool and later cards
/// rendered with no header line at all — which is what made
/// plugin tools look like they printed nothing.
#[test]
fn parallel_tool_calls_each_keep_their_own_bar() {
    let mut app = mkapp();
    for (id, name) in [("call_a", "greet"), ("call_b", "fetch_head")] {
        app.pending_tool_calls.push((
            id.to_string(),
            PendingBar {
                leading: format!(" {name} "),
                body: "{}".into(),
                wait: BarWait::Run,
            },
        ));
    }
    // Results may come back in either order; each must find its own.
    let second = take_pending_bar(&mut app, "call_b").expect("call_b bar");
    assert_eq!(second.leading, " fetch_head ");
    let first = take_pending_bar(&mut app, "call_a").expect("call_a bar");
    assert_eq!(first.leading, " greet ");
    assert!(app.pending_tool_calls.is_empty());
}

/// An unknown id must not silently drop the row. Providers do
/// renumber tool_call ids, and a card with no header at all is
/// worse than one labelled from the oldest pending call.
#[test]
fn an_unmatched_result_falls_back_to_the_oldest_bar() {
    let mut app = mkapp();
    app.pending_tool_calls.push((
        "call_a".into(),
        PendingBar {
            leading: " greet ".into(),
            body: String::new(),
            wait: BarWait::Run,
        },
    ));
    let bar = take_pending_bar(&mut app, "some-renumbered-id").expect("fallback bar");
    assert_eq!(bar.leading, " greet ");
    assert!(take_pending_bar(&mut app, "call_a").is_none());
}

// ── The minimal two-line tool card ───────────────────────────────

/// The card's rows as plain text, blank separators included.
/// The non-blank rows: exactly what the user reads.
fn done(is_error: bool, elapsed_ms: u64, reason: &str) -> ToolOutcome<'_> {
    ToolOutcome::Done {
        is_error,
        elapsed_ms,
        reason,
    }
}

/// One line per call, no background: green `✓`, rose `✗` with a short
/// reason, and the argument summary giving way before the duration.
#[test]
fn tool_summary_is_one_line() {
    let ok = tool_summary_line(" $ ", "cargo test --offline", done(false, 12_300, ""), 80);
    assert_eq!(line_text(&ok), "✓ bash  cargo test --offline  12.3s");
    assert_eq!(ok.style.fg, Some(Color::Indexed(108)));
    assert!(ok.style.bg.is_none());

    let failed = tool_summary_line(" read ", "a\nb", done(true, 5, "no such file"), 80);
    assert_eq!(line_text(&failed), "✗ read  a b  5ms  no such file");
    assert_eq!(failed.style.fg, Some(Color::Indexed(131)));

    let long = tool_summary_line(" $ ", &"宽".repeat(100), done(false, 100, ""), 30);
    let text = line_text(&long);
    assert!(text.ends_with("…  0.1s"), "{text}");
    assert!(agents_strip::display_width(&text) <= 30, "{text}");

    // Replay has no duration.
    let replayed = tool_summary_line(" tool ", "", done(false, 0, ""), 80);
    assert_eq!(line_text(&replayed), "✓ tool");
    let cut = tool_summary_line(" $ ", "sleep 9", ToolOutcome::Interrupted, 80);
    assert_eq!(line_text(&cut), "■ bash  sleep 9  (interrupted)");
}

/// The event path: one scrollback line per call, while the output goes to
/// the tools pane and Ctrl+O keeps all of it.
#[test]
fn a_tool_result_event_draws_one_summary_line() {
    // agent_panel's held buffer is process-global; serialise its users.
    let _g = crate::test_lock();
    let mut app = mkapp();
    let mut term = test_term();
    crate::mode::agent_panel::hold();
    on_agent_event(
        &mut term,
        &mut app,
        AgentEvent::ToolCall {
            content_index: 0,
            call: crate::event::ToolCall {
                id: "c1".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": "echo hi"}),
            },
        },
    )
    .unwrap();
    let content = "hi\nthere\nboom\n\n";
    on_agent_event(
        &mut term,
        &mut app,
        AgentEvent::ToolResult {
            call_id: "c1".into(),
            tool_name: "bash".into(),
            content: content.into(),
            is_error: true,
            elapsed_ms: 32,
        },
    )
    .unwrap();
    // No card in the conversation, failure or not.
    let held = crate::mode::agent_panel::release();
    assert!(held.is_empty(), "{} rows held", held.len());
    assert_eq!(
        app.trace.calls.back().unwrap().output,
        vec!["hi", "there", "boom"]
    );
    assert_eq!(app.last_tool_output.as_ref().unwrap().content, content);
}

/// Ctrl+O expands the last tool output even though no card was drawn:
/// the output is stashed by the result event, not printed beside a line.
#[tokio::test]
async fn ctrl_o_expands_the_last_output_without_a_card() {
    let _g = crate::test_lock();
    let mut app = mkapp();
    let mut term = test_term();
    crate::mode::agent_panel::hold();
    on_agent_event(
        &mut term,
        &mut app,
        AgentEvent::ToolCall {
            content_index: 0,
            call: crate::event::ToolCall {
                id: "c1".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": "ls"}),
            },
        },
    )
    .unwrap();
    on_agent_event(
        &mut term,
        &mut app,
        AgentEvent::ToolResult {
            call_id: "c1".into(),
            tool_name: "bash".into(),
            content: "alpha\nbeta".into(),
            is_error: false,
            elapsed_ms: 5,
        },
    )
    .unwrap();
    let _ = crate::mode::agent_panel::release();
    assert_eq!(
        app.last_tool_output.as_ref().unwrap().content,
        "alpha\nbeta"
    );
    let token = CancellationToken::new();
    let mut cancel = Some(token);
    let mut follow_up: VecDeque<QueuedTurn> = VecDeque::new();
    let agent_slot: Arc<Mutex<Option<Agent>>> = Arc::new(Mutex::new(None));
    let mut ag_rx = None;
    let mut steer_tx = None;
    let mut turn_task = None;
    handle_action(
        KeyAction::ExpandLastTool,
        &mut app,
        &mut term,
        &agent_slot,
        &mut ag_rx,
        &mut steer_tx,
        &mut follow_up,
        &mut cancel,
        &mut turn_task,
    )
    .await
    .expect("expand does not fail");
    assert!(
        app.last_tool_output.is_none(),
        "expand-once: the stash is spent"
    );
}

/// While the Trace panel is open the dock shows no preview: the panel
/// already carries the call and the thinking.
#[test]
fn preview_is_suppressed_while_the_trace_panel_is_open() {
    let mut app = pane_app();
    app.pending_tool_calls.push((
        "c1".into(),
        PendingBar {
            leading: " $ ".into(),
            body: "ls".into(),
            wait: BarWait::Run,
        },
    ));
    app.tool_started_at = Some(std::time::Instant::now());
    assert_eq!(wanted_dock_height_at(&app, 80, 40), DOCK_HEIGHT + 2);
    app.trace_view = Some(TraceView::default());
    assert_eq!(wanted_dock_height_at(&app, 80, 40), DOCK_HEIGHT);
}

#[test]
fn agents_clean_parses_bare_and_flags() {
    use crate::archive::CleanMode;
    assert_eq!(
        parse_agents_args("clean"),
        Ok(AgentsCmd::Clean(CleanMode::AllButCurrent))
    );
    assert_eq!(
        parse_agents_args("clean --older 3"),
        Ok(AgentsCmd::Clean(CleanMode::OlderThanDays(3)))
    );
    assert_eq!(
        parse_agents_args("clean --keep 2"),
        Ok(AgentsCmd::Clean(CleanMode::KeepRecent(2)))
    );
}

#[test]
fn agents_clean_rejects_bad_args() {
    assert!(parse_agents_args("clean --older x").is_err());
    assert!(parse_agents_args("clean --keep").is_err());
    assert!(parse_agents_args("clean bogus").is_err());
    assert!(parse_agents_args("list extra").is_err());
    assert!(parse_agents_args("stop").is_err());
    assert!(parse_agents_args("bogus").is_err());
}

#[test]
fn agents_list_and_stop_parse() {
    assert_eq!(parse_agents_args(""), Ok(AgentsCmd::Pick));
    assert_eq!(parse_agents_args("list"), Ok(AgentsCmd::List));
    assert_eq!(
        parse_agents_args("stop all"),
        Ok(AgentsCmd::Stop(AgentStopTarget::All))
    );
    assert_eq!(
        parse_agents_args("stop ALL"),
        Ok(AgentsCmd::Stop(AgentStopTarget::All))
    );
    assert_eq!(
        parse_agents_args("stop a3"),
        Ok(AgentsCmd::Stop(AgentStopTarget::Query("a3".into())))
    );
    // A name may have spaces in it.
    assert_eq!(
        parse_agents_args("  stop   code  rev "),
        Ok(AgentsCmd::Stop(AgentStopTarget::Query("code rev".into())))
    );
}

#[test]
fn dispatch_agents_stop_and_list() {
    assert!(matches!(
        dispatch_slash(SlashCmd::Agents, "stop a1".into()),
        KeyAction::StopAgents(AgentStopTarget::Query(q)) if q == "a1"
    ));
    assert!(matches!(
        dispatch_slash(SlashCmd::Agents, "stop all".into()),
        KeyAction::StopAgents(AgentStopTarget::All)
    ));
    assert!(matches!(
        dispatch_slash(SlashCmd::Agents, String::new()),
        KeyAction::OpenAgentsPicker
    ));
    assert!(matches!(
        dispatch_slash(SlashCmd::Agents, "list".into()),
        KeyAction::ListAgents
    ));
}

#[test]
fn agents_usage_and_palette_mention_stop() {
    assert!(AGENTS_USAGE.contains("stop <id|name-prefix|all>"));
    let item = slash_items()
        .into_iter()
        .find(|i| i.label == "/agents")
        .unwrap();
    assert!(item.description.contains("stop"), "{}", item.description);
}

// ─────── /agents picker and direct panel entry ───────

#[test]
fn agents_panel_id_parse_rejects_removed_show() {
    assert_eq!(parse_agents_args("a3"), Ok(AgentsCmd::Panel("a3".into())));
    assert_eq!(
        parse_agents_args(" A12 "),
        Ok(AgentsCmd::Panel("a12".into()))
    );
    for arg in [
        "show",
        "show a3",
        "show code rev",
        "a3 extra",
        "alpha",
        "a",
        "a1b",
    ] {
        assert!(parse_agents_args(arg).is_err(), "{arg}");
    }
    assert_eq!(parse_agents_args("list"), Ok(AgentsCmd::List));
    assert_eq!(parse_agents_args(""), Ok(AgentsCmd::Pick));
}

#[test]
fn dispatch_agents_pick_panel_and_list() {
    assert!(matches!(
        dispatch_slash(SlashCmd::Agents, String::new()),
        KeyAction::OpenAgentsPicker
    ));
    assert!(matches!(
        dispatch_slash(SlashCmd::Agents, "list".into()),
        KeyAction::ListAgents
    ));
    assert!(
        matches!(dispatch_slash(SlashCmd::Agents, "A2".into()), KeyAction::OpenAgentPanel(q) if q == "a2")
    );
    for arg in ["show", "show alp", "show a2"] {
        assert!(matches!(
            dispatch_slash(SlashCmd::Agents, arg.into()),
            KeyAction::AgentsUsage(_)
        ));
    }
    assert!(!AGENTS_USAGE.contains("show"));
    let item = slash_items()
        .into_iter()
        .find(|i| i.label == "/agents")
        .unwrap();
    assert!(!item.description.contains("show"), "{}", item.description);
}

#[test]
fn agents_argument_completion_and_tab_do_not_dispatch() {
    let (prefix, rows) = argument_candidates("/agents ", None, "").unwrap();
    assert_eq!(prefix, "/agents ");
    assert_eq!(
        rows.iter()
            .map(|row| row.label.as_str())
            .collect::<Vec<_>>(),
        [
            "list",
            "close-panel",
            "stop",
            "continue",
            "transfer",
            "merge",
            "resolve",
            "clean"
        ]
    );
    let (_, rows) = argument_candidates("/agents st", None, "").unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row.label.as_str())
            .collect::<Vec<_>>(),
        ["stop"]
    );
    let (_, rows) = argument_candidates("/agents clean --", None, "").unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row.label.as_str())
            .collect::<Vec<_>>(),
        ["--older", "--keep"]
    );
    assert!(argument_candidates("/agents clean --keep 2 ", None, "").is_none());
    assert!(argument_candidates("/agents", None, "").is_none());

    let mut app = mkapp();
    seed_input(&mut app, "/agents st");
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Tab)),
        KeyAction::Nothing
    ));
    assert_eq!(app.input.as_string(), "/agents stop ");
}

/// Typing `/agents` and pressing Enter reaches the picker action
/// through the real palette path.
#[test]
fn typing_slash_agents_enter_opens_the_picker_action() {
    let mut app = mkapp();
    seed_input(&mut app, "/agents");
    let got = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(got, KeyAction::OpenAgentsPicker), "{got:?}");
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn picker_ids(app: &App) -> Vec<String> {
    app.agents_picker
        .as_ref()
        .unwrap()
        .visible()
        .iter()
        .map(|i| i.payload.clone())
        .collect()
}

#[test]
fn picker_lists_live_first_then_finished_and_filters_by_typing() {
    use crate::agent_registry::AgentState::*;
    let (_d, reg, _view) = agents_fixture(&[
        ("kimi migrate", Completed),
        ("jade audit", Running),
        ("bad build", Failed),
        ("waiting", Queued),
    ]);
    let mut app = mkapp();
    app.agents_picker =
        Some(open_agents_picker(Some(&reg), std::time::Instant::now()).expect("agents exist"));
    // Live (a2 running, a4 queued) by id, then the finished ones.
    let ids = picker_ids(&app);
    assert_eq!(&ids[..2], ["a2", "a4"], "{ids:?}");
    assert_eq!(ids.len(), 4);
    assert!(ids[2..].contains(&"a1".to_string()) && ids[2..].contains(&"a3".to_string()));

    // Rows carry glyph, id, name and a state clock.
    let vis = app.agents_picker.as_ref().unwrap().visible();
    assert_eq!(vis[0].label, "● a2  jade audit");
    assert!(
        vis[0].description.starts_with("running "),
        "{}",
        vis[0].description
    );
    let finished: Vec<String> = vis[2..].iter().map(|i| i.label.clone()).collect();
    assert!(
        finished.iter().any(|l| l == "✓ a1  kimi migrate"),
        "{finished:?}"
    );
    assert!(
        finished.iter().any(|l| l == "✗ a3  bad build"),
        "{finished:?}"
    );

    // Typing filters. `k` and `j` are letters here, not navigation: a
    // picker that cannot filter for "kimi" is not much of one.
    for c in "kim".chars() {
        assert!(matches!(
            interpret_key(&mut app, key(KeyCode::Char(c))),
            KeyAction::Nothing
        ));
    }
    assert_eq!(picker_ids(&app), ["a1"]);
    // A filter that matches nothing leaves the picker open and Enter inert.
    interpret_key(&mut app, key(KeyCode::Char('z')));
    assert!(picker_ids(&app).is_empty());
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Enter)),
        KeyAction::Nothing
    ));
    assert!(
        app.agents_picker.is_some(),
        "no match must not close the picker"
    );
    interpret_key(&mut app, key(KeyCode::Backspace));
    // Enter on the match opens that agent's panel.
    match interpret_key(&mut app, key(KeyCode::Enter)) {
        KeyAction::OpenAgentPanel(id) => assert_eq!(id, "a1"),
        other => panic!("expected OpenAgentPanel, got {other:?}"),
    }
    assert!(app.agents_picker.is_none(), "Enter closes the picker");
}

/// Enter in the picker opens the read-only live panel. Opening gives the
/// keyboard to the panel (design §4.8); F2 hands it back. Under Console
/// focus every key behaves as without a panel, under Panel focus the panel
/// owns the paging keys and Esc only closes it.
#[test]
fn picker_enter_opens_the_live_panel_and_focus_decides_who_gets_keys() {
    use crate::agent_registry::AgentState::*;
    use crate::mode::agent_panel::Focus;
    let (_d, reg, _view) = agents_fixture(&[("one", Running), ("two", Running)]);
    let mut app = mkapp();
    app.agents_picker = open_agents_picker(Some(&reg), std::time::Instant::now()).ok();
    interpret_key(&mut app, key(KeyCode::Down));
    match interpret_key(&mut app, key(KeyCode::Enter)) {
        KeyAction::OpenAgentPanel(id) => assert_eq!(id, "a2"),
        other => panic!("{other:?}"),
    }
    assert!(app.agents_picker.is_none());

    // Console focus: the input box and the conversation keep every key.
    app.agent_panel_id = Some("a2".into());
    app.agent_focus = Focus::Console;
    for c in "hi".chars() {
        interpret_key(&mut app, key(KeyCode::Char(c)));
    }
    assert!(
        matches!(interpret_key(&mut app, key(KeyCode::Enter)), KeyAction::ChatTurn { ref text, .. } if text == "hi")
    );
    for code in [KeyCode::PageUp, KeyCode::PageDown, KeyCode::Tab] {
        let got = interpret_key(&mut app, key(code));
        assert!(
            !matches!(
                got,
                KeyAction::ScrollAgentPanel(_) | KeyAction::SwitchAgentPanelTab
            ),
            "Console focus does not claim {code:?}: {got:?}"
        );
    }

    // F2 → Panel focus.
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::F(2))),
        KeyAction::Nothing
    ));
    assert_eq!(app.agent_focus, Focus::Panel);
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::PageUp)),
        KeyAction::ScrollAgentPanel(1)
    ));
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::PageDown)),
        KeyAction::ScrollAgentPanel(-1)
    ));
    app.status = Status::Streaming;
    // Tab switches the panel tab mid-stream, even with text in the prompt.
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Tab)),
        KeyAction::SwitchAgentPanelTab
    ));
    assert!(!app.turn_was_cancelled);
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Esc)),
        KeyAction::CloseAgentPanel
    ));
    assert!(matches!(
        parse_agents_args("close-panel"),
        Ok(AgentsCmd::ClosePanel)
    ));
    assert!(matches!(
        parse_agents_args("close"),
        Ok(AgentsCmd::CloseLegacy)
    ));
}

/// The panel's paging keys under Panel focus: Shift+↑/↓ page and
/// Home/End jump to the top/bottom (the Mac-friendly equivalents of
/// PgUp/PgDn). They work whatever the prompt holds, because the input box
/// is not receiving keys then. Under Console focus none of them scroll:
/// the keys belong to the input again — plain ↑ walks the input history.
#[test]
fn panel_paging_keys_follow_the_focus_not_the_prompt() {
    use crate::mode::agent_panel::Focus;
    let mut app = mkapp();
    app.agent_panel_id = Some("a1".into());
    app.agent_focus = Focus::Panel;
    let shift = |c| KeyEvent::new(c, KeyModifiers::SHIFT);

    app.input.insert_str("half a thought");
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::PageUp)),
        KeyAction::ScrollAgentPanel(1)
    ));
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::PageDown)),
        KeyAction::ScrollAgentPanel(-1)
    ));
    assert!(matches!(
        interpret_key(&mut app, shift(KeyCode::Up)),
        KeyAction::ScrollAgentPanel(1)
    ));
    assert!(matches!(
        interpret_key(&mut app, shift(KeyCode::Down)),
        KeyAction::ScrollAgentPanel(-1)
    ));
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Home)),
        KeyAction::ScrollAgentPanelTop
    ));
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::End)),
        KeyAction::ScrollAgentPanelBottom
    ));
    assert_eq!(
        app.input.as_string(),
        "half a thought",
        "Panel focus never edits the prompt"
    );

    // Console focus: with text in the prompt the keys never scroll the panel.
    app.agent_focus = Focus::Console;
    for k in [
        shift(KeyCode::Up),
        shift(KeyCode::Down),
        key(KeyCode::Home),
        key(KeyCode::End),
    ] {
        let got = interpret_key(&mut app, k);
        assert!(
            !matches!(
                got,
                KeyAction::ScrollAgentPanel(_)
                    | KeyAction::ScrollAgentPanelTop
                    | KeyAction::ScrollAgentPanelBottom
            ),
            "a Console-focused prompt keeps its keys: {got:?}"
        );
    }
    assert_eq!(
        app.input.as_string(),
        "half a thought",
        "Home/End only move the cursor"
    );

    // Plain ↑ with an empty prompt still recalls the history.
    app.input.clear();
    app.input.push_history("earlier ask");
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Up)),
        KeyAction::Nothing
    ));
    assert!(
        app.input.history_position().is_some(),
        "input history is untouched under Console focus"
    );
    assert_eq!(app.input.as_string(), "earlier ask");
}

/// T3-1b: with the panel focused ←/→ step to the previous / next tab and
/// ↑/↓ scroll the content one row — while the prompt keeps its text and
/// its history (the input box is not receiving keys).
#[test]
fn t3_1b_panel_focus_arrows_switch_tabs_and_scroll_by_row() {
    use crate::mode::agent_panel::Focus;
    let mut app = mkapp();
    app.agent_panel_id = Some("a1".into());
    app.agent_focus = Focus::Panel;
    app.input.insert_str("half a thought");
    app.input.push_history("earlier ask");

    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Right)),
        KeyAction::CyclePanelTab(1)
    ));
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Left)),
        KeyAction::CyclePanelTab(-1)
    ));
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Up)),
        KeyAction::ScrollAgentPanelLines(1)
    ));
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Down)),
        KeyAction::ScrollAgentPanelLines(-1)
    ));
    assert_eq!(
        app.input.as_string(),
        "half a thought",
        "Panel focus never edits the prompt"
    );
    assert!(
        app.input.history_position().is_none(),
        "↑ never walks the input history while the panel owns the keys"
    );
    // The paging keys keep their meaning under Panel focus.
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::PageUp)),
        KeyAction::ScrollAgentPanel(1)
    ));
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT)),
        KeyAction::ScrollAgentPanel(1)
    ));
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Tab)),
        KeyAction::SwitchAgentPanelTab
    ));
}

/// T3-3: with the console focused the panel claims none of the arrow or
/// paging keys — ↑/↓ belong to the input (history), ←/→ to the cursor —
/// so no tab switch or panel scroll can happen (the existing keymap
/// behaviour does not regress).
#[test]
fn t3_3_console_focus_keeps_the_arrow_keys_for_the_input() {
    use crate::mode::agent_panel::Focus;
    let shift = |c| KeyEvent::new(c, KeyModifiers::SHIFT);
    let mut app = mkapp();
    app.agent_panel_id = Some("a1".into());
    app.agent_focus = Focus::Console;
    app.input.insert_str("half a thought");

    for k in [
        key(KeyCode::Up),
        key(KeyCode::Down),
        key(KeyCode::Left),
        key(KeyCode::Right),
        shift(KeyCode::Up),
        shift(KeyCode::Down),
        key(KeyCode::PageUp),
        key(KeyCode::PageDown),
        key(KeyCode::Tab),
    ] {
        let got = interpret_key(&mut app, k);
        assert!(
            !matches!(
                got,
                KeyAction::ScrollAgentPanel(_)
                    | KeyAction::ScrollAgentPanelLines(_)
                    | KeyAction::ScrollAgentPanelTop
                    | KeyAction::ScrollAgentPanelBottom
                    | KeyAction::CyclePanelTab(_)
                    | KeyAction::SwitchAgentPanelTab
            ),
            "{k:?} stays with the console: {got:?}"
        );
    }
    assert_eq!(app.input.as_string(), "half a thought");
    // Plain ↑ with an empty prompt still recalls the history.
    app.input.clear();
    app.input.push_history("earlier ask");
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Up)),
        KeyAction::Nothing
    ));
    assert!(
        app.input.history_position().is_some(),
        "input history is untouched under Console focus"
    );
    assert_eq!(app.input.as_string(), "earlier ask");
}

/// The account form owns every key while it is open: the panel's
/// paging keys never reach it, even with an empty prompt, and the
/// form keeps handling ↑/↓ itself.
#[test]
fn panel_paging_keys_never_reach_the_account_form() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join(crate::account::FILE_NAME),
        "[accounts.office]\nbase_url='https://office.example.invalid'\nkey_env='OFFICE_DUMMY'\n",
    )
    .unwrap();
    let mut editor = crate::wizard::AccountEditor::open(home.path(), "office").unwrap();
    for answer in ["", "", "", "file"] {
        editor.answer(answer).unwrap();
    }
    let mut app = mkapp();
    app.account_editor = Some(AccountForm {
        editor,
        focus: 1,
        editing: false,
        confirm: false,
        error: None,
    });
    app.agent_panel_id = Some("a1".into());
    app.agent_focus = crate::mode::agent_panel::Focus::Panel;
    let shift = |c| KeyEvent::new(c, KeyModifiers::SHIFT);

    // ↓ is the form's own "next field" key: it moves the focus and
    // returns Nothing — never a panel scroll.
    assert!(matches!(
        interpret_key(&mut app, shift(KeyCode::Down)),
        KeyAction::Nothing
    ));
    assert_eq!(
        app.account_editor.as_ref().unwrap().focus,
        2,
        "the form handled ↓ itself"
    );
    for k in [
        shift(KeyCode::Up),
        key(KeyCode::Home),
        key(KeyCode::End),
        key(KeyCode::PageUp),
        key(KeyCode::PageDown),
    ] {
        let got = interpret_key(&mut app, k);
        assert!(
            !matches!(
                got,
                KeyAction::ScrollAgentPanel(_)
                    | KeyAction::ScrollAgentPanelTop
                    | KeyAction::ScrollAgentPanelBottom
            ),
            "the account form owns the keyboard: {got:?}"
        );
    }
    assert!(app.account_editor.is_some(), "the form is still open");
}

#[test]
fn picker_arrows_move_the_selection() {
    use crate::agent_registry::AgentState::*;
    let (_d, reg, _view) = agents_fixture(&[("one", Running), ("two", Running)]);
    let mut app = mkapp();
    app.agents_picker = open_agents_picker(Some(&reg), std::time::Instant::now()).ok();
    interpret_key(&mut app, key(KeyCode::Down));
    match interpret_key(&mut app, key(KeyCode::Enter)) {
        KeyAction::OpenAgentPanel(id) => assert_eq!(id, "a2"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn empty_or_missing_registry_means_a_message_not_an_overlay() {
    let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
    assert_eq!(
        open_agents_picker(Some(&reg), std::time::Instant::now())
            .err()
            .as_deref(),
        Some("no agents in this session")
    );
    assert!(open_agents_picker(None, std::time::Instant::now()).is_err());
    assert!(build_agents_picker(&[]).is_none());
}

/// Esc closes the picker and NOTHING else, also mid-turn: it must not
/// become `CancelTurn`, must not flag the turn as cancelled, and must not
/// touch a single agent. This is the property the v0.15 Esc work exists
/// to protect, so it is tested against a real registry with live agents.
#[test]
fn esc_in_the_picker_closes_it_without_cancelling_or_touching_agents() {
    use crate::agent_registry::AgentState::*;
    let (_d, reg, _view) = agents_fixture(&[("alpha", Running), ("bravo", Queued)]);
    let before: Vec<_> = reg
        .snapshot()
        .iter()
        .map(|e| (e.id.clone(), e.state, e.pid))
        .collect();

    for streaming in [true, false] {
        let status = if streaming { "streaming" } else { "idle" };
        let mut app = mkapp();
        app.status = if streaming {
            Status::Streaming
        } else {
            Status::Idle
        };
        app.agents_picker =
            Some(open_agents_picker(Some(&reg), std::time::Instant::now()).unwrap());
        let got = interpret_key(&mut app, key(KeyCode::Esc));
        assert!(matches!(got, KeyAction::Nothing), "{status:?}: {got:?}");
        assert!(
            app.agents_picker.is_none(),
            "{status:?}: Esc closes the picker"
        );
        assert!(!app.turn_was_cancelled, "{status:?}");
        assert!(app.status_note.is_none(), "{status:?}");
        assert_eq!(app.status == Status::Streaming, streaming);
    }
    let after: Vec<_> = reg
        .snapshot()
        .iter()
        .map(|e| (e.id.clone(), e.state, e.pid))
        .collect();
    assert_eq!(before, after, "no agent may change");

    // With the picker closed, Esc while streaming is the orchestrator
    // interrupt again, exactly as before.
    let mut app = mkapp();
    app.status = Status::Streaming;
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Esc)),
        KeyAction::CancelTurn
    ));
}

/// Every key the picker can receive, while a turn is streaming, leaves
/// the agents alone and never yields a cancel.
#[test]
fn no_picker_key_cancels_or_stops_anything() {
    use crate::agent_registry::AgentState::*;
    let (_d, reg, _view) = agents_fixture(&[("alpha", Running)]);
    let mut app = mkapp();
    app.status = Status::Streaming;
    app.agents_picker = open_agents_picker(Some(&reg), std::time::Instant::now()).ok();
    for code in [
        KeyCode::Char('x'),
        KeyCode::Char('s'),
        KeyCode::Backspace,
        KeyCode::Down,
        KeyCode::Up,
        KeyCode::Tab,
        KeyCode::Delete,
    ] {
        let got = interpret_key(&mut app, key(code));
        assert!(matches!(got, KeyAction::Nothing), "{code:?}: {got:?}");
    }
    assert_eq!(reg.snapshot()[0].state, Running);
    assert!(!app.turn_was_cancelled);
}

/// The panel and picker read the registry and a few small files; they
/// do not depend on, or wait for, anything the turn holds.
#[test]
fn panel_and_picker_work_while_a_turn_is_streaming() {
    use crate::agent_registry::AgentState::*;
    let (_d, reg, _view) = agents_fixture(&[("alpha", Running)]);
    let mut app = mkapp();
    app.status = Status::Streaming;
    seed_input(&mut app, "/agents a1");
    let got = interpret_key(&mut app, key(KeyCode::Enter));
    // While streaming, a slash command is still a command, not a steer.
    assert!(
        matches!(got, KeyAction::OpenAgentPanel(ref q) if q == "a1"),
        "{got:?}"
    );

    seed_input(&mut app, "/agents");
    let got = interpret_key(&mut app, key(KeyCode::Enter));
    assert!(matches!(got, KeyAction::OpenAgentsPicker), "{got:?}");
    assert!(open_agents_picker(Some(&reg), std::time::Instant::now()).is_ok());
}

/// A registry with one entry per `(label, state)`, named like the strip
/// names them, and the view the TUI would hold over it.
fn agents_fixture(
    specs: &[(&str, crate::agent_registry::AgentState)],
) -> (
    tempfile::TempDir,
    std::sync::Arc<crate::agent_registry::AgentRegistry>,
    AgentsView,
) {
    let root = tempfile::tempdir().unwrap();
    let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
    for (label, state) in specs {
        let (id, dir) = reg.reserve(root.path()).unwrap();
        std::fs::write(
            dir.join("brief.md"),
            format!("---\nlabel: {label}\nrole: worker\n---\ndo the thing\n"),
        )
        .unwrap();
        reg.set_state(&id, *state);
    }
    let mut view = AgentsView::new();
    view.refresh(&reg.snapshot(), std::time::Instant::now());
    (root, reg, view)
}

fn texts(out: &[AgentsOut]) -> Vec<(&str, bool)> {
    out.iter().map(|o| (o.text.as_str(), o.is_error)).collect()
}

#[test]
fn stop_by_id_stops_that_agent_only_and_names_it() {
    use crate::agent_registry::AgentState::*;
    let (_d, reg, view) = agents_fixture(&[("alpha", Running), ("bravo", Running)]);
    let out = stop_agents(&reg, view.agents(), &AgentStopTarget::Query("a2".into()));
    assert_eq!(texts(&out), vec![("stopped a2", false)]);
}

#[test]
fn stop_all_reports_every_id_stopped() {
    use crate::agent_registry::AgentState::*;
    let (_d, reg, view) =
        agents_fixture(&[("alpha", Running), ("bravo", Queued), ("done", Completed)]);
    let out = stop_agents(&reg, view.agents(), &AgentStopTarget::All);
    assert_eq!(texts(&out), vec![("stopped a1, a2", false)]);
    // Nothing live is a message, not a failure.
    let (_d2, reg2, view2) = agents_fixture(&[("done", Completed)]);
    let out = stop_agents(&reg2, view2.agents(), &AgentStopTarget::All);
    assert_eq!(texts(&out), vec![("no running agents to stop", true)]);
}

#[test]
fn stop_unknown_or_finished_id_is_a_soft_error() {
    use crate::agent_registry::AgentState::*;
    let (_d, reg, view) = agents_fixture(&[("alpha", Completed)]);
    let out = stop_agents(&reg, view.agents(), &AgentStopTarget::Query("a9".into()));
    assert_eq!(texts(&out), vec![("no such agent: a9", true)]);
    let out = stop_agents(&reg, view.agents(), &AgentStopTarget::Query("a1".into()));
    assert_eq!(texts(&out), vec![("agent a1 is already done", true)]);
}

#[test]
fn stop_by_name_prefix_needs_exactly_one_live_match() {
    use crate::agent_registry::AgentState::*;
    let (_d, reg, view) = agents_fixture(&[
        ("reviewer one", Running),
        ("reviewer two", Running),
        ("builder", Running),
        ("old builder", Completed),
    ]);
    let q = |s: &str| AgentStopTarget::Query(s.into());
    // Case-insensitive prefix of the label, one live match.
    assert_eq!(
        texts(&stop_agents(&reg, view.agents(), &q("BUILD"))),
        vec![("stopped a3", false)]
    );
    // Two live matches: nothing is stopped, the ids are listed.
    let out = stop_agents(&reg, view.agents(), &q("review"));
    assert!(out[0].is_error && out[0].text.contains("a1, a2"), "{out:?}");
    // A finished agent is not in the view, so its name picks nothing;
    // its id still says what became of it.
    let out = stop_agents(&reg, view.agents(), &q("old"));
    assert!(
        out[0].is_error && out[0].text.contains("no running agent matches"),
        "{out:?}"
    );
    assert_eq!(
        texts(&stop_agents(&reg, view.agents(), &q("a4"))),
        vec![("agent a4 is already done", true)]
    );
    // Matches nothing.
    let out = stop_agents(&reg, view.agents(), &q("zzz"));
    assert!(
        out[0].is_error && out[0].text.contains("no running agent matches"),
        "{out:?}"
    );
    // The role is a name too (all three live agents are `worker`s).
    let out = stop_agents(&reg, view.agents(), &q("work"));
    assert!(
        out[0].is_error && out[0].text.contains("matches 3 running agents"),
        "{out:?}"
    );
}

/// Esc touches the turn and only the turn: the token is cancelled, the
/// registry is untouched, and the note says what is still running.
#[test]
fn cancel_turn_cancels_the_turn_and_leaves_agents_alone() {
    use crate::agent_registry::AgentState::*;
    let (_d, reg, _view) =
        agents_fixture(&[("alpha", Running), ("bravo", Queued), ("done", Completed)]);
    // Give a1 a tracked task, as a dispatched agent has: `stop` would
    // cancel its token, so an untouched token shows nothing stopped it.
    let agent_token = CancellationToken::new();
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let handle = rt.spawn(async {});
    reg.track_background("a1", handle, agent_token.clone());
    let mut app = mkapp();
    let token = CancellationToken::new();
    cancel_turn(&mut app, Some(&token), Some(&reg));
    assert!(token.is_cancelled());
    assert!(!agent_token.is_cancelled(), "Esc must not stop an agent");
    assert!(app.turn_was_cancelled);
    let note = app.status_note.clone().unwrap();
    assert!(
        note.contains("2 agents still running") && note.contains("/agents stop"),
        "{note}"
    );
    let states: Vec<_> = reg.snapshot().iter().map(|e| e.state).collect();
    assert_eq!(
        states,
        vec![Running, Queued, Completed],
        "no agent may be touched"
    );
    assert!(!reg.has_pending_reports());
}

#[test]
fn cancel_turn_with_no_agents_has_no_agent_note() {
    let mut app = mkapp();
    let token = CancellationToken::new();
    cancel_turn(&mut app, Some(&token), None);
    assert_eq!(app.status_note.as_deref(), Some("cancelling…"));
    // And with nothing to cancel it does nothing at all.
    let mut app = mkapp();
    cancel_turn(&mut app, None, None);
    assert!(app.status_note.is_none() && !app.turn_was_cancelled);
    // One agent reads in the singular.
    use crate::agent_registry::AgentState::Running;
    let (_d, reg, _v) = agents_fixture(&[("alpha", Running)]);
    cancel_turn(&mut app, Some(&CancellationToken::new()), Some(&reg));
    assert!(app.status_note.unwrap().contains("1 agent still running"));
}

#[test]
fn dispatch_agents_clean_yields_clean_agents_action() {
    let got = dispatch_slash(SlashCmd::Agents, "clean --older 3".to_string());
    match got {
        KeyAction::CleanAgents(crate::archive::CleanMode::OlderThanDays(3)) => {}
        other => panic!("expected CleanAgents(OlderThanDays(3)), got {other:?}"),
    }
}

#[test]
fn dispatch_agents_bad_arg_yields_usage() {
    let got = dispatch_slash(SlashCmd::Agents, "bogus".to_string());
    match got {
        KeyAction::AgentsUsage(msg) => assert!(msg.contains("Usage: /agents")),
        other => panic!("expected AgentsUsage, got {other:?}"),
    }
}

#[test]
fn parse_sessions_args_accepts_the_documented_forms() {
    use SessionsClean::*;
    for (arg, want) in [
        ("", SessionsCmd::List),
        ("list", SessionsCmd::List),
        ("  list  ", SessionsCmd::List),
        ("clean", SessionsCmd::Clean(Policy)),
        (
            "clean --older-than 7d",
            SessionsCmd::Clean(OlderThanDays(7)),
        ),
        ("clean --older-than 7", SessionsCmd::Clean(OlderThanDays(7))),
        (
            "clean --older-than=14d",
            SessionsCmd::Clean(OlderThanDays(14)),
        ),
        (
            "clean --older-than 0d",
            SessionsCmd::Clean(OlderThanDays(0)),
        ),
        ("clean --all-but-active", SessionsCmd::Clean(AllButActive)),
    ] {
        assert_eq!(parse_sessions_args(arg), Ok(want), "{arg:?}");
    }
}

#[test]
fn parse_sessions_args_rejects_anything_else() {
    for arg in [
        "bogus",
        "list extra",
        "clean --older-than",
        "clean --older-than xd",
        "clean --older-than -3d",
        "clean --older-than 7w",
        "clean --keep 3",
        "clean --all-but-active --older-than 3d",
        "clean --older-than 3d --older-than 4d",
        "clean junk",
    ] {
        assert_eq!(
            parse_sessions_args(arg),
            Err(SESSIONS_USAGE.to_string()),
            "{arg:?}"
        );
    }
}

#[test]
fn dispatch_sessions_yields_list_clean_and_usage() {
    assert!(matches!(
        dispatch_slash(SlashCmd::Sessions, String::new()),
        KeyAction::ListSessions
    ));
    assert!(matches!(
        dispatch_slash(SlashCmd::Sessions, "clean --older-than 3d".into()),
        KeyAction::CleanSessions(SessionsClean::OlderThanDays(3))
    ));
    assert!(matches!(
        dispatch_slash(SlashCmd::Sessions, "clean".into()),
        KeyAction::CleanSessions(SessionsClean::Policy)
    ));
    match dispatch_slash(SlashCmd::Sessions, "nope".into()) {
        KeyAction::SessionsUsage(msg) => assert!(msg.contains("Usage: /sessions")),
        other => panic!("expected SessionsUsage, got {other:?}"),
    }
}

/// `/sessions` sits next to `/usage` and `/resume`: typing each
/// in full must run that command and not one of its neighbours.
#[test]
fn sessions_usage_and_resume_do_not_shadow_each_other() {
    assert!(slash_items().iter().any(|i| i.label == "/sessions"));
    let mut app = mkapp();
    assert!(known_command_names(&app).iter().any(|n| n == "sessions"));
    for (text, check) in [
        (
            "/sessions",
            (|a: &KeyAction| matches!(a, KeyAction::ListSessions)) as fn(&KeyAction) -> bool,
        ),
        ("/sessions list", |a| matches!(a, KeyAction::ListSessions)),
        ("/sessions clean --all-but-active", |a| {
            matches!(a, KeyAction::CleanSessions(SessionsClean::AllButActive))
        }),
        ("/usage", |a| matches!(a, KeyAction::ShowWorkerUsage)),
        ("/resume", |a| matches!(a, KeyAction::OpenResumePicker)),
    ] {
        app = mkapp();
        seed_input(&mut app, text);
        let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
        assert!(check(&got), "{text:?} dispatched {got:?}");
    }
}

/// `/model refresh [account]` replaces the old `/models refresh`; any
/// other argument is still a model id to swap to.
#[tokio::test]
async fn model_probe_applies_only_latest_success_while_idle() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = mkapp();
    let mut a = agent_with_id(dir.path(), "probe", HooksConfig::default());
    let original = std::fs::read_to_string(&a.session_path).unwrap();
    let endpoint = |model: &str| crate::account::ResolvedEndpoint {
        model: model.into(),
        account_id: "office".into(),
        base_url: "http://127.0.0.1:1".into(),
        api_key: "test-only".into(),
        api_kind: Some("openai".into()),
        provider: None,
        inline_think_tags: None,
        legacy_inline_key: false,
    };
    let ready = |model: &str, result| ModelProbe {
        endpoint: endpoint(model),
        task: tokio::spawn(async move { result }),
    };
    async fn wait(probe: &ModelProbe) {
        while !probe.task.is_finished() {
            tokio::task::yield_now().await;
        }
    }
    app.model_probe = Some(ready("stale", Ok(())));
    wait(app.model_probe.as_ref().unwrap()).await;
    app.model_probe = Some(ready("fails", Err("HTTP 404".into())));
    wait(app.model_probe.as_ref().unwrap()).await;
    assert_eq!(
        apply_ready_model_probe(&mut app, &mut a).await,
        Some(("office/fails".into(), Err("HTTP 404".into())))
    );
    assert_eq!(a.model, "m");
    assert_eq!(std::fs::read_to_string(&a.session_path).unwrap(), original);

    app.model_probe = Some(ready("new", Ok(())));
    wait(app.model_probe.as_ref().unwrap()).await;
    app.status = Status::Streaming;
    assert!(apply_ready_model_probe(&mut app, &mut a).await.is_none());
    assert_eq!(a.model, "m");
    app.status = Status::Idle;
    assert_eq!(
        apply_ready_model_probe(&mut app, &mut a).await,
        Some(("office/new".into(), Ok(())))
    );
    assert_eq!(a.model, "new");
    assert_eq!(app.model, "new");
    assert!(std::fs::read_to_string(&a.session_path)
        .unwrap()
        .contains("office/new"));

    app.model_probe = Some(ready("superseded-by-profile", Ok(())));
    swap_endpoint(&mut app, &mut a, &endpoint("profile"));
    assert!(apply_ready_model_probe(&mut app, &mut a).await.is_none());
    assert_eq!(a.model, "profile");
}

/// Replies "ok" and reports a fixed usage for every request.
struct UsageProvider(crate::event::Usage);

#[async_trait::async_trait]
impl crate::agent::loop_::Provider for UsageProvider {
    fn id(&self) -> &'static str {
        "usage"
    }
    async fn stream_turn(
        &self,
        _ctx: &crate::agent::context::Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<crate::event::Usage, String> {
        let _ = tx
            .send(AgentEvent::TextDelta {
                content_index: 0,
                text: "ok".into(),
            })
            .await;
        let _ = tx
            .send(AgentEvent::Done {
                finish_reason: crate::event::FinishReason::Stop,
                usage: self.0.clone(),
            })
            .await;
        Ok(self.0.clone())
    }
}

/// Switch the main endpoint the way /model and /profile do, run one
/// turn on it if given a usage, and refresh as the TUI does after a turn.
async fn segment_turn(
    app: &mut App,
    slot: &Arc<Mutex<Option<Agent>>>,
    ep: &crate::account::ResolvedEndpoint,
    usage: Option<crate::event::Usage>,
) {
    {
        let mut g = slot.lock().await;
        let a = g.as_mut().unwrap();
        swap_endpoint(app, a, ep);
        if let Some(usage) = usage {
            a.provider = Box::new(UsageProvider(usage));
            let (tx, mut rx) = mpsc::channel(64);
            let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
            a.run_turn("hi", &tx, None, None).await.unwrap();
            drop(tx);
            drain.await.unwrap();
        }
    }
    refresh_status(app, slot).await;
}

/// Footer cache hit and token counts cover only the current main
/// endpoint; `/usage` keeps every endpoint (repeats summed) and the
/// cumulative session usage is untouched.
#[tokio::test]
async fn footer_usage_follows_main_endpoint_and_usage_report_keeps_history() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = mkapp();
    let endpoint = |account: &str, model: &str| crate::account::ResolvedEndpoint {
        model: model.into(),
        account_id: account.into(),
        base_url: "http://127.0.0.1:1".into(),
        api_key: "test-only".into(),
        api_kind: Some("openai".into()),
        provider: None,
        inline_think_tags: None,
        legacy_inline_key: false,
    };
    let request = |input: u32, hits: Option<u64>| crate::event::Usage {
        input_tokens: input,
        output_tokens: 7,
        cache_read_tokens: hits.unwrap_or(0) as u32,
        cache_write_tokens: 0,
        cache_sample: hits.map(|hits| crate::event::CacheSample {
            hits,
            input: u64::from(input),
        }),
    };
    let slot = Arc::new(Mutex::new(Some(agent_with_id(
        dir.path(),
        "segments",
        HooksConfig::default(),
    ))));
    let footer = |app: &App| stats_footer(app, 200).to_string();
    refresh_status(&mut app, &slot).await;
    assert!(
        !footer(&app).contains("cache"),
        "no sample yet: {}",
        footer(&app)
    );

    segment_turn(
        &mut app,
        &slot,
        &endpoint("alpha", "model-a"),
        Some(request(100, Some(50))),
    )
    .await;
    assert!(footer(&app).contains("cache 50.0%"), "{}", footer(&app));
    assert!(footer(&app).contains("↑100"), "{}", footer(&app));

    segment_turn(&mut app, &slot, &endpoint("beta", "model-b"), None).await;
    let fresh = footer(&app);
    assert!(
        !fresh.contains("cache") && !fresh.contains('↑'),
        "fresh endpoint shows no old totals: {fresh}"
    );
    assert_eq!(
        app.usage.input_tokens, 100,
        "cumulative session usage is kept"
    );

    segment_turn(
        &mut app,
        &slot,
        &endpoint("beta", "model-b"),
        Some(request(40, Some(0))),
    )
    .await;
    assert!(
        footer(&app).contains("cache 0.0%"),
        "reported zero shows 0%: {}",
        footer(&app)
    );
    assert!(
        footer(&app).contains("↑40") && !footer(&app).contains("↑140"),
        "{}",
        footer(&app)
    );

    segment_turn(
        &mut app,
        &slot,
        &endpoint("alpha", "model-a"),
        Some(request(300, Some(30))),
    )
    .await;
    assert!(
        footer(&app).contains("cache 10.0%"),
        "only the new A segment: {}",
        footer(&app)
    );
    assert!(footer(&app).contains("↑300"), "{}", footer(&app));

    // A plain refresh (turn end, compaction, resume) keeps the segment.
    refresh_status(&mut app, &slot).await;
    assert!(footer(&app).contains("cache 10.0%"), "{}", footer(&app));

    let main = slot.lock().await.as_ref().unwrap().main_usage.by_endpoint();
    let report = line_texts(&main_usage_status_lines(&main, 120)).join("\n");
    assert!(report.starts_with("◆ Main model usage\n"), "{report}");
    // A: (50 + 30) / (100 + 300) = 20%, not the 30% mean of 50% and 10%.
    assert_eq!(report.matches("alpha/model-a").count(), 1, "{report}");
    assert!(
        report.contains("input 400 · output 14 · cache read 80 · cache write 0 · cache hit 20.0%"),
        "{report}"
    );
    assert!(report.contains("beta/model-b"), "{report}");
    assert!(
        report.contains("input 40 · output 7 · cache read 0 · cache write 0 · cache hit 0.0%"),
        "{report}"
    );

    let total = &app.usage;
    assert_eq!((total.input_tokens, total.output_tokens), (440, 21));
    let sample = total.cache_sample.unwrap();
    assert_eq!((sample.hits, sample.input), (80, 440));
    assert!(line_texts(&main_usage_status_lines(&[], 80))
        .join("\n")
        .contains("No main-model usage"));
}

#[test]
fn model_refresh_dispatches_refresh_not_swap() {
    assert!(matches!(
        dispatch_slash(SlashCmd::Model, "refresh".into()),
        KeyAction::RefreshModels(None)
    ));
    assert!(matches!(
        dispatch_slash(SlashCmd::Model, " refresh  work ".into()),
        KeyAction::RefreshModels(Some(ref id)) if id == "work"
    ));
    assert!(matches!(
        dispatch_slash(SlashCmd::Model, "".into()),
        KeyAction::OpenModelPicker
    ));
    assert!(matches!(
        dispatch_slash(SlashCmd::Model, "gpt-5".into()),
        KeyAction::SwapModel(ModelChoice::Raw(ref m)) if m == "gpt-5"
    ));
    assert!(!slash_items()
        .iter()
        .any(|i| i.label == "/models" || i.label == "/session"));
}

#[test]
fn agents_in_palette() {
    assert!(slash_items().iter().any(|i| i.label == "/agents"));
}

#[test]
fn mcp_is_in_the_palette_and_dispatches_to_show_mcp() {
    let item = slash_items()
        .into_iter()
        .find(|i| i.label == "/mcp")
        .expect("/mcp must be offered by the palette");
    assert_eq!(item.payload, SlashCmd::Mcp);
    assert!(!item.description.is_empty());
    assert!(matches!(
        dispatch_slash(SlashCmd::Mcp, String::new()),
        KeyAction::ShowMcp
    ));
    // A stray argument is ignored rather than becoming a usage error:
    // the command is read-only and takes none.
    assert!(matches!(
        dispatch_slash(SlashCmd::Mcp, "extra".to_string()),
        KeyAction::ShowMcp
    ));
}

#[test]
fn mcp_is_a_known_command_and_enter_runs_it_even_mid_stream() {
    let mut app = mkapp();
    assert!(known_command_names(&app).iter().any(|n| n == "mcp"));
    for status in [Status::Idle, Status::Streaming] {
        let mut app = mkapp();
        app.status = status.clone();
        seed_input(&mut app, "/mcp");
        let got = interpret_key(&mut app, KeyEvent::from(KeyCode::Enter));
        assert!(matches!(got, KeyAction::ShowMcp), "{status:?}: {got:?}");
    }
    // And Tab-completion offers it from a prefix.
    seed_input(&mut app, "/mc");
    let m = app.palette.as_ref().unwrap();
    let labels: Vec<_> = m.visible().iter().map(|i| i.label.clone()).collect();
    assert!(labels.iter().any(|l| l == "/mcp"), "{labels:?}");
}

fn mcp_plain(mcp: &crate::mcp::manager::McpManager, orchestrator: bool) -> String {
    mcp_report_lines(mcp, orchestrator, 0)
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn mcp_report_lines_renders_every_state_from_the_apps_manager() {
    use crate::mcp::config::SkippedServer;
    use crate::mcp::manager::McpManager;
    let none = McpManager::empty();
    let out = mcp_plain(&none, false);
    assert!(out.contains("No MCP servers configured"), "{out}");
    assert!(out.contains("mcp.json"), "{out}");

    let skipped = McpManager::empty().with_config_problems(
        vec![SkippedServer {
            name: "gw".into(),
            reason: "server \"gw\": WebSocket is not supported".into(),
        }],
        vec!["could not read (denied); no MCP servers configured (/x/mcp.json)".into()],
    );
    let out = mcp_plain(&skipped, true);
    assert!(out.contains("gw [skipped]"), "{out}");
    assert!(out.contains("WebSocket is not supported"), "{out}");
    assert!(out.contains("Orchestrator mode"), "{out}");
    assert!(out.contains("could not read (denied)"), "{out}");
}

/// Typing a command name in full must preselect that command.
#[test]
fn typing_a_command_name_preselects_it() {
    for cmd in [
        "/settings",
        "/skills",
        "/model",
        "/account",
        "/compact",
        "/name",
        "/export",
        "/agents",
        "/mcp",
        "/tools",
        "/sessions",
        "/resume",
    ] {
        let mut app = mkapp();
        seed_input(&mut app, cmd);
        let sel = app.palette.as_ref().unwrap().selected().unwrap();
        assert_eq!(
            sel.label, cmd,
            "typing {cmd:?} preselected {:?} instead",
            sel.label
        );
    }
}

// ── Phase 5 Plan 3: agents strip wiring ─────────────────────────

/// Fabricate an `AgentEntry` backed by a real tempdir with a
/// `brief.md` (and optional `report.md`), so `AgentsView::refresh`'s
/// IO path has something real to read — never touches the global
/// registry (05-03-PLAN.md: "do not touch the global registry in
/// tests").
fn fabricate_agent(
    id: &str,
    state: crate::agent_registry::AgentState,
    label: &str,
) -> (tempfile::TempDir, crate::agent_registry::AgentEntry) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("brief.md"),
        format!("---\nlabel: {label}\nrole: worker\n---\ndo the thing\n"),
    )
    .unwrap();
    let entry = crate::agent_registry::AgentEntry {
        route: Default::default(),
        id: id.to_string(),
        pid: None,
        transcript_start: None,
        state,
        started: std::time::Instant::now(),
        finished: None,
        dir: dir.path().to_path_buf(),
    };
    (dir, entry)
}

#[test]
fn agents_strip_hidden_when_empty() {
    // The dock's footer carries the active profile, which comes from
    // the machine's persisted selection when no scratch home is set:
    // two Apps built a moment apart would render different rows on a
    // developer box with a profile switched on. Pin a scratch home so
    // the comparison is about the strip, not about `~/.nanopi/profile`.
    let _home = crate::TempNanopiHome::new();
    let app = mkapp();
    assert!(app.agents_view.is_empty());
    let rows_before = render_input_rows(&app);

    // A second App with an untouched (empty) AgentsView must render
    // byte-identical dock input rows to the pre-change layout.
    let app2 = mkapp();
    let rows_after = render_input_rows(&app2);
    assert_eq!(rows_before, rows_after);

    // And the strip itself must occupy zero rows.
    let area = Rect::new(0, 0, 80, 24);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    // No "● agents" strip row anywhere in the buffer.
    let mut found = false;
    for y in 0..area.height {
        let row: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
        if row.contains("● agents") {
            found = true;
        }
    }
    assert!(
        !found,
        "strip header must not render when the view is empty"
    );
}

#[test]
fn agents_strip_shows_entries() {
    let mut app = mkapp();
    let (_d1, e1) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
    let (_d2, e2) = fabricate_agent("a2", crate::agent_registry::AgentState::Queued, "bravo");
    app.agents_view
        .refresh(&[e1, e2], std::time::Instant::now());

    let area = Rect::new(0, 0, 80, 24);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let rows: Vec<String> = (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();
    let all = rows.join("\n");
    assert!(all.contains("● agents"), "{all}");
    assert!(all.contains("● agents  2 working"), "{all}");
    assert!(all.contains(" alpha"), "{all}");
    assert!(
        all.contains("◌ a2 · 0s  bravo"),
        "queued agents get the dim pulse; unnamed ones show their id: {all}"
    );
    assert!(all.contains("a1 · 0s  alpha"), "{all}");
    // The strip sits under the footer: `● agents` comes after the input
    // box and the last dock row is an agent row.
    let main_idx = rows.iter().position(|r| r.contains("● agents")).unwrap();
    let input_idx = rows.iter().position(|r| r.starts_with("> ")).unwrap();
    assert!(
        main_idx > input_idx + 2,
        "strip must be below the footer: {rows:#?}"
    );
    assert!(rows.last().unwrap().contains("bravo"), "{rows:#?}");
}

#[test]
fn strip_shrinks_input_budget() {
    let mut app = mkapp();
    let mut dirs = Vec::new();
    let mut entries = Vec::new();
    for (id, label) in [("a1", "one"), ("a2", "two"), ("a3", "three")] {
        let (d, e) = fabricate_agent(id, crate::agent_registry::AgentState::Running, label);
        dirs.push(d);
        entries.push(e);
    }
    app.agents_view.refresh(&entries, std::time::Instant::now());
    app.input.insert_str("a\nb\nc\nd\ne\nf");

    let rows = render_input_rows(&app);
    // 3 agents -> strip_h = 1 (header) + 3 rows = 4; input budget is
    // max(1, MAX_INPUT_LINES - 4) = max(1, 1) = 1 content line, plus
    // top/bottom border rows that `render_input_rows` filters out
    // (it only keeps the `>`-prefixed row and any non-blank rows
    // after it).
    assert!(
        rows.len() <= 2,
        "expected a shrunk input box (<=2 visible rows), got {}: {rows:#?}",
        rows.len()
    );
}

#[test]
fn overlay_wins_over_strip() {
    let mut app = mkapp();
    let (_d, e) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
    app.agents_view.refresh(&[e], std::time::Instant::now());
    seed_input(&mut app, "/");
    assert!(app.palette.is_some(), "sanity: palette should be open");

    let area = Rect::new(0, 0, 80, 24);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let rows: Vec<String> = (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();
    let all = rows.join("\n");
    // Palette renders (its own content, e.g. a slash command label).
    assert!(all.contains('/'), "palette should still render: {all}");
    // The strip must not show its full agent rows while the overlay
    // is open — at most the "● agents" line may appear.
    let header_count = rows.iter().filter(|r| r.contains("● agents")).count();
    assert!(header_count <= 1, "{all}");
}

#[test]
fn strip_render_deterministic_across_ticks() {
    let mut app = mkapp();
    let (_d, e) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
    app.agents_view.refresh(&[e], std::time::Instant::now());

    // The spinner and the comet bar animate from the frame time, so pin
    // it: two draws of the same state at the same instant must match
    // (two `Instant::now()` reads could straddle a 30 ms comet step).
    let now = std::time::Instant::now();
    let area = Rect::new(0, 0, 80, 24);
    let mut buf1 = Buffer::empty(area);
    draw_dock_at(&mut buf1, area, &app, now);
    let mut buf2 = Buffer::empty(area);
    draw_dock_at(&mut buf2, area, &app, now);
    assert_eq!(buf1, buf2);
}

#[test]
fn strip_short_terminal_shows_available_identities() {
    let mut app = mkapp();
    app.term_rows = 12;
    let mut dirs = Vec::new();
    let mut entries = Vec::new();
    for (id, label) in [("a1", "one"), ("a2", "two")] {
        let (d, e) = fabricate_agent(id, crate::agent_registry::AgentState::Running, label);
        dirs.push(d);
        entries.push(e);
    }
    app.agents_view.refresh(&entries, std::time::Instant::now());

    let area = Rect::new(0, 0, 80, 24);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let rows: Vec<String> = (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();
    let header_rows: Vec<&String> = rows.iter().filter(|r| r.contains("● agents")).collect();
    assert_eq!(header_rows.len(), 1, "exactly one strip row: {rows:#?}");
    assert!(rows.iter().any(|r| r.contains("a1")), "{rows:#?}");
    assert!(rows.iter().any(|r| r.contains("a2")), "{rows:#?}");
    assert!(rows.iter().any(|r| r.starts_with("> ")), "{rows:#?}");
}

// ── Task 2: Ctrl+G toggle / Esc collapse / display-only ─────────

#[test]
fn ctrl_g_toggles_strip() {
    let mut app = mkapp();
    let (_d, e) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
    app.agents_view.refresh(&[e], std::time::Instant::now());
    seed_input(&mut app, "hello"); // non-empty input must survive untouched.

    let action = interpret_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
    );
    assert!(matches!(action, KeyAction::ToggleAgentsStrip), "{action:?}");
    assert_eq!(
        app.input.as_string(),
        "hello",
        "Ctrl+G must not touch the input buffer"
    );

    assert!(!app.agents_strip_expanded);
    apply_toggle_for_test(&mut app);
    assert!(app.agents_strip_expanded);
    apply_toggle_for_test(&mut app);
    assert!(!app.agents_strip_expanded);
}

/// Mirrors `handle_action(KeyAction::ToggleAgentsStrip, ...)`'s flag
/// flip without requiring a live `Term` (that path also inserts
/// scrollback lines, exercised separately via `agents_detail_block`).
fn apply_toggle_for_test(app: &mut App) {
    if !app.agents_view.is_empty() {
        app.agents_strip_expanded = !app.agents_strip_expanded;
    }
}

#[test]
fn strip_expanded_resets_when_agents_view_becomes_empty() {
    // WR-02 regression: expanding the strip, then letting all agents
    // age out of the view, must clear the expand flag so the strip
    // starts collapsed the next time any agent appears.
    let mut app = mkapp();
    app.agents_strip_expanded = true;
    reset_strip_expanded_on_became_empty(&mut app, true);
    assert!(
        !app.agents_strip_expanded,
        "became_empty=true must clear the expand flag"
    );

    // Sanity: when the view did NOT become empty, the flag is untouched.
    let mut app2 = mkapp();
    app2.agents_strip_expanded = true;
    reset_strip_expanded_on_became_empty(&mut app2, false);
    assert!(
        app2.agents_strip_expanded,
        "became_empty=false must not touch the expand flag"
    );
}

#[test]
fn ctrl_g_without_agents_is_noop() {
    let mut app = mkapp();
    assert!(app.agents_view.is_empty());
    let action = interpret_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
    );
    assert!(matches!(action, KeyAction::ToggleAgentsStrip));
    apply_toggle_for_test(&mut app);
    assert!(!app.agents_strip_expanded, "no agents -> toggle is a no-op");
}

#[test]
fn esc_collapses_strip() {
    let mut app = mkapp();
    let (_d, e) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
    app.agents_view.refresh(&[e], std::time::Instant::now());
    app.agents_strip_expanded = true;

    // Idle: Esc collapses instead of arming the double-Esc timer.
    let action = interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(action, KeyAction::CollapseAgentsStrip),
        "{action:?}"
    );
    assert!(
        app.last_esc_at.is_none(),
        "collapse must not arm the double-Esc timer"
    );

    // Turn running: Esc keeps its existing cancel behavior.
    let mut app2 = mkapp();
    let (_d2, e2) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
    app2.agents_view.refresh(&[e2], std::time::Instant::now());
    app2.agents_strip_expanded = true;
    app2.status = Status::Streaming;
    app2.turn_started_at = Some(std::time::Instant::now());
    let action2 = interpret_key(&mut app2, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(action2, KeyAction::CancelTurn), "{action2:?}");
}

#[test]
fn expanded_strip_shows_detail() {
    let mut app = mkapp();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("brief.md"),
        "---\nlabel: alpha\nrole: worker\n---\ndo the thing\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("report.md"),
        "---\nturns: 3\ntokens: 120\nworktree: /tmp/wt\nbranch: agent/a1\n---\ndone\n",
    )
    .unwrap();
    let entry = crate::agent_registry::AgentEntry {
        route: Default::default(),
        id: "a1".into(),
        pid: None,
        transcript_start: None,
        state: crate::agent_registry::AgentState::Running,
        started: std::time::Instant::now(),
        finished: None,
        dir: dir.path().to_path_buf(),
    };
    app.agents_view.refresh(&[entry], std::time::Instant::now());

    let lines = agents_detail_block(&app, 80);
    let all = lines.join("\n");
    assert!(all.contains("turns"), "{all}");
    assert!(all.contains("worktree"), "{all}");
    assert!(all.contains("report.md"), "{all}");
}

/// UI-03/T-05-06: feeding every ordinary key plus the strip's own
/// toggle/collapse keys at a REAL `AgentRegistry` with a reserved
/// (queued) entry must never change that entry's state or call
/// stop — the strip is read-only.
#[test]
fn strip_is_display_only_no_mutation() {
    let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
    let agents_root = tempfile::tempdir().unwrap();
    // Reserve a live entry the same way a dispatch would.
    let (id, dir) = reg.reserve(agents_root.path()).expect("reserve");
    std::fs::write(dir.join("brief.md"), "---\nlabel: alpha\n---\n").unwrap();

    let mut app = mkapp();
    app.agents_view
        .refresh(&reg.snapshot(), std::time::Instant::now());
    app.agents_strip_expanded = false;

    for key in [
        KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
    ] {
        let _ = interpret_key(&mut app, key);
    }

    let snap = reg.snapshot();
    let entry = snap
        .iter()
        .find(|e| e.id == id)
        .expect("entry still present");
    assert_eq!(
        entry.state,
        crate::agent_registry::AgentState::Queued,
        "no strip key may change agent state"
    );
}

// ─────── profiles ───────

#[test]
fn profile_editor_overlay_owns_the_dock_and_every_key() {
    use crate::mode::profile_editor::{tests as pe, EditorEvent};
    let mut app = mkapp();
    app.term_rows = 40;
    app.profile_editor = Some(pe::editor());
    // No slash palette, no text answer: the overlay takes the keys.
    assert!(matches!(
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)
        ),
        KeyAction::Nothing
    ));
    sync_palette(&mut app);
    assert!(app.palette.is_none() && app.input.as_string().is_empty());
    assert!(
        wanted_dock_height(&app) > DOCK_HEIGHT,
        "the overlay grows the dock"
    );
    // Enter opens the orchestrator picker; typing filters it.
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        KeyAction::Nothing
    ));
    assert!(matches!(
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE)
        ),
        KeyAction::Nothing
    ));
    let area = Rect::new(0, 0, 100, 20);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let text: String = (0..20)
        .map(|y| {
            (0..100)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
                + "\n"
        })
        .collect();
    assert!(
        text.contains("Edit profile") && text.contains("Filter: g"),
        "{text}"
    );
    // Esc clears the filter, then goes back home; a clean Esc cancels.
    for _ in 0..2 {
        assert!(matches!(
            interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            KeyAction::Nothing
        ));
    }
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        KeyAction::ProfileEditor(EditorEvent::Cancel)
    ));
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(matches!(
        interpret_key(&mut app, ctrl_c),
        KeyAction::ProfileEditor(EditorEvent::Cancel)
    ));
}

#[test]
fn profile_slash_parses_subcommands() {
    for (arg, want) in [
        ("", ProfileCmd::List),
        ("list", ProfileCmd::List),
        (
            "create work",
            ProfileCmd::Create {
                name: "work".into(),
                copy: false,
            },
        ),
        (
            "create work --copy",
            ProfileCmd::Create {
                name: "work".into(),
                copy: true,
            },
        ),
        (
            "copy_as_new work local",
            ProfileCmd::CopyAsNew {
                source: "work".into(),
                name: "local".into(),
            },
        ),
        (
            "rename work office",
            ProfileCmd::Rename {
                old: "work".into(),
                new: "office".into(),
            },
        ),
        (
            "mv work office",
            ProfileCmd::Rename {
                old: "work".into(),
                new: "office".into(),
            },
        ),
        ("edit", ProfileCmd::Edit(None)),
        ("use", ProfileCmd::Use(None)),
        ("use work", ProfileCmd::Use(Some("work".into()))),
        ("show", ProfileCmd::Show),
        (
            "delete work",
            ProfileCmd::Delete {
                name: "work".into(),
                confirmed: false,
            },
        ),
        (
            "delete work --yes",
            ProfileCmd::Delete {
                name: "work".into(),
                confirmed: true,
            },
        ),
        (
            "rm work --yes",
            ProfileCmd::Delete {
                name: "work".into(),
                confirmed: true,
            },
        ),
    ] {
        match dispatch_slash(SlashCmd::Profile, arg.to_string()) {
            KeyAction::Profile(cmd) => assert_eq!(cmd, want, "{arg:?}"),
            other => panic!("{arg:?}: got {other:?}"),
        }
    }
    for bad in [
        "rename work",
        "rename work office extra",
        "mv work ../office",
        "mv ../work office",
        "switch local",
        "show now",
        "copy_as_new work",
        "copy_as_new work ../local",
        "create",
        "use a b",
        "bogus x",
        "use ../etc",
        "delete ../work --yes",
        "delete work --force",
    ] {
        assert!(
            matches!(
                dispatch_slash(SlashCmd::Profile, bad.to_string()),
                KeyAction::ProfileUsage(_)
            ),
            "{bad:?} must be a usage error"
        );
    }
}

/// While the wizard runs, Enter answers it (never chats) and Esc /
/// Ctrl-C cancel it (Ctrl-C must not quit nanopi).
#[test]
fn profile_wizard_owns_enter_esc_and_ctrl_c() {
    let mut app = mkapp();
    let (flow, _) = crate::wizard::Flow::start(Default::default());
    let target = crate::wizard::WizardTarget::in_dir(std::path::Path::new("/nonexistent"));
    app.profile_wizard = Some(ProfileWizard {
        name: "w".into(),
        flow,
        target,
        account_home: None,
        prompt: String::new(),
    });

    for c in "2".chars() {
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
        );
    }
    match interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
        KeyAction::ProfileWizardInput(t) => assert_eq!(t, "2"),
        other => panic!("Enter must answer the wizard, got {other:?}"),
    }
    // An empty line accepts the [default] — it must still be sent.
    match interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
        KeyAction::ProfileWizardInput(t) => assert_eq!(t, ""),
        other => panic!("empty Enter must answer the wizard, got {other:?}"),
    }
    // Answers (the API key among them) never enter the input history.
    for c in "sk-secret".chars() {
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
        );
    }
    interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    interpret_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert!(
        !app.input.as_string().contains("sk-secret"),
        "key leaked into history"
    );
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        KeyAction::ProfileWizardCancel
    ));
    assert!(matches!(
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
        ),
        KeyAction::ProfileWizardCancel
    ));
}

#[test]
fn a_limit_ended_turn_is_announced() {
    assert_eq!(turn_limit_notice(None, 50), None);
    assert!(turn_limit_notice(Some("max_turns"), 50)
        .unwrap()
        .contains("after 50 model rounds"));
    assert!(turn_limit_notice(Some("token_budget"), 50)
        .unwrap()
        .contains("token budget"));
}

#[test]
fn account_status_distinguishes_cache_and_protocol_and_redacts_secrets_at_narrow_widths() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join(crate::account::FILE_NAME),
        r#"[accounts.office]
base_url = "http://localhost:8642/private-path?token=private-query#private-fragment"
key = "fake-local-secret"
vendor = "fallback"
api_kind = "anthropic"
"#,
    )
    .unwrap();
    let store = crate::account::AccountStore::load_in(home.path()).unwrap();
    let account = &store.accounts()["office"];
    crate::discovery::seed_cache(home.path(), "office", account, &["gpt-5.4", "tts-1"]);
    crate::provider::health::observe(
        home.path(),
        "office",
        "gpt-5.4",
        crate::provider::health::now(),
        Some(crate::provider::ErrorKind::RateLimit),
    )
    .unwrap();
    let statuses =
        crate::account_ui::account_statuses(home.path(), &store, None, Some("office")).unwrap();
    for width in [24, 80] {
        let lines = account_status_lines(&statuses, width);
        let report = line_texts(&lines).join("\n");
        for text in [
            "office (active)",
            "http://localhost:8642",
            "Generic gateway (fallback adapter)",
            "Anthropic Messages (configured)",
            "local inline key",
            "1 chat / 2 total",
            "Fresh cache",
            "UTC",
            "gpt-5.4: model temporarily unavailable: rate limited",
            "health is from recent real requests",
        ] {
            assert!(report.contains(text), "missing {text:?}: {report}");
        }
        for secret in [
            "fake-local-secret",
            "private-path",
            "private-query",
            "private-fragment",
        ] {
            assert!(!report.contains(secret));
        }
        for line in &lines {
            assert!(wrap_scrollback(line, width, Style::default())
                .iter()
                .all(|row| row.iter().map(|(_, w)| w).sum::<usize>() <= width));
        }
    }
    assert!(
        crate::account_ui::account_statuses(home.path(), &store, Some("missing"), None).is_err()
    );
    assert!(line_texts(&account_status_lines(&[], 80))
        .join("\n")
        .contains("No accounts configured"));
    let cli = crate::account_ui::account_show_lines(home.path(), &store, "office")
        .unwrap()
        .join("\n");
    assert!(
        cli.contains("Fresh cache")
            && !cli.contains("fake-local-secret")
            && !cli.contains("private-query")
    );
    let replacement = r#"[accounts.office]
base_url = "http://localhost:8642/private-path?token=private-query#private-fragment"
key = "fake-local-secret"
vendor = "fallback"
api_kind = "anthropic"
discovery_ttl_hours = 0
"#;
    std::fs::write(home.path().join(crate::account::FILE_NAME), replacement).unwrap();
    let store = crate::account::AccountStore::load_in(home.path()).unwrap();
    let statuses =
        crate::account_ui::account_statuses(home.path(), &store, Some("office"), None).unwrap();
    assert!(statuses[0].discovery.contains("Stale cache"));
}

#[test]
fn account_form_navigation_validation_and_safe_display() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join(crate::account::FILE_NAME);
    let original = "[accounts.office]\nbase_url='https://office.example.invalid/private?token=secret'\nkey_env='OLD_SECRET_LOCATOR'\n";
    std::fs::write(&file, original).unwrap();
    let editor = crate::wizard::AccountEditor::open(home.path(), "office").unwrap();
    let mut app = mkapp();
    app.account_editor = Some(AccountForm {
        editor,
        focus: 0,
        editing: false,
        confirm: false,
        error: None,
    });
    let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
    interpret_key(&mut app, key(KeyCode::Down));
    assert_eq!(app.account_editor.as_ref().unwrap().focus, 1);
    interpret_key(&mut app, key(KeyCode::Enter));
    let form = app.account_editor.as_mut().unwrap();
    form.editor.answer("anthropic").unwrap();
    form.editing = false;
    form.editor.form_confirm().unwrap();
    let area = Rect::new(0, 0, 100, 16);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let text: String = (0..area.height)
        .flat_map(|y| (0..area.width).map(move |x| (x, y)))
        .map(|(x, y)| buf[(x, y)].symbol())
        .collect();
    assert!(text.contains("anthropic") && text.contains("changed"));
    assert!(
        !text.contains("private")
            && !text.contains("secret")
            && !text.contains("OLD_SECRET_LOCATOR")
    );
    assert_eq!(std::fs::read_to_string(file).unwrap(), original);
}

#[test]
fn account_editor_masks_input_and_owns_escape() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join(crate::account::FILE_NAME),
        "[accounts.office]\nbase_url='https://office.example.invalid'\nkey_env='OFFICE_DUMMY'\n",
    )
    .unwrap();
    let mut editor = crate::wizard::AccountEditor::open(home.path(), "office").unwrap();
    for answer in ["", "", "", "file"] {
        editor.answer(answer).unwrap();
    }
    let mut app = mkapp();
    app.account_editor = Some(AccountForm {
        editor,
        focus: 3,
        editing: true,
        confirm: false,
        error: None,
    });
    app.input.insert_str("/fake-editor-secret");
    sync_palette(&mut app);
    assert!(app.palette.is_none());
    let area = Rect::new(0, 0, 80, 24);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let rows: String = (0..area.height)
        .flat_map(|y| (0..area.width).map(move |x| (x, y)))
        .map(|(x, y)| buf[(x, y)].symbol())
        .collect();
    assert!(rows.contains("••••") && !rows.contains("fake-editor-secret"));
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        KeyAction::ProfileWizardCancel
    ));
    assert!(app.input.is_empty());
}

#[test]
fn backup_prompt_masks_password_and_owns_escape() {
    let home = tempfile::tempdir().unwrap();
    let words: Vec<String> = ["export"].iter().map(|s| s.to_string()).collect();
    let request = crate::backup::cli::parse_words(&words, home.path()).unwrap();
    let mut app = mkapp();
    app.backup_prompt = Some(crate::backup::cli::Prompt::new(home.path(), request));
    app.input.insert_str("/synthetic-backup-password");
    sync_palette(&mut app);
    assert!(app.palette.is_none());
    let area = Rect::new(0, 0, 80, 24);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let rows: String = (0..area.height)
        .flat_map(|y| (0..area.width).map(move |x| (x, y)))
        .map(|(x, y)| buf[(x, y)].symbol())
        .collect();
    assert!(rows.contains("••••") && !rows.contains("synthetic-backup-password"));
    // Enter hands the line to the modal and keeps it out of history.
    assert!(
        matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        KeyAction::ProfileWizardInput(s) if s == "/synthetic-backup-password")
    );
    assert!(app.input.is_empty());
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        KeyAction::ProfileWizardCancel
    ));
}

#[test]
fn backup_import_review_owns_the_dock_and_every_key() {
    use crate::mode::backup_import::{tests as bi, ImportEvent};
    let f = bi::fixture();
    let (prompt, view) = bi::open(&f);
    let mut app = mkapp();
    app.term_rows = 40;
    app.backup_import = Some(BackupImport {
        view,
        prompt: Some(prompt),
    });
    // The dock grows for the overlay and nothing else draws in it.
    let h = wanted_dock_height(&app);
    assert!(h > DOCK_HEIGHT && h <= 38, "{h}");
    let area = Rect::new(0, 0, 90, h);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let rows: String = (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
                + "\n"
        })
        .collect();
    assert!(
        rows.contains("Backup import")
            && rows.contains("Profiles & accounts")
            && rows.contains("Esc cancel"),
        "{rows}"
    );
    // Typed characters never reach the input line or the palette.
    assert!(matches!(
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)
        ),
        KeyAction::Nothing
    ));
    sync_palette(&mut app);
    assert!(app.input.is_empty() && app.palette.is_none());
    // Navigation is handled in place; the plan screen's first Enter is Back.
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
        KeyAction::Nothing
    ));
    assert!(matches!(
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE)
        ),
        KeyAction::Nothing
    ));
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        KeyAction::Nothing
    ));
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        KeyAction::BackupImport(ImportEvent::Cancel)
    ));
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(matches!(
        interpret_key(&mut app, ctrl_c),
        KeyAction::BackupImport(ImportEvent::Cancel)
    ));
    assert!(
        !f.dst.path().join("skills/beta").exists(),
        "nothing written"
    );
}

#[test]
fn account_wizard_masks_secret_in_live_dock_and_owns_slash_input() {
    let mut app = mkapp();
    let (mut flow, _) = crate::wizard::Flow::start(Default::default());
    flow.answer("1");
    flow.answer("");
    assert!(flow.asking_secret());
    app.profile_wizard = Some(ProfileWizard {
        name: "w".into(),
        flow,
        target: crate::wizard::WizardTarget::in_dir(std::path::Path::new("/nonexistent")),
        account_home: Some(PathBuf::from("/nonexistent")),
        prompt: "api key: ".into(),
    });
    app.status_note = Some("api key: ".into());
    app.input.insert_str("/dummy-wizard-secret");
    sync_palette(&mut app);
    assert!(app.palette.is_none());
    let area = Rect::new(0, 0, 80, 24);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let rows: String = (0..area.height)
        .flat_map(|y| (0..area.width).map(move |x| (x, y)))
        .map(|(x, y)| buf[(x, y)].symbol())
        .collect();
    assert!(rows.contains("api key:"));
    assert!(rows.contains("••••"));
    assert!(!rows.contains("dummy-wizard-secret"));
    assert!(
        matches!(interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        KeyAction::ProfileWizardInput(s) if s == "/dummy-wizard-secret")
    );
    assert!(app.input.is_empty());
}

#[test]
fn account_wizard_status_note_shows_new_until_the_id_is_chosen() {
    let (mut flow, _) = crate::wizard::Flow::start_account(vec![]);
    let mut w = ProfileWizard {
        name: String::new(),
        flow: flow.clone(),
        target: crate::wizard::WizardTarget::in_dir(std::path::Path::new("/nonexistent")),
        account_home: Some(PathBuf::from("/nonexistent")),
        prompt: String::new(),
    };
    assert_eq!(
        wizard_status_note(&w, "Choice [1]: "),
        "account (new): Choice [1]:  (Esc cancels)"
    );
    flow.answer("2");
    flow.answer("");
    w.flow = flow;
    assert_eq!(
        wizard_status_note(&w, "model [deepseek-chat]: "),
        "account deepseek: model [deepseek-chat]:  (Esc cancels)"
    );
    w.account_home = None;
    w.name = "work".into();
    let (flow, _) = crate::wizard::Flow::start(Default::default());
    w.flow = flow;
    assert_eq!(
        wizard_status_note(&w, "model: "),
        "profile work: model:  (Esc cancels)"
    );
}

#[test]
fn wizard_masks_only_the_key() {
    assert_eq!(wizard_echo("model: ", "gpt", false), "model: gpt");
    assert_eq!(
        wizard_echo("api key: ", "sk-secret", true),
        "api key: •••• (9 chars)"
    );
    assert!(!wizard_echo("api key: ", "sk-secret", true).contains("secret"));
}

#[test]
fn profile_list_shows_saved_settings_and_continues_after_an_error() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let broken = crate::profile::create_in(h, "broken", None).unwrap();
    std::fs::write(broken, "api_key = \"do-not-print\"\n[broken").unwrap();
    let work = crate::profile::create_in(h, "work", None).unwrap();
    std::fs::write(
        &work,
        r#"
[orchestrator]
model = "office/lead"
preference = "auto"
[workers]
pool = ["office/worker", "other/*"]
"#,
    )
    .unwrap();
    let lines = profile_list_lines(h, "work", 120);
    let text = line_texts(&lines);
    assert!(text.contains(&"  default".into()));
    assert!(text.contains(&"  work (active)".into()));
    assert!(!text.join("\n").contains("do-not-print"));
    assert!(!text
        .iter()
        .any(|line| line.trim_start().starts_with("Account:")));
    for (label, value) in [
        ("Config", work.to_str().unwrap()),
        ("Orchestrator", "office/lead"),
        ("Workers", "office/worker, other/*"),
        ("Preference", "Auto"),
        ("Error", "could not load config"),
    ] {
        assert!(
            text.iter()
                .any(|line| line.starts_with(&format!("    {label}:")) && line.contains(value)),
            "{text:?}"
        );
    }
    assert_eq!(
        text.iter()
            .filter(|l| l.contains("inherits orchestrator"))
            .count(),
        1
    );
    assert!(text.iter().any(|l| l.contains("default (fixed routing)")));
    assert!(text.iter().any(|l| l.contains("/profile edit [name]")));
    assert!(text.iter().any(|l| l.trim() == "/profile delete <name>"));
}

#[test]
fn profile_delete_confirmation_owns_keys_and_defaults_to_cancel() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let config = crate::profile::create_in(h, "office", None).unwrap();
    let mut app = mkapp();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

    for cancel in [KeyCode::Enter, KeyCode::Esc] {
        seed_input(&mut app, "/profile rm office");
        let KeyAction::Profile(ProfileCmd::Delete { name, confirmed }) =
            interpret_key(&mut app, key(KeyCode::Enter))
        else {
            panic!("expected delete command")
        };
        assert!(!confirmed);
        assert!(!request_profile_delete(&mut app, h, "default", &name, confirmed).unwrap());
        assert!(app.input.is_empty());
        assert!(app.palette.is_none() && app.palette_arg_prefix.is_none());

        let area = Rect::new(0, 0, 80, DOCK_HEIGHT);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        let text: String = buf.content().iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("Delete `office`?"));
        assert!(text.contains("Profile files are removed. Shared accounts are unaffected."));
        assert!(text.contains("→ Cancel"));

        for ignored in [KeyCode::Char('/'), KeyCode::Char('y'), KeyCode::Tab] {
            assert!(matches!(
                interpret_key(&mut app, key(ignored)),
                KeyAction::Nothing
            ));
        }
        if cancel == KeyCode::Esc {
            // Esc cancels even after selecting Delete.
            interpret_key(&mut app, key(KeyCode::Down));
            assert_eq!(app.profile_delete.as_ref().unwrap().menu.cursor(), 1);
        }
        assert!(matches!(
            interpret_key(&mut app, key(cancel)),
            KeyAction::Nothing
        ));
        assert!(app.profile_delete.is_none());
        assert!(app.input.is_empty() && app.palette.is_none() && app.palette_arg_prefix.is_none());
        assert!(config.is_file());
    }
}

#[test]
fn profile_delete_requires_selection_and_rechecks_at_confirmation() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let config = crate::profile::create_in(h, "office", None).unwrap();
    let accounts = h.join("accounts.toml");
    std::fs::write(&accounts, "shared").unwrap();
    let mut app = mkapp();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

    // Confirm once with the profile now active, then again while inactive.
    for active_at_confirm in ["office", "default"] {
        assert!(!request_profile_delete(&mut app, h, "default", "office", false).unwrap());
        assert!(matches!(
            interpret_key(&mut app, key(KeyCode::Down)),
            KeyAction::Nothing
        ));
        assert!(config.is_file(), "selection alone must not delete");
        let KeyAction::Profile(ProfileCmd::Delete { name, confirmed }) =
            interpret_key(&mut app, key(KeyCode::Enter))
        else {
            panic!("expected confirmed delete")
        };
        assert!(confirmed);
        assert_eq!(name, "office");
        assert!(app.profile_delete.is_none());
        let outcome = request_profile_delete(&mut app, h, active_at_confirm, &name, confirmed);
        if active_at_confirm == "office" {
            assert!(outcome.unwrap_err().contains("switch first"));
            assert!(config.is_file());
        } else {
            assert!(outcome.unwrap());
            assert!(!config.parent().unwrap().exists());
        }
    }
    assert_eq!(std::fs::read_to_string(accounts).unwrap(), "shared");
}

#[test]
fn profile_delete_refuses_protected_and_missing_targets_before_opening() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let work = crate::profile::create_in(h, "work", None).unwrap();
    let mut app = mkapp();
    let check_refusal = |app: &mut App, name, reason: &str| {
        for confirmed in [false, true] {
            let error = request_profile_delete(app, h, "work", name, confirmed).unwrap_err();
            assert!(error.contains(reason), "{error}");
            assert!(app.profile_delete.is_none());
        }
    };
    check_refusal(&mut app, "default", "default");
    check_refusal(&mut app, "work", "switch first");
    check_refusal(&mut app, "../work", "invalid profile name");
    check_refusal(&mut app, "missing", "no profile `missing`");
    #[cfg(unix)]
    {
        let link = crate::profile::dir_in(h, "linked");
        std::os::unix::fs::symlink(work.parent().unwrap(), &link).unwrap();
        check_refusal(&mut app, "linked", "symlink");
        assert!(link.is_symlink());
    }
    assert!(work.is_file());
    assert!(!crate::profile::dir_in(h, "missing").exists());
}

#[test]
fn profile_rename_only_requires_idle_for_the_active_profile() {
    let home = crate::TempNanopiHome::new();
    let h = home.path();
    let work = crate::profile::create_in(h, "work", None).unwrap();
    crate::profile::create_in(h, "local", None).unwrap();
    crate::profile::switch("work").unwrap();
    let mut app = mkapp();
    app.account_id = "@work".into();
    let mut a = agent_with_id(h, "profile-rename", HooksConfig::default());
    let model = a.model.clone();
    a.main_usage.select("@work", &model);
    a.main_usage.record(&crate::event::Usage {
        input_tokens: 120,
        ..Default::default()
    });
    app.status = Status::Streaming;
    assert!(
        request_profile_rename(&mut app, Some(&mut a), h, "work", "office", 0)
            .unwrap_err()
            .contains("turn")
    );
    assert!(!request_profile_rename(&mut app, None, h, "local", "staging", 1).unwrap());
    assert_eq!(crate::profile::current(), "work");
    app.status = Status::Idle;
    assert!(
        request_profile_rename(&mut app, None, h, "work", "office", 0)
            .unwrap_err()
            .contains("turn")
    );
    let reg = crate::agent_registry::AgentRegistry::new(&crate::config::AgentConfig::default());
    let (worker, _) = reg.reserve(h).unwrap();
    assert!(request_profile_rename(
        &mut app,
        Some(&mut a),
        h,
        "work",
        "office",
        live_agents(Some(&reg))
    )
    .unwrap_err()
    .contains("queued"));
    assert!(profile_rename_busy(false, true, 0)
        .unwrap()
        .contains("compaction"));
    assert!(work.is_file());
    assert!(!crate::profile::exists_in(h, "office"));
    reg.set_state(&worker, crate::agent_registry::AgentState::Completed);
    assert!(request_profile_rename(
        &mut app,
        Some(&mut a),
        h,
        "work",
        "office",
        live_agents(Some(&reg))
    )
    .unwrap());
    assert_eq!(crate::profile::current(), "office");
    assert_eq!(
        crate::profile::read_persisted_in(h).as_deref(),
        Some("office")
    );
    assert_eq!(app.account_id, "@office");
    assert_eq!(a.model, model, "rename does not switch the endpoint");
    assert_eq!(
        a.main_usage.current().input_tokens,
        120,
        "rename keeps the footer segment"
    );
    assert_eq!(
        a.main_usage
            .by_endpoint()
            .iter()
            .map(|e| e.account.as_str())
            .collect::<Vec<_>>(),
        ["@office"]
    );
    assert!(stats_footer(&app, 120)
        .to_string()
        .contains("profile: office"));
    assert!(!work.exists());
}

#[test]
fn applying_profile_endpoint_does_not_enable_orchestrator_mode() {
    let home = crate::TempNanopiHome::new();
    let path = crate::profile::create_in(home.path(), "office", None).unwrap();
    std::fs::write(&path, "model='fixture-model'\nbase_url='http://127.0.0.1:1'\napi_key='fake'\n[experimental]\norchestrator=true\n").unwrap();
    let cfg = crate::config::load_profile_config(&path).unwrap();
    let ep = crate::profile::resolve_endpoint_in(home.path(), "office", &cfg, |_| None).unwrap();
    let mut app = mkapp();
    let mut a = agent_with_id(home.path(), "profile-off", HooksConfig::default());
    crate::profile::switch("office").unwrap();
    apply_profile_endpoint(&mut app, &mut a, home.path(), &cfg, &ep);
    assert!(!app.orchestrator);
    assert!(app.saved_registry.is_none());
    assert_eq!(a.model, "fixture-model");
    assert_eq!(app.active_profile, "office");
    assert!(stats_footer(&app, 120)
        .to_string()
        .contains("profile: office"));
}

#[test]
fn worker_route_notices_are_live_deduplicated_and_keep_failover() {
    use crate::agent_registry::AgentRegistry;
    use crate::worker_routing::RouteRecord;
    let dir = tempfile::tempdir().unwrap();
    let reg = AgentRegistry::new(&crate::config::AgentConfig::default());
    let (old, _) = reg.reserve(dir.path()).unwrap();
    let mut route = RouteRecord {
        account: Some("office".into()),
        model: Some("org/worker".into()),
        source: Some("auto".into()),
        reason: Some("small\nedit\x1b\u{202e}".into()),
        ..Default::default()
    };
    reg.record_route(&old, route.clone(), true);
    let mut notices = reg.subscribe_route_notices();
    let (id, _) = reg.reserve(dir.path()).unwrap();
    reg.record_route(&id, route.clone(), true);
    route.source = Some("fast".into());
    reg.record_route(&id, route.clone(), true); // source-only update
    route.account = Some("backup".into());
    route.source = Some("fallback".into());
    route.reason = Some("fallback: provider server error".into());
    reg.record_route(&id, route, true);
    reg.set_state(&id, crate::agent_registry::AgentState::Completed);
    assert_eq!(
        worker_route_line(notices.try_recv().unwrap()),
        format!("↳ {id} · office/org/worker · Auto: small edit")
    );
    assert_eq!(
        worker_route_line(notices.try_recv().unwrap()),
        format!("↳ {id} · backup/org/worker · fallback: provider server error")
    );
    assert!(notices.try_recv().is_err());

    let (id, _) = reg.reserve(dir.path()).unwrap();
    let route = RouteRecord {
        account: Some("@legacy".into()),
        model: Some("東京".repeat(40)),
        source: Some("default".into()),
        reason: None,
        ..Default::default()
    };
    reg.record_route_with_note(
        &id,
        route,
        true,
        Some("endpoint unavailable; no eligible fallback"),
    );
    let line = worker_route_line(notices.try_recv().unwrap());
    assert!(
        line.contains("… · default: endpoint unavailable; no eligible fallback"),
        "{line}"
    );
    assert!(!line.contains("@legacy"));
}

#[test]
fn merged_footer_shows_profile_without_routing_details() {
    let mut app = mkapp();
    app.model = "office/very-long-model-name".into();
    app.active_profile = "工作-東京".into();
    app.orchestrator = false;
    app.status = Status::Streaming;
    let wide = stats_footer(&app, 120).to_string();
    for expected in [
        "office/very-long-model-name",
        "profile: 工作-東京",
        "ctx",
        "⎈ solo",
        "streaming",
    ] {
        assert!(wide.contains(expected), "{wide}");
    }
    for omitted in ["decision", "workers", "session override"] {
        assert!(!wide.contains(omitted), "{wide}");
    }
    for width in 0..120 {
        assert!(stats_footer(&app, width).width() <= width);
    }
}

#[test]
fn profile_is_in_the_palette() {
    assert!(slash_items().iter().any(|i| i.label == "/profile"));
}

// ─────── orchestrator mode (06-02) ───────

#[test]
fn orchestrator_slash_toggles_flag() {
    assert!(matches!(
        dispatch_slash(SlashCmd::Orchestrator, "".to_string()),
        KeyAction::ShowOrchestrator
    ));
    assert!(matches!(
        dispatch_slash(SlashCmd::Orchestrator, "on".to_string()),
        KeyAction::SetOrchestrator(true)
    ));
    assert!(matches!(
        dispatch_slash(SlashCmd::Orchestrator, "off".to_string()),
        KeyAction::SetOrchestrator(false)
    ));
    match dispatch_slash(SlashCmd::Orchestrator, "bogus".to_string()) {
        KeyAction::OrchestratorUsage(msg) => assert!(msg.contains("Usage: /orchestrator")),
        other => panic!("got {other:?}"),
    }
}

#[test]
fn orchestrator_rejects_removed_profile_subcommands_and_account_hint() {
    for (arg, hint) in [
        ("use", "/profile use"),
        ("use work", "/profile use"),
        ("show", "/profile show"),
    ] {
        match dispatch_slash(SlashCmd::Orchestrator, arg.into()) {
            KeyAction::OrchestratorUsage(msg) => assert!(
                msg.contains("removed") && msg.contains(hint),
                "{arg}: {msg}"
            ),
            other => panic!("{arg}: got {other:?}"),
        }
    }
    for (arg, want) in [
        ("use", ProfileCmd::Use(None)),
        ("use work", ProfileCmd::Use(Some("work".into()))),
        ("show", ProfileCmd::Show),
    ] {
        assert_eq!(parse_profile_args(arg), Ok(want), "{arg}");
    }
    assert!(parse_profile_args("use ../x").is_err());
    assert!(parse_profile_args("show work").is_err());
    for bad in [
        "pool add raw-id",
        "pool add work/foo*",
        "pool add work/",
        "pool rm",
        "setup",
        "setup now",
        "show now",
    ] {
        assert!(parse_orchestrator_args(bad).is_err(), "{bad}");
    }
    assert_eq!(
        account_pool_hint("work"),
        "Profile unchanged. Use /profile edit to select models from work."
    );
}

#[test]
fn command_status_empty_sections_and_toggle_share_the_same_layout() {
    let summary =
        crate::session_gc::SessionSummary::new(&[], crate::config::SessionConfig::default());
    let sessions = line_texts(&sessions_status_lines(&summary, vec![], 80)).join("\n");
    assert!(sessions.starts_with("◆ Sessions\n"));
    assert!(sessions.contains("0 · 0 B") && sessions.contains("keep 30d, cap 500 MiB"));
    assert!(sessions.contains("No sessions on this machine yet."));

    let home = tempfile::tempdir().unwrap();
    let store = crate::memory::Store::at(home.path());
    let memory = memory_status_lines(&store.status(&Default::default(), ""), 100);
    let report = line_texts(&memory).join("\n");
    assert!(report.starts_with("◆ Memory\n"));
    assert!(report.contains("0 active · 0 archived · 0 in trash"));
    assert!(
        report.contains("0 waiting for /dream") && report.contains("general for this endpoint")
    );
    assert_eq!(
        memory.last().unwrap().spans.last().unwrap().style,
        STATUS_DIM
    );
    assert!(report.contains("No library entries yet"));

    let registry = crate::agent_registry::AgentRegistry::with_run_id(
        &Default::default(),
        "status-test".into(),
    );
    let usage = registry.worker_usage(&Default::default());
    let report = line_texts(&worker_usage_status_lines(Some(&usage), 80)).join("\n");
    assert!(report.starts_with("◆ Worker usage\n") && report.contains("0 tokens"));
    assert!(report.contains("unlimited") && report.contains("No worker usage recorded"));
    assert!(line_texts(&worker_usage_status_lines(None, 80))
        .join("\n")
        .contains("No worker usage recorded"));

    for (enabled, label) in [(true, "on"), (false, "off")] {
        let lines = line_texts(&orchestrator_toggle_lines(enabled, 80));
        assert_eq!(
            lines,
            [
                "◆ Orchestrator",
                &format!("  Mode: {label}"),
                "  Takes effect from the next turn."
            ]
        );
    }
}

#[test]
fn command_status_populated_sections_keep_details() {
    let now = std::time::SystemTime::now();
    let files = [crate::session_gc::SessionFile {
        path: "/tmp/session.jsonl".into(),
        id: "0190aaaa-bbbb".into(),
        size: 1024,
        mtime: now,
        cwd: Some("/tmp/工程".into()),
        name: Some("实验".into()),
        protection: Some(crate::session_gc::Protection::Named),
    }];
    let summary = crate::session_gc::SessionSummary::new(
        &files,
        crate::config::SessionConfig {
            keep_days: 0,
            max_total_mb: 0,
        },
    );
    let rows = crate::session_gc::format_list_rows(&files, now, None);
    let report = line_texts(&sessions_status_lines(&summary, rows, 80)).join("\n");
    for text in [
        "1 · 1.0 KiB",
        "keep off, cap off",
        "0190aaaa",
        "named",
        "/tmp/工程",
        "实验",
    ] {
        assert!(report.contains(text), "missing {text:?}: {report}");
    }

    let memory = crate::memory::MemoryStatus {
        active: 1,
        archived: 2,
        trash: 3,
        full_disclosure: true,
        root: "/tmp/记忆/memory".into(),
        recent: vec!["2026-12-03 · notes · method · active · 记录".into()],
        pending_notes: 4,
    };
    let report = line_texts(&memory_status_lines(&memory, 80)).join("\n");
    for text in [
        "1 active · 2 archived · 3 in trash",
        "full for this endpoint",
        "4 waiting for /dream",
        "/tmp/记忆/memory",
        "Recent entries",
        "记录",
    ] {
        assert!(report.contains(text), "missing {text:?}: {report}");
    }
    assert!(!report.contains("No library entries"));

    let registry = crate::agent_registry::AgentRegistry::with_run_id(
        &Default::default(),
        "status-test".into(),
    );
    registry.record_worker_usage(
        "alpha",
        "org/worker",
        &serde_json::json!({
            "input_tokens": 7, "output_tokens": 3, "cache_read_tokens": 4, "cache_write_tokens": 2,
        }),
    );
    let budget = crate::config::BudgetSection {
        max_tokens_per_run: Some(40),
        per_model_tokens: Some([("alpha/org/worker".into(), 14)].into()),
        ..Default::default()
    };
    let usage = registry.worker_usage(&budget);
    let report = line_texts(&worker_usage_status_lines(Some(&usage), 80)).join("\n");
    for text in [
        "10 tokens",
        "30 tokens remaining",
        "input 7 · output 3 · cache read 4 · cache write 2",
        "org/worker",
        "alpha/org/worker",
        "4 tokens remaining",
    ] {
        assert!(report.contains(text), "missing {text:?}: {report}");
    }
}

#[test]
fn command_status_narrow_layout_preserves_cjk_and_keeps_model_ids_whole_when_possible() {
    let mut block = StatusBlock::new("Orchestrator", 16, 18);
    let model = "acct/模型-v1";
    block.field("Model", model);
    let path = "/tmp/工程资料/记忆与回顾/档案.md";
    block.muted("Store", path);
    let lines = block.lines;
    let wrapped = |line: &Line| -> Vec<String> {
        wrap_scrollback(line, 16, Style::default())
            .into_iter()
            .map(|row| {
                assert!(row.iter().map(|(_, columns)| columns).sum::<usize>() <= 16);
                row.into_iter()
                    .map(|(glyph, _)| glyph.content.into_owned())
                    .collect()
            })
            .collect()
    };
    assert_eq!(line_text(&lines[1]), "  Model:");
    assert_eq!(wrapped(&lines[2])[0].trim(), model);
    let rows = wrapped(&lines[4]);
    assert!(rows.len() > 1);
    assert_eq!(rows.concat().trim(), path);
}

#[test]
fn orchestrator_show_inherited_single_model_never_repeats_its_id() {
    let (home, store, _, ep) = crate::worker_routing::tests::fixture();
    let cfg = toml::from_str("[workers]\npool = []").unwrap();
    let routing = crate::worker_routing::WorkerRouting::new(home.path(), store, &cfg, &ep).unwrap();
    let id = crate::worker_routing::model_label(&ep.account_id, &ep.model);
    for width in [24, 80] {
        let report = line_texts(&routing_show_lines(
            "default",
            (&ep.account_id, &ep.model),
            false,
            &cfg,
            &[],
            Some(&routing),
            width,
        ))
        .join("\n");
        assert_eq!(report.matches(&id).count(), 1, "{report}");
        for text in [
            "empty (no listed alternatives)",
            "orchestrator model only (inherited)",
            "Routing:",
            "fixed",
        ] {
            assert!(report.contains(text), "missing {text:?}: {report}");
        }
    }
}

#[test]
fn orchestrator_show_distinguishes_offline_excluded_and_missing_models() {
    let (home, store, _, ep) = crate::worker_routing::tests::fixture();
    let mut cfg: crate::config::Config = toml::from_str(
        r#"
[orchestrator]
model = 'alpha/gpt-5.4'
preference = 'auto'
[workers]
pool = ['alpha/*', 'beta/org/custom', 'missing/m']
"#,
    )
    .unwrap();
    cfg.workers.as_mut().unwrap().project_pool = Some(vec![
        "alpha/gpt-5.4".parse().unwrap(),
        "missing/*".parse().unwrap(),
    ]);
    let lists = crate::discovery::snapshots(home.path(), &store, None).unwrap();
    let routing =
        crate::worker_routing::WorkerRouting::new(home.path(), store.clone(), &cfg, &ep).unwrap();
    for width in [24, 100] {
        let lines = routing_show_lines(
            "test",
            ("alpha", "session-model"),
            true,
            &cfg,
            &lists,
            Some(&routing),
            width,
        );
        let rows: Vec<_> = line_texts(&lines)
            .into_iter()
            .map(|line| line.trim().to_string())
            .collect();
        let report = rows.join("\n");
        for text in [
            "Profile:",
            "test",
            "Orchestrator:",
            "alpha/session-model",
            "Work preference:",
            "Auto",
            "beta/org/custom\nunavailable: excluded by project pool",
            "missing/m\nunavailable: account not configured",
            "Project restriction\nalpha/gpt-5.4\nmissing/*",
            "Runtime roster\nalpha/gpt-5.4",
        ] {
            assert!(report.contains(text), "missing {text:?}: {report}");
        }
    }
    assert!(pool_overlaps_project(
        &"alpha/*".parse().unwrap(),
        &["gpt-5.4".parse().unwrap()],
        "alpha"
    ));
    assert!(!pool_overlaps_project(
        &"beta/*".parse().unwrap(),
        &["gpt-5.4".parse().unwrap()],
        "alpha"
    ));
}

// ── /goal and /loop ─────────────────────────────────────────────

#[test]
fn goal_and_loop_commands_route_from_the_palette() {
    use crate::goal::GoalCmd;
    use crate::loops::LoopCmd;
    let cases: Vec<(&str, KeyAction)> = vec![
        (
            "/goal all tests pass",
            KeyAction::Goal(GoalCmd::Set("all tests pass".into())),
        ),
        ("/goal", KeyAction::Goal(GoalCmd::Status)),
        ("/goal clear", KeyAction::Goal(GoalCmd::Clear)),
        ("/loop stop", KeyAction::Loop(LoopCmd::Stop)),
        (
            "/loop 5m check CI",
            KeyAction::Loop(LoopCmd::Start {
                interval: Some(std::time::Duration::from_secs(300)),
                prompt: Some("check CI".into()),
            }),
        ),
    ];
    for (typed, want) in cases {
        let mut app = mkapp();
        seed_input(&mut app, typed);
        let got = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(format!("{got:?}"), format!("{want:?}"), "{typed}");
    }
    let mut app = mkapp();
    seed_input(&mut app, "/loop 0m x");
    let got = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(got, KeyAction::GoalLoopUsage(_)), "{got:?}");
}

#[test]
fn a_goal_line_inside_a_message_sets_the_goal() {
    assert_eq!(
        split_inline_goal("/goal one line"),
        None,
        "one line: the palette's job"
    );
    assert_eq!(
        split_inline_goal("1. A 2 保持现状\n/goal 镜像构建得小一点，然后跑起来"),
        Some((
            "1. A 2 保持现状".into(),
            "镜像构建得小一点，然后跑起来".into()
        ))
    );
    assert_eq!(
        split_inline_goal("ok\n  /goal first\nsecond line"),
        Some(("ok".into(), "first\nsecond line".into()))
    );
    assert_eq!(
        split_inline_goal("/goal\nall tests pass"),
        Some((String::new(), "all tests pass".into()))
    );
    // Not a /goal line.
    assert_eq!(split_inline_goal("see /goal docs\nthanks"), None);
    assert_eq!(split_inline_goal("a\n/goals are nice"), None);
    assert_eq!(split_inline_goal("a\n/goal   "), None);

    // Through the submit path, typed with Shift+Enter between lines.
    let mut app = mkapp();
    for c in "1. A 2".chars() {
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
        );
    }
    interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    for c in "/goal build it small".chars() {
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
        );
    }
    let got = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    match got {
        KeyAction::GoalInline {
            preamble,
            condition,
        } => {
            assert_eq!(
                (preamble.as_str(), condition.as_str()),
                ("1. A 2", "build it small")
            );
        }
        other => panic!("expected GoalInline, got {other:?}"),
    }
    // A multi-line message that starts with /goal keeps every line.
    let mut app = mkapp();
    for c in "/goal tests pass".chars() {
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
        );
    }
    interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    for c in "and lint is clean".chars() {
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
        );
    }
    let got = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        format!("{got:?}"),
        format!(
            "{:?}",
            KeyAction::Goal(crate::goal::GoalCmd::Set(
                "tests pass\nand lint is clean".into()
            ))
        )
    );
}

#[test]
fn goal_and_loop_names_are_reserved_from_plugins() {
    assert!(crate::command::RESERVED_COMMAND_NAMES.contains(&"goal"));
    assert!(crate::command::RESERVED_COMMAND_NAMES.contains(&"loop"));
}

#[test]
fn esc_on_an_empty_idle_prompt_stops_a_loop() {
    let mut app = mkapp();
    // No loop: Esc only arms the fork picker's double tap.
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Esc)),
        KeyAction::Nothing
    ));
    let mut app = mkapp();
    app.loop_state = Some(crate::loops::LoopState::new(
        None,
        crate::loops::Pace::SelfPaced,
        std::time::Instant::now(),
    ));
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Esc)),
        KeyAction::Loop(crate::loops::LoopCmd::Stop)
    ));
    // Mid-turn, Esc still cancels the turn.
    app.status = Status::Streaming;
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Esc)),
        KeyAction::CancelTurn
    ));
}

// ── /goal's preflight alignment interview ───────────────────────

/// Feed the interview's next report into the app the way the task
/// would, then run one tick.
fn prep_done(app: &mut App, outcome: crate::goal::InterviewOutcome) -> GoalPrepTick {
    app.goal_prep
        .as_ref()
        .expect("an interview must be in progress")
        .tx
        .send(crate::goal::InterviewEvent::Done(outcome))
        .unwrap();
    goal_prep_tick(app, true)
}

fn a_confirmed_agreement() -> crate::goal::Agreement {
    crate::goal::Agreement {
        outcome: "make the build fast".into(),
        out_of_scope: vec!["commits and pushes".into()],
        assumptions: vec![],
        criteria: vec![crate::goal::Criterion {
            requirement: "make the build fast".into(),
            evidence: "`cargo build` output under 10s".into(),
        }],
        confirmed: true,
    }
}

/// `/goal <condition>` starts an interview, not a turn: the goal
/// does not exist, the status says so, and nothing can drive a turn
/// until the confirmation arrives.
#[test]
fn a_goal_waits_for_the_alignment_interview_and_its_confirmation() {
    let mut app = mkapp();
    let lines = begin_goal_prep(
        &mut app,
        "make the build fast".into(),
        String::new(),
        crate::goal::Scout::default(),
    );
    assert!(lines.iter().any(|(l, _)| l.contains("goal not set yet")));
    assert!(app.goal.is_none(), "no goal before the confirmation");
    assert!(
        !unattended_automation_turn(&app),
        "the user is at the keyboard, ask_user stays"
    );
    assert!(goal_status_lines(&app, std::time::Instant::now())[0].contains("aligning goal"));
    // No kickoff yet: a tick with nothing to report starts nothing.
    assert!(goal_prep_tick(&mut app, true).kickoff.is_none());
    // The agreement being displayed still starts nothing.
    app.goal_prep
        .as_ref()
        .unwrap()
        .tx
        .send(crate::goal::InterviewEvent::Lines(vec![
            "◎ goal agreement".into()
        ]))
        .unwrap();
    let tick = goal_prep_tick(&mut app, true);
    assert!(tick.kickoff.is_none() && app.goal.is_none());
    assert_eq!(tick.lines[0].0, "◎ goal agreement");

    // The confirmation: now — and only now — the goal exists, with
    // the agreement, and its kickoff carries the criteria.
    let agreement = a_confirmed_agreement();
    let tick = prep_done(
        &mut app,
        crate::goal::InterviewOutcome::Confirmed(agreement.clone()),
    );
    let g = app.goal.as_ref().expect("the confirmed goal must be set");
    assert_eq!(g.agreement.as_ref(), Some(&agreement));
    let kickoff = tick
        .kickoff
        .expect("the kickoff prompt starts the first turn");
    assert!(kickoff.starts_with("Goal: make the build fast"));
    assert!(
        kickoff.contains("`cargo build` output under 10s"),
        "{kickoff}"
    );
    assert!(kickoff.contains("commits and pushes"), "{kickoff}");
    assert!(tick.lines.iter().any(|(l, _)| l.contains("goal set")));
    assert!(app.goal_prep.is_none());
    // And the same goal now counts as unattended automation.
    assert!(unattended_automation_turn(&app));
}

/// Confirmed while a turn is still running: the goal exists but must
/// not be judged by that turn, so it waits paused for an idle tick.
#[test]
fn a_confirmation_during_a_turn_waits_for_it_to_end() {
    let mut app = mkapp();
    app.status = Status::Streaming;
    begin_goal_prep(
        &mut app,
        "make the build fast".into(),
        String::new(),
        crate::goal::Scout::default(),
    );
    app.goal_prep
        .as_ref()
        .unwrap()
        .tx
        .send(crate::goal::InterviewEvent::Done(
            crate::goal::InterviewOutcome::Confirmed(a_confirmed_agreement()),
        ))
        .unwrap();
    let tick = goal_prep_tick(&mut app, false);
    assert!(
        tick.kickoff.is_some(),
        "the kickoff is ready, the turn is not"
    );
    let g = app.goal.as_ref().unwrap();
    assert!(
        g.paused
            .as_deref()
            .is_some_and(|p| p.contains("running turn")),
        "{:?}",
        g.paused
    );
    assert!(
        !unattended_automation_turn(&app),
        "a waiting goal drives nothing"
    );
    // The running turn ending must not spawn a verdict for the new goal.
    assert!(goal_status_lines(&app, std::time::Instant::now())
        .iter()
        .any(|l| l.contains("paused")));
}

/// An inline `/goal` line keeps its preamble out of the first turn
/// until the interview confirms.
#[test]
fn an_inline_goal_sends_its_preamble_only_after_the_confirmation() {
    let mut app = mkapp();
    begin_goal_prep(
        &mut app,
        "make the build fast".into(),
        "1. keep the CLI stable".into(),
        crate::goal::Scout::default(),
    );
    assert!(app.goal.is_none());
    let tick = prep_done(
        &mut app,
        crate::goal::InterviewOutcome::Confirmed(a_confirmed_agreement()),
    );
    let kickoff = tick.kickoff.unwrap();
    assert!(
        kickoff.starts_with("1. keep the CLI stable\n\nGoal: make the build fast"),
        "{kickoff}"
    );
}

/// Cancelling — Esc, `/goal clear`, or the questions being answered
/// with Esc — starts nothing and puts the replaced goal back.
#[test]
fn cancelling_the_interview_starts_nothing_and_restores_the_previous_goal() {
    let mut app = mkapp();
    let mut previous = crate::goal::Goal::new("tests pass".into(), 0, 1);
    previous.turns_evaluated = 2;
    app.goal = Some(previous);
    let lines = begin_goal_prep(
        &mut app,
        "make the build fast".into(),
        String::new(),
        crate::goal::Scout::default(),
    );
    assert!(
        lines.iter().any(|(l, _)| l.contains("tests pass")),
        "{lines:?}"
    );
    assert!(
        app.goal.is_none(),
        "the previous goal must not drive turns meanwhile"
    );

    let tick = prep_done(
        &mut app,
        crate::goal::InterviewOutcome::Cancelled("you cancelled".into()),
    );
    assert!(tick.kickoff.is_none(), "nothing may start");
    let g = app.goal.as_ref().expect("the previous goal is back");
    assert_eq!(g.condition, "tests pass");
    assert_eq!(g.turns_evaluated, 2);
    assert!(g.paused.is_none(), "it was live, so it resumes");
    assert!(tick
        .lines
        .iter()
        .any(|(l, _)| l.contains("previous goal is still set")));
}

/// A headless-shaped refusal (no UI to ask) must not start the goal
/// either, and says what to do instead.
#[test]
fn an_unavailable_interview_does_not_start_the_goal() {
    let mut app = mkapp();
    begin_goal_prep(
        &mut app,
        "make the build fast".into(),
        String::new(),
        crate::goal::Scout::default(),
    );
    let tick = prep_done(
        &mut app,
        crate::goal::InterviewOutcome::Unavailable("no interactive UI".into()),
    );
    assert!(app.goal.is_none() && tick.kickoff.is_none());
    assert!(tick
        .lines
        .iter()
        .any(|(l, _)| l.contains("needs an interactive session")));
    assert!(tick
        .lines
        .iter()
        .any(|(l, _)| l.contains("nothing was started")));
}

/// Esc on an empty idle prompt aborts the interview; mid-turn it
/// still cancels the turn.
#[test]
fn esc_aborts_the_alignment_interview() {
    let mut app = mkapp();
    begin_goal_prep(
        &mut app,
        "make the build fast".into(),
        String::new(),
        crate::goal::Scout::default(),
    );
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        KeyAction::CancelGoalPrep
    ));
    app.status = Status::Streaming;
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        KeyAction::CancelTurn
    ));
}

/// The agreement is what `/goal` status and the next turn prompt
/// read from; a goal without one (an old session) still works.
#[test]
fn status_shows_the_agreement_and_the_turn_prompt_carries_it() {
    let now = std::time::Instant::now();
    let mut app = mkapp();
    let mut g = crate::goal::Goal::new("make the build fast".into(), 0, 1);
    g.agreement = Some(a_confirmed_agreement());
    assert!(g.turn_prompt().contains("`cargo build` output under 10s"));
    app.goal = Some(g);
    let lines = goal_status_lines(&app, now);
    assert_eq!(lines[0], "◎ goal: make the build fast");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("evidence: `cargo build` output under 10s")),
        "{lines:?}"
    );
    // A legacy goal: no agreement, the old prompt shape.
    app.goal = Some(crate::goal::Goal::new("c".into(), 0, 1));
    assert!(goal_status_lines(&app, now).len() >= 2);
    assert!(!app
        .goal
        .as_ref()
        .unwrap()
        .turn_prompt()
        .contains("Goal agreement"));
}

#[test]
fn goal_status_and_footer() {
    let now = std::time::Instant::now();
    let mut app = mkapp();
    assert_eq!(goal_status_lines(&app, now)[0], "No goal set.");
    assert!(goal_loop_segments(&app, now).is_empty());

    let mut g = crate::goal::Goal::new("tests pass".into(), 0, 1);
    g.turns_evaluated = 2;
    g.last_reason = Some("1 test fails".into());
    app.goal = Some(g);
    let lines = goal_status_lines(&app, now);
    assert_eq!(lines[0], "◎ goal: tests pass");
    assert!(lines[1].contains("2 turn(s) evaluated"), "{lines:?}");
    assert!(lines.iter().any(|l| l.contains("last check: 1 test fails")));
    assert!(goal_loop_segments(&app, now)[0].starts_with("◎ goal "));
    app.goal.as_mut().unwrap().paused = Some("x".into());
    assert_eq!(goal_loop_segments(&app, now), ["◎ goal paused"]);
    assert!(goal_status_lines(&app, now)
        .iter()
        .any(|l| l.contains("paused: x")));

    app.goal = None;
    app.goal_done = Some(crate::goal::Finished {
        condition: "tests pass".into(),
        achieved: true,
        reason: "all green".into(),
        elapsed: std::time::Duration::from_secs(90),
        turns: 3,
        tokens: 1234,
    });
    let lines = goal_status_lines(&app, now);
    assert!(
        lines[0].contains("last goal achieved: tests pass"),
        "{lines:?}"
    );
    assert!(lines[1].contains("3 turn(s)") && lines[1].contains("all green"));
}

#[test]
fn loop_status_and_footer() {
    let now = std::time::Instant::now();
    let mut app = mkapp();
    assert_eq!(loop_status_lines(&app, now)[0], "No loop running.");
    let mut l = crate::loops::LoopState::new(
        Some("check CI".into()),
        crate::loops::Pace::Fixed(std::time::Duration::from_secs(300)),
        now,
    );
    l.fired(now);
    app.loop_state = Some(l);
    let lines = loop_status_lines(&app, now);
    assert!(
        lines[0].contains("every 5m") && lines[0].contains("check CI"),
        "{lines:?}"
    );
    assert_eq!(goal_loop_segments(&app, now), ["⟳ loop 5m · next 5m00s"]);
    app.loop_state.as_mut().unwrap().next_fire = None;
    assert_eq!(goal_loop_segments(&app, now), ["⟳ loop 5m · running"]);
}

#[test]
fn footer_shows_the_goal_fitted_to_the_line() {
    use unicode_width::UnicodeWidthStr;
    let mut app = mkapp();
    assert_eq!(footer_brief(&app, 200), None);
    app.goal = Some(crate::goal::Goal::new("all tests\n  pass".into(), 0, 1));
    assert_eq!(
        footer_brief(&app, 200).as_deref(),
        Some("  · ◎ all tests pass")
    );
    // Too long: cut with an ellipsis, never wider than the room.
    app.goal = Some(crate::goal::Goal::new(
        "清理磁盘直到根分区可用空间超过一百GB并且报告每一项释放的空间".into(),
        0,
        1,
    ));
    let b = footer_brief(&app, 30).unwrap();
    assert!(b.ends_with('…'), "{b}");
    assert!(b.width() <= 30, "{b} is {} wide", b.width());
    assert_eq!(footer_brief(&app, 9), None, "no room, no sliver");
    // No goal: the loop's prompt.
    app.goal = None;
    app.loop_state = Some(crate::loops::LoopState::new(
        Some("check CI".into()),
        crate::loops::Pace::SelfPaced,
        std::time::Instant::now(),
    ));
    assert_eq!(footer_brief(&app, 200).as_deref(), Some("  · ⟳ check CI"));
}

#[test]
fn background_needs_a_goal_or_loop() {
    let mut app = mkapp();
    assert!(background_refusal(&app).unwrap().contains("nothing to run"));
    app.goal = Some(crate::goal::Goal::new("c".into(), 0, 1));
    assert_eq!(background_refusal(&app), None);
    // A paused goal alone has nothing to run.
    app.goal.as_mut().unwrap().paused = Some("x".into());
    assert!(background_refusal(&app).is_some());
    app.loop_state = Some(crate::loops::LoopState::new(
        None,
        crate::loops::Pace::SelfPaced,
        std::time::Instant::now(),
    ));
    assert_eq!(background_refusal(&app), None);
    app.background_pending = true;
    assert!(background_refusal(&app).unwrap().contains("already"));
    assert!(goal_loop_segments(&app, std::time::Instant::now())[0].contains("to background"));
}

#[test]
fn effort_command_parses_and_routes() {
    use crate::agent::thinking::ThinkingLevel as L;
    assert_eq!(parse_effort_args(""), Ok(EffortCmd::Show));
    assert_eq!(parse_effort_args("HIGH"), Ok(EffortCmd::Set(Some(L::High))));
    assert_eq!(
        parse_effort_args("xhigh"),
        Ok(EffortCmd::Set(Some(L::Xhigh)))
    );
    assert_eq!(parse_effort_args("max"), Ok(EffortCmd::Set(Some(L::Max))));
    assert_eq!(
        parse_effort_args("minimal"),
        Ok(EffortCmd::Set(Some(L::Minimal)))
    );
    for a in ["auto", "default", "off"] {
        assert_eq!(parse_effort_args(a), Ok(EffortCmd::Set(None)), "{a}");
    }
    assert!(parse_effort_args("ultra")
        .unwrap_err()
        .contains("usage: /effort"));
    let mut app = mkapp();
    seed_input(&mut app, "/effort high");
    let got = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        matches!(got, KeyAction::Effort(EffortCmd::Set(Some(L::High)))),
        "{got:?}"
    );
    assert!(crate::command::RESERVED_COMMAND_NAMES.contains(&"effort"));
    assert_eq!(effort_label(None), "auto");
    assert_eq!(effort_label(Some(L::Minimal)), "minimal (= low)");
}

#[test]
fn background_command_routes() {
    let mut app = mkapp();
    seed_input(&mut app, "/background list");
    let got = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        matches!(got, KeyAction::Background(ref a) if a == "list"),
        "{got:?}"
    );
    assert!(crate::command::RESERVED_COMMAND_NAMES.contains(&"background"));
}

/// `schedule_wakeup` is on the agent exactly while a self-paced loop
/// runs, and comes back if a rebuild dropped it.
#[test]
fn wakeup_tool_follows_the_loop() {
    let dir = tmp_dir();
    let agent = agent_with_id(&dir, "sess-loop", HooksConfig::default());
    let slot = Arc::new(Mutex::new(Some(agent)));
    let mut app = mkapp();
    let has = |slot: &Arc<Mutex<Option<Agent>>>| {
        let g = slot.try_lock().unwrap();
        let a = g.as_ref().unwrap();
        (
            a.registry.get(crate::loops::TOOL_NAME).is_some(),
            a.context
                .tools
                .iter()
                .any(|t| t.name == crate::loops::TOOL_NAME),
        )
    };
    sync_wakeup_tool(&mut app, &slot, None);
    assert_eq!(has(&slot), (false, false));
    sync_wakeup_tool(&mut app, &slot, Some(crate::loops::Pace::SelfPaced));
    assert_eq!(has(&slot), (true, true));
    assert!(app.wakeup_tool_on);
    // A rebuild drops it; the next idle tick puts it back.
    {
        let mut g = slot.try_lock().unwrap();
        let a = g.as_mut().unwrap();
        a.registry.remove(crate::loops::TOOL_NAME);
        a.context.tools = a.registry.all_specs();
    }
    sync_wakeup_tool(&mut app, &slot, Some(crate::loops::Pace::SelfPaced));
    assert_eq!(has(&slot), (true, true));
    sync_wakeup_tool(&mut app, &slot, None);
    assert_eq!(has(&slot), (false, false));
    assert!(!app.wakeup_tool_on);
}

#[test]
fn orchestrator_toggle_updates_context_tools() {
    let dir = tmp_dir();
    let mut agent = agent_with_id(&dir, "sess-orch", HooksConfig::default());
    // Seed the Agent the way `build_fresh` would: a non-orchestrator
    // registry + prompt, so the "off" path has something real to
    // restore.
    agent.context.tools = agent.registry.all_specs();
    let before_names = agent.registry.names();
    let before_prompt = crate::agent::build::compose_system_prompt(
        &agent.cwd,
        &before_names,
        &agent.skills,
        agent.no_context_files,
        &agent.prompt_overrides,
    );
    agent.set_system_base(before_prompt.clone());

    let mut app = mkapp();
    apply_orchestrator_mode(&mut app, &mut agent, true);

    let mut after_names = agent.registry.names();
    after_names.sort();
    assert_eq!(after_names, interactive_orchestrator_names());
    let mut tool_spec_names: Vec<String> =
        agent.context.tools.iter().map(|s| s.name.clone()).collect();
    tool_spec_names.sort();
    assert_eq!(tool_spec_names, after_names);
    assert!(
        agent
            .system_base
            .as_deref()
            .unwrap()
            .contains("orchestrator")
            || agent
                .system_base
                .as_deref()
                .unwrap()
                .to_lowercase()
                .contains("coordinat"),
        "{:?}",
        agent.system_base
    );

    apply_orchestrator_mode(&mut app, &mut agent, false);
    let mut restored_names = agent.registry.names();
    restored_names.sort();
    let mut before_names_sorted = before_names.clone();
    before_names_sorted.sort();
    assert_eq!(restored_names, before_names_sorted);
    let mut tool_spec_names_after: Vec<String> =
        agent.context.tools.iter().map(|s| s.name.clone()).collect();
    tool_spec_names_after.sort();
    assert_eq!(tool_spec_names_after, before_names_sorted);
    assert_eq!(agent.system_base.as_deref(), Some(before_prompt.as_str()));
}

/// A changed rubric reaches the prompt at the next turn start, once, and the
/// session's personality stays in it.
#[test]
fn a_changed_rubric_rebuilds_the_prompt_once() {
    let _home = crate::TempNanopiHome::new();
    let dir = tmp_dir();
    let mut agent = agent_with_id(&dir, "sess-rubric", HooksConfig::default());
    agent.personality = Some(P::Cautious);
    let mut app = mkapp();
    app.orchestrator = true;
    apply_orchestrator_mode(&mut app, &mut agent, true);
    let marked = |agent: &mut Agent| agent.set_system_base("marker".into());
    marked(&mut agent);
    refresh_rubric_prompt(&mut app, &mut agent);
    assert_eq!(agent.system_base.as_deref(), Some("marker"));
    let out = stats_command_lines("difficulty set deploy 7", &dir);
    assert!(out[0].contains("deploy 4 → 7"), "{out:?}");
    refresh_rubric_prompt(&mut app, &mut agent);
    let base = agent.system_base.clone().unwrap();
    assert!(base.contains("deploy 7") && base.contains("Work personality: Cautious"));
    marked(&mut agent);
    refresh_rubric_prompt(&mut app, &mut agent);
    assert_eq!(agent.system_base.as_deref(), Some("marker"), "only once");
    // The turn-start arm is out of a test's reach; pin the call.
    let src = include_str!("actions/handle.rs");
    assert_eq!(src.matches("refresh_rubric_prompt(app, a)").count(), 1);
}

#[test]
fn orchestrator_toggle_on_twice_is_idempotent() {
    let dir = tmp_dir();
    let mut agent = agent_with_id(&dir, "sess-orch2", HooksConfig::default());
    agent.context.tools = agent.registry.all_specs();
    let before_names = agent.registry.names();

    let mut app = mkapp();
    apply_orchestrator_mode(&mut app, &mut agent, true);
    // Calling "on" again must not stash the (already orchestrator)
    // registry as "the original".
    apply_orchestrator_mode(&mut app, &mut agent, true);
    apply_orchestrator_mode(&mut app, &mut agent, false);
    let mut restored = agent.registry.names();
    restored.sort();
    let mut expected = before_names.clone();
    expected.sort();
    assert_eq!(
        restored, expected,
        "double on-then-off must restore the real original registry"
    );
}

#[test]
fn orchestrator_toggle_does_not_touch_running_agents() {
    let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
    let agents_root = tempfile::tempdir().unwrap();
    let (id, dir) = reg.reserve(agents_root.path()).expect("reserve");
    std::fs::write(dir.join("brief.md"), "---\nlabel: alpha\n---\n").unwrap();
    let before = reg.snapshot();
    let before_entry = before.iter().find(|e| e.id == id).cloned();

    let agent_dir = tmp_dir();
    let mut agent = agent_with_id(&agent_dir, "sess-orch3", HooksConfig::default());
    let mut app = mkapp();
    apply_orchestrator_mode(&mut app, &mut agent, true);
    apply_orchestrator_mode(&mut app, &mut agent, false);

    let after = reg.snapshot();
    let after_entry = after.iter().find(|e| e.id == id).cloned();
    assert_eq!(
        before_entry.map(|e| e.state),
        after_entry.map(|e| e.state),
        "toggling orchestrator mode must never touch AgentRegistry"
    );
}

#[test]
fn try_apply_orchestrator_toggle_refuses_mid_turn_without_flipping_flag() {
    // CR-02: a toggle attempted while the Agent is out of
    // `agent_slot` (turn in flight) must neither silently flip
    // `app.orchestrator` nor report success — it must refuse and
    // leave the flag exactly as it was.
    let mut app = mkapp();
    assert!(!app.orchestrator);

    let outcome = try_apply_orchestrator_toggle(&mut app, None, true);
    assert_eq!(outcome, OrchestratorToggleOutcome::RefusedBusy);
    assert!(
        !app.orchestrator,
        "a refused toggle must not flip app.orchestrator"
    );

    // Once the Agent is back in the slot, the toggle must succeed.
    let dir = tmp_dir();
    let mut agent = agent_with_id(&dir, "sess-cr02", HooksConfig::default());
    let outcome = try_apply_orchestrator_toggle(&mut app, Some(&mut agent), true);
    assert_eq!(outcome, OrchestratorToggleOutcome::Applied);
    assert!(app.orchestrator);
}

#[test]
fn try_apply_orchestrator_toggle_is_noop_when_value_unchanged() {
    let mut app = mkapp();
    let outcome = try_apply_orchestrator_toggle(&mut app, None, false);
    assert_eq!(outcome, OrchestratorToggleOutcome::Unchanged);
    assert!(!app.orchestrator);
}

#[test]
fn reload_extensions_guarded_leaves_restricted_registry_live_and_updates_saved() {
    // WR-01: `/reload`'s extension step must not register plugin
    // tools straight into the orchestrator-restricted (closed-list)
    // registry. Simulate the guarded path and assert the live
    // registry is still exactly `ToolRegistry::orchestrator()` names
    // afterward, and `saved_registry` (what "off" restores) is kept
    // up to date rather than dropped.
    let dir = tmp_dir();
    let mut agent = agent_with_id(&dir, "sess-wr01", HooksConfig::default());
    let original_names = {
        let mut n = agent.registry.names();
        n.sort();
        n
    };

    let mut app = mkapp();
    apply_orchestrator_mode(&mut app, &mut agent, true);
    assert!(app.saved_registry.is_some());

    let report = reload_extensions_guarded(&mut app, &mut agent, &[]);
    // No wasm feature / no extensions configured here, so nothing
    // loads — the point is the registry swap-and-restore bookkeeping,
    // not actual plugin loading (that is covered by `agent_spawn.rs`
    // integration tests with the `wasm` feature).
    let _ = report;

    let mut live_names = agent.registry.names();
    live_names.sort();
    assert_eq!(
        live_names,
        interactive_orchestrator_names(),
        "the live registry must stay the orchestrator closed list after a guarded reload"
    );
    let mut tool_spec_names: Vec<String> =
        agent.context.tools.iter().map(|s| s.name.clone()).collect();
    tool_spec_names.sort();
    assert_eq!(
        tool_spec_names, live_names,
        "context.tools must be resynced to the restricted registry, not the saved one"
    );

    // Toggling off must restore the saved registry (updated by the
    // guarded reload), not the orchestrator-restricted one.
    apply_orchestrator_mode(&mut app, &mut agent, false);
    let mut restored_names = agent.registry.names();
    restored_names.sort();
    assert_eq!(
        restored_names, original_names,
        "saved_registry must still round-trip back to the pre-orchestrator set"
    );
}

#[test]
fn reload_resyncs_system_prompt_to_orchestrator_mode() {
    // CR-01: `/reload` must recompose the system prompt with
    // `compose_system_prompt_mode(.., app.orchestrator)`, matching the
    // other rebuild sites (`/new`, `/resume`, `/import`, `/fork`),
    // rather than unconditionally using the plain non-orchestrator
    // template. This test pins the composition call directly (the
    // same expression `handle_reload` uses) since `handle_reload`
    // itself has no test seam (`Term` is not a `TestBackend`).
    let dir = tmp_dir();
    let agent = agent_with_id(&dir, "sess-cr01", HooksConfig::default());
    let mut app = mkapp();
    app.orchestrator = true;

    let tool_names = agent.registry.names();
    // The helper `handle_reload` calls, not a copy of its body.
    let base = orchestrator_aware_base_prompt(&agent, app.orchestrator);
    let non_orchestrator_base = crate::agent::build::compose_system_prompt(
        &agent.cwd,
        &tool_names,
        &agent.skills,
        agent.no_context_files,
        &agent.prompt_overrides,
    );
    assert_ne!(
        base, non_orchestrator_base,
        "orchestrator-mode reload must not fall back to the plain template"
    );
}

fn echo_catalogue() -> Vec<crate::mcp::catalogue::CatalogueEntry> {
    vec![crate::mcp::catalogue::CatalogueEntry {
        name: "mcp__demo__echo".to_string(),
        description: "Echoes its input.".to_string(),
    }]
}

/// Every path that recomposes the orchestrator prompt must carry the
/// MCP catalogue. `/new`, `/resume`, `/import`, `/fork` and startup
/// all rebuild the Agent and then run `apply_orchestrator_mode`;
/// `/reload` recomposes through the same helper. So: the toggle on,
/// a toggle off and back on, and the reload expression.
#[test]
fn every_orchestrator_recompose_carries_the_mcp_catalogue() {
    crate::mcp::catalogue::with_catalogue(echo_catalogue(), || {
        let dir = tmp_dir();
        let mut agent = agent_with_id(&dir, "sess-mcp-cat", HooksConfig::default());
        agent.context.tools = agent.registry.all_specs();
        let mut app = mkapp();

        apply_orchestrator_mode(&mut app, &mut agent, true);
        assert!(
            agent
                .context
                .system
                .as_deref()
                .unwrap()
                .contains("mcp__demo__echo"),
            "startup / new / resume / import / fork: {:?}",
            agent.context.system
        );
        // The registry is still exactly the orchestrator closed list:
        // the catalogue is text for the model, never a callable.
        assert_eq!(agent.registry.names(), interactive_orchestrator_names());

        // /reload: same registry, recomposed in place.
        agent.set_system_base(String::from("stale"));
        let base = orchestrator_aware_base_prompt(&agent, true);
        agent.set_system_base(base);
        assert!(agent
            .context
            .system
            .as_deref()
            .unwrap()
            .contains("mcp__demo__echo"));

        // Out of orchestrator mode the agent has the tools itself.
        apply_orchestrator_mode(&mut app, &mut agent, false);
        assert!(!agent
            .context
            .system
            .as_deref()
            .unwrap()
            .contains("mcp__demo__echo"));
        apply_orchestrator_mode(&mut app, &mut agent, true);
        assert!(agent
            .context
            .system
            .as_deref()
            .unwrap()
            .contains("mcp__demo__echo"));
    });
}

/// `ask_user` exists only while the TUI agent is the orchestrator:
/// on adds it on top of the closed list, off restores a registry
/// without it.
#[test]
fn ask_user_is_registered_only_in_tui_orchestrator_mode() {
    let dir = tmp_dir();
    let mut agent = agent_with_id(&dir, "sess-ask-reg", HooksConfig::default());
    assert!(agent.registry.get("ask_user").is_none());
    let mut app = mkapp();
    apply_orchestrator_mode(&mut app, &mut agent, true);
    assert!(agent.registry.get("ask_user").is_some());
    assert!(agent.context.tools.iter().any(|t| t.name == "ask_user"));
    assert!(agent.system_base.as_deref().unwrap().contains("ask_user"));
    apply_orchestrator_mode(&mut app, &mut agent, false);
    assert!(agent.registry.get("ask_user").is_none());
    assert!(agent.context.tools.iter().all(|t| t.name != "ask_user"));
    assert!(rebuild_registry(&app).get("ask_user").is_none());
}

/// Unattended /goal and /loop turns hide `ask_user` from the
/// request's tool schemas; normal interactive turns (no automation,
/// a paused goal, a chat turn between loop iterations) restore it.
/// The registry itself is untouched either way.
#[test]
fn ask_user_schema_hidden_only_for_unattended_automation_turns() {
    let dir = tmp_dir();
    let mut agent = agent_with_id(&dir, "sess-ask-auto", HooksConfig::default());
    let mut app = mkapp();
    apply_orchestrator_mode(&mut app, &mut agent, true);
    let has = |a: &Agent| a.context.tools.iter().any(|t| t.name == "ask_user");
    assert!(!unattended_automation_turn(&app));

    // /goal active: hidden.
    app.goal = Some(crate::goal::Goal::new("done".into(), 0, 1));
    assert!(unattended_automation_turn(&app));
    set_ask_user_schema_visible(&mut agent, !unattended_automation_turn(&app));
    assert!(!has(&agent));
    assert!(
        agent.registry.get("ask_user").is_some(),
        "registry keeps the tool"
    );
    let n = agent.context.tools.len();
    set_ask_user_schema_visible(&mut agent, false);
    assert_eq!(agent.context.tools.len(), n, "idempotent");

    // Goal paused for manual input: restored.
    app.goal.as_mut().unwrap().paused = Some("x".into());
    assert!(!unattended_automation_turn(&app));
    set_ask_user_schema_visible(&mut agent, !unattended_automation_turn(&app));
    assert!(has(&agent));
    set_ask_user_schema_visible(&mut agent, true);
    assert_eq!(
        agent
            .context
            .tools
            .iter()
            .filter(|t| t.name == "ask_user")
            .count(),
        1
    );

    // /loop iteration: hidden; a chat turn between iterations, or
    // after the loop ends: restored.
    app.goal = None;
    app.loop_state = Some(crate::loops::LoopState::new(
        Some("check".into()),
        crate::loops::Pace::SelfPaced,
        std::time::Instant::now(),
    ));
    app.loop_turn = true;
    assert!(unattended_automation_turn(&app));
    set_ask_user_schema_visible(&mut agent, !unattended_automation_turn(&app));
    assert!(!has(&agent));
    app.loop_turn = false;
    assert!(!unattended_automation_turn(&app));
    app.loop_turn = true;
    app.loop_state = None;
    assert!(!unattended_automation_turn(&app));
    set_ask_user_schema_visible(&mut agent, !unattended_automation_turn(&app));
    assert!(has(&agent));

    // Without ask_user registered (orchestrator off, like print
    // mode's generic registries), nothing is ever added.
    apply_orchestrator_mode(&mut app, &mut agent, false);
    set_ask_user_schema_visible(&mut agent, true);
    assert!(!has(&agent));
}

/// A stale `ask_user` call during automation fails fast with the
/// actionable message and never opens the overlay; once automation
/// is over the same tool prompts normally again.
#[tokio::test]
async fn stale_ask_user_during_automation_never_opens_and_restores_after() {
    let mut app = mkapp();
    app.ask_user_tool.set_unattended(true);
    let tool = app.ask_user_tool.clone();
    let out = crate::tool::Tool::execute(
        &tool,
        serde_json::json!({"questions": [{"id": "q", "title": "T", "question": "Which?",
            "multi_select": false, "options": [{"id": "a", "label": "A"}, {"id": "b", "label": "B"}]}]}),
        &crate::tool::ToolContext { cwd: std::path::PathBuf::from("/tmp") },
    )
    .await
    .unwrap();
    assert!(
        out.is_error && out.content.contains("unattended /goal or /loop"),
        "{}",
        out.content
    );
    settle().await;
    assert_eq!(ask_user_tick(&mut app), AskUserTick::Nothing);
    assert!(app.ask_user.is_none());

    // Restored: the next interactive turn clears the flag.
    app.ask_user_tool.set_unattended(false);
    let pending = ask_request(&app);
    settle().await;
    // A request queued just before automation started is answered
    // `cancelled` instead of opening a prompt.
    app.ask_user_tool.set_unattended(true);
    assert_eq!(ask_user_tick(&mut app), AskUserTick::Nothing);
    assert_eq!(
        pending.await.unwrap(),
        crate::tool::ask_user::AskUserReply::Cancelled
    );
    app.ask_user_tool.set_unattended(false);
    let pending = ask_request(&app);
    settle().await;
    assert_eq!(ask_user_tick(&mut app), AskUserTick::Opened);
    pending.abort();
}

fn ask_request(app: &App) -> tokio::task::JoinHandle<crate::tool::ask_user::AskUserReply> {
    let tool = app.ask_user_tool.clone();
    tokio::spawn(async move {
        tool.ask(&serde_json::json!({"questions": [{"id": "q", "title": "T", "question": "Which?",
            "multi_select": false, "options": [{"id": "a", "label": "A"}, {"id": "b", "label": "B"}]}]}))
            .await
            .unwrap()
    })
}

async fn settle() {
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn ask_user_overlay_answers_owns_keys_and_draws_in_the_dock() {
    let mut app = mkapp();
    let pending = ask_request(&app);
    settle().await;
    assert_eq!(ask_user_tick(&mut app), AskUserTick::Opened);
    assert!(app.ask_user.is_some());
    assert_eq!(
        wanted_dock_height(&app),
        crate::mode::ask_user::AskView::wanted_height(app.term_rows, DOCK_HEIGHT)
    );
    // Esc on an untouched prompt cancels instead of interrupting the turn.
    let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
    assert_eq!(
        ask_user_key(&mut app, key(KeyCode::Down)),
        AskUserKey::Consumed
    );
    assert_eq!(
        ask_user_key(&mut app, key(KeyCode::Enter)),
        AskUserKey::Consumed
    );
    match ask_user_key(&mut app, key(KeyCode::Enter)) {
        AskUserKey::Closed {
            lines,
            submitted: true,
            pass_through: false,
        } => assert_eq!(lines, vec!["T → B"]),
        other => panic!("{other:?}"),
    }
    assert!(app.ask_user.is_none());
    let reply = pending.await.unwrap();
    assert_eq!(
        reply.to_json(),
        serde_json::json!({"status": "answered", "answers": {"q": {"selected": ["b"], "other": null}}})
    );
}

#[tokio::test]
async fn ask_user_ctrl_c_cancels_and_passes_through() {
    let mut app = mkapp();
    let pending = ask_request(&app);
    settle().await;
    ask_user_tick(&mut app);
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(matches!(
        ask_user_key(&mut app, ctrl_c),
        AskUserKey::Closed {
            submitted: false,
            pass_through: true,
            ..
        }
    ));
    assert_eq!(
        pending.await.unwrap(),
        crate::tool::ask_user::AskUserReply::Cancelled
    );
}

#[tokio::test]
async fn ask_user_overlay_withdrawn_when_turn_cancelled_and_waits_for_other_prompts() {
    let mut app = mkapp();
    // Another full-dock overlay is open: the request waits.
    app.profile_editor = Some(crate::mode::profile_editor::tests::editor());
    let pending = ask_request(&app);
    settle().await;
    assert_eq!(ask_user_tick(&mut app), AskUserTick::Nothing);
    assert!(app.ask_user.is_none());
    app.profile_editor = None;
    assert_eq!(ask_user_tick(&mut app), AskUserTick::Opened);
    // The turn is cancelled: the tool future is dropped.
    pending.abort();
    let _ = pending.await;
    assert_eq!(ask_user_tick(&mut app), AskUserTick::Withdrawn);
    assert!(app.ask_user.is_none());
    // A request whose call is already gone never opens.
    let gone = ask_request(&app);
    settle().await;
    gone.abort();
    let _ = gone.await;
    assert_eq!(ask_user_tick(&mut app), AskUserTick::Nothing);
}

#[test]
fn apply_orchestrator_mode_off_with_no_saved_registry_does_not_panic() {
    // WR-02: calling "off" with no `saved_registry` to restore (e.g.
    // orchestrator mode was never turned on for this Agent) must be a
    // harmless no-op — not a panic, not a silent corruption of
    // `context.tools`.
    let dir = tmp_dir();
    let mut agent = agent_with_id(&dir, "sess-wr02", HooksConfig::default());
    agent.context.tools = agent.registry.all_specs();
    let before_names = agent.registry.names();

    let mut app = mkapp();
    assert!(app.saved_registry.is_none());
    apply_orchestrator_mode(&mut app, &mut agent, false);

    let mut after_names = agent.registry.names();
    after_names.sort();
    let mut before_sorted = before_names.clone();
    before_sorted.sort();
    assert_eq!(
        after_names, before_sorted,
        "registry must be left untouched"
    );
}

/// Every other `draw_dock` test renders into an 80x24 `Rect`, where
/// `Constraint::Min(0)` absorbs 14 rows of slack and the constraint
/// sum can never be exceeded. Production renders into the fixed
/// `DOCK_HEIGHT` inline viewport, where the budget is exact — so
/// the geometry that actually ships was the one geometry nothing
/// covered. Assert at the real height, for every strip size, that
/// the input box keeps a usable content row and the strip stays
/// bottom-anchored.
#[test]
fn dock_fits_at_real_height_for_every_strip_size() {
    let now = std::time::Instant::now();
    let area = Rect::new(0, 0, 80, DOCK_HEIGHT);
    for n_agents in 0..=4usize {
        let mut app = mkapp();
        let fabricated: Vec<_> = (0..n_agents)
            .map(|i| {
                fabricate_agent(
                    &format!("a{i}"),
                    crate::agent_registry::AgentState::Running,
                    &format!("agent-{i}"),
                )
            })
            .collect();
        let entries: Vec<_> = fabricated.iter().map(|(_d, e)| e.clone()).collect();
        app.agents_view.refresh(&entries, now);
        app.term_rows = 40;

        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        let rows: Vec<String> = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect();

        // The input box must still have its `> ` content row: an
        // off-by-one in the budget silently eats it, leaving two
        // bare border rules and nowhere to type.
        assert!(
            rows.iter().any(|r| r.starts_with("> ")),
            "{n_agents} agents: input content row lost at height {}: {rows:#?}",
            DOCK_HEIGHT
        );

        if n_agents == 0 {
            assert!(
                !rows.iter().any(|r| r.contains("● agents")),
                "no agents must mean no strip: {rows:#?}"
            );
        } else {
            // Strip is bottom-anchored, below the footer.
            let main_idx = rows.iter().position(|r| r.contains("● agents")).unwrap();
            let input_idx = rows.iter().position(|r| r.starts_with("> ")).unwrap();
            assert!(
                main_idx > input_idx,
                "{n_agents} agents: strip must sit below the input box: {rows:#?}"
            );
        }
    }
}

/// Rows of the left column's dock for one panel frame, plus the dock
/// height the frame settled on. `draw_split` re-derives that height for
/// the narrower column, so every panel test reads it back from `app`.
fn split_frame(
    app: &mut App,
    area: Rect,
    view: &crate::mode::agent_panel::PanelView,
) -> (u16, Vec<String>) {
    let mut buf = Buffer::empty(area);
    draw_split(&mut buf, area, app, Some(view));
    let (left, _) = crate::mode::agent_panel::split(area);
    let dock_h = app.dock_h;
    let rows = (left.height - dock_h..left.height)
        .map(|y| {
            (left.x..left.x + left.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();
    (dock_h, rows)
}

fn panel_for(entry: &crate::agent_registry::AgentEntry) -> crate::mode::agent_panel::PanelView {
    crate::mode::agent_panel::PanelView::new(entry, Some("alpha".into()))
}

/// A running worker caught mid tool call, whose activity label
/// (`▶ $ <command>`) is the text the detail row wraps.
fn agent_running_command(
    id: &str,
    command: &str,
) -> (tempfile::TempDir, crate::agent_registry::AgentEntry) {
    use std::io::Write as _;
    let (dir, mut e) = fabricate_agent(id, crate::agent_registry::AgentState::Running, "alpha");
    let transcript = dir.path().join("transcript.jsonl");
    let stamp = (chrono::Utc::now() - chrono::Duration::seconds(3)).to_rfc3339();
    let mut f = std::fs::File::create(&transcript).unwrap();
    writeln!(
        f,
        "{}",
        serde_json::json!({"type": "tool_call", "id": "c1", "tool_name": "bash",
        "timestamp": stamp, "arguments": {"command": command}})
    )
    .unwrap();
    e.transcript_start = Some(0);
    (dir, e)
}

/// The panel's left column is narrower than the terminal, and it used to
/// reuse `app.dock_h` exactly as the inline screen had left it. When that
/// height was stale — e.g. the last inline frame ran with a menu open, so
/// the dock was still at `DOCK_HEIGHT` — the strip got too few rows and
/// fell back to one compact row per worker: identity, bar and activity on
/// a single line, no detail row.
#[test]
fn split_keeps_the_detailed_strip_when_the_dock_height_is_stale() {
    let now = std::time::Instant::now();
    let mut app = mkapp();
    app.term_rows = 40;
    let (_d, e) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
    app.agents_view.refresh(&[e.clone()], now);
    app.dock_h = DOCK_HEIGHT; // stale: never grew for the detail row
    let area = Rect::new(0, 0, 120, 40);
    let (dock_h, rows) = split_frame(&mut app, area, &panel_for(&e));

    assert_eq!(
        dock_h,
        DOCK_HEIGHT + 1,
        "the split re-derives the dock height: {rows:#?}"
    );
    let detail: Vec<usize> = (0..rows.len())
        .filter(|&i| rows[i].trim_start().starts_with('▕'))
        .collect();
    assert_eq!(
        detail.len(),
        1,
        "one running worker keeps its detail row: {rows:#?}"
    );
    assert!(
        rows[detail[0] - 1].contains("a1"),
        "identity row above it: {rows:#?}"
    );
    assert!(
        rows[detail[0]].contains("0 calls"),
        "activity on the detail row: {rows:#?}"
    );
}

/// The detail row's wrapped continuation rows have to be counted at the
/// column the strip is drawn in. Measured at the full terminal width they
/// came out as zero, so the dock never grew for them and the activity was
/// clipped instead of wrapped after the panel opened.
#[test]
fn split_measures_wrap_rows_at_the_left_column_width() {
    let now = std::time::Instant::now();
    let mut app = mkapp();
    app.term_rows = 40;
    // Fits on the full-width detail row, needs a continuation row at the
    // panel's ~55% left column.
    let (_d, e) = agent_running_command(
        "a1",
        "cargo test --lib agents_strip agent_detail mode::tui -- --nocapture --test-threads 1",
    );
    app.agents_view.refresh(&[e.clone()], now);
    let area = Rect::new(0, 0, 120, 40);
    // The inline screen's own measurement (see `redraw`): full width.
    app.agents_view.note_draw_area(area.width, app.term_rows);
    let full = wanted_dock_height(&app);
    assert_eq!(full, DOCK_HEIGHT + 2, "one continuation row at 120 columns");

    let (dock_h, rows) = split_frame(&mut app, area, &panel_for(&e));
    assert_eq!(
        app.agents_view.draw_width(),
        66,
        "measured at the left column"
    );
    assert_eq!(
        dock_h,
        full + 1,
        "the narrow column needs one more continuation row: {rows:#?}"
    );
    let detail: Vec<usize> = (0..rows.len())
        .filter(|&i| rows[i].trim_start().starts_with('▕'))
        .collect();
    assert_eq!(detail.len(), 1, "{rows:#?}");
    // The label wraps onto rows indented to the activity column rather
    // than being clipped with an ellipsis, and the tail survives.
    let cont = &rows[detail[0] + 1];
    assert!(
        cont.trim_start().len() > 4,
        "indented continuation: {rows:#?}"
    );
    assert!(
        rows.last()
            .unwrap()
            .trim_end()
            .ends_with("--test-threads 1"),
        "the wrapped tail is not clipped away: {rows:#?}"
    );
}

/// Closing the panel must put the dock back to the full-width height: the
/// inline path re-measures at the terminal width, not at the left column
/// the strip was last drawn in.
#[test]
fn closing_the_panel_restores_the_full_width_dock_height() {
    let now = std::time::Instant::now();
    let mut app = mkapp();
    app.term_rows = 40;
    let (_d, e) = agent_running_command(
        "a1",
        "cargo test --lib agents_strip agent_detail mode::tui -- --nocapture --test-threads 1",
    );
    app.agents_view.refresh(&[e.clone()], now);
    let area = Rect::new(0, 0, 120, 40);
    // The inline screen's measurement (see `redraw`): full width.
    app.agents_view.note_draw_area(area.width, app.term_rows);
    app.dock_h = wanted_dock_height(&app);
    let full = app.dock_h;

    let (left, _) = crate::mode::agent_panel::split(area);
    let opened = split_dock_height(&mut app, left);
    assert!(
        opened > full,
        "opening the panel grows the dock for the wrap row"
    );

    // What the inline redraw does once the panel is gone (see `redraw`):
    // note the terminal width, then measure again.
    app.agents_view.note_draw_area(120, app.term_rows);
    app.dock_h = wanted_dock_height(&app);
    assert_eq!(app.dock_h, full, "the full-width height comes back");
}

/// A short terminal keeps the compact single-row layout — there is no
/// room for detail rows even in the split.
#[test]
fn split_falls_back_to_compact_rows_on_a_short_terminal() {
    let now = std::time::Instant::now();
    let mut app = mkapp();
    app.term_rows = 20;
    let (_d, e) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
    app.agents_view.refresh(&[e.clone()], now);
    let area = Rect::new(0, 0, 120, 20);
    let (dock_h, rows) = split_frame(&mut app, area, &panel_for(&e));

    assert_eq!(dock_h, DOCK_HEIGHT, "no growth below DETAIL_TERM_ROWS");
    assert!(
        !rows.iter().any(|r| r.trim_start().starts_with('▕')),
        "no detail row: {rows:#?}"
    );
    assert!(
        rows.iter().any(|r| r.contains("a1") && r.contains("alpha")),
        "identity and activity share one row: {rows:#?}"
    );
}

/// The dock never grows past the column it lives in, however tall the
/// strip would like to be.
#[test]
fn split_dock_never_exceeds_the_left_column() {
    let now = std::time::Instant::now();
    let mut app = mkapp();
    app.term_rows = 40;
    let entries: Vec<_> = (0..3)
        .map(|i| {
            fabricate_agent(
                &format!("a{i}"),
                crate::agent_registry::AgentState::Running,
                "alpha",
            )
        })
        .collect();
    let snapshot: Vec<_> = entries.iter().map(|(_, e)| e.clone()).collect();
    app.agents_view.refresh(&snapshot, now);
    let area = Rect::new(0, 0, 120, 12);
    let (dock_h, _) = split_frame(&mut app, area, &panel_for(&snapshot[0]));
    assert!(dock_h <= 12, "dock {dock_h} must fit the 12-row column");
}

#[test]
fn dock_lists_eight_agents_and_keeps_input_under_height_pressure() {
    let mut app = mkapp();
    let entries: Vec<_> = (0..8)
        .map(|i| {
            fabricate_agent(
                &format!("worker{i}"),
                crate::agent_registry::AgentState::Running,
                "task",
            )
        })
        .collect();
    let snapshot: Vec<_> = entries.iter().map(|(_, e)| e.clone()).collect();
    app.agents_view
        .refresh(&snapshot, std::time::Instant::now());
    for term_rows in [24, 12] {
        app.term_rows = term_rows;
        app.dock_h = wanted_dock_height_at(&app, 80, term_rows);
        let area = Rect::new(0, 0, 80, app.dock_h.min(term_rows));
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        let rows: Vec<String> = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        assert!(rows.iter().any(|r| r.starts_with("> ")), "{rows:?}");
        if term_rows == 24 {
            for i in 0..8 {
                assert!(
                    rows.iter().any(|r| r.contains(&format!("worker{i}"))),
                    "{rows:?}"
                );
            }
            assert!(!rows.iter().any(|r| r.contains("+4 more")), "{rows:?}");
        }
    }
}

#[test]
fn detailed_worker_dock_grows_only_for_small_rosters_on_tall_terminals() {
    let mut app = mkapp();
    app.term_rows = 40;
    let entries: Vec<_> = (0..4)
        .map(|i| {
            fabricate_agent(
                &format!("a{i}"),
                crate::agent_registry::AgentState::Running,
                "task",
            )
        })
        .collect();
    let snapshot: Vec<_> = entries.iter().map(|(_, e)| e.clone()).collect();
    for count in 1..=4 {
        app.agents_view
            .refresh(&snapshot[..count], std::time::Instant::now());
        app.dock_h = wanted_dock_height(&app);
        assert_eq!(
            app.dock_h,
            DOCK_HEIGHT + if count <= 3 { count as u16 } else { 1 }
        );
        let area = Rect::new(0, 0, 80, app.dock_h);
        let mut buf = Buffer::empty(area);
        draw_dock(&mut buf, area, &app);
        let rows: Vec<String> = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        assert!(rows.iter().any(|r| r.starts_with("> ")), "{rows:?}");
        // A running worker gets a second, progress-bar row. Since the
        // two-row redesign that row is not the old inline "    ▕"
        // bar (which sat after the name on the agent row): it is
        // drawn on its own line, indented to the agent-id column so
        // the bar lines up under the name. Assert that contract —
        // exactly one detail row per running worker while the
        // detailed layout applies (<= 3 agents), and none past it.
        let detail: Vec<usize> = (0..rows.len())
            .filter(|&i| rows[i].trim_start().starts_with('▕'))
            .collect();
        assert_eq!(detail.len(), if count <= 3 { count } else { 0 }, "{rows:?}");
        for (k, i) in detail.iter().enumerate() {
            // The bar starts in the same column as the agent id on the
            // row above. Compare display columns (char positions, not
            // byte offsets — the spinner glyph is 3 bytes, 1 column).
            let prev: Vec<char> = rows[i - 1].chars().collect();
            let cur: Vec<char> = rows[*i].chars().collect();
            let bar_col = cur.iter().position(|c| *c == '▕').unwrap();
            let id: Vec<char> = format!("a{k}").chars().collect();
            let id_col = (0..=prev.len() - id.len()).find(|&s| prev[s..s + id.len()] == id[..]);
            assert_eq!(
                Some(bar_col),
                id_col,
                "the bar must align with the agent id: {rows:?}"
            );
        }
    }
    app.agents_view
        .refresh(&snapshot[..1], std::time::Instant::now());
    app.term_rows = 23;
    assert_eq!(wanted_dock_height(&app), DOCK_HEIGHT);
    app.term_rows = 40;
    seed_input(&mut app, "/");
    assert!(!app.palette.is_none());
    assert_eq!(wanted_dock_height(&app), DOCK_HEIGHT);
}

/// With a dropdown open the strip must not steal a row from it —
/// the slack formula used to count the input box as 2 rows when it
/// is 3, so the strip took a row anyway and the menu rendered one
/// entry short of its budget.
#[test]
fn overlay_keeps_its_full_height_at_real_dock_height() {
    let now = std::time::Instant::now();
    let mut app = mkapp();
    let (_d, e) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
    app.agents_view.refresh(&[e], now);
    app.term_rows = 40;
    seed_input(&mut app, "/");
    assert!(app.palette.is_some(), "sanity: palette should be open");

    let area = Rect::new(0, 0, 80, DOCK_HEIGHT);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let rows: Vec<String> = (0..area.height)
        .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
        .collect();

    assert!(
        !rows.iter().any(|r| r.contains("● agents")),
        "at DOCK_HEIGHT the overlay needs every slack row, so the \
         strip must hide rather than shrink it: {rows:#?}"
    );
    assert!(rows.iter().any(|r| r.starts_with("> ")), "{rows:#?}");
    assert_eq!(wanted_dock_height(&mkapp()), 10);
    assert!(
        rows[8].contains("session ") && rows[9].contains("profile: "),
        "{rows:#?}"
    );
}

/// ORC-01/02: a plain TUI session — no config, no `--tools` — must
/// come up as an orchestrator AND actually have the restricted
/// registry applied to its agent. Without this the startup swap
/// could be deleted entirely and the suite would stay green while
/// the interactive main agent silently kept its full file/shell
/// toolset, which is the one regression this feature exists to
/// prevent.
#[test]
fn default_session_starts_as_a_restricted_orchestrator() {
    use crate::config::ExperimentalConfig;

    let decision = startup_orchestrator_decision(&ExperimentalConfig::default(), &[]);
    assert_eq!(
        decision,
        OrchestratorDecision {
            on: true,
            note: None
        },
        "a bare session must default to orchestrator mode"
    );

    // ...and applying it must really restrict the agent.
    let dir = tmp_dir();
    let mut agent = agent_with_id(&dir, "sess-default-orc", HooksConfig::default());
    agent.context.tools = agent.registry.all_specs();
    assert!(agent.registry.get("bash").is_some(), "sanity: starts full");

    let mut app = mkapp();
    apply_orchestrator_mode(&mut app, &mut agent, decision.on);
    assert_eq!(agent.registry.names(), interactive_orchestrator_names());
    for t in ["write", "edit"] {
        assert!(
            agent.registry.get(t).is_none(),
            "`{t}` must be gone in the default session"
        );
    }
}

/// An explicit `--tools` allowlist is a RESTRICTION. The
/// orchestrator registry is a closed list that ignores it, so
/// applying the default on top would discard the restriction and
/// hand the model an `agent` tool whose children run the full
/// standard set — a restriction flag that grants more.
#[test]
fn explicit_tools_allowlist_suppresses_the_orchestrator_default() {
    use crate::config::ExperimentalConfig;
    let allow = vec!["read".to_string(), "grep".to_string()];

    // Default (implicit) orchestrator yields to the allowlist.
    let d = startup_orchestrator_decision(&ExperimentalConfig::default(), &allow);
    assert_eq!(
        d,
        OrchestratorDecision {
            on: false,
            note: None
        }
    );

    // An explicit `orchestrator = true` still wins, but says so.
    let explicit_on = ExperimentalConfig {
        orchestrator: Some(true),
        ..Default::default()
    };
    let d = startup_orchestrator_decision(&explicit_on, &allow);
    assert!(d.on);
    assert!(d.note.is_some(), "a conflict must never be silent");

    // An explicit `false` is off either way, with no note.
    let explicit_off = ExperimentalConfig {
        orchestrator: Some(false),
        ..Default::default()
    };
    assert_eq!(
        startup_orchestrator_decision(&explicit_off, &allow),
        OrchestratorDecision {
            on: false,
            note: None
        }
    );
    assert_eq!(
        startup_orchestrator_decision(&explicit_off, &[]),
        OrchestratorDecision {
            on: false,
            note: None
        }
    );
}

/// Every mid-session registry rebuild (`/new`, `/resume`,
/// `/import`, `/fork`, `/orchestrator off`) must reproduce what
/// startup built. `standard_with_allowlist(&[])` returns the BARE
/// standard set, so calling it directly on an empty allowlist
/// silently dropped `list_agents`/`stop_agent`/`send_message` for
/// the rest of the session — the agent could dispatch children and
/// then never list or stop them.
#[test]
fn tui_registry_keeps_control_tools_when_no_allowlist() {
    let built = tui_registry(&[], None).expect("empty allowlist is always valid");
    assert_eq!(
        built.names(),
        {
            let mut n = crate::tool::ToolRegistry::standard_with_control().names();
            n.retain(|t| t != "job_wait");
            n
        },
        "rebuild must match what startup installs"
    );
    for t in ["list_agents", "stop_agent", "send_message"] {
        assert!(built.get(t).is_some(), "control tool `{t}` was dropped");
    }
}

/// With an explicit `--tools` allowlist the control tools are NOT
/// added: they are only meaningful on the unrestricted set, and the
/// user asked for exactly these tools.
#[test]
fn tui_registry_honours_an_explicit_allowlist() {
    let built =
        tui_registry(&["read".to_string(), "grep".to_string()], None).expect("known tool names");
    assert_eq!(built.names(), vec!["grep", "read"]);
    assert!(built.get("send_message").is_none());
    assert!(built.get("agent").is_none());
}

// ── MCP wiring ──────────────────────────────────────────────────
//
// These need real connections (the manager owns processes), so they
// run a small runtime of their own: the tests are synchronous like
// the rest of this module, and the runtime must outlive the clients'
// reader tasks.

#[cfg(unix)]
fn mcp_fixture(rt: &tokio::runtime::Runtime) -> Arc<crate::mcp::manager::McpManager> {
    use crate::mcp::manager::{testing::fake_server, ManagerOptions, McpManager};
    Arc::new(rt.block_on(McpManager::connect(
        vec![fake_server("fs", "", &["read_file", "write.file"])],
        ManagerOptions::default(),
    )))
}

#[cfg(unix)]
const MCP_NAMES: [&str; 2] = ["mcp__fs__read_file", "mcp__fs__write_file"];

#[cfg(unix)]
fn names_with_mcp(registry: &ToolRegistry) -> Vec<String> {
    registry
        .names()
        .into_iter()
        .filter(|n| n.starts_with("mcp__"))
        .collect()
}

/// Trap 1. MCP tools are registered before orchestrator mode saves
/// the registry, so: on → exactly the orchestrator closed list
/// (untouched, no MCP tools); off → the MCP tools are back; and again.
#[cfg(unix)]
#[test]
fn mcp_tools_stay_out_of_orchestrator_mode_and_survive_leaving_it() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut app = mkapp();
    app.mcp = mcp_fixture(&rt);

    let dir = tmp_dir();
    let mut agent = agent_with_id(&dir, "sess-mcp-orch", HooksConfig::default());
    agent.registry = rebuild_registry(&app);
    assert_eq!(names_with_mcp(&agent.registry), MCP_NAMES);

    for _ in 0..2 {
        apply_orchestrator_mode(&mut app, &mut agent, true);
        assert_eq!(
            agent.registry.names(),
            interactive_orchestrator_names(),
            "orchestrator mode must stay exactly the closed list"
        );
        assert!(agent
            .context
            .tools
            .iter()
            .all(|t| !t.name.starts_with("mcp__")));

        apply_orchestrator_mode(&mut app, &mut agent, false);
        assert_eq!(names_with_mcp(&agent.registry), MCP_NAMES);
        assert!(agent.registry.get("bash").is_some());
        assert!(agent
            .context
            .tools
            .iter()
            .any(|t| t.name == "mcp__fs__read_file"));
    }
    rt.block_on(app.mcp.shutdown());
}

/// Trap 2. The five rebuild sites (`/new`, `/resume`, `/import`,
/// `/fork`, startup resume) all call `rebuild_registry`; this is the
/// behaviour they depend on — a rebuild keeps MCP tools and keeps
/// the control tools — and the next test pins that nobody bypasses it.
#[cfg(unix)]
#[test]
fn a_rebuilt_registry_keeps_mcp_and_control_tools() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut app = mkapp();
    app.mcp = mcp_fixture(&rt);
    let pids = app.mcp.pids();

    for _ in 0..3 {
        let rebuilt = rebuild_registry(&app);
        assert_eq!(names_with_mcp(&rebuilt), MCP_NAMES);
        assert!(
            rebuilt.get("list_agents").is_some(),
            "control tools must survive too"
        );
    }
    assert_eq!(app.mcp.pids(), pids, "a rebuild must reuse the connections");

    // And with orchestrator on at the time of the rebuild, the way
    // `/new` does it: reset the saved registry, rebuild, re-apply.
    app.orchestrator = true;
    let dir = tmp_dir();
    let mut agent = agent_with_id(&dir, "sess-mcp-new", HooksConfig::default());
    agent.registry = rebuild_registry(&app);
    app.saved_registry = None;
    apply_orchestrator_mode(&mut app, &mut agent, true);
    apply_orchestrator_mode(&mut app, &mut agent, false);
    assert_eq!(names_with_mcp(&agent.registry), MCP_NAMES);
    rt.block_on(app.mcp.shutdown());
}

/// Why the previous test is enough: the only way to lose MCP at a
/// rebuild is a site that builds the registry some other way. The
/// call below is the old per-site shape, which no site may use.
#[test]
fn no_rebuild_site_calls_tui_registry_directly() {
    fn collect(dir: &std::path::Path, out: &mut String) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .expect("read tui dir")
            .map(|e| e.expect("dir entry").path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                collect(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs")
                && path.file_name().is_some_and(|n| n != "tests.rs")
            {
                out.push_str(&std::fs::read_to_string(&path).expect("read tui source"));
            }
        }
    }
    let root = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src/mode/tui"));
    let mut production = std::fs::read_to_string(root.with_extension("rs")).expect("read tui.rs");
    collect(root, &mut production);
    let needle = ["tui_registry(", "&app"].concat();
    assert_eq!(
        production.matches(&needle).count(),
        1,
        "only `rebuild_registry` may call tui_registry with the app's state; \
         any other rebuild site silently drops MCP tools"
    );
}

/// Trap 4. An allowlist narrows: it never gains MCP tools, even if
/// a connected manager reaches `tui_registry`.
#[cfg(unix)]
#[test]
fn a_tools_allowlist_never_gains_mcp_tools() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mcp = mcp_fixture(&rt);
    let built = tui_registry(&["read".to_string(), "grep".to_string()], Some(&mcp))
        .expect("known tool names");
    assert_eq!(built.names(), vec!["grep", "read"]);
    rt.block_on(mcp.shutdown());
}

#[test]
fn footer_prioritizes_numeric_context_and_cache_over_decoration() {
    use crate::event::CacheSample;
    let mut app = mkapp();
    app.active_profile = "default".into();
    app.account_id = "@test".into();
    app.orchestrator = true;
    app.model = "claude-opus-4-7".into();
    app.context_chars = 2_000_000;
    app.set_footer_vendor(crate::vendor::pick_vendor(None, None, &app.model), "");
    app.endpoint_usage.input_tokens = 1_000_000; // includes calls that did not report hits
    app.endpoint_usage
        .record_cache_sample(Some(CacheSample { hits: 0, input: 20 }));
    let actual = |app: &App, width| stats_footer(app, width).to_string();
    assert!(actual(&app, 100).contains("ctx 50.0%/1.0M ███░░░ · cache 0.0%"));
    app.endpoint_usage.record_cache_sample(Some(CacheSample {
        hits: 20,
        input: 60,
    }));
    let wide = actual(&app, 100);
    assert!(wide.starts_with("claude-opus-4-7 · ctx "), "{wide}");
    assert!(
        wide.contains("cache 25.0% · profile: default · anthropic · ↑1.0M"),
        "{wide}"
    );
    assert_eq!(wide.matches("cache").count(), 1);
    let without_extra_cell = actual(&app, stats_footer(&app, 100).width() - 1);
    assert!(
        !without_extra_cell.contains(['█', '░']),
        "{without_extra_cell}"
    );
    assert_eq!(actual(&app, 32), "ctx 50.0%/1.0M · cache 25.0%");
    assert_eq!(actual(&app, 24), "50.0%/1.0M · cache 25.0%");
    for width in 0..100 {
        assert!(stats_footer(&app, width).width() <= width);
    }

    app.model = "no-such-model-東京".into();
    app.endpoint_usage.cache_sample = None;
    app.endpoint_usage.cache_read_tokens = 200;
    let unknown = actual(&app, 100);
    assert!(
        unknown.contains("ctx ?/128.0k") && unknown.contains("R200"),
        "{unknown}"
    );
    assert!(
        !unknown.contains("cache") && !unknown.contains(['█', '░']),
        "{unknown}"
    );
}

#[test]
fn location_footer_preserves_session_and_clips_unicode_fields() {
    let mut app = mkapp();
    app.session_id = "東京a123456789".into();
    let cwd = "~/作業/project-with-long-name";
    let branch = "feat/東京-long-branch";
    let wide = location_footer(&app, cwd, branch, 100).to_string();
    assert_eq!(
        wide,
        "~/作業/project-with-long-name (feat/東京-long-branch) · session 東京a12345"
    );
    let narrow = location_footer(&app, cwd, branch, 44).to_string();
    assert!(
        narrow.contains(" (feat/") && narrow.ends_with(" · session 東京a12345"),
        "{narrow}"
    );
    for width in 0..100 {
        assert!(location_footer(&app, cwd, branch, width).width() <= width);
    }
}

#[test]
fn location_footer_strips_bidi_override_from_names() {
    let mut app = mkapp();
    app.session_id = "ab\u{202e}cdefgh12".into();
    app.active_profile = "work\u{202e}\u{200b}x".into();
    let footer =
        location_footer(&app, "~/proj\u{202e}gpj.exe", "main\u{2066}x\u{2069}", 100).to_string();
    assert!(!footer.contains('\u{202e}'), "{footer:?}");
    assert!(
        !footer.contains(['\u{2066}', '\u{2069}', '\u{200b}']),
        "{footer:?}"
    );
    assert!(
        footer.contains("~/projgpj.exe (mainx)") && footer.contains("session abcdefgh"),
        "{footer:?}"
    );
    let stats = stats_footer(&app, 120).to_string();
    assert!(
        !stats.contains(['\u{202e}', '\u{200b}']) && stats.contains("profile: workx"),
        "{stats:?}"
    );
}

#[test]
fn status_line_shows_only_effective_effort_or_budget() {
    use crate::agent::thinking::ThinkingLevel::Xhigh;
    let mut app = mkapp();
    let switch = |app: &mut App, model: &str| {
        app.model = model.into();
        app.set_footer_vendor(crate::vendor::pick_vendor(None, None, model), "");
    };
    switch(&mut app, "claude-opus-5-5");
    assert_eq!(footer_effort(&app), None);
    app.thinking = Some(Xhigh);
    assert_eq!(footer_effort(&app).as_deref(), Some("effort:xhigh"));
    switch(&mut app, "claude-opus-4-6");
    assert_eq!(footer_effort(&app).as_deref(), Some("effort:high"));
    switch(&mut app, "claude-3-7-sonnet-latest");
    assert_eq!(footer_effort(&app).as_deref(), Some("thinking:16.4k"));
    switch(&mut app, "gpt-5");
    assert_eq!(footer_effort(&app).as_deref(), Some("effort:high"));
    switch(&mut app, "gpt-4o");
    assert_eq!(footer_effort(&app), None);
    app.api_kind = None;
    let minimax_base = "https://api.minimaxi.com/anthropic";
    let switch_minimax = |app: &mut App, model: &str| {
        app.model = model.into();
        app.set_footer_vendor(
            crate::vendor::pick_vendor(None, Some(minimax_base), model),
            minimax_base,
        );
    };
    switch_minimax(&mut app, "MiniMax-M3.1-Flash");
    assert_eq!(footer_effort(&app).as_deref(), Some("effort:xhigh"));
    switch_minimax(&mut app, "MiniMax-M3");
    assert_eq!(footer_effort(&app), None); // M3 has no depth control.
    app.api_kind = Some(crate::provider::ApiKind::Anthropic);
    switch(&mut app, "gpt-5");
    // This adapter writes the vendor's explicit reasoning_effort even
    // when the chosen wire is Anthropic.
    assert_eq!(footer_effort(&app).as_deref(), Some("effort:high"));
}

/// ORC-05: the status badge marks the deviation, not the default.
/// Orchestrator mode is the default main flow, so it gets NO badge;
/// turning it off surfaces `⎈ solo`.
#[test]
fn status_line_shows_solo_segment_when_orchestrator_off() {
    let mut app = mkapp();
    app.orchestrator = false;
    let area = Rect::new(0, 0, 80, 24);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let all: String = (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all.contains("⎈ solo"), "{all}");
}

#[test]
fn status_line_omits_mode_segment_in_default_orchestrator_mode() {
    let app_on = {
        let mut a = mkapp();
        a.orchestrator = true;
        a
    };
    let app_off = {
        let mut a = mkapp();
        a.orchestrator = false;
        a
    };
    let area = Rect::new(0, 0, 80, 24);

    let mut buf_on = Buffer::empty(area);
    draw_dock(&mut buf_on, area, &app_on);
    let mut buf_off = Buffer::empty(area);
    draw_dock(&mut buf_off, area, &app_off);

    let render = |buf: &Buffer| -> String {
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let on_text = render(&buf_on);
    let off_text = render(&buf_off);
    assert!(
        !on_text.contains('⎈'),
        "no badge in the default mode: {on_text}"
    );
    assert!(off_text.contains("⎈ solo"), "{off_text}");
}

/// Only a plain `y` allows a sudo command; refusing is the default
/// (Enter, Esc, n), Ctrl-C refuses, and anything else is ignored
/// rather than typed into the input box.
#[test]
fn sudo_prompt_only_a_plain_y_allows() {
    let k = |code, mods| KeyEvent::new(code, mods);
    assert_eq!(
        sudo_key_decision(k(KeyCode::Char('y'), KeyModifiers::NONE)),
        Some(true)
    );
    assert_eq!(
        sudo_key_decision(k(KeyCode::Char('Y'), KeyModifiers::SHIFT)),
        Some(true)
    );
    for refuse in [
        k(KeyCode::Char('n'), KeyModifiers::NONE),
        k(KeyCode::Enter, KeyModifiers::NONE),
        k(KeyCode::Esc, KeyModifiers::NONE),
        k(KeyCode::Char('c'), KeyModifiers::CONTROL),
    ] {
        assert_eq!(sudo_key_decision(refuse), Some(false), "{refuse:?}");
    }
    for ignored in [
        k(KeyCode::Char('x'), KeyModifiers::NONE),
        k(KeyCode::Char('y'), KeyModifiers::CONTROL),
        k(KeyCode::Up, KeyModifiers::NONE),
    ] {
        assert_eq!(sudo_key_decision(ignored), None, "{ignored:?}");
    }
}

// ── The pending (Queued) area for manual steers ─────────────────

/// The whole dock, one plain-string row per terminal line.
fn dock_rows(app: &App) -> Vec<String> {
    let area = Rect::new(0, 0, 80, 24);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, app);
    (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

/// Enter mid-stream parks the message in the ledger and notifies
/// the running turn — and the notification is only a claim: the
/// text is still in the ledger (so it is still in the dock and
/// still takeable with ↑) until the turn actually takes it.
/// Nothing here can echo: `steer_manual` has no `Term`.
#[test]
fn steer_manual_parks_the_message_and_notifies_without_consuming() {
    let app = mkapp();
    let (tx, mut rx) = mpsc::channel::<SteerMessage>(4);
    steer_manual(&app, Some(&tx), "check the logs".into());
    assert_eq!(
        app.steer_ledger.len(),
        1,
        "sending the marker is not consumption"
    );
    assert_eq!(
        app.steer_ledger.preview(3).shown,
        vec!["check the logs".to_string()]
    );

    let (id, marker_ledger) = match rx.try_recv().expect("the running turn is notified") {
        SteerMessage::ManualSteer { id, ledger } => (id, ledger),
        other => panic!("expected a ManualSteer marker, got {other:?}"),
    };
    // The turn's take — the same ledger the dock reads.
    assert_eq!(marker_ledger.take(id).as_deref(), Some("check the logs"));
    assert!(
        app.steer_ledger.is_empty(),
        "consumed exactly once: the dock row goes with it"
    );
    assert_eq!(
        marker_ledger.take(id),
        None,
        "and the marker cannot take it twice"
    );
}

/// No live turn (the receiver is gone): the message still waits
/// in the ledger rather than vanishing, and ↑ can take it.
#[test]
fn steer_manual_without_a_live_turn_still_parks_the_message() {
    let app = mkapp();
    steer_manual(&app, None, "late message".into());
    assert_eq!(
        app.steer_ledger.len(),
        1,
        "a message with nowhere to go still waits"
    );
    assert_eq!(
        app.steer_ledger.take_all(),
        vec!["late message".to_string()]
    );
}

/// ↑ on the first editor line takes every waiting message back,
/// in the original order, in front of the draft — the point of
/// the whole feature: the text returns for editing, and the turn's
/// take can no longer get it.
#[test]
fn up_on_first_line_retrieves_waiting_steers_in_order_before_the_draft() {
    let mut app = mkapp();
    app.steer_ledger.enqueue("first steer".into());
    app.steer_ledger.enqueue("second steer".into());
    seed_input(&mut app, "draft");

    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Up)),
        KeyAction::Nothing
    ));
    assert_eq!(
        app.input.as_string(),
        "first steer\nsecond steer\ndraft",
        "retrieved in original order, draft still behind them"
    );
    assert_eq!(
        app.input.cursor(),
        (1, "second steer".len()),
        "cursor at the end of the retrieved text, above the draft"
    );
    assert!(
        app.steer_ledger.is_empty(),
        "retrieval consumed them — the turn can no longer take them"
    );

    // With nothing waiting, ↑ is the ordinary editor key again.
    let before = app.input.as_string();
    interpret_key(&mut app, key(KeyCode::Up));
    assert_eq!(
        app.input.as_string(),
        before,
        "no pending messages: the buffer is untouched"
    );
    assert_eq!(
        app.input.cursor().0,
        0,
        "and Up moves between lines as before"
    );
    assert!(
        app.input.history_position().is_none(),
        "history is empty here, so nothing to walk"
    );
}

/// An empty editor takes a waiting message straight in.
#[test]
fn up_retrieves_into_an_empty_editor() {
    let mut app = mkapp();
    app.steer_ledger.enqueue("taken back".into());
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Up)),
        KeyAction::Nothing
    ));
    assert_eq!(app.input.as_string(), "taken back");
    assert!(app.steer_ledger.is_empty());
}

/// Nothing pending: the history walk is exactly what it was —
/// the new key must not shadow it.
#[test]
fn up_without_waiting_messages_still_walks_the_history() {
    let mut app = mkapp();
    app.input.push_history("older prompt");
    interpret_key(&mut app, key(KeyCode::Up));
    assert_eq!(app.input.as_string(), "older prompt");
    assert!(
        app.input.history_position().is_some(),
        "plain history recall, untouched"
    );
}

/// Off the first line Up still moves between lines — retrieval
/// only ever fires on row zero, and only for a plain ↑.
#[test]
fn up_off_first_line_moves_between_lines_and_shift_up_is_not_a_retrieve() {
    let mut app = mkapp();
    app.steer_ledger.enqueue("waiting".into());
    app.input.insert_str("one\ntwo"); // cursor lands on row 1
    assert_eq!(app.input.cursor().0, 1, "precondition: not the first line");

    interpret_key(&mut app, key(KeyCode::Up));
    assert_eq!(app.input.cursor().0, 0, "line navigation first");
    assert_eq!(app.steer_ledger.len(), 1, "row 1 does not retrieve");

    // Shift+Up has its own bindings; it must not become a retrieve.
    interpret_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
    assert_eq!(
        app.steer_ledger.len(),
        1,
        "only a plain ↑ takes messages back"
    );
}

/// The dock area itself: header, at most three previews, the
/// remainder count, and positioned directly above the status strip
/// (the chat / thinking / command line). The dock grows for it
/// instead of squeezing the input box.
#[test]
fn queued_area_shows_three_previews_and_the_remainder_above_the_status_strip() {
    let mut app = mkapp();
    for i in 0..5 {
        app.steer_ledger.enqueue(format!("message number {i}"));
    }
    app.turn_started_at = Some(std::time::Instant::now());

    let rows = dock_rows(&app);
    let queued_at = rows
        .iter()
        .position(|r| r.contains("Queued"))
        .expect("the area is shown");
    let status_at = rows
        .iter()
        .position(|r| r.contains("thinking"))
        .expect("the status strip is drawn");
    assert!(
        queued_at < status_at,
        "Queued sits above the chat/thinking/command line"
    );

    let body = rows.join("\n");
    assert!(body.contains("message number 0"), "first preview");
    assert!(body.contains("message number 1"), "second preview");
    assert!(body.contains("message number 2"), "third preview");
    assert!(
        !body.contains("message number 3"),
        "previews are bounded at three"
    );
    assert!(
        !body.contains("message number 4"),
        "previews are bounded at three"
    );
    assert!(
        body.contains("+2 more"),
        "the remainder is counted, not shown"
    );

    assert_eq!(
        wanted_dock_height(&app),
        DOCK_HEIGHT + 5,
        "header + 3 previews + remainder = 5 dock-growth rows"
    );
}

/// Empty means hidden; so does an open overlay — the menu wins
/// the dock, exactly like the compaction bar.
#[test]
fn queued_area_is_hidden_when_empty_or_under_an_overlay() {
    let mut app = mkapp();
    assert!(
        dock_rows(&app).iter().all(|r| !r.contains("Queued")),
        "nothing waiting: no area at all"
    );
    assert_eq!(wanted_dock_height(&app), DOCK_HEIGHT, "and no dock growth");

    app.steer_ledger.enqueue("waiting".into());
    assert!(
        dock_rows(&app).iter().any(|r| r.contains("Queued")),
        "a waiting message shows"
    );
    assert_eq!(
        wanted_dock_height(&app),
        DOCK_HEIGHT + 2,
        "header + one preview"
    );

    app.palette = Some(crate::render::menu::MenuState::new(Vec::new()));
    assert!(
        dock_rows(&app).iter().all(|r| !r.contains("Queued")),
        "the overlay owns the dock"
    );
    assert_eq!(
        wanted_dock_height(&app),
        DOCK_HEIGHT,
        "and the dock collapses for it"
    );
}

// ── todo-0.19.1 §5: force-insert a Queued prompt (T6) ──────────────

/// T6-1: a running request AND something queued — the chord cancels
/// the old request (its token fires, `turn_was_cancelled` set) and
/// queues exactly ONE merged prompt. The queued text leaves the
/// ledger before the merge is queued, so the turn-done drain starts
/// the merge once and finds nothing else: no duplicate of either
/// half, no lost message.
#[tokio::test]
async fn t6_1_force_insert_cancels_the_request_and_sends_one_merged_prompt() {
    let mut app = mkapp();
    app.status = Status::Streaming;
    app.turn_prompt = Some("answer the first question".into());
    // Still awaiting its first reply: not in the context yet, so the
    // merge is the only way it reaches the model.
    app.pending_chat = Some(pending_chat("answer the first question"));
    app.steer_ledger.enqueue("queued follow-up".into());
    let _g = send_guard();

    let token = CancellationToken::new();
    let mut cancel = Some(token.clone());
    let mut follow_up: VecDeque<QueuedTurn> = VecDeque::new();
    let agent_slot: Arc<Mutex<Option<Agent>>> = Arc::new(Mutex::new(None));
    let mut ag_rx = None;
    let mut steer_tx = None;
    let mut turn_task = None;
    let mut term = test_term();

    handle_action(
        KeyAction::ForceInsertQueued,
        &mut app,
        &mut term,
        &agent_slot,
        &mut ag_rx,
        &mut steer_tx,
        &mut follow_up,
        &mut cancel,
        &mut turn_task,
    )
    .await
    .expect("force-insert does not fail");

    assert!(token.is_cancelled(), "the old request receives the cancel");
    assert!(app.turn_was_cancelled, "and is marked aborted, Esc-style");
    assert!(
        app.steer_ledger.is_empty(),
        "the queued prompt left the queue — it cannot start on its own too"
    );
    assert_eq!(follow_up.len(), 1, "exactly ONE merged prompt is queued");

    // The turn-done drain, verbatim: the merge starts, once.
    let mut reports = VecDeque::new();
    let next = pick_with_registry(None, &mut follow_up, &mut reports, None, &app.steer_ledger)
        .expect("the merged prompt starts the next turn");
    let merged = next.text().to_string();
    assert_eq!(
        merged.matches("answer the first question").count(),
        1,
        "{merged}"
    );
    assert!(merged.contains("queued follow-up"), "{merged}");
    assert!(app.pending_chat.is_none(), "no draft left to recover twice");
    assert_eq!(
        pick_with_registry(None, &mut follow_up, &mut reports, None, &app.steer_ledger),
        None,
        "nothing else waits — the merged prompt was sent exactly once"
    );
}

/// T6-2: without a queued prompt the chord does nothing at all —
/// streaming or idle: no error, no request, no cancel flag, and the
/// queue (when there is one but no request running) stays untouched.
#[test]
fn t6_2_force_insert_without_a_queue_does_nothing() {
    let k = |code, mods| KeyEvent::new(code, mods);
    let chord = k(KeyCode::Char('q'), KeyModifiers::CONTROL);

    // Streaming, but nothing queued.
    let mut app = mkapp();
    app.status = Status::Streaming;
    app.turn_prompt = Some("current".into());
    assert!(
        matches!(interpret_key(&mut app, chord), KeyAction::Nothing),
        "no queue: the chord is a no-op"
    );
    assert!(!app.turn_was_cancelled, "the running request is untouched");
    assert!(app.steer_ledger.is_empty());

    // Something queued, but no request running (cancellable).
    let mut app = mkapp();
    app.status = Status::Idle;
    app.steer_ledger.enqueue("waiting".into());
    assert!(
        matches!(interpret_key(&mut app, chord), KeyAction::Nothing),
        "no cancellable request: the chord is a no-op"
    );
    assert!(!app.turn_was_cancelled);
    assert_eq!(
        app.steer_ledger.len(),
        1,
        "the queue is untouched — it still starts as an ordinary turn"
    );
}

/// T6-3: the hint names the LIVE binding and the LIVE binding is the
/// only chord that triggers — rebind in settings, and both follow.
#[test]
fn t6_3_rebind_syncs_the_queued_hint_and_the_trigger() {
    let k = |code, mods| KeyEvent::new(code, mods);
    let mut app = mkapp();
    app.status = Status::Streaming;
    app.steer_ledger.enqueue("waiting".into());

    // Default: Ctrl+Q triggers and the hint says so.
    assert!(matches!(
        interpret_key(&mut app, k(KeyCode::Char('q'), KeyModifiers::CONTROL)),
        KeyAction::ForceInsertQueued
    ));
    let row = dock_rows(&app)
        .into_iter()
        .find(|r| r.contains("Queued"))
        .expect("the Queued area is shown");
    assert!(row.contains("ctrl+q"), "default chord named: {row}");

    // Rebind to Ctrl+B.
    app.bindings.set(
        crate::keys::ActionId::ForceInsertQueued,
        crate::keys::KeySpec {
            code: KeyCode::Char('b'),
            mods: KeyModifiers::CONTROL,
        },
    );
    assert!(
        matches!(
            interpret_key(&mut app, k(KeyCode::Char('b'), KeyModifiers::CONTROL)),
            KeyAction::ForceInsertQueued
        ),
        "the new chord triggers"
    );
    assert!(
        !matches!(
            interpret_key(&mut app, k(KeyCode::Char('q'), KeyModifiers::CONTROL)),
            KeyAction::ForceInsertQueued
        ),
        "the old chord no longer triggers"
    );
    let row = dock_rows(&app)
        .into_iter()
        .find(|r| r.contains("Queued"))
        .expect("the Queued area is still shown");
    assert!(row.contains("ctrl+b"), "hint follows the rebind: {row}");
    assert!(!row.contains("ctrl+q"), "the stale chord is gone: {row}");

    // Not offered while idle: no hint either (nothing to cancel).
    app.status = Status::Idle;
    let row = dock_rows(&app)
        .into_iter()
        .find(|r| r.contains("Queued"))
        .expect("the queue itself still shows");
    assert!(!row.contains("ctrl+b"), "hint only while offered: {row}");
}

/// T6-4: executed tools are NOT rolled back or replayed. The cancel
/// only ever reaches the request's token — `force_insert` has no path
/// to the agent at all — so a tool result already in the context
/// survives the merge untouched, and the merged prompt states that
/// boundary instead of pretending the turn never happened.
#[tokio::test]
async fn t6_4_force_insert_keeps_executed_tool_results_in_the_context() {
    let dir = tmp_dir();
    let mut agent = agent_with_id(&dir, "t6-4", HooksConfig::default());
    agent
        .context
        .push_tool_result("call-1", "the tool already ran", false);
    let agent_slot: Arc<Mutex<Option<Agent>>> = Arc::new(Mutex::new(Some(agent)));

    let mut app = mkapp();
    app.status = Status::Streaming;
    app.turn_prompt = Some("run the tests".into());
    app.steer_ledger.enqueue("now fix the failing one".into());
    let token = CancellationToken::new();
    let mut cancel = Some(token.clone());
    let mut follow_up: VecDeque<QueuedTurn> = VecDeque::new();
    let mut ag_rx = None;
    let mut steer_tx = None;
    let mut turn_task = None;
    let mut term = test_term();

    handle_action(
        KeyAction::ForceInsertQueued,
        &mut app,
        &mut term,
        &agent_slot,
        &mut ag_rx,
        &mut steer_tx,
        &mut follow_up,
        &mut cancel,
        &mut turn_task,
    )
    .await
    .expect("force-insert does not fail");
    assert!(token.is_cancelled());

    {
        let g = agent_slot.lock().await;
        let kept = g.as_ref().expect("the agent is still there");
        assert_eq!(
            kept.context.messages.len(),
            1,
            "the executed tool result is neither rolled back nor replayed"
        );
        match &kept.context.messages[0] {
            crate::agent::context::ContextMessage::Tool {
                tool_call_id,
                content,
                ..
            } => {
                assert_eq!(tool_call_id, "call-1");
                assert_eq!(content, "the tool already ran");
            }
            other => panic!("expected the tool result to survive, got {other:?}"),
        }
    }
    let merged = follow_up.front().expect("one merged prompt").text();
    assert!(
        merged.contains("此前工具结果保留"),
        "the merge states the tool boundary honestly: {merged}"
    );
    // Tools ran, so the prompt was committed and is in the context:
    // the merge must not repeat it (todo-0.19.1 §5 duplicate).
    assert!(!merged.contains("run the tests"), "{merged}");
    assert!(merged.contains("now fix the failing one"), "{merged}");
}

/// T6-5 (the decided boundary): only the FIRST queued item merges.
/// The rest keep their queue order and start as ordinary turns, so
/// nothing is dropped and nothing beyond the first is force-inserted.
#[test]
fn t6_5_force_insert_merges_only_the_first_queued_item() {
    let mut app = mkapp();
    app.status = Status::Streaming;
    app.turn_prompt = Some("the running prompt".into());
    app.pending_chat = Some(pending_chat("the running prompt"));
    app.steer_ledger.enqueue("first queued".into());
    app.steer_ledger.enqueue("second queued".into());
    app.steer_ledger.enqueue("third queued".into());
    let _g = send_guard();
    let token = CancellationToken::new();
    let mut follow_up: VecDeque<QueuedTurn> = VecDeque::new();

    assert!(force_insert(&mut app, Some(&token), &mut follow_up, None));
    assert!(token.is_cancelled());
    assert_eq!(
        app.steer_ledger.len(),
        2,
        "only the first item left the queue"
    );
    assert_eq!(follow_up.len(), 1, "exactly one merge");
    let merged = follow_up.front().unwrap().text().to_string();
    assert!(merged.contains("the running prompt") && merged.contains("first queued"));
    assert!(!merged.contains("second queued") && !merged.contains("third queued"));

    // The turn-done drain: merge first, then the rest FIFO — and once
    // the first is taken, a second force-insert refuses (the request
    // it would cancel is already the cancelled one).
    let mut reports = VecDeque::new();
    let mut pick = |slot: &mut VecDeque<QueuedTurn>,
                    ledger: &std::sync::Arc<crate::steer_ledger::SteerLedger>| {
        pick_with_registry(None, slot, &mut reports, None, ledger)
    };
    let first = pick(&mut follow_up, &app.steer_ledger).unwrap();
    assert!(first.text().contains("first queued"));
    assert!(
        !force_insert(&mut app, Some(&token), &mut follow_up, None),
        "the cancelled request cannot be force-inserted into again"
    );
    let second = pick(&mut follow_up, &app.steer_ledger).unwrap();
    assert!(is_chat(&second, "second queued"), "{second:?}");
    let third = pick(&mut follow_up, &app.steer_ledger).unwrap();
    assert!(is_chat(&third, "third queued"), "{third:?}");
    assert_eq!(pick(&mut follow_up, &app.steer_ledger), None);
}

/// T6-6 (todo-0.19.1 §5 duplicate): once the running prompt is in the
/// context — committed chat, or a non-chat turn pushed at start — the
/// merged resend carries only the queued prompt (plus the boundary
/// note). Nothing queued is lost and the rest of the queue keeps order.
#[test]
fn t6_6_force_insert_does_not_repeat_a_prompt_already_in_context() {
    for committed_chat in [true, false] {
        let mut app = mkapp();
        app.status = Status::Streaming;
        app.turn_prompt = Some("the old prompt".into());
        if committed_chat {
            // The first reply arrived: `ChatCommitted` moved the
            // prompt into history (and the context).
            app.pending_chat = Some(pending_chat("the old prompt"));
            assert!(commit_pending_chat(&mut app).is_some());
        }
        app.steer_ledger
            .enqueue("new line one\nnew line two".into());
        app.steer_ledger.enqueue("second queued".into());
        let _g = send_guard();
        let token = CancellationToken::new();
        let mut follow_up: VecDeque<QueuedTurn> = VecDeque::new();
        assert!(force_insert(&mut app, Some(&token), &mut follow_up, None));
        let merged = follow_up.front().unwrap().text().to_string();
        assert!(!merged.contains("the old prompt"), "{merged}");
        assert!(merged.contains("new line one\nnew line two"), "{merged}");
        assert!(merged.contains("此前工具结果保留"), "{merged}");
        assert!(!merged.contains("second queued"), "{merged}");
        assert_eq!(app.steer_ledger.len(), 1, "the rest stays queued");
        assert!(app.pending_chat.is_none());
        assert!(token.is_cancelled() && app.turn_was_cancelled);
    }
}

/// `merge_force_insert` itself: the old prompt appears at most once,
/// and only when the caller says the model has not seen it.
#[test]
fn t6_7_merge_force_insert_includes_the_old_prompt_only_when_unseen() {
    let unseen = merge_force_insert("old", "new");
    assert_eq!(unseen.matches("old").count(), 1, "{unseen}");
    assert!(unseen.starts_with("old") && unseen.ends_with("new"));
    let seen = merge_force_insert("", "new");
    assert!(seen.ends_with("\n\nnew"), "{seen}");
    assert!(seen.contains("not repeated"), "{seen}");
}

/// The idle pick starts the oldest waiting steer as a Chat turn —
/// text and draft identical, so the delayed-echo / Esc-withdraw
/// convention from the previous step applies — in FIFO order.
#[test]
fn pick_follow_up_starts_waiting_steers_as_chat_turns_in_order() {
    let _g = send_guard();
    let ledger = crate::steer_ledger::SteerLedger::default();
    ledger.enqueue("first steer".into());
    ledger.enqueue("second steer".into());
    let mut slot = VecDeque::new();
    let mut reports = VecDeque::new();

    let first = pick_with_registry(None, &mut slot, &mut reports, None, &ledger)
        .expect("a waiting steer starts the next turn");
    assert!(
        is_chat(&first, "first steer"),
        "as a Chat turn: no echo before the first reply, Esc puts it back"
    );
    let second = pick_with_registry(None, &mut slot, &mut reports, None, &ledger)
        .expect("the second one follows");
    assert!(
        is_chat(&second, "second steer"),
        "FIFO: the older message first"
    );
    assert!(
        pick_with_registry(None, &mut slot, &mut reports, None, &ledger).is_none(),
        "and then nothing"
    );
    assert!(ledger.is_empty());
}

/// A line already waiting in `follow_up_slot` is older than a
/// steer that arrived afterwards: the pick keeps it ahead, the
/// same rule `steer_or_queue` used to enforce by refusing the
/// channel send.
#[test]
fn an_older_queued_line_starts_before_a_waiting_steer() {
    let _g = send_guard();
    let ledger = crate::steer_ledger::SteerLedger::default();
    ledger.enqueue("typed later".into());
    let mut slot = VecDeque::new();
    slot.push_back(QueuedTurn::Other("typed earlier".into()));
    let mut reports = VecDeque::new();

    assert_eq!(
        pick_with_registry(None, &mut slot, &mut reports, None, &ledger),
        Some(QueuedTurn::Other("typed earlier".into())),
        "the queued line keeps its place"
    );
    assert!(
        pick_with_registry(None, &mut slot, &mut reports, None, &ledger)
            .is_some_and(|t| is_chat(&t, "typed later")),
        "the waiting steer follows"
    );
}

// ── The Pending area (this turn's prompt, before its first reply) ──

/// A Chat turn whose prompt and draft are both `want`.
fn is_chat(turn: &QueuedTurn, want: &str) -> bool {
    matches!(turn, QueuedTurn::Chat { text, draft, .. } if text == want && draft == want)
}

fn pending_chat(text: &str) -> PendingChat {
    PendingChat {
        gate: ChatCommit::default(),
        text: text.into(),
        draft: text.into(),
        shown: None,
    }
}

/// Up to 3 gray preview lines then `…(+N lines)`; control and bidi
/// characters are stripped and every line is cut to display width.
#[test]
fn pending_area_previews_three_lines_and_a_remainder() {
    let mut app = mkapp();
    app.status = Status::Streaming;
    let long = "宽".repeat(60); // 120 columns: wider than the 80-col dock
    let text = format!("one\u{202e}evil\u{1b}[31m\ntwo\n{long}\nfour\nfive");
    app.pending_chat = Some(pending_chat(&text));
    let rows = dock_rows(&app);
    let at = rows
        .iter()
        .position(|r| r.contains("Pending · Esc to edit"))
        .expect("pending header");
    assert_eq!(
        rows[at + 1].trim(),
        "oneevil[31m",
        "sanitized, own line: {rows:#?}"
    );
    assert_eq!(rows[at + 2].trim(), "two");
    let third = rows[at + 3].trim();
    assert!(
        third.starts_with('宽') && third.ends_with('…'),
        "cut to width: {third}"
    );
    // Two-column chars: the "  " indent plus the cut text fits 80 cols.
    assert!(
        2 + 2 * third.matches('宽').count() + 1 <= 80,
        "cut by display width, not chars: {third}"
    );
    assert_eq!(rows[at + 4].trim(), "…(+2 lines)");
    assert!(
        !rows.iter().any(|r| r.contains("four")),
        "only 3 preview lines"
    );
    assert!(
        !rows.iter().any(|r| r.contains("Waiting for reply")),
        "status strip does not repeat it"
    );

    // The preview text is gray, not the normal foreground.
    let area = Rect::new(0, 0, 80, 24);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let x = rows[at + 1].find("one").unwrap() as u16;
    assert_eq!(
        buf[(x, (at + 1) as u16)].fg,
        Color::DarkGray,
        "preview drawn gray"
    );

    // Exactly three lines: no remainder row.
    app.pending_chat = Some(pending_chat("a\nb\nc"));
    let rows = dock_rows(&app);
    assert!(!rows.iter().any(|r| r.contains("lines)")), "{rows:#?}");
}

/// A pasted chip previews as its label (the editor's shown form), not
/// the raw paste; the submitted text is still the original.
#[test]
fn pending_area_shows_chip_labels_for_a_pasted_prompt() {
    let raw = long_paste();
    let mut app = mkapp();
    paste_into_input(&mut app, &raw);
    let KeyAction::ChatTurn { text, draft, .. } = interpret_key(&mut app, key(KeyCode::Enter))
    else {
        panic!("expected a chat turn");
    };
    assert_eq!(draft, raw);
    let shown = app.pending_chat_shown.take();
    assert_eq!(shown.as_deref(), Some("[paste#1 · 8 lines]"));
    app.pending_chat = Some(PendingChat {
        gate: ChatCommit::default(),
        text,
        draft,
        shown,
    });
    app.status = Status::Streaming;
    let rows = dock_rows(&app);
    let at = rows
        .iter()
        .position(|r| r.contains("Pending · Esc to edit"))
        .expect("pending header");
    assert_eq!(rows[at + 1].trim(), "[paste#1 · 8 lines]");
    assert!(
        !rows.iter().any(|r| r.contains("row 2")),
        "raw paste not previewed"
    );

    // A plain prompt stages nothing.
    seed_input(&mut app, "plain");
    let _ = interpret_key(&mut app, key(KeyCode::Enter));
    assert!(app.pending_chat_shown.is_none());
}

/// Esc only takes the Pending prompt back: Queued steers stay queued
/// (↑ still owns them) and the dock drops the Pending area.
#[test]
fn esc_takes_back_only_the_pending_prompt() {
    let mut app = mkapp();
    app.status = Status::Streaming;
    app.pending_chat = Some(pending_chat("pending prompt"));
    app.steer_ledger.enqueue("queued steer".into());
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Esc)),
        KeyAction::CancelTurn
    ));
    cancel_turn(&mut app, Some(&CancellationToken::new()), None);
    assert_eq!(app.input.as_string(), "pending prompt");
    assert!(app.pending_chat.is_none());
    assert_eq!(app.steer_ledger.len(), 1, "Esc leaves Queued alone");
    let rows = dock_rows(&app);
    assert!(!rows.iter().any(|r| r.contains("Pending · Esc to edit")));
    assert!(rows.iter().any(|r| r.contains("queued steer")));
    // ↑ (not Esc) is still how a Queued steer comes back.
    let mut app2 = mkapp();
    app2.steer_ledger.enqueue("queued steer".into());
    interpret_key(&mut app2, key(KeyCode::Up));
    assert_eq!(app2.input.as_string(), "queued steer");
}

/// First reply: the prompt leaves Pending for the output area exactly
/// once, and becomes history.
#[test]
fn first_reply_moves_pending_to_output_once() {
    let mut app = mkapp();
    app.status = Status::Streaming;
    app.pending_chat = Some(pending_chat("hello there"));
    assert_eq!(
        commit_pending_chat(&mut app).map(|(text, _)| text),
        Some("hello there".to_string())
    );
    assert_eq!(
        commit_pending_chat(&mut app),
        None,
        "a second commit echoes nothing"
    );
    assert!(app.pending_chat.is_none());
    assert!(!dock_rows(&app)
        .iter()
        .any(|r| r.contains("Pending · Esc to edit")));
    interpret_key(&mut app, key(KeyCode::Up));
    assert_eq!(
        app.input.as_string(),
        "hello there",
        "committed prompt is in history"
    );
    // Esc after commit has nothing to recover.
    app.input.clear();
    cancel_turn(&mut app, Some(&CancellationToken::new()), None);
    assert!(app.input.is_empty() && app.recovered_chats.is_empty());
}

/// A turn that fails before its first reply puts the prompt back in the
/// editor (or the recovery stack when a new draft owns the editor).
#[test]
fn failed_turn_recovers_the_pending_prompt() {
    let mut app = mkapp();
    app.pending_chat = Some(pending_chat("  lost?  "));
    recover_pending_chat(&mut app);
    assert_eq!(app.input.as_string(), "  lost?  ");
    assert!(app.pending_chat.is_none());

    let mut app = mkapp();
    seed_input(&mut app, "newer draft");
    app.pending_chat = Some(pending_chat("older"));
    recover_pending_chat(&mut app);
    assert_eq!(
        app.input.as_string(),
        "newer draft",
        "a new draft is never replaced"
    );
    assert_eq!(
        app.recovered_chats.front().map(String::as_str),
        Some("older")
    );
}

/// Pending and Queued coexist: Pending sits above Queued, both above
/// the status strip, each with its own header.
#[test]
fn pending_and_queued_areas_coexist() {
    // `plugin_send` is process-wide: keep a parallel plugin test
    // from leaking into (or being drained by) this pick.
    let _g = send_guard();
    let mut app = mkapp();
    app.status = Status::Streaming;
    app.turn_started_at = Some(std::time::Instant::now());
    app.pending_chat = Some(pending_chat("the prompt"));
    app.steer_ledger.enqueue("a steer".into());
    let rows = dock_rows(&app);
    let pending_at = rows
        .iter()
        .position(|r| r.contains("Pending · Esc to edit"))
        .expect("pending");
    let queued_at = rows
        .iter()
        .position(|r| r.trim_start().starts_with("Queued"))
        .expect("queued");
    let status_at = rows
        .iter()
        .position(|r| r.contains("thinking"))
        .expect("status");
    assert!(pending_at < queued_at && queued_at < status_at, "{rows:#?}");
    assert!(rows[pending_at + 1].contains("the prompt"));
    assert!(rows[queued_at + 1..status_at]
        .iter()
        .any(|r| r.contains("a steer")));
}

// ── A draft never delays a message: agent reports, plugin messages,
// watch notices and /loop iterations start at the next safe boundary.

fn draft_pick(
    reg: &crate::agent_registry::AgentRegistry,
    slot: &mut VecDeque<QueuedTurn>,
    app: &mut App,
) -> Option<QueuedTurn> {
    let mut reports: VecDeque<ReportBatch> = VecDeque::new();
    pick_follow_up_with_registry(
        None,
        slot,
        &mut reports,
        Some(reg),
        &app.steer_ledger,
        &mut app.watch_notices,
    )
}

/// The editor's observable state: text, cursor, chips, focus.
fn editor_state(app: &App) -> (String, (usize, usize), bool, Vec<String>, String) {
    (
        app.input.as_string(),
        app.input.cursor(),
        app.input.has_chips(),
        app.input.display().0,
        format!("{:?}", app.agent_focus),
    )
}

/// A draft does not block a finished agent's report. It is picked
/// (delivered) once, and the draft's text and cursor are untouched.
#[test]
fn draft_in_editor_does_not_hold_agent_report() {
    // `plugin_send` is process-wide: keep a parallel plugin test
    // from leaking into (or being drained by) this pick.
    let _g = send_guard();
    let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
    reg.push_entry("[watchdog] warn".into());
    let mut app = mkapp();
    seed_input(&mut app, "half a thought");
    // Move the cursor off the end so "unchanged" means something.
    app.input
        .handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    let before = editor_state(&app);
    let mut slot = VecDeque::new();
    let got = draft_pick(&reg, &mut slot, &mut app).expect("delivered despite the draft");
    assert!(got.text().contains("[watchdog] warn"), "{got:?}");
    assert!(!reg.has_pending_reports(), "taken, so delivered once");
    assert_eq!(draft_pick(&reg, &mut slot, &mut app), None, "no repeat");
    assert_eq!(
        editor_state(&app),
        before,
        "draft text and cursor untouched"
    );
    assert_eq!(app.input.as_string(), "half a thought");
}

/// The report turn really starts (idle path, `handle_action`) with a
/// chip draft in the editor: text, cursor, chip and focus are exactly
/// as before.
#[tokio::test]
async fn report_turn_with_chip_draft_keeps_the_editor() {
    let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
    reg.push_report("a1", crate::agent_registry::AgentState::Completed, "done");
    let mut app = mkapp();
    seed_input(&mut app, "look at ");
    app.input.paste_image("/tmp/a.png");
    seed_input(&mut app, " please");
    assert!(app.input.has_chips());
    let before = editor_state(&app);
    let mut follow_up: VecDeque<QueuedTurn> = VecDeque::new();
    let next = draft_pick(&reg, &mut follow_up, &mut app).expect("report picked");
    assert!(next.text().contains("[agent a1 finished"), "{next:?}");

    let _g = send_guard();
    let agent_slot: Arc<Mutex<Option<Agent>>> = Arc::new(Mutex::new(None));
    let (mut ag_rx, mut steer_tx, mut cancel, mut turn_task) = (None, None, None, None);
    let mut term = test_term();
    handle_action(
        next.into_action(),
        &mut app,
        &mut term,
        &agent_slot,
        &mut ag_rx,
        &mut steer_tx,
        &mut follow_up,
        &mut cancel,
        &mut turn_task,
    )
    .await
    .expect("the report turn starts");
    assert_eq!(app.status, Status::Streaming, "delivered as a turn");
    assert!(app.pending_chat.is_none(), "not posing as the user's chat");
    assert_eq!(editor_state(&app), before, "chip draft, cursor, focus kept");
    if let Some(t) = turn_task.take() {
        t.abort();
    }
}

/// Several reports arrive during a draft: each is delivered once, in
/// order (the outbox slot first, then the registry's batch), none lost.
#[test]
fn reports_during_draft_deliver_each_once_in_order() {
    // `plugin_send` is process-wide: keep a parallel plugin test
    // from leaking into (or being drained by) this pick.
    let _g = send_guard();
    let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
    reg.push_report("a3", crate::agent_registry::AgentState::Completed, "third");
    let mut app = mkapp();
    seed_input(&mut app, "draft");
    let mut slot: VecDeque<QueuedTurn> = VecDeque::new();
    let mut reports: VecDeque<ReportBatch> = ["report one", "report two"]
        .map(|r| r.to_string().into())
        .into();
    let mut got = Vec::new();
    while let Some(t) =
        pick_with_registry(None, &mut slot, &mut reports, Some(&reg), &app.steer_ledger)
    {
        got.push(t.text().to_string());
    }
    assert_eq!(got.len(), 3, "{got:?}");
    assert_eq!(got[0], "report one");
    assert_eq!(got[1], "report two");
    assert!(got[2].contains("[agent a3 finished"), "{got:?}");
    assert!(reports.is_empty() && !reg.has_pending_reports());
    assert_eq!(app.input.as_string(), "draft");
}

/// Busy main model with a draft: the report goes to the running turn
/// as one `FollowUp` (consumed at its next iteration boundary), and the
/// later idle pick finds nothing to send again.
#[test]
fn busy_turn_with_draft_consumes_report_once_at_boundary() {
    // `plugin_send` is process-wide: keep a parallel plugin test
    // from leaking into (or being drained by) this pick.
    let _g = send_guard();
    let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
    reg.push_report("a1", crate::agent_registry::AgentState::Completed, "done");
    let mut app = mkapp();
    seed_input(&mut app, "typing while it works");
    app.status = Status::Streaming;
    let (tx, mut rx) = mpsc::channel(8);
    let mut agent_reports: VecDeque<ReportBatch> = VecDeque::new();
    send_agent_reports_to_turn_with_registry(Some(&tx), &mut agent_reports, Some(&reg));
    match rx.try_recv().expect("sent to the turn") {
        SteerMessage::FollowUp { text } => assert!(text.contains("[agent a1 finished")),
        other => panic!("expected FollowUp, got {other:?}"),
    }
    assert!(rx.try_recv().is_err(), "exactly once");
    let mut slot = VecDeque::new();
    assert_eq!(
        pick_with_registry(
            None,
            &mut slot,
            &mut agent_reports,
            Some(&reg),
            &app.steer_ledger,
        ),
        None,
        "nothing left for the turn end to deliver twice"
    );
    assert_eq!(app.input.as_string(), "typing while it works");
}

/// Plugin messages, text or chip in the editor: delivered at once, each
/// once and in order, and the turn that starts leaves the editor alone.
#[tokio::test]
async fn plugin_messages_do_not_wait_for_a_chip_draft() {
    let _g = send_guard();
    crate::plugin_send::send("p", "first").expect("queued, no live channel");
    crate::plugin_send::send("q", "second").expect("queued, no live channel");
    let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
    let mut app = mkapp();
    seed_input(&mut app, "look at ");
    app.input.paste_image("/tmp/a.png");
    seed_input(&mut app, " please");
    app.input
        .handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    let before = editor_state(&app);
    let mut slot: VecDeque<QueuedTurn> = VecDeque::new();
    let first = draft_pick(&reg, &mut slot, &mut app).expect("delivered despite the draft");
    assert_eq!(first.text(), "first");
    start_beside_draft(&mut app, first).await;
    assert_eq!(editor_state(&app), before);
    let second = draft_pick(&reg, &mut slot, &mut app).expect("the next one");
    assert_eq!(second.text(), "second");
    assert_eq!(draft_pick(&reg, &mut slot, &mut app), None, "no repeat");
}

/// Run `next` through `handle_action` as the idle tick does, check a
/// turn started, and abort it.
async fn start_beside_draft(app: &mut App, next: QueuedTurn) {
    let agent_slot: Arc<Mutex<Option<Agent>>> = Arc::new(Mutex::new(None));
    let (mut ag_rx, mut steer_tx, mut cancel, mut turn_task) = (None, None, None, None);
    let mut follow_up = VecDeque::new();
    let mut term = test_term();
    handle_action(
        next.into_action(),
        app,
        &mut term,
        &agent_slot,
        &mut ag_rx,
        &mut steer_tx,
        &mut follow_up,
        &mut cancel,
        &mut turn_task,
    )
    .await
    .expect("the turn starts");
    assert_eq!(app.status, Status::Streaming, "delivered as a turn");
    assert!(app.pending_chat.is_none(), "not posing as the user's chat");
    if let Some(t) = turn_task.take() {
        t.abort();
    }
}

#[test]
fn user_sources_go_first_with_a_draft() {
    // `plugin_send` is process-wide: keep a parallel plugin test
    // from leaking into (or being drained by) this pick.
    let _g = send_guard();
    let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
    reg.push_entry("[watchdog] warn".into());
    let mut app = mkapp();
    seed_input(&mut app, "typing");
    let mut slot: VecDeque<QueuedTurn> = VecDeque::new();
    slot.push_back(QueuedTurn::Other("user line".into()));
    let mut reports: VecDeque<ReportBatch> = VecDeque::new();
    let got = pick_with_registry(None, &mut slot, &mut reports, Some(&reg), &app.steer_ledger)
        .expect("the user's queued line still goes");
    assert_eq!(got.text(), "user line");
    assert!(
        reg.has_pending_reports(),
        "the report did not leapfrog or vanish"
    );
    // The next pick delivers the report, still behind the user's line.
    let got = pick_with_registry(None, &mut slot, &mut reports, Some(&reg), &app.steer_ledger)
        .expect("the report follows");
    assert!(got.text().contains("[watchdog] warn"));
}

/// The watchdog row under the agent rows grows the dock by exactly the row
/// it draws in — inline and in the panel split — and leaves the input box
/// and every agent row where they were.
#[test]
fn watchdog_row_dock_height_matches_the_draw() {
    use crate::watchdog::Tone;
    let now = std::time::Instant::now();
    let mut app = mkapp();
    app.term_rows = 40;
    let (_d, e) = fabricate_agent("a1", crate::agent_registry::AgentState::Running, "alpha");
    app.agents_view.refresh(&[e.clone()], now);
    app.agents_view.note_draw_area(80, app.term_rows);
    let before = wanted_dock_height(&app);
    assert_eq!(before, DOCK_HEIGHT + 1);
    app.agents_view.watch_mut().record(
        &[("⊙ a1: headers_slow 62s".into(), Tone::Warn)],
        None,
        true,
        1,
        now,
        "11:04",
    );
    app.dock_h = wanted_dock_height(&app);
    assert_eq!(app.dock_h, before + 1, "one row for the watchdog line");
    let area = Rect::new(0, 0, 80, app.dock_h);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let rows: Vec<String> = (0..area.height)
        .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
        .collect();
    assert!(rows.iter().any(|r| r.starts_with("> ")), "{rows:#?}");
    assert!(
        rows.last()
            .unwrap()
            .starts_with("watchdog 11:04 · a1: headers_slow 62s"),
        "{rows:#?}"
    );
    assert_eq!(buf[(0, area.height - 1)].fg, Color::Yellow);
    let detail: Vec<usize> = (0..rows.len())
        .filter(|&i| rows[i].trim_start().starts_with('▕'))
        .collect();
    assert_eq!(
        detail,
        vec![rows.len() - 2],
        "the detail row stays, right above it: {rows:#?}"
    );
    assert!(rows[rows.len() - 3].contains("a1"), "{rows:#?}");

    // Panel split: same accounting at the left column.
    let split = Rect::new(0, 0, 120, 40);
    let (dock_h, rows) = split_frame(&mut app, split, &panel_for(&e));
    assert_eq!(dock_h, DOCK_HEIGHT + 2, "{rows:#?}");
    assert!(
        rows.last().unwrap().starts_with("watchdog 11:04"),
        "{rows:#?}"
    );
    assert!(
        rows[rows.len() - 2].trim_start().starts_with('▕'),
        "{rows:#?}"
    );

    // Short terminal: no growth and no row.
    app.term_rows = 20;
    assert_eq!(wanted_dock_height(&app), DOCK_HEIGHT);
    app.dock_h = DOCK_HEIGHT;
    let area = Rect::new(0, 0, 80, DOCK_HEIGHT);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let rows: Vec<String> = (0..area.height)
        .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
        .collect();
    assert!(!rows.iter().any(|r| r.contains("watchdog")), "{rows:#?}");
    assert!(rows.iter().any(|r| r.starts_with("> ")), "{rows:#?}");
}

// ── background jobs in the interactive agent ────────────────────

/// Every interactive list (default, orchestrator, toggled back, rebuilt
/// for `/new` and resume) has `job_start` and neither `job_wait` nor the
/// removed `schedule_task`; workers and `-p` keep `job_wait`.
#[test]
fn interactive_agents_have_no_job_wait() {
    let app = mkapp();
    let mut narrowed = mkapp();
    narrowed.tools_allow = vec!["job_start".into(), "job_wait".into()];
    for r in [
        rebuild_registry(&app),
        rebuild_registry(&narrowed),
        interactive_orchestrator_registry(&app),
    ] {
        assert!(r.get("job_wait").is_none());
        assert!(r.get("schedule_task").is_none());
        let start = r.get("job_start").expect("job_start").spec();
        assert!(!start.description.contains("job_wait"));
    }
    let mut app = mkapp();
    let dir = tmp_dir();
    let mut agent = agent_with_id(&dir, "sess-jobs-reg", HooksConfig::default());
    agent.registry = rebuild_registry(&app);
    for on in [true, false] {
        apply_orchestrator_mode(&mut app, &mut agent, on);
        assert!(agent.context.tools.iter().all(|t| t.name != "job_wait"));
        assert!(agent.context.tools.iter().any(|t| t.name == "job_start"));
        let system = agent.context.system.clone().unwrap_or_default();
        assert!(!system.contains("job_wait"), "{system}");
        assert!(system.contains("saying in on_done"), "{system}");
    }
    for r in [
        crate::tool::ToolRegistry::standard(),
        crate::tool::ToolRegistry::standard_with_control(),
        crate::tool::ToolRegistry::orchestrator(),
    ] {
        assert!(r.get("job_wait").is_some());
        assert!(r.get("schedule_task").is_none());
    }
}

/// A job notice in the outbox starts a turn at idle, even while the
/// editor holds a draft.
#[test]
fn job_notice_opens_a_turn_when_idle() {
    let reg = crate::agent_registry::AgentRegistry::new(&crate::config::AgentConfig::default());
    let notice = "[job j-1a2b exited 0 after 3s · 2 B output · use job_output to read]";
    reg.push_entry(notice.into());
    let next = pick_follow_up_with_registry(
        None,
        &mut std::collections::VecDeque::new(),
        &mut std::collections::VecDeque::new(),
        Some(&reg),
        &crate::steer_ledger::SteerLedger::default(),
        &mut crate::watch::PendingNotices::default(),
    )
    .expect("a turn");
    match next.into_action() {
        KeyAction::NoticeTurn(text) => assert_eq!(text, notice),
        other => panic!("{other:?}"),
    }
}

/// Sessions written while `schedule_task` existed still load: its tool
/// call and fired message replay, and `quit_state.tasks` is ignored.
#[test]
fn old_session_with_schedule_task_still_loads() {
    let home = crate::TempNanopiHome::new();
    let path = home.path().join("old.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"type":"session","version":2,"id":"x","timestamp":"t","cwd":"/","model":"m","base_url":"u"}"#,
            "\n",
            r#"{"type":"message","id":"1","timestamp":"t","role":"user","content":"[Scheduled task #1, set 4m ago] check CI"}"#,
            "\n",
            r#"{"type":"tool_call","timestamp":"t","id":"c1","tool_name":"schedule_task","arguments":{"delay_seconds":60,"task":"check CI"}}"#,
            "\n",
            r#"{"type":"tool_result","timestamp":"t","id":"c1","tool_call_id":"c1","content":"{\"id\":1}","is_error":false}"#,
            "\n",
            r#"{"type":"quit_state","mode":"keep","tasks":[{"id":1,"text":"check CI","due_unix":1}],"jobs_stopped":0}"#,
            "\n",
        ),
    )
    .unwrap();
    let (_, entries) = session::read_session(&path).unwrap();
    assert_eq!(entries.len(), 4, "{entries:?}");
    let agent = Agent::load_session(&path, home.path()).unwrap();
    let replayed = format!("{:?}", agent.context.messages);
    assert!(replayed.contains("schedule_task"), "{replayed}");
}

/// A due `/loop` iteration fires with a chip draft in the editor, once,
/// and the turn it starts leaves the editor alone.
#[tokio::test]
async fn due_loop_iteration_fires_beside_a_draft() {
    let _g = send_guard();
    let mut app = mkapp();
    let t0 = std::time::Instant::now();
    app.loop_state = Some(crate::loops::LoopState::new(
        Some("check CI".into()),
        crate::loops::Pace::Fixed(std::time::Duration::from_secs(300)),
        t0,
    ));
    seed_input(&mut app, "typing ");
    app.input.paste_image("/tmp/a.png");
    let _ = interpret_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    let before = editor_state(&app);
    let LoopPoll::Fire(text) = poll_loop(&mut app, t0, false) else {
        panic!("a draft and a fresh key must not delay the iteration");
    };
    assert!(text.contains("check CI"), "{text}");
    assert!(app.loop_turn);
    assert_eq!(app.loop_state.as_ref().unwrap().iterations, 1);
    assert_eq!(poll_loop(&mut app, t0, false), LoopPoll::Nothing, "once");
    start_beside_draft(&mut app, QueuedTurn::Notice(text)).await;
    assert_eq!(editor_state(&app), before);
}

// ── Tips in the thinking strip (docs/tips-strip-design.md §8.6) ─────

/// One strip row as text. A wide (CJK) symbol covers the next cell, so
/// that cell is skipped rather than read as a filler.
fn strip_row(app: &App, width: u16) -> String {
    let area = Rect::new(0, 0, width, 1);
    let mut buf = Buffer::empty(area);
    draw_status_strip(&mut buf, area, app);
    let mut out = String::new();
    let mut x = 0u16;
    while x < width {
        let sym = buf[(x, 0)].symbol();
        out.push_str(sym);
        x += crate::mode::agents_strip::display_width(sym).max(1) as u16;
    }
    out
}

fn started_ago(secs: u64) -> Option<std::time::Instant> {
    std::time::Instant::now().checked_sub(std::time::Duration::from_secs(secs))
}

/// A turn waiting on its first token, `secs` old, opening on tip 1 (K02).
fn waiting_app(secs: u64) -> Option<App> {
    let mut app = mkapp();
    app.turn_started_at = Some(started_ago(secs)?);
    app.tips_start = 1;
    app.tips_lang = crate::mode::tips::TipLang::En;
    Some(app)
}

#[test]
fn strip_shows_tip_while_waiting() {
    let Some(app) = waiting_app(5) else { return };
    let row = strip_row(&app, 120);
    assert!(row.contains("thinking ("), "{row}");
    assert!(row.contains("  ·  Tip: "), "{row}");
    let head: String = crate::mode::tips::TIPS[1].en.chars().take(20).collect();
    assert!(row.contains(&head), "{row}");
}

/// No delay: the tip is there from the first frame of the turn.
#[test]
fn strip_tip_at_turn_start() {
    let mut app = mkapp();
    app.turn_started_at = Some(std::time::Instant::now());
    app.tips_lang = crate::mode::tips::TipLang::En;
    let row = strip_row(&app, 120);
    assert!(row.contains("Tip:"), "{row}");
}

/// While thinking, the row says `Ctrl+T for details` (the trace has the
/// text) in place of a tip; the text itself stays in the preview above.
#[test]
fn strip_tip_while_thinking() {
    let Some(mut app) = waiting_app(5) else {
        return;
    };
    note_thinking_delta(&mut app, "pondering the question");
    let row = strip_row(&app, 120);
    assert!(row.starts_with("✻ thinking · "), "{row}");
    assert!(row.contains("Ctrl+T for details"), "{row}");
    assert!(!row.contains("pondering"), "{row}");
}

#[test]
fn strip_no_tip_when_disabled() {
    let Some(mut app) = waiting_app(5) else {
        return;
    };
    app.settings_file.show_tips = Some(false);
    let row = strip_row(&app, 120);
    assert!(row.contains("thinking ("), "{row}");
    assert!(!row.contains("Tip:"), "{row}");
    // Thinking: the label and clock only.
    app.thinking_active = true;
    app.thinking_started_at = Some(std::time::Instant::now());
    let row = strip_row(&app, 120);
    assert!(
        row.starts_with("✻ thinking · ") && !row.contains("Tip:"),
        "{row}"
    );
}

#[test]
fn strip_no_tip_when_narrow() {
    let Some(app) = waiting_app(5) else { return };
    // "⠙ thinking (5.0s)" is 17 columns → 23 left, under TIP_MIN_WIDTH.
    let row = strip_row(&app, 40);
    assert!(row.contains("thinking"), "{row}");
    assert!(!row.contains("Tip:"), "{row}");
}

#[test]
fn strip_truncates_with_ellipsis() {
    let Some(app) = waiting_app(5) else { return };
    let row = strip_row(&app, 60);
    assert!(row.contains("Tip:"), "{row}");
    assert!(row.contains('…'), "{row}");
    assert!(
        crate::mode::agents_strip::display_width(&row) <= 60,
        "{row}"
    );
}

#[test]
fn strip_zh_tip() {
    let Some(mut app) = waiting_app(5) else {
        return;
    };
    app.tips_lang = crate::mode::tips::TipLang::Zh;
    let row = strip_row(&app, 120);
    assert!(row.contains("提示："), "{row}");
    assert!(row.contains("Ctrl+C"), "K02 in Chinese: {row}");
}

#[test]
fn strip_tool_bar_has_priority() {
    let Some(mut app) = waiting_app(5) else {
        return;
    };
    app.tool_started_at = Some(std::time::Instant::now());
    app.pending_tool_calls.push((
        "id".into(),
        PendingBar {
            leading: " $ ".into(),
            body: "ls".into(),
            wait: BarWait::Run,
        },
    ));
    let row = strip_row(&app, 120);
    assert!(row.contains("Elapsed"), "{row}");
    assert!(!row.contains("Tip:"), "{row}");
}

#[test]
fn strip_idle_blank() {
    let mut app = mkapp();
    app.turn_started_at = None;
    let row = strip_row(&app, 120);
    assert!(row.chars().all(|c| c == ' '), "{row:?}");
}

#[test]
fn strip_zero_width_no_panic() {
    let Some(mut app) = waiting_app(5) else {
        return;
    };
    let area = Rect::new(0, 0, 0, 1);
    let mut buf = Buffer::empty(area);
    draw_status_strip(&mut buf, area, &app);
    app.thinking_active = true;
    app.thinking_started_at = Some(std::time::Instant::now());
    draw_status_strip(&mut buf, area, &app);
    for w in 1..=3 {
        let _ = strip_row(&app, w);
    }
}

#[test]
fn turn_start_rotates_first_tip() {
    let mut app = mkapp();
    reset_tips_for_turn(&mut app);
    let first = app.tips_start;
    assert_eq!(app.tips_prev_first, Some(first));
    assert!(first < crate::mode::tips::TIPS.len());
    reset_tips_for_turn(&mut app);
    assert_ne!(
        app.tips_start, first,
        "consecutive turns open on different tips"
    );
    assert_eq!(app.tips_prev_first, Some(app.tips_start));
}

#[test]
fn settings_menu_has_tip_rows() {
    let _home = crate::TempNanopiHome::new();
    let menu = build_settings_menu(&crate::settings_toml::SettingsFile::default());
    let labels: Vec<String> = menu.visible().iter().map(|i| i.label.clone()).collect();
    let hide = labels
        .iter()
        .position(|l| l.starts_with("Hide thinking output"))
        .expect("hide row");
    assert_eq!(labels[hide + 1], "Show tips               on", "{labels:?}");
    assert_eq!(
        labels[hide + 2],
        "Tips language           auto",
        "{labels:?}"
    );

    let mut app = mkapp();
    cycle_settings_row(&mut app, SettingsRow::TipsLang);
    assert_eq!(app.settings_file.tips_lang.as_deref(), Some("en"));
    assert_eq!(app.tips_lang, crate::mode::tips::TipLang::En);
    cycle_settings_row(&mut app, SettingsRow::TipsLang);
    assert_eq!(app.settings_file.tips_lang.as_deref(), Some("zh"));
    assert_eq!(app.tips_lang, crate::mode::tips::TipLang::Zh);
    cycle_settings_row(&mut app, SettingsRow::TipsLang);
    assert_eq!(app.settings_file.tips_lang.as_deref(), Some("auto"));
    assert_eq!(app.tips_lang, crate::mode::tips::env_lang());
    assert_eq!(
        crate::settings_toml::load().tips_lang.as_deref(),
        Some("auto"),
        "saved"
    );

    cycle_settings_row(&mut app, SettingsRow::ShowTips);
    assert_eq!(app.settings_file.show_tips, Some(false));
    let labels: Vec<String> = build_settings_menu(&app.settings_file)
        .visible()
        .iter()
        .map(|i| i.label.clone())
        .collect();
    assert!(
        labels.contains(&"Show tips               off".to_string()),
        "{labels:?}"
    );
}

#[test]
fn account_panel_overlay_owns_the_dock_and_every_key() {
    use crate::mode::account_panel::{tests as ap, PanelEvent};
    let (_dir, panel) = ap::fixture();
    let mut app = mkapp();
    app.term_rows = 40;
    app.account_panel = Some(panel);
    assert!(matches!(
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)
        ),
        KeyAction::Nothing
    ));
    sync_palette(&mut app);
    assert!(app.palette.is_none() && app.input.as_string().is_empty());
    assert!(
        wanted_dock_height(&app) > DOCK_HEIGHT,
        "the overlay grows the dock"
    );
    assert!(matches!(
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE)
        ),
        KeyAction::Nothing
    ));
    let area = Rect::new(0, 0, 110, 20);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let text: String = (0..20)
        .map(|y| {
            (0..110)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
                + "\n"
        })
        .collect();
    assert!(
        text.contains("Accounts") && text.contains("2 Models") && text.contains("gpt-4.1"),
        "{text}"
    );
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
        KeyAction::Nothing
    ));
    assert!(matches!(
        interpret_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)
        ),
        KeyAction::AccountPanel(PanelEvent::Changed)
    ));
    assert!(matches!(
        interpret_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        KeyAction::AccountPanel(PanelEvent::Close)
    ));
}

#[test]
fn account_panel_switches_tabs_after_a_toggle() {
    use crate::mode::account_panel::{tests as ap, PanelEvent, Tab};
    let (_dir, panel) = ap::fixture();
    let mut app = mkapp();
    app.term_rows = 12;
    app.account_panel = Some(panel);
    let k = |c| KeyEvent::new(c, KeyModifiers::NONE);
    assert!(matches!(
        interpret_key(&mut app, k(KeyCode::Right)),
        KeyAction::Nothing
    ));
    assert!(matches!(
        interpret_key(&mut app, k(KeyCode::Char(' '))),
        KeyAction::AccountPanel(PanelEvent::Changed)
    ));
    assert!(
        matches!(
            interpret_key(&mut app, k(KeyCode::Enter)),
            KeyAction::Nothing
        ),
        "Enter does not toggle back"
    );
    assert!(matches!(
        interpret_key(&mut app, k(KeyCode::Char('2'))),
        KeyAction::Nothing
    ));
    assert_eq!(app.account_panel.as_ref().unwrap().tab, Tab::Models);
    assert!(matches!(
        interpret_key(&mut app, k(KeyCode::Tab)),
        KeyAction::Nothing
    ));
    assert_eq!(
        app.account_panel.as_ref().unwrap().tab,
        Tab::Stats,
        "Tab cycles tabs"
    );
    assert!(matches!(
        interpret_key(&mut app, k(KeyCode::BackTab)),
        KeyAction::Nothing
    ));
    assert_eq!(app.account_panel.as_ref().unwrap().tab, Tab::Models);
    // At the smallest dock the tab bar and the hint line both stay visible.
    let h = wanted_dock_height(&app);
    let area = Rect::new(0, 0, 110, h);
    let mut buf = Buffer::empty(area);
    draw_dock(&mut buf, area, &app);
    let text: String = (0..h)
        .map(|y| {
            (0..110)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
                + "\n"
        })
        .collect();
    assert!(
        text.contains("2 Models") && text.contains("Esc close"),
        "{text}"
    );
}

#[test]
fn account_menu_keeps_list_and_mentions_the_panel() {
    assert!(ACCOUNT_SUBS
        .iter()
        .any(|(s, d)| *s == "list" && d.contains("settings panel")));
    for sub in ["list", "show", "add", "edit", "remove", "test", "import"] {
        assert!(ACCOUNT_SUBS.iter().any(|(s, _)| *s == sub), "{sub}");
    }
}

// ── M1: focus model for the agent panel (design §4, §7.2) ───────────

/// A registry with the given agents (id order a1, a2, …), plus an `App`
/// whose panel is open on `shown` with Panel focus. The panel's terminal
/// is headless (`DockBackend` is a sink in tests) and its screen guard is
/// inert, so nothing touches the real terminal.
fn panel_fixture(
    specs: &[(&str, crate::agent_registry::AgentState)],
    shown: &str,
) -> (
    tempfile::TempDir,
    std::sync::Arc<crate::agent_registry::AgentRegistry>,
    App,
    Term,
) {
    let (d, reg, _view) = agents_fixture(specs);
    let mut app = mkapp();
    let snap = reg.snapshot();
    let entry = snap.iter().find(|e| e.id == shown).unwrap();
    let view = crate::mode::agent_panel::PanelView::new(entry, None);
    app.agent_panel = Some(AgentPanel {
        term: Terminal::new(DockBackend::new()).unwrap(),
        view: Some(view),
        screen: AgentPanelScreen(false),
    });
    app.agent_panel_id = Some(shown.to_string());
    app.agent_focus = crate::mode::agent_panel::Focus::Panel;
    (d, reg, app, test_term())
}

/// T1: with the panel focused, Esc only closes the panel — also while a
/// turn streams and whatever the prompt holds — and never cancels the turn.
#[test]
fn t1_panel_focus_esc_only_closes_the_panel_even_while_streaming() {
    use crate::mode::agent_panel::Focus;
    let mut app = mkapp();
    app.agent_panel_id = Some("a1".into());
    app.agent_focus = Focus::Panel;
    for streaming in [true, false] {
        app.status = if streaming {
            Status::Streaming
        } else {
            Status::Idle
        };
        for text in ["", "typed words"] {
            app.input.clear();
            app.input.insert_str(text);
            let got = interpret_key(&mut app, key(KeyCode::Esc));
            assert!(
                matches!(got, KeyAction::CloseAgentPanel),
                "streaming={streaming} input={text:?}: {got:?}"
            );
            assert!(!app.turn_was_cancelled);
        }
    }
}

/// T2: with the console focused Esc is exactly what it is without a panel.
#[test]
fn t2_console_focus_esc_interrupts_like_without_a_panel() {
    use crate::mode::agent_panel::Focus;
    let mut app = mkapp();
    app.status = Status::Streaming;
    let without = format!("{:?}", interpret_key(&mut app, key(KeyCode::Esc)));
    assert_eq!(without, "CancelTurn");
    let mut app = mkapp();
    app.status = Status::Streaming;
    app.agent_panel_id = Some("a1".into());
    app.agent_focus = Focus::Console;
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Esc)),
        KeyAction::CancelTurn
    ));
    // Idle, empty prompt: the double-Esc bookkeeping of the console runs.
    app.status = Status::Idle;
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Esc)),
        KeyAction::Nothing
    ));
    assert!(app.last_esc_at.is_some(), "console Esc handling ran");
    // Ctrl+C is not claimed by the panel in either focus.
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    for focus in [Focus::Console, Focus::Panel] {
        app.agent_focus = focus;
        let got = interpret_key(&mut app, ctrl_c);
        assert!(
            !matches!(
                got,
                KeyAction::CloseAgentPanel | KeyAction::CycleAgentPanel(_)
            ),
            "{focus:?}: {got:?}"
        );
    }
}

/// T3: printable keys under Panel focus never reach the input box; the
/// status note names the CURRENT binding of the focus key.
#[test]
fn t3_panel_focus_printable_keys_do_not_enter_the_input() {
    use crate::mode::agent_panel::Focus;
    let mut app = mkapp();
    app.agent_panel_id = Some("a1".into());
    app.agent_focus = Focus::Panel;
    // `d` is the Timeline detail toggle under Panel focus (todo-0.19.1 #2).
    for c in ['x', '1', ' ', '/'] {
        assert!(matches!(
            interpret_key(&mut app, key(KeyCode::Char(c))),
            KeyAction::Nothing
        ));
    }
    assert!(app.input.is_empty(), "{:?}", app.input.as_string());
    assert!(
        app.palette.is_none(),
        "'/' does not open the palette either"
    );
    let note = app.status_note.clone().unwrap();
    assert!(note.contains("f2"), "{note}");
    // Console focus: typing works again.
    app.agent_focus = Focus::Console;
    interpret_key(&mut app, key(KeyCode::Char('x')));
    assert_eq!(app.input.as_string(), "x");
}

/// T4: the focus key toggles Console ↔ Panel; with no panel it does nothing.
#[test]
fn t4_focus_key_round_trips_and_is_inert_without_a_panel() {
    use crate::mode::agent_panel::Focus;
    let mut app = mkapp();
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::F(2))),
        KeyAction::Nothing
    ));
    assert_eq!(app.agent_focus, Focus::Console);
    assert!(app.input.is_empty());
    app.agent_panel_id = Some("a1".into());
    for want in [Focus::Panel, Focus::Console, Focus::Panel] {
        interpret_key(&mut app, key(KeyCode::F(2)));
        assert_eq!(app.agent_focus, want);
    }
}

/// T6: `/agent close-panel` and `/agents close-panel` are the same command.
#[test]
fn t6_agent_alias_close_panel_equals_agents_close_panel() {
    for line in [
        "/agents close-panel",
        "/agent close-panel",
        "  /agent close-panel",
    ] {
        let mut app = mkapp();
        seed_input(&mut app, line);
        let got = interpret_key(&mut app, key(KeyCode::Enter));
        assert!(
            matches!(got, KeyAction::CloseAgentPanel),
            "{line:?}: {got:?}"
        );
    }
    // The alias carries its arguments through unchanged.
    let mut app = mkapp();
    seed_input(&mut app, "/agent a2");
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Enter)),
        KeyAction::OpenAgentPanel(id) if id == "a2"
    ));
    assert_eq!(apply_aliases("/agent a2"), "/agents a2");
    assert_eq!(apply_aliases("/agents a2"), "/agents a2");
    assert_eq!(apply_aliases("/agentx a2"), "/agentx a2");
    assert_eq!(apply_aliases("hello /agent"), "hello /agent");
}

/// T7: `/agents close` still closes the panel, via the hidden alias that
/// names the new spelling; the usage line only knows `close-panel`.
#[test]
fn t7_legacy_agents_close_is_a_hidden_alias_with_a_rename_notice() {
    assert!(matches!(
        dispatch_slash(SlashCmd::Agents, "close".into()),
        KeyAction::CloseAgentPanelLegacy
    ));
    assert!(matches!(
        dispatch_slash(SlashCmd::Agents, "close-panel".into()),
        KeyAction::CloseAgentPanel
    ));
    assert!(AGENTS_USAGE.contains("close-panel"));
    assert!(!AGENTS_USAGE.contains("close |"), "{AGENTS_USAGE}");
    assert!(matches!(
        dispatch_slash(SlashCmd::Agents, "close now".into()),
        KeyAction::AgentsUsage(_)
    ));
}

/// T8: `/agent` is not a palette row and not a known command name.
#[test]
fn t8_agent_alias_is_not_offered_in_completion() {
    let mut app = mkapp();
    assert!(!known_command_names(&app).iter().any(|n| n == "agent"));
    assert!(known_command_names(&app).iter().any(|n| n == "agents"));
    seed_input(&mut app, "/agent");
    let labels: Vec<String> = app
        .palette
        .as_ref()
        .unwrap()
        .visible()
        .iter()
        .map(|i| i.label.clone())
        .collect();
    assert_eq!(labels, ["/agents"], "only the real command is offered");
}

/// T9: rebinding FocusSwitch in the Keybindings menu: the new key works,
/// the old one does not, and hints name the new key.
#[test]
fn t9_rebinding_focus_switch_moves_the_key() {
    use crate::mode::agent_panel::Focus;
    let _home = crate::TempNanopiHome::new();
    let mut app = mkapp();
    app.agent_panel_id = Some("a1".into());
    app.agent_focus = Focus::Panel;
    app.keybindings_menu = Some(build_keybindings_menu(&app.bindings));
    assert!(
        app.keybindings_menu
            .as_ref()
            .unwrap()
            .visible()
            .iter()
            .any(|i| i.payload == crate::keys::ActionId::FocusSwitch),
        "listed in /settings → Keybindings"
    );
    app.keybindings_menu = None;
    app.capture_key_for = Some(crate::keys::ActionId::FocusSwitch);
    interpret_key(&mut app, key(KeyCode::F(6)));
    assert!(app.capture_key_for.is_none());
    assert_eq!(focus_key_label(&app), "f6");
    // Capturing reopens the Keybindings menu; close it like the user would.
    assert!(app.keybindings_menu.is_some());
    app.keybindings_menu = None;
    // Old key: no longer the focus key (Panel focus swallows it, no toggle).
    interpret_key(&mut app, key(KeyCode::F(2)));
    assert_eq!(app.agent_focus, Focus::Panel);
    interpret_key(&mut app, key(KeyCode::F(6)));
    assert_eq!(app.agent_focus, Focus::Console);
    interpret_key(&mut app, key(KeyCode::F(6)));
    assert_eq!(app.agent_focus, Focus::Panel);
    // The prompt hint follows the binding.
    interpret_key(&mut app, key(KeyCode::Char('x')));
    assert!(app.status_note.unwrap().contains("f6"));
}

/// T10: `[` / `]` cycle through the agents in the picker's order, wrap
/// around, keep the current tab; under Console focus they are text.
#[test]
fn t10_brackets_cycle_agents_and_keep_the_tab() {
    use crate::agent_registry::AgentState::*;
    use crate::mode::agent_panel::{Focus, Tab};
    let (_d, reg, mut app, mut term) = panel_fixture(
        &[("one", Running), ("two", Running), ("three", Completed)],
        "a1",
    );
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Char(']'))),
        KeyAction::CycleAgentPanel(1)
    ));
    assert!(matches!(
        interpret_key(&mut app, key(KeyCode::Char('['))),
        KeyAction::CycleAgentPanel(-1)
    ));
    app.agent_panel
        .as_mut()
        .unwrap()
        .view
        .as_mut()
        .unwrap()
        .show_tab(Tab::Workflow);
    let snap = reg.snapshot();
    let mut seen = Vec::new();
    for _ in 0..3 {
        cycle_agent_panel_in(&mut term, &mut app, &snap, 1).unwrap();
        seen.push(app.agent_panel_id.clone().unwrap());
        let p = app.agent_panel.as_ref().unwrap();
        assert_eq!(p.view.as_ref().unwrap().id, *seen.last().unwrap());
        assert_eq!(p.view.as_ref().unwrap().tab(), Tab::Workflow, "tab is kept");
    }
    assert_eq!(
        seen,
        ["a2", "a3", "a1"],
        "order a1, a2 (live) then a3; wraps"
    );
    cycle_agent_panel_in(&mut term, &mut app, &snap, -1).unwrap();
    assert_eq!(
        app.agent_panel_id.as_deref(),
        Some("a3"),
        "backwards wraps too"
    );
    assert_eq!(app.agent_focus, Focus::Panel);
    // Console focus: brackets are ordinary characters.
    app.agent_focus = Focus::Console;
    interpret_key(&mut app, key(KeyCode::Char('[')));
    assert_eq!(app.input.as_string(), "[");
}

/// T11: `/agents <id>` with the panel open switches inside it: same
/// terminal, no re-open; focus goes to the panel.
#[test]
fn t11_agents_id_with_an_open_panel_switches_in_place() {
    use crate::agent_registry::AgentState::*;
    use crate::mode::agent_panel::{Focus, Tab};
    let (_d, reg, mut app, mut term) = panel_fixture(&[("one", Running), ("two", Running)], "a1");
    app.agent_focus = Focus::Console;
    app.agent_panel
        .as_mut()
        .unwrap()
        .view
        .as_mut()
        .unwrap()
        .show_tab(Tab::Workflow);
    // A marker on the open panel's terminal's backend: it survives only if
    // the panel was not torn down and rebuilt.
    let marker = ratatui::layout::Size {
        width: 77,
        height: 7,
    };
    app.agent_panel
        .as_mut()
        .unwrap()
        .term
        .backend_mut()
        .inline_size = Some(marker);
    let snap = reg.snapshot();
    open_agent_panel_in(&mut term, &mut app, &snap, "a2").unwrap();
    assert_eq!(app.agent_panel_id.as_deref(), Some("a2"));
    let p = app.agent_panel.as_ref().unwrap();
    assert_eq!(p.view.as_ref().unwrap().id, "a2");
    assert_eq!(p.view.as_ref().unwrap().tab(), Tab::Workflow);
    assert!(p.screen.0 == false, "screen guard untouched");
    assert_eq!(
        p.term.backend().inline_size,
        Some(marker),
        "same panel terminal, not re-opened"
    );
    assert_eq!(app.agent_focus, Focus::Panel);
}

/// T12: an agent starting or finishing changes the count and the state
/// only — the agent on show stays.
#[test]
fn t12_agent_start_or_finish_does_not_change_the_shown_agent() {
    use crate::agent_registry::AgentState::*;
    let (_d, reg, app, _term) = panel_fixture(&[("one", Running), ("two", Running)], "a1");
    assert_eq!(position_in(&reg.snapshot(), "a1"), Some((1, 2)));
    // a1 finishes, a new agent starts.
    reg.set_state("a1", Completed);
    let root = tempfile::tempdir().unwrap();
    let (id, _dir) = reg.reserve(root.path()).unwrap();
    reg.set_state(&id, Running);
    // The tick's refresh follows the SAME id.
    let snap = reg.snapshot();
    let mut app = app;
    if let Some(p) = app.agent_panel.as_mut() {
        let entry = snap.iter().find(|e| e.id == p.view.as_ref().unwrap().id);
        p.view.as_mut().unwrap().refresh(entry);
        assert_eq!(p.view.as_ref().unwrap().id, "a1");
        assert_eq!(p.view.as_ref().unwrap().state, Completed);
    }
    assert_eq!(app.agent_panel_id.as_deref(), Some("a1"));
    assert_eq!(
        position_in(&snap, "a1"),
        Some((3, 3)),
        "finished agents sort last"
    );
    // And nothing in the key path moves it either.
    interpret_key(&mut app, key(KeyCode::Tab));
    assert_eq!(app.agent_panel_id.as_deref(), Some("a1"));
}

// ── todo-0.19.1 #7: /personality — parse, route, footer, isolation ──

use crate::personality::Personality as P;

#[test]
fn personality_command_parses_routes_and_is_reserved() {
    // Bare shows; canonical AND short footer forms set; every clearing
    // alias goes to `Set(None)`.
    assert_eq!(parse_personality_args(""), Ok(PersonalityCmd::Show));
    assert_eq!(
        parse_personality_args("Efficient"),
        Ok(PersonalityCmd::Set(Some(P::Efficient)))
    );
    assert_eq!(
        parse_personality_args("cau"),
        Ok(PersonalityCmd::Set(Some(P::Cautious)))
    );
    for a in ["off", "clear", "default", "none"] {
        assert_eq!(
            parse_personality_args(a),
            Ok(PersonalityCmd::Set(None)),
            "{a} must clear"
        );
    }
    // An unknown word is a usage error, and `parse` itself must reject
    // it so a session file can never replay it as a mode.
    assert!(
        parse_personality_args("rapid")
            .unwrap_err()
            .contains("usage: /personality"),
        "unknown personality names a usage line"
    );
    assert_eq!(P::parse("rapid"), None);

    // Typed at the prompt, Enter routes it as the parsed action.
    let mut app = mkapp();
    seed_input(&mut app, "/personality cautious");
    let got = interpret_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        matches!(
            got,
            KeyAction::Personality(PersonalityCmd::Set(Some(P::Cautious)))
        ),
        "{got:?}"
    );
    assert!(crate::command::RESERVED_COMMAND_NAMES.contains(&"personality"));
}

/// Wide terminals carry the full name, narrow ones `eff`/`caut` (no
/// `p:` prefix) — and unset leaves the footer byte-identical to before.
#[test]
fn footer_shows_personality_wide_short_and_not_when_unset() {
    use crate::personality::Personality as P;
    let footer = |app: &App, width: usize| stats_footer(app, width).to_string();
    let mut app = mkapp();
    app.active_profile = "work".into();
    let bare = footer(&app, 200);
    let bare_narrow = footer(&app, 56);

    app.personality = Some(P::Efficient);
    let wide = footer(&app, 200);
    assert!(wide.contains("efficient"), "{wide}");
    assert!(!wide.contains("p:"), "no p: prefix: {wide}");
    assert!(!bare.contains("efficient"), "unset shows nothing: {bare}");

    let narrow = footer(&app, 56);
    assert!(narrow.contains("eff"), "{narrow}");
    assert!(!narrow.contains("efficient"), "{narrow}");
    assert!(!narrow.contains("p:"), "{narrow}");

    app.personality = Some(P::Cautious);
    let (wide, narrow) = (footer(&app, 200), footer(&app, 56));
    assert!(wide.contains("cautious") && !wide.contains("p:"), "{wide}");
    assert!(
        narrow.contains("caut") && !narrow.contains("cautious"),
        "{narrow}"
    );
    assert!(!narrow.contains("p:"), "{narrow}");
    app.personality = None;
    assert_eq!(footer(&app, 200), bare, "unset is byte-identical");
    assert_eq!(footer(&app, 56), bare_narrow, "unset is byte-identical");
}

/// A turn in flight refuses the switch and changes nothing — same
/// contract as `/effort`: no session entry, no knob move, no re-pin.
#[tokio::test]
async fn personality_switch_is_refused_while_the_agent_is_in_a_turn() {
    let dir = tmp_dir();
    let mut agent = agent_with_id(&dir, "sess-per-busy", HooksConfig::default());
    agent.permission = crate::agent::permission::PermissionGate::new(false);
    let session_path = agent.session_path.clone();
    let slot = Arc::new(Mutex::new(None)); // the slot a live turn leaves behind
    drop(agent);
    let mut app = mkapp();
    app.personality = Some(P::Efficient);
    let mut term = test_term();
    apply_personality(&mut term, &mut app, &slot, Some(P::Cautious))
        .await
        .unwrap();
    assert_eq!(
        app.personality,
        Some(P::Efficient),
        "refusal keeps the old mode"
    );
    let text = std::fs::read_to_string(&session_path).unwrap();
    assert!(
        !text.contains("personality_change"),
        "a refused switch writes nothing: {text}"
    );
}

/// Session isolation, end to end: a live session with the knob set
/// (and the dispatch pin holding it) starts a `/new`; the fresh agent
/// runs unset and dispatches from it are unpinned. Then the old
/// session is resumed and its recorded switch comes back — agent,
/// footer cache and pin all restored together.
#[tokio::test]
async fn new_clears_and_resume_restores_agent_footer_and_dispatch_pin() {
    let _h = crate::TempNanopiHome::new();
    let cwd = tmp_dir();
    std::fs::create_dir_all(cwd.join("proj")).unwrap();
    let (first_path, _) =
        crate::session::new_session(&cwd.join("proj"), "m", "https://api.example/v1").unwrap();
    crate::session::append_personality_change(&first_path, None, Some(P::Cautious)).unwrap();

    let mut live = agent_with_id(&cwd.join("proj"), "sess-per-live", HooksConfig::default());
    live.personality = Some(P::Cautious);
    let slot = Arc::new(Mutex::new(Some(live)));
    crate::tool::agent::update_launch_spec(|spec| spec.personality = Some(P::Cautious));

    let mut app = mkapp();
    app.personality = Some(P::Cautious);
    let mut term = test_term();
    session_actions(KeyAction::NewSession, &mut app, &mut term, &slot)
        .await
        .unwrap();

    {
        let g = slot.lock().await;
        let a = g.as_ref().unwrap();
        assert_eq!(a.personality, None, "/new starts unset");
        assert_ne!(
            a.session_id, "sess-per-live",
            "a fresh session was swapped in"
        );
        let base = a.system_base.clone().expect("/new composes the base");
        assert!(
            !base.contains("Work personality:"),
            "no strategy section without a mode: {base}"
        );
    }
    assert_eq!(app.personality, None, "the footer cache follows");
    crate::tool::agent::update_launch_spec(|spec| spec.personality = None);

    // Resume the first session: its replayed knob must come back.
    let mut resumed =
        crate::agent::loop_::Agent::load_session(&first_path, &cwd.join("proj")).unwrap();
    assert_eq!(
        resumed.personality,
        Some(P::Cautious),
        "replay restored the mode"
    );
    // What `/resume` does next: hydrate (which composes the base
    // WITHOUT the personality), then re-append the restored mode.
    let diags = resumed.hydrate_resumed(
        Box::new(DeadProvider),
        crate::tool::ToolRegistry::standard(),
        crate::agent::permission::PermissionGate::new(false),
        HooksConfig::default(),
        "m".into(),
        "https://api.example/v1".into(),
        String::new(),
        crate::agent::build::SkillLoadPolicy::default(),
        false,
        crate::agent::prompt_override::PromptOverrides::from_cli(None, Vec::new(), false),
        &[],
    );
    assert!(diags.is_empty());
    let base = resumed
        .system_base
        .clone()
        .expect("hydrate composes the base");
    let base = append_personality_to_base(&base, resumed.personality);
    resumed.set_system_base(base.clone());
    assert!(
        base.contains("Work personality: Cautious"),
        "the strategy section is back for the first resumed turn"
    );
    let restored = resumed.personality;
    // The same re-pin the `/resume` action performs before the swap.
    crate::tool::agent::update_launch_spec(|spec| spec.personality = restored);
    app.personality = resumed.personality;
    assert_eq!(app.personality, Some(P::Cautious));

    // And the pin accepts the `None` direction a later `/personality
    // off` (or the /new above) must be able to write.
    crate::tool::agent::update_launch_spec(|spec| spec.personality = None);
    let _ = std::fs::remove_dir_all(&cwd);
}

/// `/reload` recomposes the base; a session with a mode set must keep
/// it — the reload re-appends the strategy section to the recomposed
/// base instead of silently clearing the knob until the next switch.
#[test]
fn reload_expression_keeps_the_personality_in_the_base() {
    let dir = tmp_dir();
    let mut agent = agent_with_id(&dir, "sess-per-reload", HooksConfig::default());
    let app = mkapp();
    agent.permission = crate::agent::permission::PermissionGate::new(false);
    agent.personality = Some(P::Cautious);
    let base = orchestrator_aware_base_prompt(&agent, app.orchestrator);
    agent.set_system_base(append_personality_to_base(&base, Some(P::Cautious)));
    assert!(agent
        .system_base
        .as_deref()
        .unwrap()
        .contains("Work personality: Cautious"));

    // The exact recompose `handle_reload` performs on the live agent.
    let base = orchestrator_aware_base_prompt(&agent, app.orchestrator);
    let base = append_personality_to_base(&base, agent.personality);
    agent.set_system_base(base.clone());
    assert!(
        base.contains("Work personality: Cautious"),
        "/reload must not drop the session's mode: {base}"
    );

    // Unset stays untouched (byte-identical base, no section).
    agent.personality = None;
    let base = orchestrator_aware_base_prompt(&agent, app.orchestrator);
    let base = append_personality_to_base(&base, agent.personality);
    agent.set_system_base(base.clone());
    assert!(!base.contains("Work personality:"));
}

// ── ISSUE #5: idle compaction (off by default) ───────────────────────

#[test]
fn idle_compact_is_off_by_default_and_waits_for_quiet_time() {
    let mut app = mkapp();
    let later = std::time::Instant::now() + std::time::Duration::from_secs(86_400);
    assert_eq!(app.idle_compact_after, None);
    assert!(!idle_compact_due(&app, true, true, later), "default off");

    app.idle_compact_after = Some(std::time::Duration::from_secs(60));
    let start = app.last_activity;
    assert!(!idle_compact_due(
        &app,
        true,
        true,
        start + std::time::Duration::from_secs(59)
    ));
    assert!(idle_compact_due(
        &app,
        true,
        true,
        start + std::time::Duration::from_secs(60)
    ));
    // Never with a turn/compaction running, or queued input.
    assert!(!idle_compact_due(&app, false, true, later));
    assert!(!idle_compact_due(&app, true, false, later));
    app.compact_queue.push_back(QueuedTurn::Other("x".into()));
    assert!(!idle_compact_due(&app, true, true, later));
}

#[tokio::test]
async fn user_message_during_idle_compact_cancels_it_and_queues_verbatim() {
    let mut app = mkapp();
    app.idle_compact_after = Some(std::time::Duration::from_secs(1));
    let token = CancellationToken::new();
    app.idle_compact = Some(token.clone());
    let pending = token.clone();
    app.compact_task = Some(tokio::spawn(async move {
        pending.cancelled().await;
        CompactOutcome {
            ran: false,
            before: 0,
            after: 0,
            usage: Default::default(),
            endpoint_usage: Default::default(),
            turn_count: 0,
        }
    }));
    let agent_slot: Arc<Mutex<Option<Agent>>> = Arc::new(Mutex::new(None));
    let (mut ag_rx, mut steer_tx, mut cancel, mut turn_task) = (None, None, None, None);
    let mut follow_up: VecDeque<QueuedTurn> = VecDeque::new();
    let mut term = test_term();
    let text = "  keep me exactly\nas typed  ";
    handle_action(
        KeyAction::StartTurn(text.into()),
        &mut app,
        &mut term,
        &agent_slot,
        &mut ag_rx,
        &mut steer_tx,
        &mut follow_up,
        &mut cancel,
        &mut turn_task,
    )
    .await
    .unwrap();
    assert!(token.is_cancelled(), "user input wins over the idle pass");
    assert!(turn_task.is_none(), "nothing starts on the taken-out agent");
    assert_eq!(app.compact_queue.len(), 1);
    assert_eq!(
        app.compact_queue[0].text(),
        text,
        "not dropped or rewritten"
    );
    let out = app.compact_task.take().unwrap().await.unwrap();
    assert!(!out.ran);
}

#[tokio::test]
async fn opening_a_session_compacts_nothing_and_restarts_the_idle_timer() {
    let _h = crate::TempNanopiHome::new();
    let cwd = tmp_dir();
    let (path, _) = crate::session::new_session(&cwd, "m", "https://api.example/v1").unwrap();
    // Large eligible history whose last activity is long past.
    for (role, content) in [
        ("user", "x".repeat(600_000)),
        ("assistant", "y".repeat(80_000)),
    ] {
        session::append_entry(
            &path,
            &session::SessionEntry::Message {
                id: crate::util::uuid::v7().to_string(),
                timestamp: "2020-01-01T00:00:00Z".into(),
                role: role.into(),
                content,
                model: None,
                origin: None,
            },
        )
        .unwrap();
    }
    let live = agent_with_id(&cwd, "open-no-compact", HooksConfig::default());
    let slot = Arc::new(Mutex::new(Some(live)));
    let mut app = mkapp();
    let after = std::time::Duration::from_secs(60);
    app.idle_compact_after = Some(after);
    app.last_activity = std::time::Instant::now() - after;
    let mut term = test_term();
    let (mut ag_rx, mut steer_tx, mut cancel, mut turn_task) = (None, None, None, None);
    let mut follow_up: VecDeque<QueuedTurn> = VecDeque::new();
    handle_action(
        KeyAction::ResumeSession(path.to_path_buf()),
        &mut app,
        &mut term,
        &slot,
        &mut ag_rx,
        &mut steer_tx,
        &mut follow_up,
        &mut cancel,
        &mut turn_task,
    )
    .await
    .unwrap();
    assert!(app.compact_task.is_none(), "no load-triggered pass");
    assert!(app.idle_compact.is_none());
    let now = std::time::Instant::now();
    assert!(!idle_compact_due(&app, true, true, now));
    assert!(idle_compact_due(&app, true, true, now + after));
}

// ── Watch sidecar notices (docs/design/watch-sidecar.md §6, §9, §12) ──

fn watch_notice(name: &str, new: usize, count: u64) -> crate::watch::WatchEvent {
    crate::watch::WatchEvent::Notice {
        name: name.into(),
        text: String::new(),
        new,
        count,
        template: Some("{new} new of {count}".into()),
        command: "wb inbox".into(),
        keys: Vec::new(),
        more: 0,
    }
}

/// With every source loaded, the pick order is
/// agent → human → steer ledger → agent report → registry report →
/// watch → plugin overflow.
#[test]
fn follow_up_sources_are_picked_in_the_documented_order_with_watch() {
    let _g = send_guard();
    crate::plugin_send::send("p", "from the plugin").expect("queued, no live channel");
    let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
    reg.push_report("a9", crate::agent_registry::AgentState::Completed, "done");
    let ledger = crate::steer_ledger::SteerLedger::default();
    ledger.enqueue("from the ledger".into());
    let mut slot: VecDeque<QueuedTurn> = VecDeque::new();
    slot.push_back(QueuedTurn::Other("from the human".into()));
    let mut reports: VecDeque<ReportBatch> = VecDeque::new();
    reports.push_back("outbox report".to_string().into());
    let mut watch = crate::watch::PendingNotices::default();
    watch.push(&watch_notice("wb", 2, 2));

    let mut got = Vec::new();
    let mut first = Some("from the agent".to_string());
    while let Some(t) = pick_follow_up_with_registry(
        first.take(),
        &mut slot,
        &mut reports,
        Some(&reg),
        &ledger,
        &mut watch,
    ) {
        got.push(t.text().to_string());
    }
    assert_eq!(got.len(), 7, "{got:?}");
    assert_eq!(got[0], "from the agent");
    assert_eq!(got[1], "from the human");
    assert_eq!(got[2], "from the ledger");
    assert_eq!(got[3], "outbox report");
    assert!(got[4].contains("[agent a9 finished"), "{got:?}");
    assert_eq!(
        got[5], "[watch wb] 2 new item(s), 2 pending, from `wb inbox`.\n2 new of 2",
        "watch before the plugin"
    );
    assert_eq!(got[6], "from the plugin");
}

/// A draft and a fresh key do not delay a watch notice: it follows the
/// agent report, is delivered once, and the editor stays as it was.
#[tokio::test]
async fn watch_notice_does_not_wait_for_a_draft() {
    let _g = send_guard();
    let reg = crate::agent_registry::AgentRegistry::new(&reg_cfg());
    reg.push_report("a1", crate::agent_registry::AgentState::Completed, "done");
    let mut app = mkapp();
    seed_input(&mut app, "typing");
    let _ = interpret_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    let before = editor_state(&app);
    app.watch_notices.push(&watch_notice("wb", 1, 1));
    app.watch_notices.push(&watch_notice("wb", 2, 3));
    assert_eq!(app.watch_notices.len(), 1, "coalesced: one per watch");
    let mut slot: VecDeque<QueuedTurn> = VecDeque::new();

    let got = draft_pick(&reg, &mut slot, &mut app).expect("report first");
    assert!(got.text().contains("[agent a1 finished"));
    let got = draft_pick(&reg, &mut slot, &mut app).expect("then the watch notice");
    assert_eq!(
        got.text(),
        "[watch wb] 3 new item(s), 3 pending, from `wb inbox`.\n3 new of 3"
    );
    assert!(app.watch_notices.is_empty());
    assert_eq!(draft_pick(&reg, &mut slot, &mut app), None, "no repeat");
    start_beside_draft(&mut app, got).await;
    assert!(app.watch_turn, "the turn runs unattended");
    assert_eq!(editor_state(&app), before);
}

/// Structural: `event_loop.rs` hands the watch queue to the pick in
/// exactly two places (idle tick, turn end), the ticker drains events
/// only through `drain_watch_events`, nothing steers a notice into a
/// running turn, and `follow_up.rs` is the only place that pops one.
#[test]
fn watch_notices_reach_the_pick_from_one_place_only() {
    let ev = include_str!("event_loop.rs");
    assert_eq!(
        ev.matches("&mut app.watch_notices").count(),
        2,
        "the idle tick and the turn end are the only hand-offs; do not add a third"
    );
    assert_eq!(ev.matches("pick_follow_up(").count(), 2);
    assert_eq!(ev.matches("drain_watch_events(").count(), 1);
    assert!(
        !ev.contains("watch_notices.pop") && !ev.contains("SteerMessage::FollowUp { text: n"),
        "a notice never steers into a running turn"
    );
    let all = [
        include_str!("actions/handle.rs"),
        include_str!("goal/drive.rs"),
        include_str!("quit.rs"),
    ]
    .concat();
    assert!(
        !all.contains("watch_notices.pop("),
        "only follow_up.rs pops"
    );
    let fu = include_str!("follow_up.rs");
    assert_eq!(fu.matches("watch.pop()").count(), 1);
    // And watch stays out of `live_work` (no keep-on-quit for it).
    let q = include_str!("quit.rs");
    let live = q
        .split_once("fn live_work")
        .unwrap()
        .1
        .split_once("\n}\n")
        .unwrap()
        .0;
    assert!(!live.contains("watch"), "watch is not live work");
}

/// A turn started by a watch notice is unattended: `ask_user` is hidden
/// from the schemas, and comes back once the turn is over.
#[test]
fn a_watch_turn_hides_ask_user() {
    let dir = tmp_dir();
    let mut agent = agent_with_id(&dir, "sess-ask-watch", HooksConfig::default());
    let mut app = mkapp();
    apply_orchestrator_mode(&mut app, &mut agent, true);
    let has = |a: &Agent| a.context.tools.iter().any(|t| t.name == "ask_user");
    assert!(!unattended_automation_turn(&app));

    app.watch_notices.push(&watch_notice("wb", 2, 2));
    let n = app.watch_notices.pop().unwrap();
    let claimed = app
        .watch_notices
        .take_staged_for(&n.text())
        .expect("staged");
    assert_eq!((claimed.name.as_str(), claimed.new), ("wb", 2));
    assert!(
        app.watch_notices.take_staged_for(&n.text()).is_none(),
        "claimed once"
    );
    // What the StartTurn arm does for it.
    app.watch_turn = true;
    assert!(unattended_automation_turn(&app));
    set_ask_user_schema_visible(&mut agent, !unattended_automation_turn(&app));
    assert!(!has(&agent));
    // Turn over (event_loop clears it).
    app.watch_turn = false;
    set_ask_user_schema_visible(&mut agent, !unattended_automation_turn(&app));
    assert!(has(&agent));
    // A human line with other text never claims a staged notice.
    app.watch_notices.push(&watch_notice("wb", 1, 1));
    app.watch_notices.pop();
    assert!(app
        .watch_notices
        .take_staged_for("typed by a human")
        .is_none());
}

/// Quit: shutdown kills the poll's process group and drops the handle,
/// the channel and queued notices; `exit_now` (every /quit choice) goes
/// through it, and so does the one place after `run_app`.
#[cfg(unix)]
#[tokio::test]
async fn quit_shuts_the_watch_sidecar_down() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("child.pid");
    let cfg = crate::config::WatchConfig {
        name: "w".into(),
        command: format!("sleep 120 & echo $! > {}; wait", pidfile.display()),
        interval: Some("5s".into()),
        timeout: Some("30s".into()),
        notify: None,
        instructions: Some("n".into()),
        cooldown: None,
        max_notices_per_hour: None,
        enabled: None,
    };
    let mut app = mkapp();
    app.start_watch(&[cfg], dir.path());
    assert!(app.watch.is_some() && app.watch_rx.is_some());
    let pid = loop {
        if let Some(p) = std::fs::read_to_string(&pidfile)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
        {
            break p;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    let alive = |pid: i32| {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| s.rsplit(')').next().and_then(|r| r.trim().chars().next()))
            .is_some_and(|c| c != 'Z')
    };
    assert!(alive(pid));
    app.watch_notices.push(&watch_notice("w", 1, 1));
    let mut term = test_term();
    exit_now(&mut term, &mut app).unwrap();
    assert!(app.should_exit);
    assert!(app.watch.is_none() && app.watch_rx.is_none());
    assert!(app.watch_notices.is_empty());
    for _ in 0..100 {
        if !alive(pid) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    }
    assert!(!alive(pid), "the poll's process group died with the quit");
    // Idempotent, so the post-run_app call is harmless.
    app.shutdown_watch();
    // And the exit path in run_tui_mode calls it after run_app.
    let src = include_str!("../tui.rs");
    let after = src.split_once("let mut result = run_app(").unwrap().1;
    let shutdown = after
        .find("app.shutdown_watch();")
        .expect("called after run_app");
    assert!(shutdown < after.find("agent_registry::kill_all_global();").unwrap());
    assert!(shutdown < after.find("std::process::exit(code)").unwrap());
}

/// `/new` and session switches forget the dedup state and drop the old
/// conversation's undelivered notices.
#[test]
fn session_reset_drops_undelivered_notices() {
    let mut app = mkapp();
    app.watch_notices.push(&watch_notice("wb", 1, 1));
    app.watch_turn = true;
    let mut term = test_term();
    end_goal_and_loop(&mut term, &mut app, "new session").unwrap();
    assert!(app.watch_notices.is_empty());
    assert!(!app.watch_turn);
}

// ── Turn timestamps ─────────────────────────────────────────────────

const SENT_AT: &str = "2026-01-02T18:04:05Z";

/// `SENT_AT` in the system timezone; literal where the test run pins TZ.
fn local_sent_at() -> String {
    let want = chrono::DateTime::parse_from_rfc3339(SENT_AT)
        .unwrap()
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    match std::env::var("TZ").as_deref() {
        Ok("UTC") => assert_eq!(want, "2026-01-02 18:04:05"),
        Ok("Asia/Shanghai") => assert_eq!(want, "2026-01-03 02:04:05"),
        _ => {}
    }
    want
}

fn row_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

/// Scrollback rows `f` writes. Callers hold `crate::test_lock`.
fn held_rows(f: impl FnOnce(&mut Term)) -> Vec<String> {
    let mut term = test_term();
    crate::mode::agent_panel::hold();
    f(&mut term);
    crate::mode::agent_panel::release()
        .iter()
        .map(|r| r.spans.iter().map(|(s, _)| s.as_str()).collect())
        .collect()
}

#[test]
fn turn_stamp_converts_offsets_and_rejects_bad_dates() {
    let east8 = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    for same_instant in [
        SENT_AT,
        "2026-01-02T13:04:05-05:00",
        "2026-01-02T23:34:05.750+05:30",
    ] {
        assert_eq!(
            turn_stamp(same_instant, &chrono::Utc).as_deref(),
            Some("2026-01-02 18:04:05")
        );
        assert_eq!(
            turn_stamp(same_instant, &east8).as_deref(),
            Some("2026-01-03 02:04:05")
        );
        assert_eq!(
            turn_stamp(same_instant, &chrono::Local),
            Some(local_sent_at())
        );
    }
    for bad in ["", "t", "2026-13-40T00:00:00Z", "2026-01-02 18:04"] {
        assert_eq!(turn_stamp(bad, &chrono::Local), None, "{bad:?}");
    }
}

/// The header reuses the top padding row: same row count with, without
/// and with an invalid time, for multi-line prompts and narrow screens.
#[test]
fn user_card_header_adds_no_rows() {
    let msg = "first line\nsecond line";
    let rows = user_echo_rows(msg, true, Some(SENT_AT), 80);
    let text: Vec<String> = rows.iter().map(|(l, _)| row_text(l)).collect();
    let header = you_header();
    assert_eq!(
        text,
        ["", header.as_str(), "  first line", "  second line", "", ""]
    );
    assert!(rows[1].1.is_some(), "inside the card");
    let (you, time) = (rows[1].0.spans[0].style, rows[1].0.spans[1].style);
    assert!(you.add_modifier.contains(Modifier::BOLD));
    assert_ne!(you.fg, time.fg, "muted time");
    assert_eq!(you.bg, rows[2].0.spans[1].style.bg, "on the card");
    let exact = header_cols(&header);
    assert_eq!(
        row_text(&user_echo_rows(msg, true, Some(SENT_AT), exact)[1].0),
        header
    );
    for (sent_at, width, want) in [
        (None, 80, "  You"),
        (Some(""), 80, "  You"),
        (Some("t"), 80, "  You"),
        (Some(SENT_AT), exact - 1, "  You"),
        (Some(SENT_AT), 4, "  Y…"),
        (Some(SENT_AT), 2, ""),
    ] {
        let got = user_echo_rows(msg, true, sent_at, width);
        assert_eq!(got.len(), rows.len());
        assert_eq!(row_text(&got[1].0), want, "{sent_at:?} at {width}");
    }
    let report = user_echo_rows(msg, false, None, 80);
    assert_eq!(row_text(&report[1].0), "");
}

#[test]
fn reply_header_names_model_and_fits_narrow_screens() {
    let time = local_sent_at();
    let full = format!("◆ glm-5 · {time}");
    let line = reply_header(Some("glm-5"), Some(SENT_AT), 80);
    assert_eq!(row_text(&line), full);
    let (name, stamp) = (line.spans[0].style, line.spans[1].style);
    assert!(name.add_modifier.contains(Modifier::BOLD));
    assert_ne!(name.fg, stamp.fg);
    assert_ne!(
        Some(name.fg),
        Some(user_echo_rows("", true, None, 80)[1].0.spans[0].style.fg)
    );
    let exact = header_cols(&full);
    for (model, sent_at, width, want) in [
        (Some("glm-5"), Some(SENT_AT), exact, full.as_str()),
        (Some("glm-5"), Some(SENT_AT), exact - 1, "◆ glm-5"),
        (Some("glm-5"), Some("bad"), 80, "◆ glm-5"),
        (None, None, 80, "◆ Assistant"),
        (Some(""), None, 80, "◆ Assistant"),
        (Some("模型模型"), None, 7, "◆ 模型…"),
    ] {
        let got = reply_header(model, sent_at, width);
        assert_eq!(row_text(&got), want, "{model:?} at {width}");
        assert!(got.width() <= width);
    }
}

fn header_cols(s: &str) -> usize {
    Line::from(s.to_owned()).width()
}

fn you_header() -> String {
    format!("  You · {}", local_sent_at())
}

fn replay_message(role: &str, content: &str, model: Option<&str>) -> session::SessionEntry {
    session::SessionEntry::Message {
        id: "m".into(),
        timestamp: SENT_AT.into(),
        role: role.into(),
        content: content.into(),
        model: model.map(str::to_owned),
        origin: None,
    }
}

/// A late first reply shows one header per user card and reply, live and
/// replayed.
#[test]
fn delayed_echo_and_replay_show_one_header_per_message() {
    let _g = crate::test_lock();
    let you = you_header();
    let model = format!("◆ m1 · {}", local_sent_at());
    let mut app = mkapp();
    app.pending_chat = Some(PendingChat {
        gate: ChatCommit::new(SENT_AT.into()),
        ..pending_chat("one\ntwo")
    });
    let delta = |text: &str| AgentEvent::TextDelta {
        content_index: 0,
        text: text.into(),
    };
    let start = || AgentEvent::ReplyStart {
        model: "m1".into(),
        sent_at: SENT_AT.into(),
    };
    let live = held_rows(|term| {
        for ev in [
            AgentEvent::ChatCommitted,
            start(),
            delta("ans"),
            delta("wer\nmore\n"),
            start(),
            delta("second reply\n"),
        ] {
            on_agent_event(term, &mut app, ev).unwrap();
        }
    });
    assert_eq!(live[..6], ["", you.as_str(), "  one", "  two", "", ""]);
    assert_eq!(
        live[6..],
        [model.as_str(), "answer", "more", "second reply"]
    );

    let replayed = held_rows(|term| {
        let entries = [
            replay_message("user", "one\ntwo", None),
            replay_message("assistant", "answer", Some("m1")),
            replay_message("user", "[agent a1 finished: done] ok", None),
            replay_message("assistant", session::ABORTED_REPLY, None),
        ];
        replay_history(term, &mut app, &entries, "old").unwrap();
    });
    assert_eq!(replayed[..6], live[..6], "replay draws the live card");
    assert_eq!(replayed[6..8], [model.as_str(), "answer"]);
    assert_eq!(replayed.iter().filter(|r| *r == &you).count(), 1);
    assert_eq!(replayed.iter().filter(|r| *r == &model).count(), 1);
    assert!(replayed
        .iter()
        .any(|r| r.contains("[agent a1 done]") && r.contains(":04:05")));
    assert!(replayed.iter().any(|r| r == session::ABORTED_REPLY));
}

/// Tool calls add no header and do not split a group: the reply texts around
/// them share one, and a tool-only exchange gets none, live and replayed.
#[test]
fn tool_calls_add_no_reply_header() {
    let _g = crate::test_lock();
    let header = format!("◆ m1 · {}", local_sent_at());
    let headers = |rows: Vec<String>| {
        rows.into_iter()
            .filter(|r| r.starts_with('◆'))
            .collect::<Vec<_>>()
    };
    let call = || AgentEvent::ToolCall {
        content_index: 0,
        call: crate::event::ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "true"}),
        },
    };
    let result = || AgentEvent::ToolResult {
        call_id: "c1".into(),
        tool_name: "bash".into(),
        content: "ok".into(),
        is_error: false,
        elapsed_ms: 1,
    };
    let reply = |text: &str| {
        [
            AgentEvent::ReplyStart {
                model: "m1".into(),
                sent_at: SENT_AT.into(),
            },
            AgentEvent::TextDelta {
                content_index: 0,
                text: text.into(),
            },
        ]
    };
    let mut app = mkapp();
    let live = held_rows(|term| {
        let events = reply("before")
            .into_iter()
            .chain([call(), result()])
            .chain(reply("after\n"))
            .chain([call(), result()]);
        for ev in events {
            on_agent_event(term, &mut app, ev).unwrap();
        }
    });
    assert_eq!(headers(live), [header.as_str()]);

    let tool: Vec<session::SessionEntry> = [
        serde_json::json!({"type": "tool_call", "id": "c1", "tool_name": "bash",
            "arguments": {"command": "true"}, "timestamp": SENT_AT}),
        serde_json::json!({"type": "tool_result", "tool_call_id": "c1",
            "content": "ok", "is_error": false, "timestamp": SENT_AT}),
    ]
    .into_iter()
    .map(|v| serde_json::from_value(v).expect("session entry"))
    .collect();
    let mut replay = |entries: &[session::SessionEntry]| {
        headers(held_rows(|term| {
            replay_history(term, &mut app, entries, "m1").unwrap()
        }))
    };
    assert!(replay(&tool).is_empty());
    let mut entries = vec![replay_message("assistant", "before", None)];
    entries.extend(tool.clone());
    entries.push(replay_message("assistant", "after", None));
    entries.extend(tool);
    assert_eq!(replay(&entries), [header.as_str()]);
}

/// One model's replies share a header until 60 s pass between neighbouring
/// segments, or an input, notice or model switch comes between them.
#[test]
fn reply_headers_group_live_and_replayed() {
    let _g = crate::test_lock();
    let at = |secs: u32| format!("2026-01-02T18:{:02}:{:02}Z", secs / 60, secs % 60);
    let entry = |role: &str, content: &str, model: &str, secs: u32| {
        let mut entry = replay_message(role, content, Some(model));
        if let session::SessionEntry::Message { timestamp, .. } = &mut entry {
            *timestamp = at(secs);
        }
        entry
    };
    // (text, model, seconds, gets a header); "" as model marks an input.
    let steps: &[(&str, &str, u32, bool)] = &[
        ("go", "", 0, false),
        // Seven short gaps, well over 60 s in total.
        ("s0", "m1", 0, true),
        ("s1", "m1", 13, false),
        ("s2", "m1", 43, false),
        ("s3", "m1", 66, false),
        ("s4", "m1", 90, false),
        ("s5", "m1", 110, false),
        ("s6", "m1", 140, false),
        ("just under", "m1", 199, false),
        ("long wait", "m1", 259, true),
        ("after it", "m1", 260, false),
        ("again", "", 261, false),
        ("answer", "m1", 262, true),
        ("[agent a1 finished: done] ok", "", 263, false),
        ("noted", "m1", 264, true),
        ("[watch ci] 1 new", "", 265, false),
        ("seen", "m1", 266, true),
        ("switched", "m2", 267, true),
        ("same", "m2", 268, false),
    ];
    let want: Vec<&str> = steps.iter().filter(|s| s.3).map(|s| s.0).collect();
    // The body row under each header, and every reply body present.
    let check = |rows: Vec<String>, want: &[&str], bodies: &[&str]| {
        let under: Vec<&str> = rows
            .windows(2)
            .filter(|w| w[0].starts_with('◆'))
            .map(|w| w[1].as_str())
            .collect();
        assert_eq!(under, want, "{rows:#?}");
        for body in bodies {
            assert!(rows.iter().any(|r| r == body), "{body}: {rows:#?}");
        }
    };
    let bodies: Vec<&str> = steps
        .iter()
        .filter(|s| !s.1.is_empty())
        .map(|s| s.0)
        .collect();

    let mut app = mkapp();
    let live = held_rows(|term| {
        for &(text, model, secs, _) in steps {
            if model.is_empty() {
                let auto = text.starts_with('[');
                render_prompt_echo(term, &mut app, text, None, auto).unwrap();
                continue;
            }
            for ev in [
                AgentEvent::ReplyStart {
                    model: model.into(),
                    sent_at: at(secs),
                },
                AgentEvent::TextDelta {
                    content_index: 0,
                    text: format!("{text}\n"),
                },
                AgentEvent::ToolCall {
                    content_index: 0,
                    call: crate::event::ToolCall {
                        id: "c".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({"command": "true"}),
                    },
                },
                AgentEvent::ToolResult {
                    call_id: "c".into(),
                    tool_name: "bash".into(),
                    content: "ok".into(),
                    is_error: false,
                    elapsed_ms: 1,
                },
            ] {
                on_agent_event(term, &mut app, ev).unwrap();
            }
        }
    });
    check(live, &want, &bodies);

    let entries: Vec<_> = steps
        .iter()
        .map(|&(text, model, secs, _)| {
            let role = if model.is_empty() {
                "user"
            } else {
                "assistant"
            };
            entry(role, text, model, secs)
        })
        .collect();
    let replayed = held_rows(|term| replay_history(term, &mut app, &entries, "m1").unwrap());
    check(replayed, &want, &bodies);

    // A hidden prefix or an earlier repaint never swallows the first header.
    app.max_replay_entries = 2;
    for _ in 0..2 {
        let tail = held_rows(|term| replay_history(term, &mut app, &entries, "m1").unwrap());
        check(tail, &["switched"], &["switched", "same"]);
    }
    // Nor the first live reply after the repaint.
    let next = held_rows(|term| {
        for ev in [
            AgentEvent::ReplyStart {
                model: "m2".into(),
                sent_at: at(269),
            },
            AgentEvent::TextDelta {
                content_index: 0,
                text: "live\n".into(),
            },
        ] {
            on_agent_event(term, &mut app, ev).unwrap();
        }
    });
    check(next, &["live"], &["live"]);
    // An answer given through `ask_user` is user input too.
    let asked = held_rows(|term| {
        for ev in [
            AgentEvent::ToolCall {
                content_index: 0,
                call: crate::event::ToolCall {
                    id: "q".into(),
                    name: crate::tool::ask_user::NAME.into(),
                    arguments: serde_json::json!({}),
                },
            },
            AgentEvent::ReplyStart {
                model: "m2".into(),
                sent_at: at(270),
            },
            AgentEvent::TextDelta {
                content_index: 0,
                text: "answered\n".into(),
            },
        ] {
            on_agent_event(term, &mut app, ev).unwrap();
        }
    });
    check(asked, &["answered"], &["answered"]);
}

/// Sessions without a per-message model use the header model and recorded
/// switches, including switches older than the repaint cap.
#[test]
fn replay_names_old_replies_from_recorded_model_changes() {
    let _g = crate::test_lock();
    let change = |to: &str| session::SessionEntry::ModelChange {
        timestamp: SENT_AT.into(),
        from: "x".into(),
        to: to.into(),
    };
    let reply = || replay_message("assistant", "a", None);
    let old: session::SessionEntry = serde_json::from_str(
        r#"{"type":"message","id":"m","timestamp":"t","role":"assistant","content":"a"}"#,
    )
    .unwrap();
    assert!(!serde_json::to_string(&old).unwrap().contains("model"));
    let time = local_sent_at();
    let names = |app: &mut App, entries: &[session::SessionEntry], header: &str| {
        held_rows(|term| replay_history(term, app, entries, header).unwrap())
            .into_iter()
            .filter(|r| r.starts_with('◆'))
            .collect::<Vec<_>>()
    };
    let mut app = mkapp();
    assert_eq!(
        names(&mut app, &[reply(), change("b"), reply()], "a"),
        [format!("◆ a · {time}"), format!("◆ b · {time}")]
    );
    assert_eq!(
        names(&mut app, &[reply()], ""),
        [format!("◆ Assistant · {time}")]
    );
    app.max_replay_entries = 1;
    assert_eq!(
        names(&mut app, &[change("b"), reply(), reply()], "a"),
        [format!("◆ b · {time}")]
    );
}

/// A steer that waits in the ledger keeps the time it was sent, whether
/// it starts the next turn or the running turn takes it.
#[test]
fn queued_and_taken_steers_keep_their_send_time() {
    let _g = crate::test_lock();
    let queued = QueuedTurn::Chat {
        text: "q".into(),
        draft: "q".into(),
        sent_at: SENT_AT.into(),
    };
    assert!(matches!(
        queued.into_action(),
        KeyAction::ChatTurn { sent_at, .. } if sent_at == SENT_AT
    ));
    let mut app = mkapp();
    let rows = held_rows(|term| {
        let taken = AgentEvent::SteerTaken {
            text: "steer".into(),
            sent_at: Some(SENT_AT.into()),
        };
        on_agent_event(term, &mut app, taken).unwrap();
    });
    assert_eq!(rows[1], you_header());
}

/// Resume replay draws the same one line per call (no duration) and leaves
/// nothing for the panes.
#[test]
fn replayed_tool_calls_draw_one_line_and_no_panes() {
    // agent_panel's held buffer is process-global; serialise its users.
    let _g = crate::test_lock();
    let mut app = mkapp();
    let mut term = test_term();
    let entries: Vec<crate::session::SessionEntry> = [
        serde_json::json!({"type": "tool_call", "id": "c1", "tool_name": "bash",
            "arguments": {"command": "false"}, "timestamp": "t"}),
        serde_json::json!({"type": "tool_result", "tool_call_id": "c1",
            "content": "out\nexit status 1", "is_error": true, "timestamp": "t"}),
    ]
    .into_iter()
    .map(|v| serde_json::from_value(v).expect("session entry"))
    .collect();
    crate::mode::agent_panel::hold();
    replay_history(&mut term, &mut app, &entries, "m").unwrap();
    let held = crate::mode::agent_panel::release();
    assert!(held.is_empty(), "{} rows held", held.len());
    assert!(app.panes.think.is_empty());
}

// ── Trace panel ─────────────────────────────────────────────────────

fn trace_press(app: &mut App, term: &mut Term, code: KeyCode, mods: KeyModifiers) {
    match interpret_key(app, KeyEvent::new(code, mods)) {
        KeyAction::ToggleTracePanel => toggle_trace_panel(term, app).unwrap(),
        KeyAction::CloseAgentPanel => close_agent_panel(term, app).unwrap(),
        KeyAction::ExpandTraceCall => app.trace_view.as_mut().unwrap().toggle_expand(&app.trace),
        KeyAction::ScrollAgentPanelLines(n) => {
            app.trace_view.as_mut().unwrap().lines(&app.trace, n)
        }
        KeyAction::ScrollAgentPanel(n) => app.trace_view.as_mut().unwrap().scroll_mut().page(n),
        KeyAction::ScrollAgentPanelTop => app.trace_view.as_mut().unwrap().home(&app.trace),
        KeyAction::ScrollAgentPanelBottom => app.trace_view.as_mut().unwrap().end(),
        KeyAction::SwitchAgentPanelTab | KeyAction::CyclePanelTab(_) => {
            app.trace_view.as_mut().unwrap().switch_tab()
        }
        _ => {}
    }
}

fn trace_app(calls: usize) -> App {
    let mut app = mkapp();
    app.trace.new_turn();
    app.trace.push_think("first thought\n想一想", true);
    for i in 0..calls {
        let id = format!("c{i}");
        app.trace.call(&id, " $ ", &format!("cmd{i:02}"));
        app.trace.result(
            &id,
            &format!("out{i:02}-a\n\u{1b}[31mout{i:02}-b"),
            false,
            12300,
        );
    }
    app.trace.new_turn();
    app.trace.push_think("second thought", true);
    app
}

fn trace_screen(app: &mut App, width: u16, height: u16) -> String {
    app.term_rows = height;
    let area = Rect::new(0, 0, width, height);
    let mut buf = Buffer::empty(area);
    draw_split(&mut buf, area, app, None);
    let mut out = String::new();
    for y in 0..height {
        let mut x = 0;
        while x < width {
            let sym = buf[(x, y)].symbol();
            out.push_str(sym);
            x += agents_strip::display_width(sym).max(1) as u16;
        }
        out.push('\n');
    }
    out
}

#[test]
fn trace_panel_opens_and_closes_from_either_focus() {
    use crate::mode::agent_panel::Focus;
    let _g = crate::test_lock();
    let mut app = trace_app(1);
    let mut term = test_term();
    let ctrl_t = (KeyCode::Char('t'), KeyModifiers::CONTROL);
    let none = KeyModifiers::NONE;
    for focus in [Focus::Panel, Focus::Console] {
        trace_press(&mut app, &mut term, ctrl_t.0, ctrl_t.1);
        assert!(app.trace_view.is_some() && app.agent_panel.is_some());
        assert_eq!(app.agent_focus, Focus::Panel);
        app.agent_focus = focus;
        trace_press(&mut app, &mut term, ctrl_t.0, ctrl_t.1);
        assert!(app.trace_view.is_none() && app.agent_panel.is_none());
        assert_eq!(app.agent_focus, Focus::Console);
    }
    // F2 moves the focus; Esc closes only a focused panel.
    trace_press(&mut app, &mut term, ctrl_t.0, ctrl_t.1);
    trace_press(&mut app, &mut term, KeyCode::F(2), none);
    assert_eq!(app.agent_focus, Focus::Console);
    trace_press(&mut app, &mut term, KeyCode::Esc, none);
    assert!(app.trace_view.is_some());
    trace_press(&mut app, &mut term, KeyCode::F(2), none);
    trace_press(&mut app, &mut term, KeyCode::Esc, none);
    assert!(app.trace_view.is_none() && app.agent_panel.is_none());
}

#[test]
fn trace_tools_select_expand_tabs_and_scroll() {
    let mut app = trace_app(40);
    app.trace_view = Some(TraceView::default());
    app.agent_focus = crate::mode::agent_panel::Focus::Panel;
    let mut term = test_term();
    let none = KeyModifiers::NONE;
    let text = trace_screen(&mut app, 120, 24);
    assert!(text.contains("[Tools] · Think"), "{text}");
    assert!(text.contains("✓ bash  cmd39  12.3s"), "{text}");
    assert!(!text.contains("cmd00") && !text.contains("out39"), "{text}");

    trace_press(&mut app, &mut term, KeyCode::Up, none);
    trace_press(&mut app, &mut term, KeyCode::Enter, none);
    let text = trace_screen(&mut app, 120, 24);
    assert!(
        text.contains("│ out38-a") && text.contains("│ out38-b"),
        "{text}"
    );
    assert!(!text.contains("[31m") && !text.contains("out39"), "{text}");
    trace_press(&mut app, &mut term, KeyCode::Enter, none);
    assert!(!trace_screen(&mut app, 120, 24).contains("out38"));

    trace_press(&mut app, &mut term, KeyCode::Home, none);
    let text = trace_screen(&mut app, 120, 24);
    assert!(text.contains("cmd00") && !text.contains("cmd39"), "{text}");
    trace_press(&mut app, &mut term, KeyCode::PageDown, none);
    assert!(!trace_screen(&mut app, 120, 24).contains("cmd00"));
    trace_press(&mut app, &mut term, KeyCode::End, none);
    assert!(trace_screen(&mut app, 120, 24).contains("cmd39"));

    trace_press(&mut app, &mut term, KeyCode::Tab, none);
    let text = trace_screen(&mut app, 120, 24);
    assert!(text.contains("Tools · [Think]"), "{text}");
    for part in [
        "── turn 1 ──",
        "first thought",
        "想一想",
        "── turn 2 ──",
        "second thought",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    app.trace.push_think(&"\nmore".repeat(60), false);
    trace_press(&mut app, &mut term, KeyCode::PageUp, none);
    assert!(!trace_screen(&mut app, 120, 24).contains("first thought"));
    trace_press(&mut app, &mut term, KeyCode::Home, none);
    assert!(trace_screen(&mut app, 120, 24).contains("first thought"));
    trace_press(&mut app, &mut term, KeyCode::Left, none);
    assert!(trace_screen(&mut app, 120, 24).contains("[Tools]"));
}

#[test]
fn trace_on_a_narrow_terminal_takes_the_whole_screen() {
    use crate::mode::agent_panel::Focus;
    let mut app = trace_app(2);
    app.trace_view = Some(TraceView::default());
    app.agent_focus = Focus::Panel;
    let text = trace_screen(&mut app, 60, 20);
    assert!(
        text.starts_with('╔') && text.lines().next().unwrap().ends_with('╗'),
        "{text}"
    );
    assert!(!text.contains("> "), "{text}");
    app.agent_focus = Focus::Console;
    let text = trace_screen(&mut app, 60, 20);
    assert!(text.contains("> ") && !text.contains("[Tools]"), "{text}");
    let text = trace_screen(&mut app, 120, 20);
    assert!(text.contains("> ") && text.contains("[Tools]"), "{text}");
}

#[test]
fn trace_and_agent_panel_share_the_right_column() {
    use crate::agent_registry::AgentState::*;
    let _g = crate::test_lock();
    let (_d, reg, mut app, mut term) = panel_fixture(&[("one", Running)], "a1");
    toggle_trace_panel(&mut term, &mut app).unwrap();
    assert!(app.trace_view.is_some() && app.agent_panel_id.is_none());
    assert!(app.agent_panel.as_ref().is_some_and(|p| p.view.is_none()));
    open_agent_panel_in(&mut term, &mut app, &reg.snapshot(), "a1").unwrap();
    assert!(app.trace_view.is_none());
    assert_eq!(app.agent_panel_id.as_deref(), Some("a1"));
    assert!(app.agent_panel.as_ref().is_some_and(|p| p.view.is_some()));
    close_agent_panel(&mut term, &mut app).unwrap();
    assert!(app.agent_panel.is_none() && app.trace_view.is_none());
}

#[test]
fn trace_is_filled_by_replay_without_thinking() {
    let _g = crate::test_lock();
    let mut app = mkapp();
    let mut term = test_term();
    app.max_replay_entries = 0;
    let entries = vec![
        session::SessionEntry::ToolCall {
            id: "c1".into(),
            tool_name: "bash".into(),
            arguments: serde_json::json!({"command": "echo hi"}),
            timestamp: String::new(),
        },
        session::SessionEntry::ToolResult {
            tool_call_id: "c1".into(),
            content: "hi\n".into(),
            images: Vec::new(),
            is_error: true,
            timestamp: String::new(),
        },
    ];
    crate::mode::agent_panel::hold();
    replay_history(&mut term, &mut app, &entries, "m").unwrap();
    crate::mode::agent_panel::release();
    assert_eq!(app.trace.calls.len(), 1);
    assert_eq!(app.trace.calls[0].output, ["hi"]);
    assert_eq!(app.trace.calls[0].done, Some((true, 0)));
    assert!(app.trace.thinks.is_empty());
}

#[test]
fn trace_memory_is_bounded_and_drops_the_oldest() {
    let mut t = Trace::default();
    let big = "x".repeat(99) + "\n";
    for i in 0..40 {
        let id = format!("c{i}");
        t.call(&id, " $ ", "big");
        t.result(&id, &big.repeat(10_000), false, 1);
    }
    assert!(t.calls.back().unwrap().cut);
    let kept: usize = t
        .calls
        .iter()
        .flat_map(|c| &c.output)
        .map(|l| l.len())
        .sum();
    assert!(kept <= TRACE_CAP && t.calls.len() < 40);
    t.push_think(&"é".repeat(TRACE_CAP), true);
    assert!(t.calls.is_empty());
    assert!(t.thinks[0].text.len() <= TRACE_CAP);
}

#[cfg(unix)]
#[tokio::test]
async fn agents_transfer_moves_the_agent_or_says_why_not() {
    use crate::tool::agent::tests::transfer_cases::{ended_agent, Installed};
    let (cwd, l) = ended_agent().await;
    let _installed = Installed::new(&l);
    let command = |line: &str| match dispatch_slash(SlashCmd::Agents, line.into()) {
        KeyAction::TransferAgent { query, model } => {
            transfer_agent(&query, model.as_deref(), cwd.path())
        }
        _ => panic!("{line} is not a transfer"),
    };
    let (text, colour) = command("transfer a1 nope");
    assert!(text.contains("not in the active worker pool"), "{text}");
    assert_eq!(colour, Color::Yellow);
    let (text, colour) = command("transfer a1 beta/org/fallback");
    assert!(
        text.contains("a1: moving from alpha/gpt-5.4 to beta/org/fallback"),
        "{text}"
    );
    assert_eq!(colour, Color::Cyan);
    l.registry.wait_stopped(&["a1".into()]).await;
    let agent = l.registry.snapshot().remove(0);
    assert_eq!(agent.state, crate::agent_registry::AgentState::Completed);
    assert_eq!(agent.route.model.as_deref(), Some("org/fallback"));
}

// ── Who said it: `You` for typed text, `Notice` for the rest ─────────

const JOB_NOTICE: &str = "[job j-1a2b exited 0 after 2s · 3 B output · use job_output to read]";
const WATCHDOG_NOTICE: &str = "[watchdog] a2: no file change yet";

fn recorded_text() -> Vec<String> {
    crate::mode::agent_panel::release()
        .into_iter()
        .map(|r| r.spans.into_iter().map(|(t, _)| t).collect::<String>())
        .collect()
}

#[tokio::test]
async fn live_notices_are_headed_notice_and_typed_lookalikes_you() {
    let _g = crate::test_lock();
    for notice in [JOB_NOTICE, WATCHDOG_NOTICE] {
        for typed in [false, true] {
            let mut app = mkapp();
            let mut term = test_term();
            let turn = if typed {
                QueuedTurn::Other(notice.into())
            } else {
                pick_user_and_reports(
                    None,
                    &mut VecDeque::new(),
                    &mut VecDeque::from([ReportBatch::from(notice.to_string())]),
                    &Default::default(),
                )
                .expect("a queued report")
            };
            let agent_slot: Arc<Mutex<Option<Agent>>> = Arc::new(Mutex::new(None));
            crate::mode::agent_panel::hold();
            handle_action(
                turn.into_action(),
                &mut app,
                &mut term,
                &agent_slot,
                &mut None,
                &mut None,
                &mut VecDeque::new(),
                &mut None,
                &mut None,
            )
            .await
            .unwrap();
            let text = recorded_text();
            let (want, other) = if typed {
                ("  You · ", "Notice")
            } else {
                ("  Notice · ", "You")
            };
            assert!(text.iter().any(|l| l.starts_with(want)), "{text:?}");
            assert!(!text.iter().any(|l| l.contains(other)), "{text:?}");
        }
    }
}

#[test]
fn replayed_notices_are_headed_notice_with_and_without_a_stored_origin() {
    let _g = crate::test_lock();
    let replay = |content: &str, origin: Option<&str>| {
        let mut line = serde_json::json!({"type": "message", "id": "m",
            "timestamp": SENT_AT, "role": "user", "content": content});
        if let Some(origin) = origin {
            line["origin"] = origin.into();
        }
        let entry: session::SessionEntry = serde_json::from_value(line).unwrap();
        let mut app = mkapp();
        let mut term = test_term();
        crate::mode::agent_panel::hold();
        replay_history(&mut term, &mut app, &[entry], "m").unwrap();
        recorded_text()
            .into_iter()
            .find(|l| l.starts_with("  You") || l.starts_with("  Notice"))
            .expect("a header")
    };
    let retry = crate::mode::tui::goal::TURN_RETRY_NUDGE;
    for notice in [
        JOB_NOTICE,
        WATCHDOG_NOTICE,
        "[/loop self-paced · iteration 1]",
        retry,
    ] {
        assert!(replay(notice, None).starts_with("  Notice · "), "{notice}");
        assert!(
            replay(notice, Some("user")).starts_with("  You · "),
            "{notice}"
        );
    }
    assert!(replay("any text", Some("auto")).starts_with("  Notice · "));
    assert!(replay("hello", None).starts_with("  You · "));
}
