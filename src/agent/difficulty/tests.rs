use super::{active_rubric, score, Answers, Assessment, Difficulty, Rubric, Score, TaskRating};

/// The step-count ladder and the implied ceiling.
#[test]
fn difficulty_follows_the_step_count() {
    for (n, d) in [
        (0, Difficulty::Easy),
        (1, Difficulty::Easy),
        (4, Difficulty::Easy),
        (5, Difficulty::Medium),
        (8, Difficulty::Medium),
        (9, Difficulty::Hard),
        (12, Difficulty::Hard),
        (13, Difficulty::Hard),
    ] {
        assert_eq!(Difficulty::from_steps(n), d, "{n} steps");
    }
    assert_eq!(
        (
            active_rubric().max_steps(Difficulty::Easy),
            active_rubric().max_steps(Difficulty::Medium),
            active_rubric().max_steps(Difficulty::Hard)
        ),
        (4, 8, 12)
    );
}

/// Parsing is case-insensitive and trims; serialization round-trips.
#[test]
fn parse_and_serialize_round_trip() {
    for d in [Difficulty::Easy, Difficulty::Medium, Difficulty::Hard] {
        assert_eq!(Difficulty::parse(d.as_str()), Some(d));
        assert_eq!(
            Difficulty::parse(&format!(" {} ", d.as_str().to_uppercase())),
            Some(d)
        );
        assert_eq!(
            Difficulty::parse(&format!("{} ", d.as_str())),
            Some(d),
            "trailing space is trimmed"
        );
        let v = serde_json::to_value(d).unwrap();
        assert_eq!(v.as_str(), Some(d.as_str()));
        assert_eq!(serde_json::from_value::<Difficulty>(v).unwrap(), d);
    }
    for bad in ["", " EASY-", "simple", "none", "1", "eaxsy"] {
        assert_eq!(Difficulty::parse(bad), None, "{bad:?}");
    }
    // Ordering: Easy < Medium < Hard.
    assert!(Difficulty::Easy < Difficulty::Medium && Difficulty::Medium < Difficulty::Hard);
}

fn rate(yes: &[&str], files_changed: u64, steps: usize) -> Score {
    let answers = yes.iter().map(|id| (id.to_string(), true)).collect();
    score(
        &active_rubric(),
        &Answers {
            answers,
            files_changed,
        },
        steps,
    )
}

/// Points of every question, and the band edges 3/4 and 7/8.
#[test]
fn score_adds_the_points_and_picks_the_band() {
    let rubric = active_rubric();
    let points: Vec<_> = rubric
        .questions
        .iter()
        .map(|q| (q.id.as_str(), q.points))
        .collect();
    assert_eq!(
        points,
        [
            ("open_design", 4),
            ("open_cause", 4),
            ("concurrency", 4),
            ("data_safety", 4),
            ("deploy", 4),
            ("remote_access", 1),
            ("algorithm_or_refactor", 3),
            ("cross_module", 2),
            ("large_context", 1),
            ("no_pattern", 1),
            ("real_env_check", 4),
            ("no_single_check", 3),
            ("external_tool_check", 2),
            ("new_tests", 1),
        ]
    );
    for (id, p) in points {
        let r = rate(&[id], 0, 1);
        assert_eq!(r.score, p, "{id}");
        let want = if p == 4 {
            Difficulty::Medium
        } else {
            Difficulty::Easy
        };
        assert_eq!(r.difficulty, want, "{id}");
    }
    for (yes, want_score, want) in [
        (&["no_single_check"][..], 3, Difficulty::Easy),
        (&["no_single_check", "new_tests"], 4, Difficulty::Medium),
        (&["open_design", "no_single_check"], 7, Difficulty::Medium),
        (&["open_design", "deploy"], 8, Difficulty::Hard),
    ] {
        let r = rate(yes, 0, 2);
        assert_eq!((r.score, r.difficulty), (want_score, want), "{yes:?}");
    }
}

#[test]
fn files_changed_is_graded() {
    for (files, points) in [(0, 0), (3, 0), (4, 1), (9, 1), (10, 2), (u64::MAX, 2)] {
        let r = rate(&[], files, 1);
        assert_eq!((r.files_points, r.score), (points, points), "{files}");
    }
}

/// With every answer no, the step points alone give the step band, so
/// `max_steps` and the "at most N steps" texts hold for scored tasks.
#[test]
fn step_points_keep_the_step_bands() {
    for steps in 1..=12 {
        let points = match steps {
            1..=2 => 0,
            3..=4 => 1,
            5..=8 => 4,
            _ => 9,
        };
        let r = rate(&[], 0, steps);
        assert_eq!(r.step_points, points, "{steps} steps");
        assert_eq!(r.difficulty, Difficulty::from_steps(steps), "{steps} steps");
        assert!(steps <= active_rubric().max_steps(r.difficulty));
    }
}

/// A declared level only raises the result.
#[test]
fn declared_only_raises() {
    let given = Answers {
        answers: [("open_design".to_string(), true)].into(),
        files_changed: 0,
    };
    let a = Assessment::new(&active_rubric(), given, "r".into(), 1);
    let rating = |declared| TaskRating {
        steps: 1,
        declared,
        assessment: Some(a.clone()),
    };
    assert_eq!(rating(None).effective(), Difficulty::Medium);
    assert_eq!(
        rating(Some(Difficulty::Easy)).effective(),
        Difficulty::Medium
    );
    assert_eq!(rating(Some(Difficulty::Hard)).effective(), Difficulty::Hard);
}

/// Every number comes from the rubric: one loaded at run time with other
/// question points, bands and step points moves the score, level, step
/// limit, refusals and prompt line with it.
#[test]
fn a_loaded_rubric_drives_everything() {
    use crate::worker_routing::{difficulty_error, pinned_difficulty_error};
    let mut json = serde_json::to_value(&*active_rubric()).unwrap();
    json["version"] = 2.into();
    json["questions"][0]["points"] = 6.into();
    json["medium_from"] = 5.into();
    json["hard_from"] = 11.into();
    json["step_points"] = serde_json::json!([[1, 0], [4, 5], [7, 11]]);
    let other: Rubric = serde_json::from_value(json).unwrap();
    let task = |rubric: &Rubric, steps| TaskRating {
        steps,
        declared: None,
        assessment: Some(Assessment::new(
            rubric,
            Answers {
                answers: [("open_design".to_string(), true)].into(),
                files_changed: 0,
            },
            "r".into(),
            steps,
        )),
    };
    let built_in = active_rubric();
    for (rubric, points, level, limits) in [
        (&*built_in, 8, Difficulty::Hard, [4, 8, 12]),
        (&other, 11, Difficulty::Hard, [3, 6, 12]),
    ] {
        let t = task(rubric, 5);
        let a = t.assessment.as_ref().unwrap();
        assert_eq!(
            (a.rubric, a.result.score, t.effective()),
            (rubric.version, points, level)
        );
        assert_eq!(
            [Difficulty::Easy, Difficulty::Medium, Difficulty::Hard].map(|d| rubric.max_steps(d)),
            limits
        );
        let [_, medium, _] = limits;
        for e in [
            difficulty_error(rubric, t.clone(), Some(Difficulty::Medium)),
            pinned_difficulty_error(rubric, "a/m", Difficulty::Medium, t),
        ] {
            let design = rubric.questions[0].points;
            assert!(
                e.contains(&format!(
                    "score {points}, mostly from open_design +{design}"
                )),
                "{e}"
            );
        }
        let long = TaskRating {
            steps: 9,
            assessment: Some(Assessment::new(rubric, Answers::default(), "r".into(), 9)),
            declared: None,
        };
        for e in [
            difficulty_error(rubric, long.clone(), Some(Difficulty::Medium)),
            pinned_difficulty_error(rubric, "a/m", Difficulty::Medium, long),
        ] {
            assert!(e.contains(&format!("at most {medium} steps")), "{e}");
        }
    }
    assert_eq!(task(&built_in, 1).effective(), Difficulty::Medium);
    let s = other.summary();
    assert!(
        s.contains("open_design 6,")
            && s.contains("steps: 4+ = 5, 7+ = 11.")
            && s.contains("Medium from 5, hard from 11."),
        "{s}"
    );
}
