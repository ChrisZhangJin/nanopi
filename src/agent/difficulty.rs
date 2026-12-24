//! Dispatch task difficulty. Ordered `Easy < Medium < Hard`; a dispatch's
//! effective difficulty is the higher of its declared `plan.difficulty` and
//! its step band ([`TaskRating::effective`]). Worker models declare the
//! hardest difficulty they take (a ceiling set per model in `/account`,
//! default Hard, narrowed by `[workers.max_difficulty]`; see
//! `crate::worker_routing::effective_ceiling`), and routing refuses a
//! task harder than every eligible model takes.

use serde::{Deserialize, Serialize};

/// Task difficulty. Ordered `Easy < Medium < Hard`.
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

/// What rates one dispatch. Refusals need both parts to name the cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskRating {
    pub steps: usize,
    /// `plan.difficulty`; `None` for plans written before it existed.
    pub declared: Option<Difficulty>,
}

impl TaskRating {
    /// The effective difficulty: the higher of the declared value and the
    /// step band.
    pub fn effective(self) -> Difficulty {
        let band = Difficulty::from_steps(self.steps);
        self.declared.map_or(band, |d| d.max(band))
    }
}

/// A bare difficulty, rated as the largest step count of its band.
impl From<Difficulty> for TaskRating {
    fn from(d: Difficulty) -> Self {
        TaskRating {
            steps: d.max_steps(),
            declared: None,
        }
    }
}

#[cfg(test)]
mod tests;
