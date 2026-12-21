//! Dispatch task difficulty: how many plan steps a worker may be given.
//! Ordered `Easy < Medium < Hard`; a dispatch's difficulty is decided by its
//! plan's step count ([`Difficulty::from_steps`]). Worker models declare the
//! hardest difficulty they take (a ceiling set per model in `/account`,
//! default Hard, narrowed by `[workers.max_difficulty]`; see
//! `crate::worker_routing::effective_ceiling`), and routing refuses a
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
mod tests;
