use super::*;

#[test]
fn an_offered_name_wins_and_a_fallback_always_exists() {
    let order = ["Turing", "Curie", "Darwin"];
    let offered = ["Turing", "Curie"];
    assert_eq!(
        choose_from(Some("curie"), &[], &order, &offered),
        "Curie",
        "offered: kept, canonical case"
    );
    assert_eq!(
        choose_from(Some("Darwin"), &[], &order, &offered),
        "Turing",
        "in the pool but not offered"
    );
    assert_eq!(
        choose_from(Some("Marie Kondo"), &[], &order, &offered),
        "Turing",
        "not a pool figure"
    );
    assert_eq!(
        choose_from(Some(" \u{1b}\n "), &[], &order, &offered),
        "Turing",
        "control-only input"
    );
    assert_eq!(choose_from(None, &[], &order, &offered), "Turing");
    assert_eq!(clean(&"x".repeat(50)).unwrap().chars().count(), 20);
}

/// The bug seen in use: the model named two agents "Marie Kondo".
/// A name another agent has is never given again, whoever asks.
#[test]
fn names_never_repeat_within_a_run() {
    let order = ["Turing", "Curie"];
    let offered = ["Turing", "Curie"];
    let taken = vec!["turing".to_string()];
    assert_eq!(
        choose_from(Some("Turing"), &taken, &order, &offered),
        "Curie",
        "taken: next free"
    );
    assert_eq!(choose_from(None, &taken, &order, &offered), "Curie");
    let all = vec!["Turing".to_string(), "Curie".to_string()];
    assert_eq!(
        choose_from(Some("Curie"), &all, &order, &offered),
        "Turing 2"
    );
}

/// Each run draws its own shortlist: different seeds give different
/// orders, and a shortlist never repeats a name.
#[test]
fn runs_draw_different_shortlists() {
    let a = Rng(0x9E37_79B9_7F4A_7C15).shuffled();
    let b = Rng(0xD1B5_4A32_D192_ED03).shuffled();
    assert_ne!(a[..SHORTLIST_LEN], b[..SHORTLIST_LEN]);
    let mut seen = std::collections::HashSet::new();
    assert!(shortlist().iter().all(|n| seen.insert(*n)));
    assert_eq!(shortlist().len(), SHORTLIST_LEN);
    assert_eq!(shortlist(), shortlist(), "fixed for the run");
    assert!(prompt_line().contains(shortlist()[0]));
}

/// Over many draws the first name offered is spread across the pool,
/// not stuck on one figure.
#[test]
fn the_first_name_is_spread_out() {
    let mut first = std::collections::HashSet::new();
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    for _ in 0..200 {
        first.insert(rng.shuffled()[0]);
    }
    assert!(
        first.len() > 50,
        "only {} distinct first names",
        first.len()
    );
}

#[test]
fn biographies_cover_the_pool_with_short_chinese_text() {
    for &name in FIGURES {
        let bio = biography(name).expect(name);
        assert!((20..=100).contains(&bio.chars().count()), "{name}: {bio}");
        assert!(
            bio.contains(|c: char| ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "{name}: {bio}"
        );
        assert_eq!(
            biography(&format!("{} 2", name.to_ascii_uppercase())),
            Some(bio)
        );
    }
    assert!(biography("von Neumann 23").unwrap().contains("冯·诺伊曼"));
    for unknown in ["a1", "", "Turing junior", "Turing 2x", "Turing 2 3"] {
        assert_eq!(biography(unknown), None, "{unknown}");
    }
}

#[test]
fn pool_names_are_distinct_and_short() {
    let mut seen = std::collections::HashSet::new();
    for f in FIGURES {
        assert!(seen.insert(f.to_ascii_lowercase()), "duplicate {f}");
        assert!(f.chars().count() <= MAX_CHARS);
    }
}
