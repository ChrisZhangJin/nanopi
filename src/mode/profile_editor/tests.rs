use super::*;

#[test]
fn preferences_describe_scoring_and_metrics_show_success() {
    assert_eq!(
        PREFERENCES.map(|(_, why)| why),
        [
            "balanced: measured success, cost and speed; tries others now and then",
            "cheapest workers that still succeed",
            "strongest workers first (tier and measured success)",
        ]
    );
    let e = ProfileEditor::new("p".into(), true, catalogue(), ProfileCurrent::default());
    let m = e.models[0].clone();
    assert!(!e.metrics(&m).contains("success"));
    let row = |d: &str, s, f, n| crate::stats::outcome::OutcomeAgg {
        account: m.account.clone(),
        model: m.model.clone(),
        difficulty: d.into(),
        w_succ: s,
        w_fail: f,
        n,
        avg_turns: 0.0,
        avg_tokens: 0.0,
        avg_duration_ms: 0.0,
        avg_cache_input: 0.0,
    };
    let e = e.with_outcomes(&[row("easy", 6.0, 0.0, 6), row("medium", 2.0, 2.0, 4)]);
    let p =
        crate::stats::outcome::smoothed_success(8.0, 2.0, crate::worker_routing::model_prior(&m));
    assert!(
        e.metrics(&m)
            .ends_with(&format!(" · success {p:.2} (n=10)")),
        "{}",
        e.metrics(&m)
    );
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl_key(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn typ(e: &mut ProfileEditor, s: &str) {
    for c in s.chars() {
        e.handle_key(key(KeyCode::Char(c)));
    }
}

fn wm(id: &str, tier: Option<crate::models::Tier>) -> WorkerModel {
    let (account, model) = id.split_once('/').unwrap();
    let mut tags = crate::models::Tags::EMPTY;
    tags.tier = tier;
    tags.tools = Some(true);
    WorkerModel {
        id: id.into(),
        account: account.into(),
        model: model.into(),
        tags,
        context: Some(200_000),
        max_difficulty: crate::worker_routing::default_max_difficulty(model),
    }
}

pub(crate) fn catalogue() -> Vec<WorkerModel> {
    use crate::models::Tier;
    vec![
        wm("office/claude-opus-5-5-20261130", Some(Tier::Frontier)),
        wm("office/claude-opus-5-5", None),
        wm("office/gpt-4.1", Some(Tier::Mid)),
        wm("office/claude-haiku-4-5", Some(Tier::Small)),
        wm("home/qwen3-max", Some(Tier::Mid)),
        wm("home/glm-5", Some(Tier::Mid)),
    ]
}

pub(crate) fn editor() -> ProfileEditor {
    ProfileEditor::new(
        "work".into(),
        false,
        catalogue(),
        ProfileCurrent {
            model: Some("office/claude-opus-5-5".into()),
            pool: Some(vec!["home/qwen3-max".into()]),
            preference: Some(WorkPreference::Auto),
            disabled: vec![],
        },
    )
}

pub(crate) fn render(e: &ProfileEditor, w: u16, h: u16) -> String {
    let area = Rect::new(0, 0, w, h);
    let mut buf = Buffer::empty(area);
    e.draw(&mut buf, area);
    (0..h)
        .map(|y| {
            (0..w)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn home_lists_sections_with_summaries_and_hints() {
    let e = editor();
    let text = render(&e, 110, 20);
    for want in [
        "Orchestrator model",
        "office/claude-opus-5-5",
        "Workers",
        "1 selected: home/qwen3-max",
        "Work preference",
        "Auto",
        "Disabled models",
        "Review changes",
        "Esc close",
    ] {
        assert!(text.contains(want), "missing {want:?}:\n{text}");
    }
    assert!(!e.dirty());
    // Narrow terminals stack summaries and keep the hints.
    let narrow = render(&e, 44, 20);
    assert!(
        narrow.contains("Orchestrator model") && narrow.contains("Esc close"),
        "{narrow}"
    );
    assert!(narrow.lines().all(|l| display_width(l) <= 44));
}

#[test]
fn clean_esc_cancels_but_dirty_esc_asks_first() {
    let mut e = editor();
    assert_eq!(e.handle_key(key(KeyCode::Esc)), EditorEvent::Cancel);
    // Edit the preference: Down×2 to Work preference, Enter, Down (Economy), Enter.
    e.handle_key(key(KeyCode::Down));
    e.handle_key(key(KeyCode::Down));
    e.handle_key(key(KeyCode::Enter));
    assert_eq!(e.screen(), &Screen::Preference);
    e.handle_key(key(KeyCode::Down));
    e.handle_key(key(KeyCode::Enter));
    assert_eq!(e.screen(), &Screen::Home);
    assert!(e.dirty());
    assert!(render(&e, 110, 20).contains("● edited"));
    assert_eq!(e.handle_key(key(KeyCode::Esc)), EditorEvent::None);
    assert_eq!(e.screen(), &Screen::Discard(false));
    // Enter on the default "Keep editing" returns home.
    e.handle_key(key(KeyCode::Enter));
    assert_eq!(e.screen(), &Screen::Home);
    e.handle_key(key(KeyCode::Esc));
    e.handle_key(key(KeyCode::Right));
    assert_eq!(e.handle_key(key(KeyCode::Enter)), EditorEvent::Cancel);
    assert_eq!(
        e.transcript(),
        vec!["Profile selection/edit cancelled; nothing saved.".to_string()]
    );
}

#[test]
fn orchestrator_picker_filters_by_typing_and_hides_snapshots() {
    let mut e = editor();
    e.handle_key(key(KeyCode::Enter));
    assert_eq!(e.screen(), &Screen::Pick(Section::Orchestrator));
    let text = render(&e, 120, 24);
    assert!(
        text.contains("[office]") && text.contains("[home]"),
        "{text}"
    );
    assert!(
        text.contains("(•) claude-opus-5-5") && text.contains("current"),
        "{text}"
    );
    assert!(
        text.contains("Frontier") && text.contains("200k ctx"),
        "{text}"
    );
    assert!(
        !text.contains("claude-opus-5-5-20261130"),
        "snapshot hidden: {text}"
    );
    assert!(text.contains("1 dated snapshots hidden"), "{text}");
    // Tab reveals snapshots; an exact id finds one too.
    e.handle_key(key(KeyCode::Tab));
    assert!(render(&e, 120, 24).contains("claude-opus-5-5-20261130"));
    e.handle_key(key(KeyCode::Tab));
    typ(&mut e, "claude-opus-5-5-20261130");
    let text = render(&e, 120, 24);
    assert!(
        text.contains("claude-opus-5-5-20261130") && text.contains("1 of 6 models"),
        "{text}"
    );
    // Filter by typing, Enter chooses — no numbers involved.
    e.handle_key(ctrl_key('u'));
    typ(&mut e, "glm");
    let text = render(&e, 120, 24);
    assert!(
        text.contains("glm-5") && !text.contains("qwen3-max"),
        "{text}"
    );
    e.handle_key(key(KeyCode::Enter));
    assert_eq!(e.screen(), &Screen::Home);
    assert!(render(&e, 120, 24).contains("home/glm-5"));
    let a = e.answers().unwrap();
    assert_eq!(a.model.as_deref(), Some("home/glm-5"));
    assert!(a.pool.is_none() && a.disabled.is_none());
}

#[test]
fn globally_disabled_models_are_marked_and_not_selectable_as_orchestrator() {
    let h = tempfile::tempdir().unwrap();
    std::fs::write(
        h.path().join(crate::account::FILE_NAME),
        "[accounts.home]\nbase_url = \"https://h.example/v1\"\nkey_env = \"H\"\n[accounts.home.models.glm-5]\nenabled = false\n",
    )
    .unwrap();
    let store = crate::account::AccountStore::load_in(h.path()).unwrap();
    let mut e = editor().with_global_disabled(&store);
    e.handle_key(key(KeyCode::Enter));
    assert_eq!(e.screen(), &Screen::Pick(Section::Orchestrator));
    typ(&mut e, "glm");
    let text = render(&e, 140, 24);
    assert!(text.contains("disabled (model disabled)"), "{text}");
    e.handle_key(key(KeyCode::Enter));
    assert_eq!(e.screen(), &Screen::Pick(Section::Orchestrator));
    assert!(render(&e, 140, 24).contains("enable it in /account first"));
    assert_eq!(e.answers().unwrap().model, None);
}

#[test]
fn untouched_editor_keeps_everything() {
    let e = editor();
    let a = e.answers().unwrap();
    assert!(a.model.is_none() && a.pool.is_none() && a.disabled.is_none());
    assert_eq!(a.preference, WorkPreference::Auto);
}

#[test]
fn workers_checklist_toggles_bulk_actions_and_discards_on_esc() {
    let mut e = editor();
    e.handle_key(key(KeyCode::Down));
    e.handle_key(key(KeyCode::Enter));
    assert_eq!(e.screen(), &Screen::Pick(Section::Workers));
    let text = render(&e, 120, 24);
    assert!(
        text.contains("Selected: 1") && text.contains("[x] qwen3-max"),
        "{text}"
    );
    // The cursor opens on the selected worker; Space unticks it.
    e.handle_key(key(KeyCode::Char(' ')));
    assert!(
        render(&e, 120, 24).contains("Selected: 0 · none → workers inherit the orchestrator model")
    );
    // Select every shown model of a filter, then clear the filter.
    typ(&mut e, "claude");
    e.handle_key(ctrl_key('a'));
    assert!(
        render(&e, 120, 24).contains("Selected: 2"),
        "opus + haiku (snapshot hidden)"
    );
    e.handle_key(ctrl_key('u'));
    let text = render(&e, 120, 24);
    assert!(
        text.contains("[x] claude-opus-5-5")
            && text.contains("[x] claude-haiku-4-5")
            && text.contains("[ ] gpt-4.1"),
        "{text}"
    );
    // Esc with no filter discards the working set.
    e.handle_key(key(KeyCode::Esc));
    assert_eq!(e.screen(), &Screen::Home);
    assert!(!e.dirty());
    // Again, and keep it with Enter.
    e.handle_key(key(KeyCode::Enter));
    typ(&mut e, "claude");
    e.handle_key(ctrl_key('a'));
    e.handle_key(key(KeyCode::Esc)); // clears the filter only
    assert_eq!(e.screen(), &Screen::Pick(Section::Workers));
    e.handle_key(key(KeyCode::Enter));
    let a = e.answers().unwrap();
    assert_eq!(
        a.pool.unwrap(),
        vec![
            "office/claude-opus-5-5",
            "office/claude-haiku-4-5",
            "home/qwen3-max"
        ]
    );
    // Ctrl+R on an empty filter clears the pool → inherit orchestrator.
    e.handle_key(key(KeyCode::Enter));
    e.handle_key(ctrl_key('r'));
    e.handle_key(key(KeyCode::Enter));
    assert_eq!(e.answers().unwrap().pool, Some(vec![]));
    assert!(render(&e, 120, 24).contains("inherit orchestrator (no pool)"));
}

#[test]
fn workers_keep_entries_outside_the_catalogue() {
    let mut e = editor();
    e.current.pool = Some(vec!["home/qwen3-max".into(), "lab/*".into()]);
    e.pool = e.current.pool.clone().unwrap();
    e.handle_key(key(KeyCode::Down));
    e.handle_key(key(KeyCode::Enter));
    let text = render(&e, 120, 30);
    assert!(
        text.contains("[other / typed]") && text.contains("[x] lab/* (all models)"),
        "{text}"
    );
    e.handle_key(key(KeyCode::Enter));
    assert!(!e.dirty(), "nothing changed");
}

#[test]
fn disabled_models_offer_account_wildcards_and_typed_rules() {
    let mut e = editor();
    // Home order: Orchestrator, Workers, Work preference, Disabled models.
    for _ in 0..3 {
        e.handle_key(key(KeyCode::Down));
    }
    e.handle_key(key(KeyCode::Enter));
    assert_eq!(e.screen(), &Screen::Pick(Section::Disabled));
    let text = render(&e, 120, 30);
    assert!(
        text.contains("[ ] office/* (all models)") && text.contains("[ ] home/* (all models)"),
        "{text}"
    );
    // Cursor starts on the first row: office/*.
    e.handle_key(key(KeyCode::Char(' ')));
    let text = render(&e, 120, 30);
    assert!(text.contains("disabled via office/*"), "{text}");
    typ(&mut e, "lab/old-model");
    let text = render(&e, 120, 30);
    assert!(text.contains("[ ] lab/old-model"), "{text}");
    e.handle_key(key(KeyCode::Char(' ')));
    e.handle_key(key(KeyCode::Esc));
    e.handle_key(key(KeyCode::Enter));
    let a = e.answers().unwrap();
    assert_eq!(a.disabled.unwrap(), vec!["lab/old-model", "office/*"]);
    // The orchestrator is caught by office/*: warned on review.
    e.handle_key(key(KeyCode::Char('r')));
    let text = render(&e, 120, 30);
    assert!(text.contains("matches disabled rule office/*"), "{text}");
}

#[test]
fn review_shows_diff_starts_on_back_and_saves() {
    let mut e = editor();
    e.handle_key(key(KeyCode::Enter));
    typ(&mut e, "glm");
    e.handle_key(key(KeyCode::Enter));
    e.handle_key(key(KeyCode::Char('r')));
    assert_eq!(e.screen(), &Screen::Review);
    assert_eq!(e.focus(), ReviewButton::Back);
    let text = render(&e, 120, 24);
    assert!(
        text.contains("office/claude-opus-5-5 → home/glm-5"),
        "{text}"
    );
    assert!(
        text.contains("[ Back ]") && text.contains("[ Save ]"),
        "{text}"
    );
    // Enter on Back never saves.
    assert_eq!(e.handle_key(key(KeyCode::Enter)), EditorEvent::None);
    assert_eq!(e.screen(), &Screen::Home);
    e.handle_key(key(KeyCode::Char('r')));
    e.handle_key(key(KeyCode::Right));
    e.handle_key(key(KeyCode::Right));
    // A held Enter is ignored.
    let mut held = key(KeyCode::Enter);
    held.kind = KeyEventKind::Repeat;
    assert_eq!(e.handle_key(held), EditorEvent::None);
    assert_eq!(e.handle_key(key(KeyCode::Enter)), EditorEvent::Save);
    // A failed save returns to the review with the reason.
    e.finish(Err("account `home` has no key".into()));
    assert_eq!(e.screen(), &Screen::Review);
    assert!(render(&e, 120, 24).contains("Not saved: account `home` has no key"));
    e.finish(Ok(Saved {
        path: "/tmp/p/config.toml".into(),
        checked: Some("home/glm-5".into()),
        active: false,
    }));
    let text = render(&e, 120, 24);
    assert!(
        text.contains("Path: /tmp/p/config.toml")
            && text.contains("Endpoint check: home/glm-5")
            && text.contains("/profile use work"),
        "{text}"
    );
    assert_eq!(e.handle_key(key(KeyCode::Enter)), EditorEvent::Close);
    assert_eq!(
        e.transcript()[0],
        "Profile `work` saved to /tmp/p/config.toml"
    );
}

#[test]
fn create_requires_an_orchestrator_before_save() {
    let mut e = ProfileEditor::new("fresh".into(), true, catalogue(), ProfileCurrent::default());
    let text = render(&e, 110, 20);
    assert!(
        text.contains("New profile") && text.contains("not chosen"),
        "{text}"
    );
    e.handle_key(key(KeyCode::Char('r')));
    e.handle_key(key(KeyCode::Right));
    e.handle_key(key(KeyCode::Right));
    assert_eq!(e.handle_key(key(KeyCode::Enter)), EditorEvent::None);
    assert!(render(&e, 110, 24).contains("Choose an orchestrator model"));
    assert!(e.answers().is_err());
    e.handle_key(key(KeyCode::Esc));
    e.cursor = 0;
    e.handle_key(key(KeyCode::Enter));
    typ(&mut e, "qwen");
    e.handle_key(key(KeyCode::Enter));
    let a = e.answers().unwrap();
    assert_eq!(a.model.as_deref(), Some("home/qwen3-max"));
    assert_eq!(
        a.pool,
        Some(vec![]),
        "create writes the pool like the text setup"
    );
    assert_eq!(
        e.transcript(),
        vec!["Profile `fresh` not created; nothing saved.".to_string()]
    );
}

#[test]
fn picker_stays_usable_in_narrow_short_terminals() {
    let mut e = editor();
    e.handle_key(key(KeyCode::Down));
    e.handle_key(key(KeyCode::Enter));
    let text = render(&e, 50, 10);
    assert!(
        text.contains("Filter:") && text.contains("Selected: 1") && text.contains("Space toggle"),
        "{text}"
    );
    assert!(text.lines().all(|l| display_width(l) <= 50));
    // The cursor row stays on screen at either end of the list.
    e.handle_key(key(KeyCode::Home));
    let text = render(&e, 50, 10);
    assert!(text.contains("▸ [ ] claude-opus-5-5"), "{text}");
    e.handle_key(key(KeyCode::End));
    let text = render(&e, 50, 10);
    assert!(text.contains("▸ [x] qwen3-max"), "{text}");
}

#[test]
fn ctrl_c_cancels_and_paste_goes_to_the_focused_input() {
    let mut e = editor();
    e.handle_key(key(KeyCode::Enter));
    e.paste("qwen\nignored");
    assert!(render(&e, 120, 24).contains("Filter: qwen▏"));
    assert_eq!(e.handle_key(ctrl_key('c')), EditorEvent::Cancel);
}
