//! Dispatch task difficulty: how many plan steps a worker may be given.
//! Ordered `Easy < Medium < Hard`; a dispatch's difficulty is decided by its
//! plan's step count ([`Difficulty::from_steps`]). Worker models declare the
//! hardest difficulty they take (`[workers.max_difficulty]`,
//! `crate::worker_routing::default_max_difficulty`), and routing refuses a
//! task harder than every eligible model takes.

use serde::{Deserialize, Serialize};

/// Task difficulty. Ordered `Easy < Medium < Hard`; a dispatch's
/// difficulty is decided by its plan's step count ([`Difficulty::from_steps`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Difficulty {
    Easy,
    Medium,
    Hard,
}

impl Difficulty {
    /// 1–4 steps easy, 5–8 medium, 9–12 (or more) hard.
    pub fn from_steps(steps: usize) -> Self {
        match steps {
            0..=4 => Difficulty::Easy,
            5..=8 => Difficulty::Medium,
            _ => Difficulty::Hard,
        }
    }

    /// The most plan steps a task of this difficulty may have.
    pub fn max_steps(self) -> usize {
        match self {
            Difficulty::Easy => 4,
            Difficulty::Medium => 8,
            Difficulty::Hard => 12,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Difficulty::Easy => "easy",
            Difficulty::Medium => "medium",
            Difficulty::Hard => "hard",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "easy" => Some(Difficulty::Easy),
            "medium" => Some(Difficulty::Medium),
            "hard" => Some(Difficulty::Hard),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Difficulty;

    /// The step-count ladder and the implied ceiling.
    #[test]
    fn difficulty_follows_the_step_count() {
        for (n, d) in [(0, Difficulty::Easy), (1, Difficulty::Easy), (4, Difficulty::Easy), (5, Difficulty::Medium), (8, Difficulty::Medium), (9, Difficulty::Hard), (12, Difficulty::Hard), (13, Difficulty::Hard)] {
            assert_eq!(Difficulty::from_steps(n), d, "{n} steps");
        }
        assert_eq!(
            (Difficulty::Easy.max_steps(), Difficulty::Medium.max_steps(), Difficulty::Hard.max_steps()),
            (4, 8, 12)
        );
    }

    /// Parsing is case-insensitive and trims; serialization round-trips.
    #[test]
    fn parse_and_serialize_round_trip() {
        for d in [Difficulty::Easy, Difficulty::Medium, Difficulty::Hard] {
            assert_eq!(Difficulty::parse(d.as_str()), Some(d));
            assert_eq!(Difficulty::parse(&format!(" {} ", d.as_str().to_uppercase())), Some(d));
            assert_eq!(Difficulty::parse(&format!("{} ", d.as_str())), Some(d), "trailing space is trimmed");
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
}
