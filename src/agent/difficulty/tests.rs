use super::Difficulty;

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
            Difficulty::Easy.max_steps(),
            Difficulty::Medium.max_steps(),
            Difficulty::Hard.max_steps()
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
