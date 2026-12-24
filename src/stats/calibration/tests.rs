use super::*;

const MODEL: &str = "acc/weak";

/// Result `i` on `model`, answering yes to `yes`.
fn sample(i: usize, model: &str, yes: &[&str], clean: bool) -> Sample {
    Sample {
        run: "r".into(),
        agent: format!("a{i}"),
        model: model.into(),
        weak: true,
        clean,
        analyzed: false,
        given: Answers {
            answers: yes.iter().map(|id| (id.to_string(), true)).collect(),
            files_changed: 0,
        },
        steps: 1,
        score: 0,
        difficulty: "easy".into(),
        reason: "r".into(),
        tokens: 0.0,
        duration_ms: 0.0,
    }
}

/// `new_tests` alternates, `cross_module` every two results.
fn answers_of(i: usize) -> Vec<&'static str> {
    let mut yes = Vec::new();
    if i % 2 == 1 {
        yes.push("new_tests");
    }
    if i / 2 % 2 == 1 {
        yes.push("cross_module");
    }
    yes
}

fn run(samples: &[Sample]) -> Result<(Vec<PointChange>, Part, Part), String> {
    analyze(&built_in_rubric(), &samples.iter().collect::<Vec<_>>())
}

/// Seeded coin flips: no answer says anything about the outcome.
fn noise(seed: u64, n: usize) -> Vec<Sample> {
    let mut state = seed;
    let mut next = || {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let ids = [
        "cross_module",
        "large_context",
        "no_pattern",
        "no_single_check",
        "new_tests",
    ];
    (0..n)
        .map(|i| {
            let yes: Vec<_> = ids.into_iter().filter(|_| next() % 2 == 0).collect();
            sample(i, MODEL, &yes, next() % 3 != 0)
        })
        .collect()
}

/// Noise gives a proposal only by rare luck; without the chance test about
/// one run in three did. The seeds are fixed, so this never flickers.
#[test]
fn noise_gives_no_proposal() {
    for (seed, n) in [(1, 60), (2, 100), (3, 200), (4, 400)] {
        assert!(run(&noise(seed, n)).is_err(), "seed {seed}");
    }
    let lucky = (0..100).filter(|s| run(&noise(s * 7919, 100)).is_ok());
    assert!(lucky.count() <= 3);
}

/// `n` results where `new_tests` (1 point) decides the outcome and
/// `cross_module` (2 points) says nothing.
fn signal(n: usize) -> Vec<Sample> {
    (0..n)
        .map(|i| sample(i, MODEL, &answers_of(i), i % 2 == 0))
        .collect()
}

#[test]
fn a_real_signal_moves_points_by_one_and_repeats() {
    let samples = signal(100);
    let (changes, fit, check) = run(&samples).unwrap();
    assert_eq!((fit.results, check.results), (70, 30));
    assert!(fit.after > fit.before && check.after - check.before >= MIN_GAIN);
    let moved: Vec<_> = changes.iter().map(|c| (&*c.id, c.from, c.to)).collect();
    assert_eq!(moved, [("cross_module", 2, 1), ("new_tests", 1, 2)]);
    assert!(changes.iter().all(|c| c.yes == 50 && c.no == 50));
    assert_eq!(run(&samples), Ok((changes, fit, check)));
}

#[test]
fn small_or_one_sided_data_is_insufficient() {
    // Too few answers per question.
    let few: Vec<_> = (0..40)
        .map(|i| {
            let yes: &[&str] = if i % 2 == 1 && i < 28 {
                &["new_tests"]
            } else {
                &[]
            };
            sample(i, MODEL, yes, i % 2 == 0)
        })
        .collect();
    let few = run(&few).unwrap_err();
    assert!(few.starts_with("insufficient data: no question"), "{few}");
    // The newest 30% all clean.
    let mut clean = signal(100);
    clean[70..].iter_mut().for_each(|s| s.clean = true);
    let e = run(&clean).unwrap_err();
    assert!(e.starts_with("insufficient data: the newest 30%"), "{e}");
    assert!(run(&[]).is_err());
}

#[test]
fn a_change_that_fails_on_newer_results_is_not_proposed() {
    let mut samples = signal(100);
    samples[70..].iter_mut().for_each(|s| s.clean = !s.clean);
    let e = run(&samples).unwrap_err();
    assert!(e.contains("did not hold on newer ones"), "{e}");
}

/// Models that differ only in how often they fail, each seeing one answer,
/// say nothing about the question.
#[test]
fn models_are_never_compared_with_each_other() {
    let samples: Vec<_> = (0..200)
        .map(|i| {
            let hard = i % 2 == 1;
            let yes: &[&str] = if hard { &["new_tests"] } else { &[] };
            let clean = (i / 2) % 5 < if hard { 1 } else { 4 };
            sample(i, if hard { "acc/b" } else { "acc/a" }, yes, clean)
        })
        .collect();
    let all: Vec<_> = samples.iter().collect();
    assert_eq!(concordance(&built_in_rubric(), &all), Some(0.5));
    assert_eq!(answer_counts("new_tests", &all), (0, 0));
    assert!(run(&samples).unwrap_err().starts_with("insufficient data"));
}

/// A question built in at 4 stays there although the data says it is
/// worth nothing; nothing goes above 6.
#[test]
fn proposals_respect_the_limits() {
    let samples: Vec<_> = (0..100)
        .map(|i| {
            let mut yes = Vec::new();
            if i % 2 == 1 {
                yes.push("new_tests");
            }
            if i / 2 % 2 == 1 {
                yes.push("deploy");
            }
            sample(i, MODEL, &yes, i % 2 == 0)
        })
        .collect();
    let all: Vec<_> = samples.iter().collect();
    let ids = |r: &Rubric| match analyze(r, &all) {
        Ok((changes, ..)) => changes.into_iter().map(|c| c.id).collect(),
        Err(_) => Vec::new(),
    };
    let with = |deploy, new_tests| {
        let r = built_in_rubric().with_value("deploy", deploy).unwrap();
        r.with_value("new_tests", new_tests).unwrap()
    };
    let has = |r: &Rubric, id: &str| ids(r).iter().any(|i| i == id);
    // One point less would help in both; only the second may go down.
    assert!(!has(&with(4, 3), "deploy"));
    assert!(has(&with(5, 4), "deploy"));
    assert!(has(&with(6, 5), "new_tests"));
    assert!(!has(&with(6, 6), "new_tests"));
}

// ── against a store ──

const NOW: i64 = 1_800_000_000_000;

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&crate::stats::db_path_in(dir.path())).unwrap();
    (dir, store)
}

fn dispatched(s: &Store, i: usize, yes: &[&str]) {
    let plan = crate::stats::rubric::tests::plan(yes, 1);
    crate::stats::rubric::record(s, "r", &format!("a{i}"), &plan, NOW + i as i64).unwrap();
}

fn outcome(agent: &str, i: usize, clean: bool) -> crate::stats::outcome::OutcomeRow {
    crate::stats::outcome::OutcomeRow {
        run: "r".into(),
        agent: agent.into(),
        at: NOW + i as i64,
        account: "acc".into(),
        model: "weak".into(),
        difficulty: "easy".into(),
        steps_total: 1,
        steps_done: u32::from(clean),
        state: "done".into(),
        worktree_outcome: None,
        checks_failed: 0,
        stop_by: None,
        provider_fault: false,
        superseded_by: None,
        score: Some(if clean { 1.0 } else { 0.0 }),
        turns: 1,
        tokens: 1000,
        duration_ms: 60_000,
        cache_hits: 0,
        cache_input: 0,
        tag: None,
    }
}

fn fill(s: &mut Store, range: std::ops::Range<usize>) {
    for i in range {
        dispatched(s, i, &answers_of(i));
        s.record_outcome(&outcome(&format!("a{i}"), i, i % 2 == 0))
            .unwrap();
    }
}

#[test]
fn only_task_results_count_and_each_task_once() {
    let (home, mut s) = store();
    for i in 0..9 {
        dispatched(&s, i, &[]);
    }
    let mut put = |i: usize, change: &dyn Fn(&mut crate::stats::outcome::OutcomeRow)| {
        let mut row = outcome(&format!("a{i}"), i, true);
        change(&mut row);
        s.record_outcome(&row).unwrap();
    };
    put(0, &|_| {});
    put(1, &|r| r.steps_done = 0);
    put(2, &|r| r.superseded_by = Some("a9".into()));
    put(3, &|r| r.checks_failed = 1);
    // A provider fault and a user stop have no score.
    put(4, &|r| (r.provider_fault, r.score) = (true, None));
    put(5, &|r| (r.stop_by, r.score) = (Some("user".into()), None));
    // Moved for lack of capability: the first model's failure, once.
    put(6, &|r| r.model = "strong".into());
    put(6, &|r| {
        (r.agent, r.state) = ("a6#t1".into(), "transferred".into());
    });
    // No assessment recorded.
    put(20, &|_| {});
    let all = samples(&s.conn, home.path()).unwrap();
    let got: Vec<_> = all
        .iter()
        .map(|s| (&*s.agent, &*s.model, s.clean))
        .collect();
    assert_eq!(
        got,
        [
            ("a0", MODEL, true),
            ("a1", MODEL, false),
            ("a2", MODEL, false),
            ("a3", MODEL, false),
            ("a6", MODEL, false),
        ]
    );
    assert!(all.iter().all(|s| s.weak));
}

/// Always clean is strong, unless the user set a ceiling below hard.
#[test]
fn a_ceiling_below_hard_makes_a_model_weak() {
    let (home, mut s) = store();
    for i in 0..5 {
        dispatched(&s, i, &[]);
        s.record_outcome(&outcome(&format!("a{i}"), i, true))
            .unwrap();
    }
    let weak = || samples(&s.conn, home.path()).unwrap()[0].weak;
    assert!(!weak());
    std::fs::write(
        home.path().join("accounts.toml"),
        "[accounts.acc]\nbase_url = \"http://127.0.0.1:9/v1\"\nkey = \"fake\"\n\
         [accounts.acc.models.weak]\nmax_difficulty = \"medium\"\n",
    )
    .unwrap();
    AccountStore::load_in(home.path()).unwrap();
    assert!(weak());
}

#[test]
fn thirty_new_results_trigger_one_analysis_across_connections() {
    let (home, mut s) = store();
    fill(&mut s, 0..29);
    assert_eq!(analyze_if_due(&s, home.path(), NOW), Ok(None));
    assert!(state_json::<Analysis>(&s.conn, "analysis")
        .unwrap()
        .is_none());
    fill(&mut s, 29..100);
    let start = std::sync::Barrier::new(4);
    let found: usize = std::thread::scope(|scope| {
        let runs: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let s = Store::open(&crate::stats::db_path_in(home.path())).unwrap();
                    start.wait();
                    usize::from(analyze_if_due(&s, home.path(), NOW).unwrap().is_some())
                })
            })
            .collect();
        runs.into_iter().map(|r| r.join().unwrap()).sum()
    });
    assert_eq!(found, 1);
    let pending: Proposal = state_json(&s.conn, "pending").unwrap().unwrap();
    assert_eq!((pending.rubric, pending.recent), (1, 100));
    assert_eq!(new_weak(&samples(&s.conn, home.path()).unwrap()), 0);
    // Old results are not analysed again; 29 new ones are not enough.
    fill(&mut s, 100..129);
    assert_eq!(analyze_if_due(&s, home.path(), NOW), Ok(None));
}

#[test]
fn the_view_explains_itself_without_data_and_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = crate::stats::db_path_in(dir.path());
    let empty = view(&path, false).unwrap().join("\n");
    assert!(!path.exists(), "a view must not create the store");
    for part in [
        "rubric v1 (active)",
        "No finished task with an assessment",
        "0 of 30 new weak-model results",
        "Pending proposal: none.",
        "routing keeps hard tasks away from weak models",
    ] {
        assert!(empty.contains(part), "{part}: {empty}");
    }
    assert!(view(&path, true).unwrap()[1].contains("v1 (active)"));

    let mut s = Store::open(&path).unwrap();
    fill(&mut s, 0..100);
    for i in 200..230 {
        dispatched(&s, i, &[]);
        let mut row = outcome(&format!("a{i}"), i, true);
        row.model = "strong".into();
        s.record_outcome(&row).unwrap();
    }
    analyze_if_due(&s, dir.path(), NOW).unwrap().unwrap();
    let full = view(&path, false).unwrap().join("\n");
    for part in [
        "new_tests 1 · 50 / 50",
        "Pending proposal (",
        "cross_module 2 → 1 (50 yes / 50 no results)",
        "newer 30%, used to check it: concordance",
        "Easy tasks still fail often",
        "Rated easy but not clean (50, newest first):",
        "r/a99 · acc/weak · score 3 · why",
        "indirect evidence, never used to change points",
        "acc/strong: easy 1.0k 1m (n=30)",
    ] {
        assert!(full.contains(part), "{part}: {full}");
    }
}
