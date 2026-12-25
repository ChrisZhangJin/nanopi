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

fn scored_row(id: &str, rank: u64, total: f64) -> serde_json::Value {
    serde_json::json!({"score_version": 2, "id": id, "rank": rank, "total": total,
        "components": {"success": 0.86, "cost": 0.5, "speed": 0.5, "tag": 0.0, "health": 1.0},
        "weights": {"success": 0.3, "cost": 0.1, "speed": 0.1, "tag": 0.25, "health": 0.25},
        "health": {"severe": null, "yielded": false, "low_balance": 0.0},
        "n": 20, "cost_known": false, "mean_ms": null, "idle_ms": null, "idle_known": true})
}

const LONG: &str = "office/tencent/deepseek-v4.1-flash-1214-with-a-very-long-suffix";

fn scored(chosen: &str, rotation: serde_json::Value) -> serde_json::Value {
    let mut second = scored_row(LONG, 2, 0.612);
    second["idle_ms"] = 180_000_000u64.into();
    serde_json::json!({"chosen": chosen, "score_leader": "office/lead", "scored_count": 2,
        "candidates": [scored_row("office/lead", 1, 0.7415), second], "rotation": rotation})
}

fn draw(dir: &tempfile::TempDir, width: u16) -> String {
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
    let area = Rect::new(0, 0, width, 80);
    let mut buf = Buffer::empty(area);
    let ctx = PanelCtx::new(Focus::Panel, "f2", None);
    draw_panel(&mut buf, area, &view, Instant::now(), &ctx);
    (0..80)
        .map(|y| {
            let line: String = (0..width).map(|x| buf[(x, y)].symbol()).collect();
            line.trim_end().to_string() + "\n"
        })
        .collect()
}

#[test]
fn normal_scored_pick_leads_with_the_score_and_reads_at_both_widths() {
    let rotation = serde_json::json!({"outcome": "ordinary", "count": 3, "limit": 20});
    let dir = archive("Auto", scored("office/lead", rotation));
    let out = text(&dir);
    for shown in [
        "Why: lead had the highest score (score 0.742).",
        "Ordinary pick; no rotation this time (counter 3/20).",
        "Weights: success 30% · cost 10% · speed 10% · tag 25% · health 25%",
        "1 ▶ office/lead [selected] · n=20",
        "0.500?",
        LONG,
    ] {
        assert!(out.contains(shown), "missing {shown}: {out}");
    }
    for legacy in ["raw router wording", "Auto gate", "cutoff", "Thompson"] {
        assert!(!out.contains(legacy), "{legacy}: {out}");
    }
    let wide = draw(&dir, 115);
    assert!(
        wide.contains(" total  succ   cost  speed   tag  hlth idle"),
        "{wide}"
    );
    assert!(
        wide.contains(" 0.612 0.860 0.500? 0.500? 0.000 1.000   2d"),
        "{wide}"
    );
    let pane = draw(&dir, 51);
    assert!(
        pane.contains(" 0.742 0.860 0.500? 0.500? 0.000 1.000  new"),
        "{pane}"
    );
    let narrow = draw(&dir, 30);
    assert!(narrow.contains("total 0.742  succ 0.860"), "{narrow}");
    assert!(narrow.contains("idle new"), "{narrow}");
}

#[test]
fn difficulty_and_score_breakdown_lead_a_long_brief() {
    let mut row = scored_row("office/anthropic/claude-haiku-5-5", 1, 0.615);
    row["components"] = serde_json::json!(
        {"success": 0.55, "cost": 1.0, "speed": 1.0, "tag": 0.0, "health": 1.0});
    row["cost_known"] = true.into();
    row["mean_ms"] = 10.into();
    let meta = serde_json::json!({"chosen": row["id"].clone(), "difficulty": "hard",
        "candidates": [row], "rotation": {"outcome": "not_counted"}});
    let dir = archive("Auto", meta.clone());
    let brief = dir.path().join("brief.md");
    let body = std::fs::read_to_string(&brief).unwrap();
    std::fs::write(&brief, body + &"long task line\n".repeat(100)).unwrap();

    // No plan: the level route.json recorded, without points.
    let out = text(&dir);
    assert!(
        out.contains("Routing\n  Task difficulty: hard (points not recorded)\n  Why:"),
        "{out}"
    );
    for shown in [
        "Selected model score: 0.615 (haiku-5-5) · component × weight = part",
        "success 0.550 × 0.300 = 0.165\n",
        "cost 1.000 × 0.100 = 0.100\n",
        "speed 1.000 × 0.100 = 0.100\n",
        "tag 0.000 × 0.250 = 0.000\n",
        "health 1.000 × 0.250 = 0.250\n",
    ] {
        assert!(out.contains(shown), "missing {shown}: {out}");
    }
    let at = |s: &str| out.find(s).unwrap();
    assert!(at("health 1.000 ×") < at("long task line"), "{out}");

    let item = serde_json::json!({"goals": [{"goal": "g", "acceptance": "a"}],
        "plan": {"assessment": crate::agent::difficulty::test_assessment(&["new_tests"]),
            "steps": [{"do": "s", "how": "h", "verify": "v"}]}});
    let plan = crate::agent::brief::plan_from_value(&item, "").unwrap();
    crate::agent::brief::write_plan(dir.path(), &plan).unwrap();
    let out = text(&dir);
    assert!(out.contains("Task difficulty: easy · points 1"), "{out}");
    assert_eq!(out.matches("difficulty: easy").count(), 1, "{out}");
    let drawn = draw(&dir, 51);
    println!("{drawn}");
    assert!(drawn.contains("Task difficulty"), "{drawn}");
    assert!(drawn.contains("0.165"), "{drawn}");

    // Missing archived numbers are said to be missing, not filled in.
    let mut bare = meta;
    bare["candidates"][0]["weights"] = serde_json::Value::Null;
    bare["candidates"][0]["total"] = serde_json::Value::Null;
    let out = text(&archive("Auto", bare));
    assert!(out.contains("model score: — (haiku-5-5)"), "{out}");
    assert!(out.contains("success 0.550 × — = —"), "{out}");
}

#[test]
fn rotation_and_health_explain_why_the_leader_lost() {
    let rotation = serde_json::json!({"outcome": "overdue", "count": 20, "limit": 20,
        "idle_hours": 24, "chosen_idle_ms": 180_000_000u64,
        "excluded": [{"id": "office/busy", "reason": "busy"}]});
    let out = text(&archive("Auto", scored(LONG, rotation.clone())));
    for shown in [
        "Why: Rotation picked deepseek-v4.1-flash-1214-with-a-very-long-suffix at dispatch 20/20: it was idle 2d (threshold 24h).",
        "Score leader lead (score 0.742) did not win",
        "Not open to rotation: busy (busy).",
    ] {
        assert!(out.contains(shown), "missing {shown}: {out}");
    }
    let mut new = rotation;
    new["outcome"] = "new".into();
    new["chosen_idle_ms"] = serde_json::Value::Null;
    let out = text(&archive("Auto", scored(LONG, new)));
    assert!(out.contains("it is new (never used)."), "{out}");

    let mut meta = scored(LONG, serde_json::json!({"outcome": "not_counted"}));
    meta["candidates"][0]["health"] = serde_json::json!({"severe": "network", "yielded": true});
    meta["candidates"].as_array_mut().unwrap().swap(0, 1);
    let out = text(&archive("Auto", meta));
    assert!(
        out.contains("ranked behind healthy workers: lead (score 0.742, severe network)."),
        "{out}"
    );
    assert!(!out.contains("unavailable then"), "{out}");
}

#[test]
fn rotation_and_health_decisions_draw_at_narrow_and_regular_widths() {
    let rotation = serde_json::json!({"outcome": "overdue", "count": 20, "limit": 20,
        "idle_hours": 24, "chosen_idle_ms": 180_000_000u64});
    let rotated = archive("Auto", scored(LONG, rotation));

    let mut meta = scored(LONG, serde_json::json!({"outcome": "not_counted"}));
    meta["candidates"][0]["health"] = serde_json::json!({"severe": "network", "yielded": true});
    meta["candidates"].as_array_mut().unwrap().swap(0, 1);
    let health = archive("Auto", meta);

    for width in [115, 51, 30] {
        // Wrapping may split a phrase anywhere, so compare without blanks.
        let flat = |s: String| {
            s.chars()
                .filter(|c| !c.is_whitespace() && *c != '║')
                .collect::<String>()
        };
        for (dir, shown) in [
            (&rotated, "it was idle 2d (threshold 24h)."),
            (&rotated, "Score leader lead (score 0.742) did not win"),
            (&health, "(score 0.742, severe network)."),
        ] {
            let drawn = flat(draw(dir, width));
            let shown = flat(shown.into());
            assert!(drawn.contains(&shown), "{width}: {shown}: {drawn}");
        }
    }
}

#[test]
fn scored_retry_missing_and_truncated_archives_claim_nothing_more() {
    let meta = scored("office/lead", serde_json::Value::Null);
    let dir = archive("Auto", meta.clone());
    let brief = dir.path().join("brief.md");
    let body = std::fs::read_to_string(&brief).unwrap();
    std::fs::write(&brief, body.replacen("---\n", "---\nroute_attempt: 2\n", 1)).unwrap();
    let out = text(&dir);
    assert!(out.contains("Why the first pick"), "{out}");
    assert!(out.contains("[first pick]"), "{out}");
    assert!(out.contains("raw router wording"), "{out}");
    assert!(out.contains("No rotation decision recorded"), "{out}");

    let mut unknown = meta.clone();
    unknown["chosen"] = "office/gone".into();
    let out = text(&archive("Auto", unknown));
    assert!(out.contains("gone has no score row"), "{out}");

    let path = dir.path().join(crate::agent::brief::ROUTE_META_FILE);
    std::fs::write(&path, &meta.to_string()[..40]).unwrap();
    let out = text(&dir);
    assert!(
        out.contains("archived routing evidence unreadable"),
        "{out}"
    );
    assert!(!out.contains("Weights"), "{out}");
}
