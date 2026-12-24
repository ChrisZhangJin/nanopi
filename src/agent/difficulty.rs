//! Dispatch task difficulty. Ordered `Easy < Medium < Hard`. The orchestrator
//! answers the questions of the [`active_rubric`]; [`score`] turns the answers
//! and the step count into a level, which `plan.difficulty` can only raise
//! ([`TaskRating::effective`]). Worker models declare the
//! hardest difficulty they take (a ceiling set per model in `/account`,
//! default Hard, narrowed by `[workers.max_difficulty]`; see
//! `crate::worker_routing::effective_ceiling`), and routing refuses a
//! task harder than every eligible model takes.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};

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
    /// The step band of plans written before assessments existed; scored
    /// tasks follow their [`Rubric`].
    pub fn from_steps(steps: usize) -> Self {
        match steps {
            0..=4 => Difficulty::Easy,
            5..=8 => Difficulty::Medium,
            _ => Difficulty::Hard,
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

/// One yes/no question of the assessment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    /// Field name in `plan.assessment` and `plan.json`.
    pub id: String,
    /// Added to the score when the answer is yes.
    pub points: u32,
    /// The question as the orchestrator reads it.
    pub text: String,
}

/// The scoring table: every number that rates a task lives here. Plans
/// record its `version` and their own result, so a later table never changes
/// how a stored plan was rated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rubric {
    pub version: u32,
    pub questions: Vec<Question>,
    /// `(from this many changed files, points)`.
    pub files_points: Vec<(u64, u32)>,
    /// `(from this many plan steps, points)`.
    pub step_points: Vec<(u64, u32)>,
    /// Lowest score rated medium.
    pub medium_from: u32,
    /// Lowest score rated hard.
    pub hard_from: u32,
}

/// The graded question: how many files the task is expected to change.
pub const FILES_CHANGED: &str = "files_changed";

/// The rubric new dispatches are scored with; for now the built-in one.
pub fn active_rubric() -> Arc<Rubric> {
    static BUILT_IN: LazyLock<Arc<Rubric>> = LazyLock::new(|| Arc::new(Rubric::built_in()));
    BUILT_IN.clone()
}

/// The points of the highest threshold `n` reaches.
fn graded(table: &[(u64, u32)], n: u64) -> u32 {
    table
        .iter()
        .filter(|(from, _)| n >= *from)
        .max_by_key(|(from, _)| *from)
        .map_or(0, |(_, points)| *points)
}

impl Rubric {
    fn built_in() -> Self {
        let questions = [
            ("open_design", 4, "a design choice is still open"),
            (
                "open_cause",
                4,
                "cause unknown, or an open investigation or review",
            ),
            (
                "concurrency",
                4,
                "concurrency, shared state or process lifecycle",
            ),
            (
                "data_safety",
                4,
                "data format, migration, deletion, permissions or secrets",
            ),
            ("deploy", 4, "deploys a service"),
            ("remote_access", 1, "needs access to a remote server"),
            (
                "algorithm_or_refactor",
                3,
                "involves an algorithm or a refactoring",
            ),
            (
                "cross_module",
                2,
                "crosses modules or changes a public interface",
            ),
            (
                "large_context",
                1,
                "much code to understand for a safe change",
            ),
            ("no_pattern", 1, "no existing pattern to follow"),
            (
                "real_env_check",
                4,
                "test data is not enough: needs real data or environment",
            ),
            ("no_single_check", 3, "one command cannot verify the result"),
            (
                "external_tool_check",
                2,
                "needs a tool outside the toolchain (browser, device; not cargo, git)",
            ),
            ("new_tests", 1, "existing tests do not cover it"),
        ];
        Rubric {
            version: 1,
            questions: questions
                .map(|(id, points, text)| Question {
                    id: id.into(),
                    points,
                    text: text.into(),
                })
                .into(),
            files_points: vec![(0, 0), (4, 1), (10, 2)],
            step_points: vec![(1, 0), (3, 1), (5, 4), (9, 9)],
            medium_from: 4,
            hard_from: 8,
        }
    }

    /// The level a number of points gives.
    pub fn level(&self, points: u32) -> Difficulty {
        if points >= self.hard_from {
            Difficulty::Hard
        } else if points >= self.medium_from {
            Difficulty::Medium
        } else {
            Difficulty::Easy
        }
    }

    /// The most steps a scored task of `level` may have: the largest count
    /// whose step points alone stay within it (0 if one step already does not).
    pub fn max_steps(&self, level: Difficulty) -> usize {
        (1..=crate::agent::brief::PLAN_MAX_STEPS)
            .rev()
            .find(|n| self.level(graded(&self.step_points, *n as u64)) <= level)
            .unwrap_or(0)
    }

    /// The table in one line, for the orchestrator's prompt.
    pub fn summary(&self) -> String {
        let yes: Vec<_> = self
            .questions
            .iter()
            .map(|q| format!("{} {}", q.id, q.points))
            .collect();
        let steps = |table: &[(u64, u32)]| {
            table
                .iter()
                .filter(|(_, points)| *points > 0)
                .map(|(from, points)| format!("{from}+ = {points}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        format!(
            "Points for yes: {}; {FILES_CHANGED}: {}; steps: {}. Medium from {}, hard from {}.",
            yes.join(", "),
            steps(&self.files_points),
            steps(&self.step_points),
            self.medium_from,
            self.hard_from
        )
    }
}

/// Longest `plan.assessment.reason`, in characters.
pub const REASON_CHARS: usize = 200;

/// What the orchestrator answered.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answers {
    /// Yes/no answers by question id.
    pub answers: BTreeMap<String, bool>,
    /// Expected number of files changed.
    pub files_changed: u64,
}

/// What a rubric makes of one set of answers and a step count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Score {
    /// The sum of `points`, `files_points` and `step_points`.
    pub score: u32,
    /// Points each yes answer added, by question id.
    pub points: BTreeMap<String, u32>,
    pub files_points: u32,
    pub step_points: u32,
    /// The levels the answers and the step count give on their own.
    /// Refusals use them to tell whether only the step count is to blame.
    pub answers_difficulty: Difficulty,
    pub steps_difficulty: Difficulty,
    /// The level the score gives.
    pub difficulty: Difficulty,
}

/// Score `answers` (an absent id counts as no) and `steps` with `rubric`.
/// The only place a score or its level is computed.
pub fn score(rubric: &Rubric, answers: &Answers, steps: usize) -> Score {
    let points: BTreeMap<String, u32> = rubric
        .questions
        .iter()
        .filter(|q| answers.answers.get(&q.id) == Some(&true))
        .map(|q| (q.id.clone(), q.points))
        .collect();
    let files_points = graded(&rubric.files_points, answers.files_changed);
    let step_points = graded(&rubric.step_points, steps as u64);
    let answer_points = points.values().sum::<u32>() + files_points;
    let score = answer_points + step_points;
    Score {
        score,
        points,
        files_points,
        step_points,
        answers_difficulty: rubric.level(answer_points),
        steps_difficulty: rubric.level(step_points),
        difficulty: rubric.level(score),
    }
}

/// `plan.assessment` as stored in `plan.json`: the answers and the result
/// they had when the task was dispatched. Never scored again on load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assessment {
    /// [`Rubric::version`] the score was computed with.
    pub rubric: u32,
    #[serde(flatten)]
    pub given: Answers,
    pub reason: String,
    #[serde(flatten)]
    pub result: Score,
}

impl Assessment {
    pub fn new(rubric: &Rubric, given: Answers, reason: String, steps: usize) -> Self {
        Assessment {
            rubric: rubric.version,
            result: score(rubric, &given, steps),
            given,
            reason,
        }
    }

    /// The yes answers with their points, most points first.
    pub fn yes_points(&self) -> Vec<(&str, u32)> {
        let points = self.result.points.iter();
        let mut top: Vec<_> = points.map(|(id, p)| (id.as_str(), *p)).collect();
        top.sort_by_key(|(_, points)| std::cmp::Reverse(*points));
        top
    }

    /// Every answer that added points, most points first.
    pub fn top_points(&self) -> Vec<(&str, u32)> {
        let mut top = self.yes_points();
        if self.result.files_points > 0 {
            top.push((FILES_CHANGED, self.result.files_points));
        }
        top.sort_by_key(|(_, points)| std::cmp::Reverse(*points));
        top
    }
}

/// `open_design +4, no_single_check +3`.
pub fn points_label(points: &[(&str, u32)]) -> String {
    points
        .iter()
        .map(|(id, points)| format!("{id} +{points}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What rates one dispatch. Refusals need the parts to name the cause.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskRating {
    pub steps: usize,
    /// `plan.difficulty`: with an assessment an optional raise, without one
    /// (older plans) the declared level, if any.
    pub declared: Option<Difficulty>,
    /// `None` for plans written before it existed.
    pub assessment: Option<Assessment>,
}

impl TaskRating {
    /// The effective difficulty: the assessed level (for plans without an
    /// assessment, the step band), or the declared one if that is higher.
    pub fn effective(&self) -> Difficulty {
        let base = self.assessment.as_ref().map_or_else(
            || Difficulty::from_steps(self.steps),
            |a| a.result.difficulty,
        );
        self.declared.map_or(base, |d| d.max(base))
    }

    /// Why the task is above `max` when its content is the cause: the
    /// questions that added most points, or the declared level. `None` when
    /// only the step count is.
    pub fn content_cause(&self, max: Difficulty) -> Option<String> {
        if let Some(a) = &self.assessment {
            let r = &a.result;
            // Steps over the cap explain it alone unless the answers would
            // be too hard with any step count.
            let by_answers = r.answers_difficulty > max || r.steps_difficulty <= max;
            let top = a.top_points();
            if r.difficulty > max && by_answers && !top.is_empty() {
                return Some(format!(
                    "score {}, mostly from {}",
                    r.score,
                    points_label(&top[..top.len().min(3)])
                ));
            }
        }
        let assessed = self.assessment.as_ref().map(|a| a.result.difficulty);
        self.declared
            .filter(|d| *d > max && Some(*d) > assessed)
            .map(|d| format!("declared {} in `plan.difficulty`", d.as_str()))
    }
}

/// A bare difficulty for tests, rated by the largest step count of its level.
#[cfg(test)]
impl From<Difficulty> for TaskRating {
    fn from(d: Difficulty) -> Self {
        TaskRating {
            steps: active_rubric().max_steps(d),
            ..Default::default()
        }
    }
}

/// A complete `plan.assessment` answering yes to `yes` and no to the rest.
#[cfg(test)]
pub(crate) fn test_assessment(yes: &[&str]) -> serde_json::Value {
    let mut v = serde_json::json!({"reason": "fixture"});
    for q in &active_rubric().questions {
        v[&q.id] = yes.contains(&q.id.as_str()).into();
    }
    v[FILES_CHANGED] = 1.into();
    v
}

#[cfg(test)]
mod tests;
