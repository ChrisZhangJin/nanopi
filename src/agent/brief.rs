//! Brief / amendment / report text model for agents (RT-09, D-09..D-11).
//!
//! A brief is a markdown file the orchestrator writes for a child. Later
//! instructions are appended as `## Amendment N` sections. Amendments are
//! only recognised after [`AMENDMENTS_MARKER`], so headings inside the
//! original task text never count as amendments.

use std::io::{self, Write};
use std::path::Path;

/// Separates the rendered brief from appended amendments.
pub const AMENDMENTS_MARKER: &str = "<!-- nanopi:amendments -->";

const AMENDMENT_PREFIX: &str = "## Amendment ";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BriefSpec {
    pub task: String,
    pub role: Option<String>,
    pub tools: Vec<String>,
    pub model: Option<String>,
    /// The dispatch contract (goals + steps + estimated model calls) the
    /// orchestrator wrote for this dispatch, rendered as `## Goals` and
    /// `## Steps` right after the task. Internal dispatches have none.
    pub plan: Option<DispatchPlan>,
}

/// The orchestrator's estimated number of model calls for one dispatch.
/// `min`/`max` are independent: either may be absent, and both are
/// estimates the orchestrator made before the run — never measurements.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EstimatedCalls {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u64>,
}

impl EstimatedCalls {
    /// `(min, max)` with the missing side filled from the other, or `None`
    /// when neither is present.
    pub fn range(&self) -> Option<(u64, u64)> {
        match (self.min, self.max) {
            (None, None) => None,
            (Some(n), None) | (None, Some(n)) => Some((n, n)),
            (Some(min), Some(max)) => Some((min.min(max), max.max(min))),
        }
    }
}

/// One goal of a dispatch: what the agent must achieve and how the result
/// is accepted.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DispatchGoal {
    pub goal: String,
    pub acceptance: String,
    /// Short task-kind tag (design §6.1), already normalised by
    /// [`normalize_tag`]. The first goal's tag is the task's tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
}

/// Longest task tag, in characters.
pub const TAG_CHARS: usize = 40;

/// Design §6.1: lowercase, trim, whitespace runs become one hyphen.
/// `None` when nothing is left.
pub fn normalize_tag(raw: &str) -> Option<String> {
    let t = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase();
    (!t.is_empty()).then_some(t)
}

/// What the user asked for (design §8). Controls task scope only; never a
/// routing gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Intent {
    QuickTest,
    FindExamples,
    Investigate,
    Implement,
}

impl Intent {
    pub const ALL: [Intent; 4] = [
        Intent::QuickTest,
        Intent::FindExamples,
        Intent::Investigate,
        Intent::Implement,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            Intent::QuickTest => "quick_test",
            Intent::FindExamples => "find_examples",
            Intent::Investigate => "investigate",
            Intent::Implement => "implement",
        }
    }
}

/// External impact a task may have (design §8). Absent means `none`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideEffect {
    None,
    RealSend,
    Purchase,
    Deploy,
}

impl SideEffect {
    pub const ALL: [SideEffect; 4] = [
        SideEffect::None,
        SideEffect::RealSend,
        SideEffect::Purchase,
        SideEffect::Deploy,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            SideEffect::None => "none",
            SideEffect::RealSend => "real_send",
            SideEffect::Purchase => "purchase",
            SideEffect::Deploy => "deploy",
        }
    }
}

/// How detailed the final report should be (design §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportLevel {
    Minimal,
    Evidence,
    Full,
}

impl ReportLevel {
    pub const ALL: [ReportLevel; 3] = [
        ReportLevel::Minimal,
        ReportLevel::Evidence,
        ReportLevel::Full,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            ReportLevel::Minimal => "minimal",
            ReportLevel::Evidence => "evidence",
            ReportLevel::Full => "full",
        }
    }
}

fn parse_enum<T: Copy>(raw: &str, all: &[T], name: impl Fn(T) -> &'static str) -> Option<T> {
    let raw = raw.trim().to_lowercase();
    all.iter().copied().find(|v| name(*v) == raw)
}

fn choices<T: Copy>(all: &[T], name: impl Fn(T) -> &'static str) -> String {
    all.iter()
        .map(|v| format!("`{}`", name(*v)))
        .collect::<Vec<_>>()
        .join(", ")
}

impl DispatchPlan {
    /// The side effects allowed; `none` when the brief named none.
    pub fn side_effects_or_none(&self) -> Vec<SideEffect> {
        if self.side_effects.is_empty() {
            vec![SideEffect::None]
        } else {
            self.side_effects.clone()
        }
    }

    /// Whether any scope field was given.
    pub fn has_scope(&self) -> bool {
        self.intent.is_some()
            || !self.side_effects.is_empty()
            || self.max_actions.is_some()
            || self.report.is_some()
    }

    /// The task's tag: the first goal's (design §6.1).
    pub fn tag(&self) -> Option<&str> {
        self.goals.first().and_then(|g| g.tag.as_deref())
    }
}

/// One step of a dispatch plan and the (1-based) goal it serves;
/// `goal` is optional and defaults to 1 (the agent's only goal).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlanStep {
    /// `do`: the action and its exact target; the only part compact views
    /// show. Older `plan.json` files hold it as `text`.
    #[serde(rename = "do", alias = "text")]
    pub action: String,
    /// Method and limits; empty only in a step loaded from an older file.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub how: String,
    /// The check and its expected result; empty as `how` is.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub verify: String,
    #[serde(default = "default_step_goal")]
    pub goal: usize,
}

/// A step with no `goal` field serves the agent's only goal.
fn default_step_goal() -> usize {
    1
}

/// The dispatch contract of one agent: exactly one goal with acceptance
/// criteria (archives written before that limit may hold
/// [`ARCHIVE_GOALS_MAX`] goals) and at most [`PLAN_MAX_STEPS`] acceptable
/// steps, each tied to a goal.
/// Stored as `plan.json` beside the brief and rendered into the brief body
/// (`## Goals`, `## Steps`), never into `timeline.jsonl` (the journal has no
/// free-text fields by design). The assessment, or in older plans the
/// declared difficulty and the step count, rates the task ([`DispatchPlan::difficulty`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DispatchPlan {
    pub v: u8,
    #[serde(default)]
    pub goals: Vec<DispatchGoal>,
    /// Steps in order.
    #[serde(default)]
    pub steps: Vec<PlanStep>,
    /// The answered questions and their result; absent in older files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assessment: Option<crate::agent::difficulty::Assessment>,
    /// `plan.difficulty` as declared: beside an assessment only ever a raise
    /// of its level, so when present it is the resulting difficulty.
    #[serde(
        default,
        rename = "difficulty",
        skip_serializing_if = "Option::is_none"
    )]
    pub declared_difficulty: Option<crate::agent::difficulty::Difficulty>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_calls: Option<EstimatedCalls>,
    /// Scope fields (design §8). They only bound the task; routing gates
    /// never read them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<Intent>,
    /// Empty means `none`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub side_effects: Vec<SideEffect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_actions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<ReportLevel>,
}

impl DispatchPlan {
    /// What rates this plan.
    pub fn rating(&self) -> crate::agent::difficulty::TaskRating {
        crate::agent::difficulty::TaskRating {
            steps: self.steps.len(),
            declared: self.declared_difficulty,
            assessment: self.assessment.clone(),
        }
    }

    /// The effective difficulty ([`TaskRating::effective`]).
    ///
    /// [`TaskRating::effective`]: crate::agent::difficulty::TaskRating::effective
    pub fn difficulty(&self) -> crate::agent::difficulty::Difficulty {
        self.rating().effective()
    }

    /// Each step's `do` line, in order.
    pub fn step_texts(&self) -> Vec<String> {
        self.steps.iter().map(|s| s.action.clone()).collect()
    }
}

/// Sidecar next to `brief.md`.
pub const PLAN_FILE: &str = "plan.json";

/// Bounds of a dispatch contract (the schema enforces the same).
/// New dispatches take exactly one goal; `plan.json` files written by
/// earlier versions may still hold up to [`ARCHIVE_GOALS_MAX`].
pub const GOALS_MAX: usize = 1;
pub const ARCHIVE_GOALS_MAX: usize = 2;
pub const PLAN_MAX_STEPS: usize = 12;
pub const STEP_DO_CHARS: usize = 200;
pub const STEP_HOW_CHARS: usize = 600;
pub const STEP_VERIFY_CHARS: usize = 300;
pub const GOAL_CHARS: usize = 300;
pub const ACCEPTANCE_CHARS: usize = 500;
const PLAN_VERSION: u8 = 2;

/// What every over-limit error tells the orchestrator to do instead.
pub const SPLIT_HINT: &str =
    "split the work into several tasks and dispatch them as a chain (one after another) or in parallel";

/// Collapse whitespace to single spaces.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Validate and build a dispatch contract from one dispatch item's `goals`
/// and `plan` (both required). Pure; `prefix` names the item for error
/// messages (`tasks[0]`; empty for single mode).
pub fn plan_from_value(item: &serde_json::Value, prefix: &str) -> Result<DispatchPlan, String> {
    use serde_json::Value;
    let key = |k: &str| {
        if prefix.is_empty() {
            k.to_string()
        } else {
            format!("{prefix}.{k}")
        }
    };
    let err = |k: &str, msg: String| -> Result<DispatchPlan, String> {
        Err(format!("`{}` {msg}", key(k)))
    };

    // ── goals ──
    let Some(goals_v) = item.get("goals").filter(|v| !v.is_null()) else {
        return err(
            "goals",
            format!("is required: exactly {GOALS_MAX} goal, each {{goal, acceptance}}"),
        );
    };
    let Value::Array(goals_arr) = goals_v else {
        return err(
            "goals",
            "must be an array of {goal, acceptance} objects".into(),
        );
    };
    if goals_arr.is_empty() || goals_arr.len() > GOALS_MAX {
        return err(
            "goals",
            format!(
                "lists {} goals; an agent takes exactly {GOALS_MAX} goal. To use more, {SPLIT_HINT}",
                goals_arr.len()
            ),
        );
    }
    let mut goals = Vec::with_capacity(goals_arr.len());
    for (i, g) in goals_arr.iter().enumerate() {
        let field = |name: &str, cap: usize| -> Result<String, String> {
            let k = key(&format!("goals[{i}].{name}"));
            let text = g
                .get(name)
                .and_then(Value::as_str)
                .map(one_line)
                .unwrap_or_default();
            if text.is_empty() {
                return Err(format!("`{k}` must be a non-empty string"));
            }
            if text.chars().count() > cap {
                return Err(format!(
                    "`{k}` is longer than {cap} characters; keep it to one short line"
                ));
            }
            Ok(text)
        };
        if !g.is_object() {
            return err(
                &format!("goals[{i}]"),
                "must be an object {goal, acceptance}".into(),
            );
        }
        let tag = match g.get("tag") {
            None | Some(Value::Null) => None,
            Some(Value::String(t)) => match normalize_tag(t) {
                Some(t) if t.chars().count() > TAG_CHARS => {
                    return err(
                        &format!("goals[{i}].tag"),
                        format!(
                            "is longer than {TAG_CHARS} characters; use a short tag like `coding`"
                        ),
                    )
                }
                t => t,
            },
            Some(_) => return err(&format!("goals[{i}].tag"), "must be a string".into()),
        };
        goals.push(DispatchGoal {
            goal: field("goal", GOAL_CHARS)?,
            acceptance: field("acceptance", ACCEPTANCE_CHARS)?,
            tag,
        });
    }

    // ── plan ──
    let Some(plan_v) = item.get("plan").filter(|v| !v.is_null()) else {
        return err(
            "plan",
            format!(
                "is required: {{steps: [{{do, how, verify}}, ...], assessment}} with 1-{PLAN_MAX_STEPS} steps"
            ),
        );
    };
    let Some(obj) = plan_v.as_object() else {
        return err("plan", "must be an object".into());
    };
    let Some(Value::Array(arr)) = obj.get("steps") else {
        return err(
            "plan.steps",
            "is required: an array of {do, how, verify} objects".into(),
        );
    };
    if arr.is_empty() {
        return err("plan.steps", "must list at least one step".into());
    }
    if arr.len() > PLAN_MAX_STEPS {
        return err(
            "plan.steps",
            format!(
                "lists {} steps; an agent takes at most {PLAN_MAX_STEPS}. {}",
                arr.len(),
                capitalize(SPLIT_HINT)
            ),
        );
    }
    let mut steps = Vec::with_capacity(arr.len());
    for (i, s) in arr.iter().enumerate() {
        let k = format!("plan.steps[{i}]");
        if !s.is_object() {
            return err(&k, "must be an object {do, how, verify}".into());
        }
        if s.get("text").is_some() {
            return err(
                &format!("{k}.text"),
                "is no longer accepted: give the step as `do` (action and target), `how` \
(method and limits) and `verify` (check and expected result)"
                    .into(),
            );
        }
        let part = |name: &str, cap: usize| -> Result<String, String> {
            let k = key(&format!("{k}.{name}"));
            let text = s
                .get(name)
                .and_then(Value::as_str)
                .map(one_line)
                .unwrap_or_default();
            if text.is_empty() {
                return Err(format!("`{k}` must be a non-empty string"));
            }
            if text.chars().count() > cap {
                return Err(format!(
                    "`{k}` is longer than {cap} characters; shorten it or split the step"
                ));
            }
            Ok(text)
        };
        let action = part("do", STEP_DO_CHARS)?;
        let how = part("how", STEP_HOW_CHARS)?;
        let verify = part("verify", STEP_VERIFY_CHARS)?;
        // `goal` is optional: a step without one serves the agent's
        // only goal.
        let goal = match s.get("goal") {
            None | Some(Value::Null) => 1,
            Some(v) => match v.as_u64() {
                Some(n) if n >= 1 && (n as usize) <= goals.len() => n as usize,
                _ => {
                    return err(
                        &format!("{k}.goal"),
                        format!(
                            "must be the number of the goal this step serves (1..={})",
                            goals.len()
                        ),
                    )
                }
            },
        };
        steps.push(PlanStep {
            action,
            how,
            verify,
            goal,
        });
    }
    let estimated_calls = match obj.get("estimated_calls") {
        None | Some(Value::Null) => None,
        Some(est) => {
            let Some(est_obj) = est.as_object() else {
                return err(
                    "plan.estimated_calls",
                    "must be an object with optional positive integer `min`/`max`".into(),
                );
            };
            let num = |k: &str| -> Result<Option<u64>, String> {
                match est_obj.get(k) {
                    None | Some(Value::Null) => Ok(None),
                    Some(n) => match n.as_u64() {
                        Some(n) if n >= 1 => Ok(Some(n)),
                        _ => Err(format!(
                            "`{}` must be a positive integer",
                            key(&format!("plan.estimated_calls.{k}"))
                        )),
                    },
                }
            };
            let min = num("min")?;
            let max = num("max")?;
            if min.is_none() && max.is_none() {
                return err(
                    "plan.estimated_calls",
                    "needs at least one of `min` or `max`".into(),
                );
            }
            if matches!((min, max), (Some(min), Some(max)) if min > max) {
                return err("plan.estimated_calls.min", "must not exceed `max`".into());
            }
            Some(EstimatedCalls { min, max })
        }
    };
    let assessment = assessment_from_value(obj.get("assessment"), steps.len(), &key)?;
    let declared_difficulty = match obj.get("difficulty") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let Some(d) = v
                .as_str()
                .and_then(crate::agent::difficulty::Difficulty::parse)
            else {
                return err(
                    "plan.difficulty",
                    "must be one of `easy`, `medium`, `hard`; omit it unless you raise the \
assessed level"
                        .into(),
                );
            };
            let assessed = &assessment.result;
            if d < assessed.difficulty {
                return err(
                    "plan.difficulty",
                    format!(
                        "is {}, below the assessed level {} (score {}). It can only raise that \
level; omit it",
                        d.as_str(),
                        assessed.difficulty.as_str(),
                        assessed.score
                    ),
                );
            }
            Some(d)
        }
    };
    let (intent, side_effects, max_actions, report) = scope_from_value(item, &key)?;
    Ok(DispatchPlan {
        v: PLAN_VERSION,
        goals,
        steps,
        assessment: Some(assessment),
        declared_difficulty,
        estimated_calls,
        intent,
        side_effects,
        max_actions,
        report,
    })
}

/// The required `plan.assessment`: every yes/no question answered with a
/// boolean, the number of files changed, and a one-line reason.
/// Scored here, once, with the active rubric.
fn assessment_from_value(
    v: Option<&serde_json::Value>,
    steps: usize,
    key: &dyn Fn(&str) -> String,
) -> Result<crate::agent::difficulty::Assessment, String> {
    use crate::agent::difficulty::{
        refresh_rubric, Answers, Assessment, FILES_CHANGED, REASON_CHARS,
    };
    use serde_json::Value;
    let rubric = refresh_rubric();
    let field = |name: &str| key(&format!("plan.assessment.{name}"));
    let Some(v) = v.filter(|v| !v.is_null()) else {
        let ids: Vec<&str> = rubric.questions.iter().map(|q| q.id.as_str()).collect();
        return Err(format!(
            "`{}` is required: true or false for each of {}; `{FILES_CHANGED}` (a number) and a \
one-line `reason`",
            key("plan.assessment"),
            ids.join(", ")
        ));
    };
    let Some(obj) = v.as_object() else {
        return Err(format!("`{}` must be an object", key("plan.assessment")));
    };
    let answer = |id: &str| obj.get(id).filter(|v| !v.is_null());
    let missing: Vec<String> = rubric
        .questions
        .iter()
        .map(|q| q.id.as_str())
        .filter(|id| answer(id).is_none())
        .chain(answer(FILES_CHANGED).is_none().then_some(FILES_CHANGED))
        .map(|id| format!("`{}`", field(id)))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "{} not answered: every question of `plan.assessment` is required",
            missing.join(", ")
        ));
    }
    let mut answers = std::collections::BTreeMap::new();
    for q in &rubric.questions {
        let Some(yes) = answer(&q.id).and_then(Value::as_bool) else {
            return Err(format!("`{}` must be true or false", field(&q.id)));
        };
        answers.insert(q.id.clone(), yes);
    }
    let Some(files_changed) = answer(FILES_CHANGED).and_then(Value::as_u64) else {
        return Err(format!(
            "`{}` must be a whole number, 0 or more",
            field(FILES_CHANGED)
        ));
    };
    if let Some(k) = obj
        .keys()
        .find(|k| *k != "reason" && *k != FILES_CHANGED && !answers.contains_key(*k))
    {
        return Err(format!("`{}` is not a question", field(k)));
    }
    let reason = obj
        .get("reason")
        .and_then(Value::as_str)
        .map(one_line)
        .unwrap_or_default();
    if reason.is_empty() {
        return Err(format!("`{}` must be a non-empty string", field("reason")));
    }
    if reason.chars().count() > REASON_CHARS {
        return Err(format!(
            "`{}` is longer than {REASON_CHARS} characters; keep it to one short line",
            field("reason")
        ));
    }
    let given = Answers {
        answers,
        files_changed,
    };
    Ok(Assessment::new(&rubric, given, reason, steps))
}

type Scope = (
    Option<Intent>,
    Vec<SideEffect>,
    Option<u64>,
    Option<ReportLevel>,
);

/// The optional scope fields of one dispatch item (design §8).
fn scope_from_value(
    item: &serde_json::Value,
    key: &dyn Fn(&str) -> String,
) -> Result<Scope, String> {
    use serde_json::Value;
    let present = |k: &str| item.get(k).filter(|v| !v.is_null());
    let intent = match present("intent") {
        None => None,
        Some(Value::String(s)) => {
            Some(parse_enum(s, &Intent::ALL, Intent::as_str).ok_or_else(|| {
                format!(
                    "`{}` must be one of {}",
                    key("intent"),
                    choices(&Intent::ALL, Intent::as_str)
                )
            })?)
        }
        Some(_) => return Err(format!("`{}` must be a string", key("intent"))),
    };
    let report = match present("report") {
        None => None,
        Some(Value::String(s)) => Some(
            parse_enum(s, &ReportLevel::ALL, ReportLevel::as_str).ok_or_else(|| {
                format!(
                    "`{}` must be one of {}",
                    key("report"),
                    choices(&ReportLevel::ALL, ReportLevel::as_str)
                )
            })?,
        ),
        Some(_) => return Err(format!("`{}` must be a string", key("report"))),
    };
    let max_actions = match present("max_actions") {
        None => None,
        Some(n) => match n.as_u64() {
            Some(n) => Some(n),
            None => {
                return Err(format!(
                    "`{}` must be a non-negative integer",
                    key("max_actions")
                ))
            }
        },
    };
    let side_effects = match present("side_effects") {
        None => Vec::new(),
        Some(v) => {
            let raw: Vec<&Value> = match v {
                Value::Array(a) => a.iter().collect(),
                one @ Value::String(_) => vec![one],
                _ => {
                    return Err(format!(
                        "`{}` must be an array of strings",
                        key("side_effects")
                    ))
                }
            };
            let mut out: Vec<SideEffect> = Vec::new();
            for r in raw {
                let e = r
                    .as_str()
                    .and_then(|s| parse_enum(s, &SideEffect::ALL, SideEffect::as_str))
                    .ok_or_else(|| {
                        format!(
                            "`{}` entries must be among {}",
                            key("side_effects"),
                            choices(&SideEffect::ALL, SideEffect::as_str)
                        )
                    })?;
                if !out.contains(&e) {
                    out.push(e);
                }
            }
            // `none` alongside a real effect is contradictory; the effect wins.
            if out.len() > 1 {
                out.retain(|e| *e != SideEffect::None);
            }
            // A lone `none` is the default; keep the plan free of it.
            if out == [SideEffect::None] {
                out.clear();
            }
            out
        }
    };
    Ok((intent, side_effects, max_actions, report))
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// Size cap of `plan.json`: every text field of the largest plan that still
/// loads at its worst-case JSON escape (six bytes per character), plus room
/// for keys and numbers.
pub(crate) const PLAN_FILE_CAP: usize = 6
    * (PLAN_MAX_STEPS * (STEP_DO_CHARS + STEP_HOW_CHARS + STEP_VERIFY_CHARS)
        + ARCHIVE_GOALS_MAX * (GOAL_CHARS + ACCEPTANCE_CHARS + TAG_CHARS)
        + crate::agent::difficulty::REASON_CHARS)
    + 4 * 1024;

/// Read `plan.json`; `None` when absent, oversized, or from another shape.
pub fn load_plan(dir: &Path) -> Option<DispatchPlan> {
    let bytes = read_head_bounded(&dir.join(PLAN_FILE), PLAN_FILE_CAP as u64 + 1)?;
    if bytes.len() > PLAN_FILE_CAP {
        return None;
    }
    let plan: DispatchPlan = serde_json::from_slice(&bytes).ok()?;
    (plan.v == PLAN_VERSION
        && (1..=ARCHIVE_GOALS_MAX).contains(&plan.goals.len())
        && (1..=PLAN_MAX_STEPS).contains(&plan.steps.len())
        && plan
            .steps
            .iter()
            .all(|s| (1..=plan.goals.len()).contains(&s.goal)))
    .then_some(plan)
}

/// Read at most `cap` bytes of a file; `None` when it cannot be read.
fn read_head_bounded(path: &Path, cap: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(cap).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// `2–5` / `3` / `(unknown)` — how an estimate renders everywhere.
pub fn estimated_calls_label(est: Option<EstimatedCalls>) -> String {
    match est.and_then(|e| e.range()) {
        Some((min, max)) if min == max => format!("{min}"),
        Some((min, max)) => format!("{min}–{max}"),
        None => "(unknown)".to_string(),
    }
}

/// The `## Goals` and `## Steps` sections of a brief body: each goal with
/// its acceptance, then the one step list (each step naming its goal) and
/// the estimate labelled as an estimate. Empty string when the plan has
/// no steps.
pub fn render_plan_section(plan: &DispatchPlan) -> String {
    if plan.steps.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n## Goals\n\n");
    for (i, g) in plan.goals.iter().enumerate() {
        out.push_str(&format!(
            "{}. {}\n   Acceptance: {}\n",
            i + 1,
            escape_body(&g.goal),
            escape_body(&g.acceptance)
        ));
        if let Some(tag) = &g.tag {
            out.push_str(&format!("   Tag: {}\n", escape_body(tag)));
        }
    }
    if plan.has_scope() {
        out.push_str("\n## Scope\n\n");
        if let Some(i) = plan.intent {
            out.push_str(&format!("- Intent: {}\n", i.as_str()));
        }
        let fx: Vec<&str> = plan
            .side_effects_or_none()
            .into_iter()
            .map(SideEffect::as_str)
            .collect();
        out.push_str(&format!("- Side effects allowed: {}\n", fx.join(", ")));
        if let Some(n) = plan.max_actions {
            out.push_str(&format!(
                "- Max actions: {n} (external actions; stop and report when reached, never retry automatically)\n"
            ));
        }
        if let Some(r) = plan.report {
            out.push_str(&format!("- Report: {}\n", r.as_str()));
        }
        if plan.intent == Some(Intent::QuickTest) {
            out.push_str(
                "- Quick test: do only the test itself, within the safety limits above, and \
report the necessary output. No extra database/log investigation, coverage statistics or full \
diagnosis unless the task asks for it; suggest those as a follow-up instead.\n",
            );
        }
    }
    out.push_str("\n## Steps\n\n");
    for (i, step) in plan.steps.iter().enumerate() {
        out.push_str(&format!(
            "{}. {} (goal {})\n",
            i + 1,
            escape_body(&step.action),
            step.goal
        ));
        for (label, part) in [("How", &step.how), ("Verify", &step.verify)] {
            if !part.is_empty() {
                out.push_str(&format!("   {label}: {}\n", escape_body(part)));
            }
        }
    }
    out.push_str(&format!(
        "\nEach step must end in a result you can check. Never skip verification to hit an \
estimate. Estimated model calls: {} — an estimate, not a measurement or a target.\n{WORKER_VERIFY_POLICY}\n",
        estimated_calls_label(plan.estimated_calls)
    ));
    out
}

/// Worker-side verification policy, in every planned brief and the pinned
/// context: repeated checks belong to the last step only.
pub(crate) const WORKER_VERIFY_POLICY: &str = "Run repeated verification (builds, tests, lint, \
diff --check, packaging) only in the last step; earlier steps only read, edit and run cheap checks (rg, reading the result, a type check). \
On a small task merge independent reads, make one edit, then check it once. \
If a command times out, do not rerun it unchanged; find out what blocks it first, starting with your own latest edit. \
Call `step_done` for each step within 30 minutes; if a step runs longer, first submit \
the facts you have confirmed so far.";

pub(crate) const STEPS_DIR: &str = "steps";

/// `num` is the 1-based step number; no user-supplied path components.
pub(crate) fn step_file(steps_dir: &Path, num: usize) -> std::path::PathBuf {
    steps_dir.join(format!("{num:02}.md"))
}

/// Bit i is set if plan step i+1 was submitted. Only probe the at most 12
/// exact filenames; never walk the directory or read the Markdown bodies.
pub(crate) fn submitted_steps(dir: &Path, total: usize) -> u16 {
    let steps = dir.join(STEPS_DIR);
    if total == 0 || !std::fs::symlink_metadata(&steps).is_ok_and(|m| m.is_dir()) {
        return 0;
    }
    (1..=total.min(PLAN_MAX_STEPS)).fold(0, |mask, n| {
        if std::fs::symlink_metadata(step_file(&steps, n)).is_ok_and(|m| m.is_file()) {
            mask | (1 << (n - 1))
        } else {
            mask
        }
    })
}

/// Read the canonical header for the panel/report, not the attachments.
/// Worst-case UTF-8 for the plan fields and first summary line fits here.
pub(crate) fn step_preview(dir: &Path, num: usize) -> Option<(String, String)> {
    let bytes = read_head_bounded(&step_file(&dir.join(STEPS_DIR), num), 16 * 1024)?;
    let text = String::from_utf8_lossy(&bytes);
    let (header, summary) = text.split_once("\n\n## Summary\n\n")?;
    let at = header.lines().last()?.strip_prefix("Completed: ")?;
    chrono::DateTime::parse_from_rfc3339(at).ok()?;
    Some((at.into(), summary.lines().next().unwrap_or_default().into()))
}

/// Shared wording for the report and terminal watchdog finding.
pub(crate) fn steps_unreported(done: u64, total: u64) -> String {
    format!("steps_unreported: {done}/{total} planned steps submitted")
}

/// Added to a worker task with a plan, and restored after compaction.
pub(crate) const STEP_DONE_INSTRUCTION: &str =
    "\n\n---\nAfter completing each planned step, immediately call \
`step_done` with its 1-based step number and a summary of the result. Do not save submissions \
until the end. Do not add or remove steps; record deviations in that step's summary. \
Only submit work that is actually complete.";

/// Header of the block [`pinned_context`] produces; compaction strips it
/// from a prior summary so it is never summarised (or duplicated).
pub const PINNED_HEADER: &str =
    "[Pinned dispatch context — reinstated from plan.json, not from the summary]";

/// What must stay in the model's context however history is compacted: the
/// dispatch goals, steps and the delivery instruction, rebuilt from
/// the brief's `plan.json`. `None` when there is no plan.
pub fn pinned_context(brief_path: &Path) -> Option<String> {
    let dir = brief_path.parent()?;
    let plan = load_plan(dir)?;
    let mut out = format!("{PINNED_HEADER}\n");
    out.push_str(&render_plan_section(&plan));
    out.push_str(STEP_DONE_INSTRUCTION);
    out.push('\n');
    Some(out)
}

/// Write `plan.json` (0600). Best-effort on the caller's error handling:
/// returns the io result so dispatch can log a debug note.
pub fn write_plan(dir: &Path, plan: &DispatchPlan) -> std::io::Result<()> {
    let body = serde_json::to_string(plan).map_err(std::io::Error::other)?;
    write_private_atomic(&dir.join(PLAN_FILE), &body)
}

/// Private atomic replace: a uniquely named 0600 temp file in the same
/// directory, fsync'd, then renamed over `path`. Readers see either the old
/// or the new content, never a torn or briefly world-readable file.
pub(crate) fn write_private_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    crate::migration::publish(path, text, true)
}

/// Neutralise lines that would be mistaken for structure on re-parse.
fn escape_body(text: &str) -> String {
    text.lines()
        .map(|l| {
            if l.trim() == AMENDMENTS_MARKER || l.starts_with(AMENDMENT_PREFIX) {
                format!("\\{l}")
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Front-matter metadata rendered ahead of a brief body (D-02).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BriefMeta {
    pub route: crate::worker_routing::RouteRecord,
    pub id: String,
    pub state: String,
    pub started: String,
    pub parent: String,
    /// Optional short label (the D-01 `description`) shown in listings.
    /// Rendered as a trailing `label:` front-matter line only when
    /// present and non-blank; briefs without one are byte-identical to
    /// before this field existed.
    pub label: Option<String>,
    /// The agent's name for people (see `agent::names`), rendered as a
    /// `name:` line when present.
    pub name: Option<String>,
    /// ISO-01: absolute path of the worktree the child runs in, when
    /// isolation is active. `None` for a normal (unisolated) dispatch.
    pub worktree: Option<String>,
    /// ISO-01: the branch created alongside `worktree`.
    pub branch: Option<String>,
    /// The dispatch's pinned work personality (todo-0.19.1 #7),
    /// rendered as a `personality:` front-matter line only when set.
    /// Briefs without one stay byte-identical to before.
    pub personality: Option<String>,
}

/// Collapse a front-matter value to a single line, trimmed, capped at 120
/// chars (T-02-03), and never empty (T-02-01: a newline in the input can
/// never forge a new key line or close the block).
fn fm_value(s: &str) -> String {
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return "(none)".to_string();
    }
    if collapsed.chars().count() > 120 {
        let truncated: String = collapsed.chars().take(120).collect();
        format!("{truncated}…")
    } else {
        collapsed
    }
}

/// Render a brief preceded by a hand-written front-matter block (D-02); no
/// YAML crate is used.
pub fn render_brief_with_meta(spec: &BriefSpec, meta: &BriefMeta) -> String {
    let role = fm_value(spec.role.as_deref().unwrap_or("(default)"));
    let model = fm_value(spec.model.as_deref().unwrap_or("(inherit)"));
    let tools = if spec.tools.is_empty() {
        "(all)".to_string()
    } else {
        fm_value(&spec.tools.join(", "))
    };
    let mut fm = format!(
        "---\nid: {}\nrole: {role}\nmodel: {model}\ntools: {tools}\nstate: {}\nstarted: {}\nparent: {}\n",
        fm_value(&meta.id),
        fm_value(&meta.state),
        fm_value(&meta.started),
        fm_value(&meta.parent),
    );
    if let Some(label) = meta.label.as_deref() {
        if !label.trim().is_empty() {
            fm.push_str(&format!("label: {}\n", fm_value(label)));
        }
    }
    if let Some(name) = meta.name.as_deref() {
        if !name.trim().is_empty() {
            fm.push_str(&format!("name: {}\n", fm_value(name)));
        }
    }
    if let Some(w) = meta.worktree.as_deref() {
        fm.push_str(&format!("worktree: {}\n", fm_value(w)));
    }
    if let Some(b) = meta.branch.as_deref() {
        fm.push_str(&format!("branch: {}\n", fm_value(b)));
    }
    if let Some(p) = meta.personality.as_deref() {
        if !p.trim().is_empty() {
            fm.push_str(&format!("personality: {}\n", fm_value(p)));
        }
    }
    for (key, value) in [
        ("account", &meta.route.account),
        ("route_source", &meta.route.source),
        ("route_reason", &meta.route.reason),
    ] {
        if let Some(value) = value {
            let value = if key == "route_reason" {
                value
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(200)
                    .collect()
            } else {
                fm_value(value)
            };
            fm.push_str(&format!("{key}: {value}\n"));
        }
    }
    fm.push_str(&format!("---\n\n{}", render_brief(spec)));
    fm
}

/// Persisted routing facts, separate from the brief itself and from editable
/// free-form model suggestions. The policy string is a fixed label.
#[derive(Default)]
pub(crate) struct RouteDiagnostics {
    pub policy: Option<&'static str>,
    pub eligible: Option<usize>,
    pub completion_ms: Option<u64>,
    pub completion_samples: Option<u64>,
    /// Smoothed success of the chosen worker (prior alone with no samples).
    pub success: Option<f64>,
    pub samples: Option<u32>,
    /// The best-scored other candidate.
    pub runner_up: Option<String>,
    /// Structured decision shared by tool metadata and the dispatch archive.
    pub route_meta: Option<serde_json::Value>,
    /// Routing stats could not be read after retries; priors were used.
    pub stats_unavailable: bool,
    /// The ranking still to be offered to idle rotation, taken once the
    /// dispatch is accepted.
    pub rotation: Option<crate::tool::agent::RotationPool>,
}

/// Initial scored dispatch decision. Fallbacks update the brief's active
/// route but leave this evidence attached to the decision that produced it.
pub(crate) const ROUTE_META_FILE: &str = "route.json";

impl RouteDiagnostics {
    pub(crate) fn insert(&self, text: &str) -> Option<String> {
        let mut text = text.to_string();
        for (key, value) in [
            ("route_policy", self.policy.map(str::to_owned)),
            ("route_eligible", self.eligible.map(|n| n.to_string())),
            (
                "route_completion_ms",
                self.completion_ms.map(|n| n.to_string()),
            ),
            (
                "route_completion_samples",
                self.completion_samples.map(|n| n.to_string()),
            ),
            ("route_success", self.success.map(|p| format!("{p:.2}"))),
            ("route_samples", self.samples.map(|n| n.to_string())),
            ("route_runner_up", self.runner_up.clone()),
            (
                "route_stats",
                self.stats_unavailable.then(|| "unavailable".to_owned()),
            ),
        ] {
            if let Some(value) = value {
                text = upsert_front_matter_field(&text, key, &value)?;
            }
        }
        Some(text)
    }
}

/// Private numeric sidecar scoped to the child process's current attempt.
/// The fallback archive moves it alongside that attempt's report/transcript.
pub(crate) const CACHE_SAMPLE_FILE: &str = "cache-sample.json";

pub(crate) fn valid_cache_sample(
    sample: crate::event::CacheSample,
) -> Option<crate::event::CacheSample> {
    (sample.input > 0 && sample.hits <= sample.input).then_some(sample)
}

/// Running cache total of the worker process, rewritten after every model
/// response that reported a sample. Numbers only; superseded by
/// [`CACHE_SAMPLE_FILE`] once the parent records the final value.
pub(crate) const CACHE_LIVE_FILE: &str = "cache-live.json";

/// Atomically replace `<dir>/cache-live.json` with `total`. Invalid or
/// absent totals write nothing.
pub(crate) fn write_live_cache(
    dir: &Path,
    total: Option<crate::event::CacheSample>,
) -> io::Result<()> {
    let Some(sample) = total.and_then(valid_cache_sample) else {
        return Ok(());
    };
    let body = serde_json::to_string(&sample).map_err(io::Error::other)?;
    crate::migration::publish(&dir.join(CACHE_LIVE_FILE), &body, true)
}

/// In a worker process (`NANOPI_WORKER_DIR` set), publish the process's
/// running cache total. Best effort: every error is ignored.
pub(crate) fn publish_live_cache(total: Option<crate::event::CacheSample>) {
    let Some(dir) = std::env::var_os(crate::agent::worker_events::DIR_ENV) else {
        return;
    };
    let _ = write_live_cache(Path::new(&dir), total);
}

/// The cache sample to show for a worker directory: the final
/// `cache-sample.json` when present, else the running `cache-live.json`.
pub(crate) fn read_cache_sample(dir: &Path) -> Option<crate::event::CacheSample> {
    let read = |file: &str| {
        let bytes = std::fs::read(dir.join(file)).ok()?;
        serde_json::from_slice::<crate::event::CacheSample>(&bytes)
            .ok()
            .and_then(valid_cache_sample)
    };
    read(CACHE_SAMPLE_FILE).or_else(|| read(CACHE_LIVE_FILE))
}

/// `cache 95%`: whole-percent hit rate; `cache 0%` when nothing hit.
pub(crate) fn cache_label(sample: Option<crate::event::CacheSample>) -> Option<String> {
    let s = sample.and_then(valid_cache_sample)?;
    Some(format!(
        "cache {}%",
        (s.hits as f64 / s.input as f64 * 100.0).round() as u64
    ))
}

/// Numeric, per-dispatch wall-clock timings. Absent phases were not measured;
/// zero means a phase ran for less than one millisecond.
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
pub(crate) struct LifecycleTimings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub premerge_verify_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postbatch_verify_ms: Option<u64>,
}

/// Separate sidecars let the dispatch, blocking merge, and batch each publish
/// without a read/modify/write race or rewriting the child's brief or report.
pub(crate) const WORKER_TIMINGS: &str = "worker-timings.json";
pub(crate) const WORKTREE_TIMINGS: &str = "worktree-timings.json";
pub(crate) const POSTBATCH_TIMING: &str = "postbatch-timing.json";

pub(crate) fn duration_ms(duration: std::time::Duration) -> u64 {
    duration.as_millis().min(u64::MAX as u128) as u64
}

impl LifecycleTimings {
    pub(crate) fn publish(&self, dir: &Path, name: &str) {
        let result = serde_json::to_string(self)
            .map_err(io::Error::from)
            .and_then(|body| crate::migration::publish(&dir.join(name), &body, true));
        if let Err(e) = result {
            crate::note!("nanopi: cannot record lifecycle timing ({name}): {e}");
        }
    }

    pub(crate) fn load(dir: &Path) -> Self {
        use io::Read as _;

        let read = |name| -> Option<Self> {
            const CAP: u64 = 256;
            let mut bytes = Vec::new();
            std::fs::File::open(dir.join(name))
                .ok()?
                .take(CAP + 1)
                .read_to_end(&mut bytes)
                .ok()?;
            if bytes.len() as u64 > CAP {
                return None;
            }
            serde_json::from_slice(&bytes).ok()
        };
        let worker = read(WORKER_TIMINGS).unwrap_or_default();
        let worktree = read(WORKTREE_TIMINGS).unwrap_or_default();
        Self {
            queue_ms: worker.queue_ms,
            execution_ms: worker.execution_ms,
            merge_ms: worktree.merge_ms,
            premerge_verify_ms: worktree.premerge_verify_ms,
            postbatch_verify_ms: read(POSTBATCH_TIMING).and_then(|t| t.postbatch_verify_ms),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.queue_ms.is_none()
            && self.execution_ms.is_none()
            && self.merge_ms.is_none()
            && self.premerge_verify_ms.is_none()
            && self.postbatch_verify_ms.is_none()
    }
}

/// Parse the leading `---` / `key: value` / `---` block only. Returns
/// empty if the content does not begin with one.
pub fn parse_front_matter(content: &str) -> Vec<(String, String)> {
    let mut lines = content.lines();
    match lines.next() {
        Some("---") => {}
        _ => return Vec::new(),
    }
    let mut out = Vec::new();
    for line in lines {
        if line == "---" {
            break;
        }
        if let Some((k, v)) = line.split_once(": ") {
            out.push((k.to_string(), v.to_string()));
        }
    }
    out
}

/// Convenience accessor over [`parse_front_matter`].
pub fn front_matter_get(content: &str, key: &str) -> Option<String> {
    parse_front_matter(content)
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

/// Rewrite a single `key: value` line inside the leading front-matter
/// block, leaving everything else byte-identical. `None` if there is no
/// block or no such key in it.
pub fn set_front_matter_field(content: &str, key: &str, value: &str) -> Option<String> {
    let mut iter = content.split_inclusive('\n');
    let first = iter.next()?;
    if first.trim_end_matches(['\n', '\r']) != "---" {
        return None;
    }
    let mut out = String::from(first);
    let mut found = false;
    let prefix = format!("{key}: ");
    loop {
        let line = iter.next()?;
        let bare = line.trim_end_matches(['\n', '\r']);
        if bare == "---" {
            out.push_str(line);
            break;
        }
        if !found && bare.starts_with(&prefix) {
            found = true;
            let ending = if line.ends_with("\r\n") {
                "\r\n"
            } else if line.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            out.push_str(&format!("{key}: {}{ending}", fm_value(value)));
        } else {
            out.push_str(line);
        }
    }
    if !found {
        return None;
    }
    out.extend(iter);
    Some(out)
}

/// Set a front-matter field, inserting it just before the closing `---`
/// when `key` isn't already present (unlike [`set_front_matter_field`],
/// which only updates an existing key). `None` if there is no leading
/// front-matter block at all. Used post-hoc for fields decided only
/// after the brief was first written (e.g. `worktree_outcome`, ISO-02).
pub fn upsert_front_matter_field(content: &str, key: &str, value: &str) -> Option<String> {
    if let Some(updated) = set_front_matter_field(content, key, value) {
        return Some(updated);
    }
    let mut lines = content.split_inclusive('\n');
    let first = lines.next()?;
    if first.trim_end_matches(['\n', '\r']) != "---" {
        return None;
    }
    let mut out = String::from(first);
    let mut inserted = false;
    for line in lines {
        if !inserted && line.trim_end_matches(['\n', '\r']) == "---" {
            out.push_str(&format!("{key}: {}\n", fm_value(value)));
            out.push_str(line);
            inserted = true;
        } else {
            out.push_str(line);
        }
    }
    Some(out)
}

/// Process-wide lock so an amendment append never races a front-matter
/// rewrite in the same process.
pub fn brief_write_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

pub fn render_brief(spec: &BriefSpec) -> String {
    let mut out = String::from("# Brief\n\n## Task\n\n");
    out.push_str(escape_body(spec.task.trim_end()).as_str());
    if let Some(plan) = &spec.plan {
        // Goals and steps follow the task: the brief's only step list.
        out.push('\n');
        out.push_str(render_plan_section(plan).trim_end());
    }
    out.push_str("\n\n## Role\n\n");
    // WR-02: every interpolated field is escaped, not just the task —
    // a role (agent system prompt) must not be able to inject amendments.
    out.push_str(&escape_body(spec.role.as_deref().unwrap_or("(default)")));
    out.push_str("\n\n## Tools\n\n");
    if spec.tools.is_empty() {
        out.push_str("(all)\n");
    } else {
        for t in &spec.tools {
            out.push_str(&format!("- {}\n", escape_body(t)));
        }
    }
    out.push_str("\n## Model\n\n");
    out.push_str(&escape_body(spec.model.as_deref().unwrap_or("(inherit)")));
    out.push_str("\n\n");
    out.push_str(AMENDMENTS_MARKER);
    out.push('\n');
    out
}

/// Append `## Amendment n` with a single `write_all` on an append handle
/// (atomic w.r.t. concurrent readers for typical sizes). New files are
/// created with mode 0o600.
pub fn append_amendment(path: &Path, n: u32, text: &str) -> io::Result<()> {
    let _guard = brief_write_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    append_amendment_locked(path, n, text)
}

/// Append the next amendment, numbering it from the file's current content.
/// Reading, numbering and appending all happen under [`brief_write_lock`],
/// so two concurrent appenders never pick the same number. Returns the
/// number used.
pub fn append_next_amendment(path: &Path, text: &str) -> io::Result<u32> {
    let _guard = brief_write_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let n = match std::fs::read_to_string(path) {
        Ok(content) => next_amendment_number(&content),
        Err(e) if e.kind() == io::ErrorKind::NotFound => 1,
        Err(e) => return Err(e),
    };
    append_amendment_locked(path, n, text)?;
    Ok(n)
}

/// Rewrite front-matter fields of `dir/brief.md` under
/// [`brief_write_lock`]: read, upsert each field, then a private atomic
/// write. A missing brief is `NotFound`; a brief without front matter is
/// `InvalidData`.
pub fn update_front_matter(dir: &Path, fields: &[(&str, &str)]) -> io::Result<()> {
    update_front_matter_with(dir, |_| {
        Ok(fields
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect())
    })
}

/// [`update_front_matter`] whose fields are decided from the current brief
/// content while the lock is held. An empty list leaves the file untouched.
pub fn update_front_matter_with<F>(dir: &Path, fields: F) -> io::Result<()>
where
    F: FnOnce(&str) -> io::Result<Vec<(String, String)>>,
{
    let _guard = brief_write_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = dir.join("brief.md");
    let content = std::fs::read_to_string(&path)?;
    let fields = fields(&content)?;
    if fields.is_empty() {
        return Ok(());
    }
    let mut text = content;
    for (key, value) in &fields {
        text = upsert_front_matter_field(&text, key, value).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid brief front-matter")
        })?;
    }
    write_private_atomic(&path, &text)
}

fn append_amendment_locked(path: &Path, n: u32, text: &str) -> io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    let time = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let chunk = format!(
        "\n{AMENDMENT_PREFIX}{n} ({time})\n\n{}\n",
        escape_body(text.trim_end())
    );
    f.write_all(chunk.as_bytes())
}

/// Parse amendments, treating the content as complete.
pub fn parse_amendments(content: &str) -> Vec<(u32, String)> {
    parse_amendments_with(content, true)
}

/// Parse amendments. With `stable = false` the content may be a torn
/// read of an in-progress append, so a final section lacking its
/// terminating newline is dropped.
pub fn parse_amendments_with(content: &str, stable: bool) -> Vec<(u32, String)> {
    // The marker only counts as a whole line (WR-02): an inline mention
    // or an escaped copy inside an interpolated field is ignored.
    let mut offset = 0;
    let mut tail = None;
    for line in content.split_inclusive('\n') {
        if line.trim() == AMENDMENTS_MARKER {
            tail = Some(&content[offset + line.len()..]);
            break;
        }
        offset += line.len();
    }
    let Some(tail) = tail else {
        return Vec::new();
    };
    let mut out: Vec<(u32, String, bool)> = Vec::new();
    let mut current: Option<(u32, Vec<&str>)> = None;
    for line in tail.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\n', '\r']);
        if let Some(num) = bare.strip_prefix(AMENDMENT_PREFIX) {
            // Accept either the bare legacy form (`N`) or the timestamped
            // form (`N (<time>)`); anything else is not a heading.
            let num_part = match num.find(" (") {
                Some(idx) if num.ends_with(')') => &num[..idx],
                _ => num,
            };
            if let Ok(n) = num_part.trim().parse::<u32>() {
                if let Some((cn, lines)) = current.take() {
                    out.push((cn, join_body(&lines), true));
                }
                current = Some((n, Vec::new()));
                continue;
            }
        }
        if let Some((_, lines)) = current.as_mut() {
            lines.push(line);
        }
    }
    if let Some((cn, lines)) = current {
        let terminated = tail.ends_with('\n');
        out.push((cn, join_body(&lines), terminated));
    }
    out.into_iter()
        .filter(|(_, _, complete)| stable || *complete)
        .map(|(n, t, _)| (n, t))
        .collect()
}

fn join_body(lines: &[&str]) -> String {
    let joined: String = lines.concat();
    joined
        .trim()
        .lines()
        .map(|l| {
            l.strip_prefix('\\')
                .filter(|r| r.starts_with(AMENDMENT_PREFIX) || r.trim() == AMENDMENTS_MARKER)
                .unwrap_or(l)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Highest amendment number + 1 (1 when none).
pub fn next_amendment_number(content: &str) -> u32 {
    parse_amendments(content)
        .iter()
        .map(|(n, _)| *n)
        .max()
        .map_or(1, |n| n.saturating_add(1))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChecklistItem {
    pub label: String,
    pub done: bool,
    pub note: String,
}

/// Front-matter metadata rendered ahead of a report body (D-03).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReportMeta {
    pub id: String,
    pub state: String,
    pub ended: String,
    pub turns: Option<u32>,
    pub tokens: Option<u64>,
    /// Which limit stopped the agent (`max_turns` | `token_budget`) when
    /// `state` is `limit_reached`; rendered as a `limit:` line.
    pub limit: Option<String>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
}

fn render_bullets(items: &[String]) -> String {
    if items.is_empty() {
        "(none)\n".to_string()
    } else {
        items
            .iter()
            .map(|i| format!("- {}\n", escape_body(i)))
            .collect()
    }
}

pub fn render_report(
    dir: &Path,
    meta: &ReportMeta,
    summary: &str,
    files_changed: &[String],
    open_issues: &[String],
    items: &[ChecklistItem],
) -> String {
    let turns = meta
        .turns
        .map(|t| t.to_string())
        .unwrap_or_else(|| "(unknown)".to_string());
    let tokens = meta
        .tokens
        .map(|t| t.to_string())
        .unwrap_or_else(|| "(unknown)".to_string());
    let mut fm = format!(
        "---\nid: {}\nstate: {}\nended: {}\nturns: {}\ntokens: {}\n",
        fm_value(&meta.id),
        fm_value(&meta.state),
        fm_value(&meta.ended),
        fm_value(&turns),
        fm_value(&tokens),
    );
    if let Some(l) = &meta.limit {
        fm.push_str(&format!("limit: {}\n", fm_value(l)));
    }
    if let Some(w) = &meta.worktree {
        fm.push_str(&format!("worktree: {}\n", fm_value(w)));
    }
    if let Some(b) = &meta.branch {
        fm.push_str(&format!("branch: {}\n", fm_value(b)));
    }
    fm.push_str("---\n\n");

    let mut out = format!("{fm}# Report\n\n");
    if let Some(plan) = load_plan(dir) {
        let total = plan.steps.len();
        let submitted = submitted_steps(dir, total);
        let done = submitted.count_ones() as u64;
        out.push_str(&format!(
            "State: {} · Completed {done}/{total}.\n\n",
            meta.state
        ));
        if done < total as u64 {
            out.push_str(&steps_unreported(done, total as u64));
            out.push_str("\n\n");
        }
        for (i, goal) in plan.goals.iter().enumerate() {
            out.push_str(&format!(
                "## Goal {}: {}\n\nAcceptance: {}\n\n",
                i + 1,
                escape_body(&goal.goal),
                escape_body(&goal.acceptance)
            ));
            for (j, step) in plan
                .steps
                .iter()
                .enumerate()
                .filter(|(_, step)| step.goal == i + 1)
            {
                let num = j + 1;
                let step_text = escape_body(&step.action);
                if submitted & (1 << j) == 0 {
                    out.push_str(&format!("- Step {num}: {step_text} — incomplete\n"));
                } else {
                    out.push_str(&format!(
                        "- Step {num}: {step_text} — [submitted](steps/{num:02}.md)\n"
                    ));
                    if let Some((at, first_line)) = step_preview(dir, num) {
                        let mut preview = first_line.chars().take(120).collect::<String>();
                        if preview.len() < first_line.len() {
                            preview.push('…');
                        }
                        out.push_str(&format!(
                            "  - Completed: {at} · {}\n",
                            escape_body(&preview)
                        ));
                    }
                }
            }
            out.push('\n');
        }
    }
    out.push_str(&format!(
        "## Files changed\n\n{}\n## Open issues\n\n{}\n## Checklist\n\n",
        render_bullets(files_changed),
        render_bullets(open_issues),
    ));
    for it in items {
        let mark = if it.done { "x" } else { " " };
        if it.note.is_empty() {
            out.push_str(&format!("- [{mark}] {}\n", it.label));
        } else {
            out.push_str(&format!("- [{mark}] {} — {}\n", it.label, it.note));
        }
    }
    out.push_str(&format!(
        "\n## Summary\n\n{}\n",
        escape_body(summary.trim_end())
    ));
    out
}

#[cfg(test)]
mod tests;
