use super::*;

fn archive(policy: &str, meta: serde_json::Value) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("brief.md"),
        format!("---\nmodel: office/anthropic/claude-opus-5-5\nroute_policy: {policy}\nroute_eligible: 4\nroute_reason: raw router wording\n---\n\n## Task\n\nt\n"),
    )
    .unwrap();
    std::fs::write(
        dir.path().join(crate::agent::brief::ROUTE_META_FILE),
        meta.to_string(),
    )
    .unwrap();
    dir
}

fn row(id: &str, p: f64, utility: f64, close: bool, kind: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "p": p, "utility": utility, "close": close,
        "sample_kind": kind, "mean": 0.86, "n": 20, "preferred": true})
}

fn screenshot() -> serde_json::Value {
    serde_json::json!({"chosen": "office/anthropic/claude-opus-5-5", "scored_count": 3,
    "difficulty": "medium",
    "difficulty_excluded": [{"id": "office/anthropic/claude-haiku-5-5", "max_difficulty": "easy"}],
    "candidates": [
        row("office/anthropic/claude-opus-5-5", 0.902, -2.493, true, "Thompson"),
        row("office/anthropic/claude-sonnet-5-5", 0.831, -3.144, false, "Thompson"),
        row("office/glm-5.3-flash", 0.525, 0.833, false, "exploration"),
    ]})
}

fn text(dir: &tempfile::TempDir) -> String {
    brief_lines(dir.path(), true)
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn screenshot_case_leads_with_the_cutoff() {
    let dir = archive("Auto", screenshot());
    let text = text(&dir);
    for shown in [
        "Why: opus-5-5 won: its draw this time, 0.902, cleared the cutoff 0.852",
        "not historical averages",
        "Missed it: sonnet-5-5 0.831, glm-5.3-flash 0.525 (random exploration draw).",
        "Utility only compares candidates within the cutoff.",
        "4 considered, 3 scored; haiku-5-5 excluded (Easy ceiling, Medium task).",
    ] {
        assert!(text.contains(shown), "missing {shown}: {text}");
    }
    assert!(!text.contains("raw router wording"), "{text}");
    // Excluded before scoring: not unknown, and not among those that missed.
    assert!(!text.contains("unknown here"), "{text}");
    assert_eq!(text.matches("haiku").count(), 1, "{text}");
    assert_eq!(text.matches(" considered").count(), 1, "{text}");
    assert!(!text.contains("  Selected: "), "named twice: {text}");
    assert!(
        !text.contains("Eligible candidates:"),
        "counted twice: {text}"
    );
    assert!(text.find("Why:") < text.find("Selected model:"), "{text}");

    // The pane of a 115-column terminal, and a very narrow one.
    let entry = AgentEntry {
        route: Default::default(),
        id: "a1".into(),
        pid: None,
        transcript_start: None,
        state: AgentState::Running,
        started: Instant::now(),
        finished: None,
        dir: dir.path().to_path_buf(),
    };
    let mut view = PanelView::new(&entry, None);
    view.show_tab(Tab::Brief);
    // 51 is the side pane of a 115-column terminal.
    let pane = split(Rect::new(0, 0, 115, 60)).1.width;
    assert_eq!(pane, 51);
    for width in [115, pane, 40, 12] {
        let area = Rect::new(0, 0, width, 60);
        let mut buf = Buffer::empty(area);
        let ctx = PanelCtx::new(Focus::Panel, "f2", None);
        draw_panel(&mut buf, area, &view, Instant::now(), &ctx);
        let drawn: String = buf.content.iter().map(|c| c.symbol()).collect();
        if width == pane {
            // The reason is on screen without scrolling.
            for y in 0..30 {
                let line: String = (0..width).map(|x| buf[(x, y)].symbol()).collect();
                println!("{}", line.trim_end());
            }
            assert!(drawn.contains("0.852"), "{drawn}");
            assert!(drawn.contains("haiku-5-5"), "{drawn}");
        }
        if width == 115 {
            for y in 0..30 {
                let line: String = (0..width).map(|x| buf[(x, y)].symbol()).collect();
                println!("{}", line.trim_end());
            }
            assert!(drawn.contains("0.852"), "{drawn}");
        }
    }
}

#[test]
fn unscored_counts_claim_only_what_was_recorded() {
    let explain = |edit: &dyn Fn(&mut serde_json::Value)| {
        let mut meta = screenshot();
        edit(&mut meta);
        text(&archive("Auto", meta))
    };
    let legacy = "4 were eligible but only 3 have recorded scores; the rest are unknown here.";
    // Missing or unreadable exclusion metadata stays unknown.
    for bad in [
        serde_json::Value::Null,
        serde_json::json!([]),
        serde_json::json!([{"id": "a/x"}, {"max_difficulty": "easy"}]),
        // A scored row and a ceiling that covers the task are not exclusions.
        serde_json::json!([{"id": "office/glm-5.3-flash", "max_difficulty": "easy"},
            {"id": "a/x", "max_difficulty": "hard"}]),
    ] {
        let out = explain(&|m| m["difficulty_excluded"] = bad.clone());
        assert!(out.contains(legacy), "{out}");
        assert!(!out.contains("excluded"), "{out}");
    }
    let out = explain(&|m| m["difficulty"] = serde_json::Value::Null);
    assert!(out.contains("haiku-5-5 excluded (Easy ceiling)."), "{out}");

    let easy = |id: &str| serde_json::json!({"id": id, "max_difficulty": "easy"});
    // Fewer exclusions than the gap: the remainder has no recorded reason.
    let dir = archive("Auto", screenshot());
    let brief = dir.path().join("brief.md");
    let body = std::fs::read_to_string(&brief).unwrap();
    std::fs::write(&brief, body.replace("eligible: 4", "eligible: 5")).unwrap();
    let out = text(&dir);
    assert!(out.contains("5 considered, 3 scored;"), "{out}");
    assert!(out.contains("1 unscored, reason not recorded"), "{out}");
    // More than the gap: named, but no sum that would double-count.
    let out = explain(&|m| m["difficulty_excluded"] = vec![easy("a/x"), easy("a/y")].into());
    assert!(out.contains("Not scored: x excluded"), "{out}");
    assert!(!out.contains(" considered"), "{out}");
    assert!(out.contains("Eligible candidates: 4"), "{out}");
}

#[test]
fn several_qualifying_candidates_are_split_by_utility_then_draw() {
    let meta = |second: f64| {
        serde_json::json!({"chosen": "a/one", "candidates": [
            row("a/one", 0.90, -1.0, true, "Thompson"),
            row("a/two", 0.88, second, true, "Thompson"),
        ]})
    };
    let out = text(&archive("Auto", meta(-2.0)));
    assert!(out.contains("utility -1.000 beat two's -2.000"), "{out}");
    assert!(!out.contains("Missed it"), "{out}");
    let out = text(&archive("Auto", meta(-1.0)));
    assert!(out.contains("Utility tied with two at -1.000"), "{out}");
    // Numbers that contradict the order are not explained away.
    let out = text(&archive("Auto", meta(0.5)));
    assert!(out.contains("not fully recorded"), "{out}");
    assert!(out.contains("raw router wording"), "{out}");
}

#[test]
fn partial_skipped_retried_and_other_policies() {
    let partial = serde_json::json!({"chosen": "a/one",
        "candidates": [{"id": "a/one"}, {"id": "a/two"}]});
    let out = text(&archive("Auto", partial));
    assert!(out.contains("not fully recorded"), "{out}");
    assert!(!out.contains("cleared"), "{out}");

    let mut skipped = screenshot();
    skipped["chosen"] = "office/anthropic/claude-sonnet-5-5".into();
    let out = text(&archive("Auto", skipped));
    assert!(out.contains("was used although"), "{out}");
    assert!(out.contains("unavailable then): opus-5-5"), "{out}");

    let dir = archive("Auto", screenshot());
    let brief = dir.path().join("brief.md");
    let body = std::fs::read_to_string(&brief).unwrap();
    std::fs::write(&brief, body.replacen("---\n", "---\nroute_attempt: 2\n", 1)).unwrap();
    assert!(text(&dir).contains("Why the first pick"));

    let out = text(&archive("High Quality", screenshot()));
    assert!(out.contains("its success estimate, 0.902"), "{out}");
    assert!(!out.contains("this dispatch's draws"), "{out}");

    let economy = serde_json::json!({"chosen": "a/one", "candidates": [
        row("a/one", 0.70, 0.5, true, ""), row("a/two", 0.90, -1.0, true, ""),
    ]});
    let out = text(&archive("Economy", economy));
    assert!(out.contains("had the best utility (0.500)"), "{out}");
    assert!(!out.contains("cutoff"), "{out}");

    let out = text(&archive("Mystery", screenshot()));
    assert!(!out.contains("Why"), "{out}");
    assert!(out.contains("raw router wording"), "{out}");
}

/// Versioned rows have no gate or draw: the recorded router's note explains
/// the pick instead of the legacy rules.
#[test]
fn versioned_scores_are_not_explained_with_legacy_gates() {
    let dir = archive(
        "Auto",
        serde_json::json!({"chosen": "office/anthropic/claude-opus-5-5", "scored_count": 1,
            "candidates": [{"score_version": 2, "id": "office/anthropic/claude-opus-5-5",
                "rank": 1, "selected": true, "total": 0.8, "mean": 0.86, "n": 20}]}),
    );
    let text = text(&dir);
    assert!(
        text.contains("Router's note (as recorded): raw router wording"),
        "{text}"
    );
    for legacy in ["Why:", "Auto gate", "cutoff"] {
        assert!(!text.contains(legacy), "{legacy}: {text}");
    }
}
