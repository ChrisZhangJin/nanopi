use super::*;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn with_builtins(first: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = first.iter().map(|t| t.to_string()).collect();
    for t in crate::stats::outcome::BUILTIN_TASK_TAGS {
        if !first.contains(&t) {
            out.push(t.to_string());
        }
    }
    out
}

/// Built-in suggestions are pickable with no history at all; custom tags
/// stay, and opening the picker saves nothing.
#[test]
fn tag_picker_offers_built_ins_without_history() {
    let (dir, mut p) = fixture();
    let model = p.models[0].id.clone();
    AccountStore::set_model_tags(dir.path(), "office", &model, &["sms-test".to_string()]).unwrap();
    p.reload().unwrap();
    typ(&mut p, "2");
    p.handle_key(key(KeyCode::Right));
    p.handle_key(key(KeyCode::Enter));
    for _ in 0..6 {
        p.handle_key(key(KeyCode::Down));
    }
    p.handle_key(key(KeyCode::Right));
    assert_eq!(
        p.tag_edit.as_ref().unwrap().candidates,
        with_builtins(&["sms-test"])
    );
    let tags = || {
        AccountStore::load_in(dir.path()).unwrap().accounts()["office"]
            .model_settings(&model)
            .map(|s| s.tags.clone())
            .unwrap_or_default()
    };
    assert_eq!(tags(), ["sms-test"]);
    typ(&mut p, "browser");
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::Changed);
    assert_eq!(tags(), ["sms-test", "browser"]);
}

fn typ(p: &mut AccountPanel, s: &str) {
    for c in s.chars() {
        p.handle_key(key(KeyCode::Char(c)));
    }
}

const TOML: &str = "# my accounts\n[accounts.office]\nbase_url = \"https://a.example:8443/v1\"\nkey_env = \"OFFICE_KEY\"\n\n[accounts.home]\nbase_url = \"https://b.example/v1\"\nkey_env = \"HOME_KEY\"\n";

/// A temp home with two accounts; `office` has a cached listing with
/// two chat models and one embedding model.
pub(crate) fn fixture() -> (tempfile::TempDir, AccountPanel) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("accounts.toml"), TOML).unwrap();
    let store = AccountStore::load_in(dir.path()).unwrap();
    let office = store.accounts().get("office").unwrap();
    crate::discovery::seed_cache(
        dir.path(),
        "office",
        office,
        &["gpt-4.1", "glm-5", "text-embedding-3-small"],
    );
    let mut p = AccountPanel::open(dir.path()).unwrap();
    p.sel = p.accounts.iter().position(|a| a.id == "office").unwrap();
    p.load_models();
    (dir, p)
}

pub(crate) fn render(p: &AccountPanel, w: u16, h: u16) -> String {
    let area = Rect::new(0, 0, w, h);
    let mut buf = Buffer::empty(area);
    p.draw(&mut buf, area);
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

fn open_quota(p: &mut AccountPanel) {
    p.handle_key(key(KeyCode::Enter)); // expand model
    p.handle_key(key(KeyCode::Down)); // select On/Off
    p.handle_key(key(KeyCode::Down)); // select Quota
    p.handle_key(key(KeyCode::Enter)); // edit Quota
}

fn file(dir: &tempfile::TempDir) -> String {
    std::fs::read_to_string(dir.path().join("accounts.toml")).unwrap()
}

fn resp(
    model: &str,
    ok: bool,
    total_ms: u64,
    headers_ms: Option<u64>,
    retries: u64,
) -> crate::stats::model_response::Row {
    crate::stats::model_response::Row {
        at: 0,
        model: model.into(),
        ok,
        total_ms,
        headers_ms,
        body_ms: None,
        retries,
        retry_wait_ms: 0,
    }
}

fn usage(
    m: &str,
    input: u64,
    output: u64,
    requests: u64,
) -> (String, crate::stats::outcome::UsageTotals) {
    (
        m.into(),
        crate::stats::outcome::UsageTotals {
            input,
            output,
            requests,
        },
    )
}

fn agg(
    account: &str,
    model: &str,
    difficulty: &str,
    w_succ: f64,
    w_fail: f64,
    n: u64,
) -> crate::stats::outcome::OutcomeAgg {
    crate::stats::outcome::OutcomeAgg {
        account: account.into(),
        model: model.into(),
        difficulty: difficulty.into(),
        w_succ,
        w_fail,
        n,
        avg_turns: 0.0,
        avg_tokens: 0.0,
        avg_duration_ms: 0.0,
        avg_cache_input: 0.0,
    }
}

fn sample_rows() -> Vec<StatsRow> {
    let mut rows: Vec<_> = (1..=10)
        .map(|i| resp("office/a", true, i * 100, Some(i * 10), 0))
        .collect();
    rows.push(resp("office/a", false, 99_999, None, 2));
    rows.push(resp("office/b", true, 500, Some(50), 1));
    rows.push(resp("other/a", true, 7, Some(1), 5)); // another account
    rows.push(resp("myoffice/a", true, 7, Some(1), 5)); // prefix look-alike
    let period = [usage("a", 100, 50, 3), usage("b", 10, 0, 1)];
    let total = [
        usage("a", 1000, 500, 30),
        usage("b", 10, 0, 1),
        usage("c", 7, 3, 2),
    ];
    let aggs = [
        agg("office", "a", "easy", 3.0, 1.0, 4),
        agg("office", "a", "hard", 1.0, 0.0, 1),
        agg("other", "a", "easy", 0.0, 9.0, 9),
    ];
    account_stats_rows("office", &rows, &period, &total, &aggs, &|_| 0.5)
}

#[test]
fn stats_rows_aggregate_per_model_and_total() {
    let r = sample_rows();
    assert_eq!(
        r.iter().map(|x| x.model.as_str()).collect::<Vec<_>>(),
        ["a", "b", "c", "total"]
    );
    let a = &r[0];
    assert_eq!((a.calls, a.ok, a.retries), (11, 10, 2));
    assert_eq!(a.mean_ms, Some(550.0));
    assert_eq!((a.p50_ms, a.p90_ms), (Some(500), Some(900)));
    assert_eq!(a.mean_headers_ms, Some(55.0));
    assert_eq!(
        (
            a.period_tokens,
            a.period_requests,
            a.total_tokens,
            a.total_requests
        ),
        (150, 3, 1500, 30)
    );
    // (3 + 1 + 4·0.5) / (5 + 4) = 6/9.
    assert_eq!(a.outcomes, 5);
    assert!((a.success.unwrap() - 6.0 / 9.0).abs() < 1e-9);
    let c = &r[2];
    assert_eq!(
        (c.calls, c.mean_ms, c.success, c.total_tokens),
        (0, None, None, 10)
    );
    let t = &r[3];
    assert_eq!((t.calls, t.ok, t.retries), (12, 11, 3));
    assert_eq!((t.p50_ms, t.p90_ms), (Some(500), Some(900)));
    assert_eq!(
        (
            t.period_tokens,
            t.period_requests,
            t.total_tokens,
            t.total_requests
        ),
        (160, 4, 1520, 33)
    );
    assert_eq!(t.outcomes, 5);
}

#[test]
fn stats_table_drops_columns_when_narrow_and_says_when_empty() {
    let rows = sample_rows();
    let text = |w: usize| {
        stats_table(&rows, w)
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let wide = text(140);
    for h in [
        "calls", "p50", "p90", "ttfb", "retry", "period", "total", "task", "67% n5", "91%", "1.5k",
    ] {
        assert!(wide.contains(h), "missing {h}:\n{wide}");
    }
    let header = |w: usize| stats_table(&rows, w)[1].to_string();
    let h = header(95);
    assert!(
        !h.contains("p90") && h.contains("ttfb") && h.contains("retry"),
        "{h}"
    );
    let h = header(85);
    assert!(
        !h.contains("p90") && !h.contains("ttfb") && h.contains("retry"),
        "{h}"
    );
    let h = header(76);
    assert!(
        !h.contains("p90") && !h.contains("ttfb") && !h.contains("retry") && h.contains("p50"),
        "{h}"
    );
    assert!(stats_table(&rows, 76)
        .iter()
        .all(|l| l.width() <= 76 || l.to_string().starts_with("requests:")));
    let empty = account_stats_rows("office", &[], &[], &[], &[], &|_| 0.5);
    assert!(empty.is_empty());
    assert_eq!(
        stats_table(&empty, 100)[0].to_string(),
        "no calls recorded yet for this account"
    );
}

#[test]
fn stats_tab_reads_the_store_once_and_scrolls() {
    let (dir, mut p) = fixture();
    let mut db =
        crate::stats::tool_durations::Store::open(&crate::stats::db_path_in(dir.path())).unwrap();
    let sample = |m: &str, ms| crate::stats::model_response::Sample {
        model: m.into(),
        ok: true,
        total_ms: ms,
        timing: Default::default(),
    };
    let now = chrono::Utc::now().timestamp_millis();
    db.record_model_responses(
        &[
            sample("office/gpt-4.1", 1200),
            sample("office/glm-5", 300),
            sample("other/x", 1),
        ],
        now,
    )
    .unwrap();
    db.add_usage(
        &crate::stats::outcome::local_day(now),
        "office",
        "gpt-4.1",
        2000,
        500,
        2,
    )
    .unwrap();
    typ(&mut p, "3");
    let text = render(&p, 160, 22);
    assert!(
        text.contains("gpt-4.1")
            && text.contains("glm-5")
            && text.contains("total")
            && text.contains("2.5k"),
        "{text}"
    );
    assert!(!text.contains("other/x"));
    // Cached: new rows are not seen until the account changes.
    db.record_model_responses(&[sample("office/new-model", 5)], now)
        .unwrap();
    assert!(!render(&p, 160, 22).contains("new-model"));
    p.handle_key(key(KeyCode::Right));
    p.handle_key(key(KeyCode::Down));
    assert_eq!(p.stats_scroll, 1);
    p.handle_key(key(KeyCode::Left));
    p.handle_key(key(KeyCode::Up));
    assert_eq!(p.selected_id(), Some("home"));
    assert!(render(&p, 160, 22).contains("no calls recorded yet for this account"));
    p.handle_key(key(KeyCode::Down));
    assert!(render(&p, 160, 22).contains("new-model"));
}

#[test]
fn parses_token_suffixes() {
    assert_eq!(parse_tokens("20M"), Ok(20_000_000));
    assert_eq!(parse_tokens("500k"), Ok(500_000));
    assert_eq!(parse_tokens("1.5m"), Ok(1_500_000));
    assert_eq!(parse_tokens("1_000"), Ok(1000));
    assert_eq!(parse_tokens("0"), Ok(0));
    for bad in ["", "k", "1.2.3", "abc", "-5"] {
        assert!(parse_tokens(bad).is_err(), "{bad}");
    }
    assert_eq!(human_tokens(20_000_000), "20M");
    assert_eq!(human_tokens(1_500_000), "1.5M");
    assert_eq!(human_tokens(500_000), "500k");
    assert_eq!(human_tokens(42), "42");
}

#[test]
fn settings_tab_shows_list_origin_credentials_and_balance() {
    let (_d, p) = fixture();
    let text = render(&p, 120, 22);
    for want in [
        "Accounts",
        "home on · 0 models",
        "office on · 2 models",
        "used 0 tok \u{b7} 0 req this month (no balance API)",
        "1 Settings",
        "2 Models",
        "3 Stats",
        "[x] Enabled",
        "https://a.example:8443",
        "environment variable",
        "e: edit endpoint/credentials (/account edit office)",
        "Esc close",
    ] {
        assert!(text.contains(want), "missing {want:?}:\n{text}");
    }
    assert!(
        !text.contains("8443/v1"),
        "only the origin is shown:\n{text}"
    );
}

#[test]
fn toggling_the_account_writes_the_file_and_refreshes() {
    let (dir, mut p) = fixture();
    assert_eq!(p.handle_key(key(KeyCode::Right)), PanelEvent::None);
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    let body = file(&dir);
    assert!(
        body.contains("enabled = false") && body.starts_with("# my accounts"),
        "{body}"
    );
    assert!(!AccountStore::load_in(dir.path()).unwrap().accounts()["office"].is_enabled());
    let text = render(&p, 120, 22);
    assert!(
        text.contains("office off") && text.contains("[ ] Enabled"),
        "{text}"
    );
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    assert_eq!(file(&dir), TOML, "re-enabling removes the key");
}

#[test]
fn model_tree_follows_visible_rows_and_backs_out_one_level() {
    let (_dir, mut p) = fixture();
    p.handle_key(key(KeyCode::Tab));
    let press = |panel: &mut AccountPanel, code| {
        assert_eq!(panel.handle_key(key(code)), PanelEvent::None);
    };
    let selected = |p: &AccountPanel, text: &str| {
        let (lines, cursor) = p.model_lines(16);
        let line = &lines[cursor.unwrap()];
        assert!(line.to_string().contains(text), "{line:?}");
        assert!(line.style.add_modifier.contains(Modifier::REVERSED));
        let screen = render(p, 34, 4); // room for just one model/settings row
        assert!(screen.contains(text), "{screen}");
    };
    let first = p.models[0].id.clone();
    let second = p.models[1].id.clone();
    press(&mut p, KeyCode::Right);
    selected(&p, &first);
    let expanded = render(&p, 80, 12);
    assert!(
        expanded.contains("On/Off: on")
            && expanded.contains("Quota: unlimited / month")
            && expanded.contains("Tags: none")
    );
    assert!(p.edit.is_none() && p.tag_edit.is_none());
    for text in [
        "On/Off:",
        "Quota:",
        "Price:",
        "Difficulty:",
        "Vision:",
        "Tags:",
        &second,
    ] {
        press(&mut p, KeyCode::Down);
        selected(&p, text);
    }
    press(&mut p, KeyCode::Enter); // another model can remain expanded
    assert_eq!(p.expanded_models.len(), 2);
    for text in [
        "Tags:",
        "Vision:",
        "Difficulty:",
        "Price:",
        "Quota:",
        "On/Off:",
        &first,
    ] {
        press(&mut p, KeyCode::Up);
        selected(&p, text);
    }
    press(&mut p, KeyCode::Down);
    press(&mut p, KeyCode::Down);
    press(&mut p, KeyCode::Right); // edit Quota
    assert!(p.edit.is_some());
    press(&mut p, KeyCode::Left);
    assert!(p.edit.is_none());
    selected(&p, "Quota:");
    press(&mut p, KeyCode::Esc);
    selected(&p, &first);
    press(&mut p, KeyCode::Esc);
    selected(&p, &first);
    assert!(!p.expanded_models.contains(&first));
    press(&mut p, KeyCode::Left);
    assert_eq!(p.focus, Focus::List);
    press(&mut p, KeyCode::Up);
    assert_eq!(p.selected_id(), Some("home"));
    assert!(p.expanded_models.is_empty());
    assert_eq!(p.handle_key(key(KeyCode::Esc)), PanelEvent::Close);
}

#[test]
fn models_tab_lists_chat_models_and_edits_the_quota() {
    let (dir, mut p) = fixture();
    typ(&mut p, "2");
    p.handle_key(key(KeyCode::Right));
    let text = render(&p, 120, 22);
    assert!(
        text.contains("gpt-4.1") && text.contains("glm-5") && text.contains("unlimited"),
        "{text}"
    );
    assert!(!text.contains("embedding"), "only chat models:\n{text}");
    let model = p.models[0].id.clone();
    open_quota(&mut p);
    assert!(p.edit.is_some());
    typ(&mut p, "20M");
    p.handle_key(key(KeyCode::Tab)); // month → total
    p.handle_key(key(KeyCode::BackTab)); // back to month
    p.handle_key(key(KeyCode::BackTab)); // week
    assert!(render(&p, 120, 22).contains("Quota: 20M"));
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::Changed);
    assert!(p.edit.is_none());
    assert_eq!(p.model_setting, Some(ModelSetting::Quota));
    assert_eq!(p.models[p.model_cursor].id, model);
    assert_eq!(p.focus, Focus::Content);
    let s = AccountStore::load_in(dir.path()).unwrap().accounts()["office"]
        .model_settings(&model)
        .cloned()
        .unwrap();
    assert_eq!(
        (s.token_limit, s.period.as_deref()),
        (Some(20_000_000), Some("week"))
    );
    assert!(
        file(&dir).contains("token_limit = 20000000"),
        "{}",
        file(&dir)
    );
    let text = render(&p, 120, 22);
    assert!(
        text.contains("20M") && text.contains("week") && text.contains("0 / 20M"),
        "{text}"
    );
    // Space on the On/Off row toggles the model off.
    p.handle_key(key(KeyCode::Up)); // Quota → On/Off
    p.handle_key(key(KeyCode::Up)); // On/Off → model row
    assert_eq!(p.model_setting, None);
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    assert!(!AccountStore::load_in(dir.path()).unwrap().accounts()["office"].model_enabled(&model));
    assert_eq!(p.model_setting, None);
    // Reopen the Quota editor: Enter on Quota row.
    p.handle_key(key(KeyCode::Enter)); // expand the model again
    p.handle_key(key(KeyCode::Down)); // On/Off
    p.handle_key(key(KeyCode::Down)); // Quota
    p.handle_key(key(KeyCode::Enter)); // edit Quota
    for _ in 0..4 {
        p.handle_key(key(KeyCode::Backspace));
    }
    typ(&mut p, "1.2.3");
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::None);
    assert!(p.edit.is_some() && render(&p, 120, 22).contains("invalid token limit"));
    assert_eq!(p.handle_key(key(KeyCode::Esc)), PanelEvent::None);
    assert!(p.edit.is_none() && p.error.is_none());
    assert_eq!(p.model_setting, Some(ModelSetting::Quota));
    assert!(file(&dir).contains("token_limit = 20000000"));
}

#[test]
fn zero_limit_saves_as_unlimited() {
    let (dir, mut p) = fixture();
    typ(&mut p, "2");
    p.handle_key(key(KeyCode::Right));
    open_quota(&mut p);
    typ(&mut p, "0");
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::Changed);
    assert_eq!(file(&dir), TOML, "all defaults leave the file unchanged");
}

#[test]
fn disabled_account_greys_its_models() {
    let (_d, mut p) = fixture();
    p.handle_key(key(KeyCode::Right));
    p.handle_key(key(KeyCode::Char(' ')));
    typ(&mut p, "2");
    let text = render(&p, 120, 22);
    assert!(
        text.contains("account disabled: all models off") && text.contains("gpt-4.1"),
        "{text}"
    );
}

#[test]
fn save_failure_is_shown_in_red() {
    let (dir, mut p) = fixture();
    std::fs::write(dir.path().join("accounts.toml"), "not = [valid").unwrap();
    p.handle_key(key(KeyCode::Right));
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::None);
    let err = p.error.clone().unwrap();
    assert!(err.starts_with("save failed"), "{err}");
    let area = Rect::new(0, 0, 120, 22);
    let mut buf = Buffer::empty(area);
    p.draw(&mut buf, area);
    assert_eq!(buf[(2, 20)].fg, Color::Red);
}

#[test]
fn tabs_focus_selection_and_close() {
    let (_d, mut p) = fixture();
    typ(&mut p, "3");
    assert!(render(&p, 120, 22).contains("no calls recorded yet for this account"));
    typ(&mut p, "1");
    assert_eq!(p.tab, Tab::Settings);
    p.handle_key(key(KeyCode::Up));
    assert_eq!(p.selected_id(), Some("home"));
    assert!(p.models.is_empty() || p.models.iter().all(|m| m.id != "text-embedding-3-small"));
    p.handle_key(key(KeyCode::Down));
    assert_eq!(p.selected_id(), Some("office"));
    assert_eq!(
        p.handle_key(key(KeyCode::Char('e'))),
        PanelEvent::EditAccount("office".into())
    );
    assert_eq!(p.handle_key(key(KeyCode::Esc)), PanelEvent::Close);
    assert_eq!(
        p.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        PanelEvent::Close
    );
}
/// The user's report: after the first enable/disable nothing else
/// seemed to work and the change "did not save". Real cause: focus sat
/// on Settings, where ↑↓ did nothing, and every Enter (pressed to
/// "save") flipped the switch back. Here a toggle is followed by the
/// keys they would try next.
#[test]
fn keys_keep_working_after_a_toggle_and_enter_does_not_undo_it() {
    let dir = tempfile::tempdir().unwrap();
    let toml = "[accounts]\n\n[accounts.alpha]\nbase_url = \"https://a.example/v1\"\nkey_env = \"A_KEY\"\n\n[accounts.alpha.balance]\nprovider = \"deepseek\"\n\n[accounts.beta]\nbase_url = \"https://b.example/v1\"\nkey_env = \"B_KEY\"\nenabled = false\n";
    std::fs::write(dir.path().join("accounts.toml"), toml).unwrap();
    let mut p = AccountPanel::open(dir.path()).unwrap();
    let body = || std::fs::read_to_string(dir.path().join("accounts.toml")).unwrap();
    assert_eq!(p.selected_id(), Some("alpha"));
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::None);
    assert_eq!(p.focus, Focus::Content);
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    assert!(body().contains("[accounts.alpha]\nbase_url = \"https://a.example/v1\"\nkey_env = \"A_KEY\"\nenabled = false"), "{}", body());
    assert!(render(&p, 120, 22).contains("✓ alpha disabled"));
    // Enter confirms, it does not toggle back.
    let saved = body();
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::None);
    assert_eq!(body(), saved);
    assert_eq!(p.focus, Focus::List);
    assert!(render(&p, 120, 22).contains("alpha is off · already saved"));
    // Tabs, focus and selection all still respond.
    p.handle_key(key(KeyCode::Right));
    for (c, t) in [('2', Tab::Models), ('3', Tab::Stats), ('1', Tab::Settings)] {
        assert_eq!(p.handle_key(key(KeyCode::Char(c))), PanelEvent::None);
        assert_eq!(p.tab, t);
    }
    assert_eq!(p.handle_key(key(KeyCode::Down)), PanelEvent::None);
    assert_eq!(
        p.selected_id(),
        Some("beta"),
        "↑↓ moves between accounts from Settings content"
    );
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    assert!(AccountStore::load_in(dir.path()).unwrap().accounts()["beta"].is_enabled());
    p.handle_key(key(KeyCode::Tab));
    assert_eq!((p.tab, p.focus), (Tab::Models, Focus::Content));
    p.handle_key(key(KeyCode::Left));
    assert_eq!(p.focus, Focus::List);
    p.handle_key(key(KeyCode::Right));
    assert_eq!(p.focus, Focus::Content);
    p.handle_key(key(KeyCode::Left));
    assert_eq!(p.focus, Focus::List);
    p.handle_key(key(KeyCode::Up));
    assert_eq!(p.selected_id(), Some("alpha"));
    assert_eq!(p.handle_key(key(KeyCode::Esc)), PanelEvent::Close);
}

#[test]
fn tab_key_cycles_settings_models_stats() {
    let (_dir, mut p) = fixture();
    assert_eq!((p.tab, p.focus), (Tab::Settings, Focus::List));
    p.handle_key(key(KeyCode::Tab));
    assert_eq!(
        (p.tab, p.focus),
        (Tab::Models, Focus::Content),
        "Tab from the list switches tab and focuses content"
    );
    p.handle_key(key(KeyCode::Tab));
    assert_eq!(p.tab, Tab::Stats);
    assert!(p.stats.is_some(), "Stats is loaded when Tab reaches it");
    p.handle_key(key(KeyCode::Tab));
    assert_eq!(p.tab, Tab::Settings);
    p.handle_key(key(KeyCode::BackTab));
    assert_eq!((p.tab, p.focus), (Tab::Stats, Focus::Content));
    // While editing a quota Tab cycles the period, not the tab.
    typ(&mut p, "2");
    p.handle_key(key(KeyCode::Right));
    open_quota(&mut p);
    let before = p.edit.as_ref().expect("editing").period.clone();
    p.handle_key(key(KeyCode::Tab));
    assert_eq!(p.tab, Tab::Models);
    assert_ne!(p.edit.as_ref().unwrap().period, before);
}

#[test]
fn quota_saves_after_a_toggle_and_a_failed_save_can_be_retried_or_cancelled() {
    let (dir, mut p) = fixture();
    p.handle_key(key(KeyCode::Right));
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    typ(&mut p, "2");
    open_quota(&mut p);
    assert!(p.edit.is_some());
    typ(&mut p, "20M");
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::Changed);
    assert!(
        p.edit.is_none() && file(&dir).contains("token_limit = 20000000"),
        "{}",
        file(&dir)
    );
    assert!(render(&p, 120, 22).contains("✓ "));
    // A write that fails keeps the edit, says why, and says how out.
    p.handle_key(key(KeyCode::Enter));
    let good = file(&dir);
    std::fs::write(dir.path().join("accounts.toml"), "not = [valid").unwrap();
    for _ in 0..4 {
        p.handle_key(key(KeyCode::Backspace));
    }
    typ(&mut p, "5M");
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::None);
    let text = render(&p, 120, 22);
    assert!(
        p.edit.is_some() && text.contains("save failed") && text.contains("Esc cancel the edit"),
        "{text}"
    );
    // Retry after the file is fixed succeeds.
    std::fs::write(dir.path().join("accounts.toml"), &good).unwrap();
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::Changed);
    assert!(p.edit.is_none() && file(&dir).contains("token_limit = 5000000"));
    // Fail again, then Esc leaves the edit and keys work normally.
    p.handle_key(key(KeyCode::Enter));
    std::fs::write(dir.path().join("accounts.toml"), "not = [valid").unwrap();
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::None);
    assert!(p.error.is_some());
    assert_eq!(p.handle_key(key(KeyCode::Esc)), PanelEvent::None);
    assert!(p.edit.is_none() && p.error.is_none());
    typ(&mut p, "1");
    assert_eq!(p.tab, Tab::Settings);
    assert_eq!(p.handle_key(key(KeyCode::Esc)), PanelEvent::Close);
}

/// Design §6.3: the Tags row adds a typed or picked tag, saves it to
/// accounts.toml and reads it back; Enter on a set tag and Backspace on an
/// empty input remove tags.
#[test]
fn model_tags_are_added_saved_and_removed() {
    let (dir, mut p) = fixture();
    // Merge adaptation (a17): Enter only accepts known tags, so the two
    // tags this test types must already exist in the goal-tag history.
    {
        let mut db =
            crate::stats::tool_durations::Store::open(&crate::stats::db_path_in(dir.path()))
                .unwrap();
        db.record_goal_tags(&["sms-test".into()], 2000).unwrap();
        db.record_goal_tags(&["coding".into()], 1000).unwrap();
    }
    typ(&mut p, "2");
    p.handle_key(key(KeyCode::Right));
    let model = p.models[0].id.clone();
    p.handle_key(key(KeyCode::Enter));
    p.handle_key(key(KeyCode::Down));
    p.handle_key(key(KeyCode::Down));
    p.handle_key(key(KeyCode::Down));
    p.handle_key(key(KeyCode::Down)); // Difficulty
    p.handle_key(key(KeyCode::Down)); // Vision
    p.handle_key(key(KeyCode::Down)); // Tags
    p.handle_key(key(KeyCode::Right));
    assert!(p.tag_edit.is_some());
    typ(&mut p, "SMS-test");
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::Changed);
    typ(&mut p, "coding");
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::Changed);
    let tags = |dir: &tempfile::TempDir| {
        AccountStore::load_in(dir.path()).unwrap().accounts()["office"]
            .model_settings(&model)
            .map(|s| s.tags.clone())
            .unwrap_or_default()
    };
    assert_eq!(tags(&dir), ["sms-test", "coding"]);
    assert!(
        file(&dir).contains("tags = [\"sms-test\", \"coding\"]"),
        "{}",
        file(&dir)
    );
    assert_eq!(p.models[p.model_cursor].id, model);
    assert_eq!(p.models[p.model_cursor].tags, ["sms-test", "coding"]);
    // Tab picks a known tag (history first, then this model's own tags).
    p.handle_key(key(KeyCode::Tab));
    assert!(
        p.tag_edit.as_ref().unwrap().input == "sms-test",
        "{:?}",
        p.tag_edit
    );
    // Enter on a tag the model has removes it.
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::Changed);
    assert_eq!(tags(&dir), ["coding"]);
    // Backspace on an empty input removes the last one; the table goes.
    assert_eq!(p.handle_key(key(KeyCode::Backspace)), PanelEvent::Changed);
    assert!(tags(&dir).is_empty());
    assert!(!file(&dir).contains("tags"), "{}", file(&dir));
    typ(&mut p, "unsaved draft");
    assert_eq!(p.handle_key(key(KeyCode::Esc)), PanelEvent::None);
    assert!(p.tag_edit.is_none());
    assert_eq!(p.model_setting, Some(ModelSetting::Tags));
    assert_eq!(p.models[p.model_cursor].id, model);
    assert_eq!(p.focus, Focus::Content);
    assert!(tags(&dir).is_empty());
    assert!(render(&p, 120, 22).contains("Tags: none"));
}

#[test]
fn difficulty_row_cycles_and_saves_account_ceiling() {
    let (dir, mut p) = fixture();
    typ(&mut p, "2");
    p.handle_key(key(KeyCode::Right));
    let model = p.models[0].id.clone();
    p.handle_key(key(KeyCode::Enter));
    for _ in 0..4 {
        p.handle_key(key(KeyCode::Down));
    }
    assert_eq!(p.model_setting, Some(ModelSetting::Difficulty));
    assert!(render(&p, 100, 14).contains("Difficulty: ●●● Hard"));
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    assert_eq!(p.models[0].max_difficulty, Difficulty::Medium);
    assert_eq!(
        AccountStore::load_in(dir.path()).unwrap().accounts()["office"]
            .model_settings(&model)
            .unwrap()
            .max_difficulty(),
        Difficulty::Medium
    );
    assert!(render(&p, 100, 14).contains("Difficulty: ●● Medium"));
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::Changed);
    assert_eq!(p.models[0].max_difficulty, Difficulty::Easy);
    assert_eq!(p.handle_key(key(KeyCode::Right)), PanelEvent::Changed);
    assert_eq!(p.models[0].max_difficulty, Difficulty::Hard);
    assert!(!file(&dir).contains("max_difficulty"));
}

#[test]
fn vision_row_cycles_auto_on_off_and_saves_at_once() {
    let (dir, mut p) = fixture();
    typ(&mut p, "2");
    p.handle_key(key(KeyCode::Right));
    let model = p.models[0].id.clone();
    p.handle_key(key(KeyCode::Enter));
    for _ in 0..5 {
        p.handle_key(key(KeyCode::Down));
    }
    assert_eq!(p.model_setting, Some(ModelSetting::Vision));
    let auto = (p.models[0].vision, p.models[0].vision_source);
    assert_ne!(auto.1, VisionSource::Manual);
    let auto_line = format!("Vision: {}  ({})", yes_no(auto.0), auto.1);
    assert!(render(&p, 100, 16).contains(&auto_line), "{auto_line}");
    let stored = || crate::account::vision_override(Some(dir.path()), "office", &model);

    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    assert_eq!(stored(), Some(true));
    assert!(p.vision_changed);
    assert!(render(&p, 100, 16).contains("Vision: yes  (manual)"));
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::Changed);
    assert_eq!(stored(), Some(false));
    assert!(render(&p, 100, 16).contains("Vision: no  (manual)"));
    assert_eq!(p.handle_key(key(KeyCode::Right)), PanelEvent::Changed);
    assert_eq!(stored(), None);
    assert_eq!((p.models[0].vision, p.models[0].vision_source), auto);
    assert!(!file(&dir).contains("vision"));
}

#[test]
fn vision_source_is_the_catalogue_when_it_has_a_flag_else_the_name_rule() {
    assert_eq!(
        auto_vision("claude-opus-4-5"),
        (true, VisionSource::Catalogue)
    );
    assert_eq!(
        auto_vision("acme-mystery-model-1"),
        (false, VisionSource::Name)
    );
}

/// A fixture home with an `office` account and a `work` profile that
/// references `office/lead` as orchestrator, worker default and pool
/// member, plus `office/other` only as a pool member.
fn linked_fixture() -> (tempfile::TempDir, AccountPanel) {
    let (dir, p) = fixture();
    std::fs::write(
        crate::profile::create_in(dir.path(), "work", None).unwrap(),
        "[orchestrator]\nmodel = \"office/gpt-4.1\"\n\n[workers]\ndefault = \"office/gpt-4.1\"\npool = [\"office/gpt-4.1\", \"office/glm-5\"]\n",
    )
    .unwrap();
    (dir, p)
}

/// T2-1a via the panel: Space on the expanded On/Off row clears the
/// orchestrator and worker default fields in `work` and removes only the
/// pool member; the note names what changed.
#[test]
fn t2_1a_panel_toggle_off_clears_main_fields_and_names_them_in_the_note() {
    let (dir, mut p) = linked_fixture();
    typ(&mut p, "2");
    p.handle_key(key(KeyCode::Right));
    p.handle_key(key(KeyCode::Enter)); // expand gpt-4.1
    p.handle_key(key(KeyCode::Down)); // On/Off row
    assert_eq!(p.model_setting, Some(ModelSetting::OnOff));
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    let work =
        crate::config::load_profile_config(&crate::profile::config_path_in(dir.path(), "work"))
            .unwrap();
    assert_eq!(
        work.orchestrator.as_ref().and_then(|o| o.model.as_ref()),
        None
    );
    assert_eq!(
        work.workers
            .as_ref()
            .and_then(|w| w.default.as_ref())
            .map(|m| m.to_string()),
        None
    );
    let pool: Vec<String> = work
        .workers
        .as_ref()
        .and_then(|w| w.pool.as_ref())
        .map(|pool| pool.iter().map(|m| m.to_string()).collect())
        .unwrap();
    assert_eq!(pool, ["office/glm-5"], "only the member was removed");
    // The note names the cleared fields and the re-pick path.
    let note = p.note.clone().unwrap();
    assert!(note.contains("gpt-4.1 off"), "{note}");
    assert!(note.contains("orchestrator model cleared"), "{note}");
    assert!(note.contains("worker default cleared"), "{note}");
    assert!(note.contains("1 worker pool member removed"), "{note}");
    assert!(note.contains("pick a new one with /profile"), "{note}");
    // Space again: back On, references stay cleared (T2-3 via the panel).
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    let note = p.note.clone().unwrap();
    assert!(note.contains("gpt-4.1 enabled"), "{note}");
    let work =
        crate::config::load_profile_config(&crate::profile::config_path_in(dir.path(), "work"))
            .unwrap();
    assert_eq!(
        work.orchestrator.as_ref().and_then(|o| o.model.as_ref()),
        None
    );
}

/// T2-1b via the panel: switching a pool-only member off removes just
/// that member; the main fields of the other model survive.
#[test]
fn t2_1b_panel_toggle_removes_only_the_referenced_pool_member() {
    let (dir, mut p) = linked_fixture();
    typ(&mut p, "2");
    p.handle_key(key(KeyCode::Right));
    // Move to the second model (glm-5, pool member only).
    p.handle_key(key(KeyCode::Down));
    let model = p.models[p.model_cursor].id.clone();
    assert_eq!(model, "glm-5");
    p.handle_key(key(KeyCode::Enter)); // expand
    p.handle_key(key(KeyCode::Down)); // On/Off
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    let work =
        crate::config::load_profile_config(&crate::profile::config_path_in(dir.path(), "work"))
            .unwrap();
    assert_eq!(
        work.orchestrator
            .as_ref()
            .and_then(|o| o.model.as_ref())
            .map(|m| m.to_string()),
        Some("office/gpt-4.1".into()),
        "main fields of the other model survive"
    );
    let pool: Vec<String> = work
        .workers
        .as_ref()
        .and_then(|w| w.pool.as_ref())
        .map(|pool| pool.iter().map(|m| m.to_string()).collect())
        .unwrap();
    assert_eq!(pool, ["office/gpt-4.1"]);
    let note = p.note.clone().unwrap();
    assert!(note.contains("1 worker pool member removed"), "{note}");
    assert!(
        !note.contains("orchestrator model cleared"),
        "orchestrator untouched: {note}"
    );
}

/// T2-2 via the panel: after the toggle the note says the model is off
/// and the row renders "off" with the hidden-in-picker hint.
#[test]
fn t2_2_panel_renders_the_off_state_and_hint() {
    let (_dir, mut p) = linked_fixture();
    typ(&mut p, "2");
    p.handle_key(key(KeyCode::Right));
    p.handle_key(key(KeyCode::Enter));
    p.handle_key(key(KeyCode::Down));
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    let text = render(&p, 120, 24);
    assert!(text.contains("On/Off: off"), "{text}");
    assert!(
        text.contains("(off: hidden in /profile & /model)"),
        "{text}"
    );
    // On again: the hint is gone.
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    let text = render(&p, 120, 24);
    assert!(text.contains("On/Off: on"), "{text}");
    assert!(!text.contains("hidden in /profile"), "{text}");
}

/// T2-3 via the panel is covered by
/// `t2_1a_panel_toggle_off_clears_main_fields_and_names_them_in_the_note`
/// (the second Space re-enables and the profile stays cleared); here the
/// no-reference case: an Off model no profile referenced still saves.
#[test]
fn t2_3_panel_toggle_without_references_says_so_and_still_saves() {
    let (dir, mut p) = fixture();
    typ(&mut p, "2");
    p.handle_key(key(KeyCode::Right));
    p.handle_key(key(KeyCode::Enter));
    p.handle_key(key(KeyCode::Down));
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    let note = p.note.clone().unwrap();
    assert!(note.contains("no profile referenced it"), "{note}");
    assert!(
        !crate::account::AccountStore::load_in(dir.path())
            .unwrap()
            .accounts()["office"]
            .model_enabled(&p.models[p.model_cursor].id),
        "the switch itself was saved"
    );
}

/// The expanded tree (On/Off, Quota, Tags rows) renders without panic at
/// narrow widths where the model name is truncated.
#[test]
fn narrow_lists_render_the_tree_without_panic() {
    let (_dir, mut p) = linked_fixture();
    typ(&mut p, "2");
    p.handle_key(key(KeyCode::Right));
    p.handle_key(key(KeyCode::Enter));
    p.handle_key(key(KeyCode::Down));
    p.handle_key(key(KeyCode::Down));
    p.handle_key(key(KeyCode::Down));
    p.handle_key(key(KeyCode::Down)); // Difficulty
    p.handle_key(key(KeyCode::Down)); // Vision
    p.handle_key(key(KeyCode::Down)); // Tags
    for w in [8u16, 10, 16, 24, 34, 48, 80, 200] {
        let text = render(&p, w, 24);
        assert!(!text.is_empty(), "w={w}");
    }
    // The cursor sits on the last settings row; every line stays within
    // the width it was rendered at. Exemption: the fixed-width table
    // (header and rows never fit 16 columns by design).
    let (lines, cursor) = p.model_lines(16);
    assert!(cursor.is_some());
    for line in &lines {
        let text = line.to_string();
        assert!(
            line.width() <= 16
                || text.contains("limit")
                || text.contains("period")
                || text.contains("unlimited")
                || text.contains("USD/Mtok")
                || text.contains("Difficulty:")
                || text.contains("Vision:"),
            "{text}",
        );
    }
}

/// T4-2 (todo 0.19.1 #3): with goal-tag history in the store, typing
/// filters the candidates and Enter only accepts one of them — unknown
/// input is refused with a note, never created. Tags already set on the
/// model keep showing up as candidates.
#[test]
fn tag_edit_filters_history_and_never_creates() {
    let (dir, mut p) = fixture();
    // Seed the store this panel reads with two dispatch goal tags.
    {
        let mut db =
            crate::stats::tool_durations::Store::open(&crate::stats::db_path_in(dir.path()))
                .unwrap();
        db.record_goal_tags(&["coding".into(), "docs".into()], 1000)
            .unwrap();
    }
    typ(&mut p, "2");
    p.handle_key(key(KeyCode::Right));
    let model = p.models[0].id.clone();
    p.handle_key(key(KeyCode::Enter)); // expand
    p.handle_key(key(KeyCode::Down)); // On/Off row
    p.handle_key(key(KeyCode::Down)); // Quota
    p.handle_key(key(KeyCode::Down)); // Price
    p.handle_key(key(KeyCode::Down)); // Difficulty
    p.handle_key(key(KeyCode::Down)); // Vision
    p.handle_key(key(KeyCode::Down)); // Tags
    p.handle_key(key(KeyCode::Right)); // open the tag editor
    let candidates = |p: &AccountPanel| p.tag_edit.as_ref().unwrap().candidates.clone();
    assert_eq!(
        candidates(&p),
        with_builtins(&["coding", "docs"]),
        "history, newest first"
    );
    // Typing only filters: "co" narrows to `coding`.
    typ(&mut p, "codi");
    let text = render(&p, 120, 22);
    assert!(
        text.contains("[ ] coding") && !text.contains("] docs"),
        "{text}"
    );
    // Enter accepts a candidate from history.
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::Changed);
    assert!(
        AccountStore::load_in(dir.path()).unwrap().accounts()["office"]
            .model_settings(&model)
            .map(|s| s.tags.clone())
            .unwrap_or_default()
            == ["coding"],
        "a filtered history tag is added"
    );
    // Unknown input never creates: `zzz` has no candidate and Enter says
    // so. (The successful Enter above cleared the input, so type straight
    // into the empty editor.)
    typ(&mut p, "zzz");
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::None);
    assert!(p.note.as_deref().unwrap_or_default().contains("无匹配标签"));
    assert!(
        AccountStore::load_in(dir.path()).unwrap().accounts()["office"]
            .model_settings(&model)
            .map(|s| s.tags.clone())
            .unwrap_or_default()
            == ["coding"],
        "nothing was created"
    );
    // An empty list says the same.
    p.handle_key(key(KeyCode::Backspace));
    p.handle_key(key(KeyCode::Backspace));
    p.handle_key(key(KeyCode::Backspace));
    assert!(p.note.as_deref().unwrap_or_default().contains("无匹配标签"));
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::None);
    // Tags configured on the model remain candidates (still offered).
    assert!(candidates(&p).contains(&"coding".to_string()));
}

/// Todo 0.19.1 #3: a configured tag outside the goal-tag history is a
/// candidate only on the model that has it (so it stays removable there);
/// another model's editor never offers it and Enter refuses to add it.
#[test]
fn non_history_tag_of_one_model_cannot_be_added_to_another() {
    let (dir, mut p) = fixture();
    let first = p.models[0].id.clone();
    let second = p.models[1].id.clone();
    AccountStore::set_model_tags(dir.path(), "office", &first, &["sms-test".to_string()]).unwrap();
    p.reload().unwrap();
    {
        let mut db =
            crate::stats::tool_durations::Store::open(&crate::stats::db_path_in(dir.path()))
                .unwrap();
        db.record_goal_tags(&["coding".into()], 1000).unwrap();
    }
    typ(&mut p, "2");
    p.handle_key(key(KeyCode::Right));
    p.handle_key(key(KeyCode::Down)); // second model (first is folded)
    assert_eq!(p.models[p.model_cursor].id, second);
    p.handle_key(key(KeyCode::Enter)); // expand
    p.handle_key(key(KeyCode::Down)); // On/Off row
    p.handle_key(key(KeyCode::Down)); // Quota
    p.handle_key(key(KeyCode::Down)); // Price
    p.handle_key(key(KeyCode::Down)); // Difficulty
    p.handle_key(key(KeyCode::Down)); // Vision
    p.handle_key(key(KeyCode::Down)); // Tags
    p.handle_key(key(KeyCode::Right)); // open the tag editor
    assert_eq!(
        p.tag_edit.as_ref().unwrap().candidates,
        with_builtins(&["coding"]),
        "no other model's custom tag"
    );
    typ(&mut p, "sms-test");
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::None);
    assert!(p.note.as_deref().unwrap_or_default().contains("无匹配标签"));
    let tags = |m: &str| {
        AccountStore::load_in(dir.path()).unwrap().accounts()["office"]
            .model_settings(m)
            .map(|s| s.tags.clone())
            .unwrap_or_default()
    };
    assert!(
        tags(&second).is_empty(),
        "nothing spread to the other model"
    );
    assert_eq!(tags(&first), ["sms-test"], "the owner keeps its tag");
}

/// T4-3 (todo 0.19.1 #3): a tag configured in accounts.toml that no
/// dispatch ever produced is kept, still offered in the editor, and can be
/// removed (Enter toggles it off, Backspace on an empty input pops it).
#[test]
fn non_history_configured_tags_are_kept_and_removable() {
    let (dir, mut p) = fixture();
    let model = p.models[0].id.clone();
    // A history-less tag, written straight into the config.
    AccountStore::set_model_tags(dir.path(), "office", &model, &["sms-test".to_string()]).unwrap();
    p.reload().unwrap();
    // Seed one goal tag after the fact; the config tag stays unmatched.
    {
        let mut db =
            crate::stats::tool_durations::Store::open(&crate::stats::db_path_in(dir.path()))
                .unwrap();
        db.record_goal_tags(&["coding".into()], 1000).unwrap();
    }
    typ(&mut p, "2");
    p.handle_key(key(KeyCode::Right));
    p.handle_key(key(KeyCode::Enter));
    p.handle_key(key(KeyCode::Down)); // On/Off row
    p.handle_key(key(KeyCode::Down)); // Quota
    p.handle_key(key(KeyCode::Down)); // Price
    p.handle_key(key(KeyCode::Down)); // Difficulty
    p.handle_key(key(KeyCode::Down)); // Vision
    p.handle_key(key(KeyCode::Down)); // Tags
    p.handle_key(key(KeyCode::Right)); // open the tag editor
    let candidates = p.tag_edit.as_ref().unwrap().candidates.clone();
    assert!(
        candidates.contains(&"sms-test".to_string()),
        "configured tag survives as a candidate: {candidates:?}"
    );
    let text = render(&p, 120, 22);
    assert!(text.contains("(sms-test)"), "{text}");
    // Enter on the input with it removes the configured tag.
    typ(&mut p, "sms-test");
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::Changed);
    assert!(
        AccountStore::load_in(dir.path()).unwrap().accounts()["office"]
            .model_settings(&model)
            .map(|s| s.tags.clone())
            .unwrap_or_default()
            .is_empty(),
        "the non-history tag was removed by hand"
    );
    // Backspace on an empty input pops the last configured tag too.
    AccountStore::set_model_tags(
        dir.path(),
        "office",
        &model,
        &["a".to_string(), "b".to_string()],
    )
    .unwrap();
    p.reload().unwrap();
    p.handle_key(key(KeyCode::Backspace));
    assert_eq!(p.handle_key(key(KeyCode::Backspace)), PanelEvent::Changed);
    assert!(
        AccountStore::load_in(dir.path()).unwrap().accounts()["office"]
            .model_settings(&model)
            .map(|s| s.tags.clone())
            .unwrap_or_default()
            .is_empty(),
        "Backspace on empty removes configured tags one by one"
    );
    // And history tags can be added on top, from the candidates.
    typ(&mut p, "coding");
    assert_eq!(p.handle_key(key(KeyCode::Enter)), PanelEvent::Changed);
    assert_eq!(
        AccountStore::load_in(dir.path()).unwrap().accounts()["office"]
            .model_settings(&model)
            .map(|s| s.tags.clone())
            .unwrap_or_default(),
        ["coding"]
    );
}

/// The checklist: ↑↓ move, Space toggles the highlighted tag and saves it
/// per model, order and highlight stay put, Esc closes.
#[test]
fn tag_checklist_toggles_persists_and_scrolls() {
    let (dir, mut p) = fixture();
    let first = p.models[0].id.clone();
    let second = p.models[1].id.clone();
    AccountStore::set_model_tags(dir.path(), "office", &first, &["zz-own".to_string()]).unwrap();
    AccountStore::set_model_tags(dir.path(), "office", &second, &["zz-own".to_string()]).unwrap();
    p.reload().unwrap();
    {
        let mut db =
            crate::stats::tool_durations::Store::open(&crate::stats::db_path_in(dir.path()))
                .unwrap();
        let tags: Vec<String> = (0..20).map(|i| format!("tag-{i:02}")).collect();
        db.record_goal_tags(&tags, 1000).unwrap();
    }
    typ(&mut p, "2");
    p.handle_key(key(KeyCode::Right));
    p.handle_key(key(KeyCode::Enter));
    for _ in 0..6 {
        p.handle_key(key(KeyCode::Down));
    }
    p.handle_key(key(KeyCode::Right));
    let saved = |model: &str| {
        AccountStore::load_in(dir.path()).unwrap().accounts()["office"]
            .model_settings(model)
            .map(|s| s.tags.clone())
            .unwrap_or_default()
    };
    let order = p.tag_edit.as_ref().unwrap().candidates.clone();
    assert_eq!(order[0], "zz-own", "assigned tags lead");
    assert!(render(&p, 120, 22).contains("[✓] zz-own"));

    p.handle_key(key(KeyCode::Down));
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    assert_eq!(saved(&first), ["zz-own", order[1].as_str()]);
    assert_eq!(p.tag_edit.as_ref().unwrap().cursor, 1);
    assert_eq!(p.tag_edit.as_ref().unwrap().candidates, order);
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    assert_eq!(saved(&first), ["zz-own"]);
    assert_eq!(saved(&second), ["zz-own"], "per model");

    // A tag outside the history leaves the list; the highlight stays.
    p.handle_key(key(KeyCode::Up));
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::Changed);
    assert!(saved(&first).is_empty());
    assert_eq!(p.tag_edit.as_ref().unwrap().candidates, order[1..]);
    assert_eq!(p.tag_edit.as_ref().unwrap().cursor, 0);

    // The highlighted row scrolls into view on short screens.
    for _ in 0..40 {
        p.handle_key(key(KeyCode::Down));
    }
    let last = order.last().unwrap();
    let text = render(&p, 100, 8);
    assert!(text.contains(&format!("[ ] {last}")), "{text}");
    println!("{text}");
    for (w, h) in [(8, 3), (16, 4), (40, 5), (80, 1)] {
        render(&p, w, h);
    }

    // No match: Space does nothing.
    typ(&mut p, "qq");
    assert_eq!(p.handle_key(key(KeyCode::Char(' '))), PanelEvent::None);
    assert!(render(&p, 100, 12).contains("no matching tag"));
    assert_eq!(p.handle_key(key(KeyCode::Esc)), PanelEvent::None);
    assert!(p.tag_edit.is_none());
    p.reload().unwrap();
    assert!(p.models[0].tags.is_empty());
}
