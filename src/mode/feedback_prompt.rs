//! TUI half of task feedback (`crate::feedback`): the queue of finished
//! agents waiting to be rated, `/feedback` argument parsing, and the
//! questions shown in the `ask_user` overlay.
//!
//! Timing: an agent is queued when its finish notice reaches the
//! orchestrator (as the turn that summarizes its report starts). The
//! question opens only once that turn has completed and the TUI is idle,
//! one agent at a time. Esc records no verdict; the agent falls through
//! to the automatic reviewer instead.

use std::collections::VecDeque;
use std::path::PathBuf;

use crate::feedback::{self, AgentFacts, FeedbackSettings, Lang, Mode, Verdict};
use crate::tool::ask_user::{Answer, AskOption, AskUserReply, Question};

/// Option id of the free-text rationale question's "skip" answer.
const SKIP: &str = "skip";

/// What a finished question is about.
#[derive(Debug, Clone)]
pub(crate) enum Purpose {
    /// First rating of a finished agent.
    Rate(AgentFacts),
    /// `/feedback revise <ref>` of an existing rating.
    Revise { reference: String },
}

/// An open question: the overlay reply arrives on `rx`.
pub(crate) struct Pending {
    pub purpose: Purpose,
    pub lang: Lang,
    pub rx: tokio::sync::oneshot::Receiver<AskUserReply>,
}

#[derive(Default)]
pub(crate) struct FeedbackState {
    /// Finished agents seen in reports; promoted to `ready` when the
    /// orchestrator turn that received them completes.
    pub awaiting_turn: Vec<PathBuf>,
    /// Ready to ask, oldest first.
    pub ready: VecDeque<PathBuf>,
    /// The question currently in the overlay.
    pub open: Option<Pending>,
    /// Archive dirs already handled this session (asked, queued for review).
    pub seen: std::collections::HashSet<PathBuf>,
    /// Language of the user's latest typed prompt.
    pub lang: Option<Lang>,
}

/// `/feedback …`
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FeedbackCmd {
    Status,
    Mode(Option<Mode>),
    Recent(usize),
    Revise(String),
    Usage(String),
}

pub(crate) const USAGE: &str = "usage: /feedback [mode [ask|auto|off] | recent [n] | revise <id|agent-id>]";

pub(crate) fn parse_args(arg: &str) -> FeedbackCmd {
    let words: Vec<&str> = arg.split_whitespace().collect();
    match words.as_slice() {
        [] => FeedbackCmd::Status,
        ["mode"] => FeedbackCmd::Mode(None),
        ["mode", m] => match Mode::parse(m) {
            Some(m) => FeedbackCmd::Mode(Some(m)),
            None => FeedbackCmd::Usage(format!("unknown mode `{m}` — {USAGE}")),
        },
        ["recent"] => FeedbackCmd::Recent(10),
        ["recent", n] => match n.parse::<usize>() {
            Ok(n) if n > 0 => FeedbackCmd::Recent(n.min(500)),
            _ => FeedbackCmd::Usage(format!("`{n}` is not a positive number — {USAGE}")),
        },
        ["revise", r] => FeedbackCmd::Revise((*r).to_string()),
        _ => FeedbackCmd::Usage(USAGE.into()),
    }
}

/// Agent ids (`a3`) named by `[agent aN finished: …]` headers in a turn's
/// prompt text.
pub(crate) fn finished_ids(text: &str, header: impl Fn(&str) -> Option<(&str, &str)>) -> Vec<String> {
    text.lines()
        .filter_map(|l| header(l).map(|(id, _)| id.to_string()))
        .collect()
}

fn verdict_question(text: String, lang: Lang) -> Question {
    Question {
        id: "verdict".into(),
        title: feedback::question_title(lang).into(),
        question: crate::tool::ask_user::sanitize_text(&text, false),
        multi_select: false,
        options: feedback::question_options(lang)
            .into_iter()
            .map(|(id, label)| AskOption { id, label, description: None, preview: None })
            .collect(),
        recommended: Vec::new(),
        allow_other: false,
    }
}

fn rationale_question(lang: Lang) -> Question {
    let (title, q, skip, other) = match lang {
        Lang::Zh => ("理由", "可选：补充一句理由（选“其他”输入）", "跳过", true),
        Lang::En => ("Reason", "Optional: add a short reason (choose Other to type it)", "Skip", true),
    };
    Question {
        id: "rationale".into(),
        title: title.into(),
        question: q.into(),
        multi_select: false,
        options: vec![AskOption { id: SKIP.into(), label: skip.into(), description: None, preview: None }],
        recommended: vec![SKIP.into()],
        allow_other: other,
    }
}

/// The rating question for a finished agent. Built from the task only.
pub(crate) fn rate_questions(facts: &AgentFacts, lang: Lang) -> Vec<Question> {
    vec![verdict_question(feedback::question_text(facts, lang), lang)]
}

/// `/feedback revise`: the same picker plus an optional rationale.
pub(crate) fn revise_questions(task: &str, lang: Lang) -> Vec<Question> {
    let text = match lang {
        Lang::Zh => format!("修改评价：「{task}」· 你对这个任务的完成情况满意吗？"),
        Lang::En => format!("Revise rating: \"{task}\" · Are you satisfied with how this task was done?"),
    };
    vec![verdict_question(text, lang), rationale_question(lang)]
}

/// `(verdict, rationale)` from a submitted overlay; `None` on cancel.
pub(crate) fn read_reply(reply: &AskUserReply) -> Option<(Verdict, Option<String>)> {
    let AskUserReply::Answered(answers) = reply else { return None };
    let verdict = answers.get("verdict")?.selected.first().and_then(|v| Verdict::parse(v))?;
    let rationale = answers
        .get("rationale")
        .and_then(|a: &Answer| a.other.clone())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Some((verdict, rationale))
}

/// Whether a finished agent goes to the user (`true`) or straight to the
/// reviewer (`false`); `None` = skip entirely.
pub(crate) fn route(cfg: &FeedbackSettings, facts: &AgentFacts, interactive: bool) -> Option<bool> {
    if !cfg.eligible(facts) {
        return None;
    }
    Some(interactive && cfg.mode() == Mode::Ask)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn slash_args() {
        assert_eq!(parse_args(""), FeedbackCmd::Status);
        assert_eq!(parse_args("mode"), FeedbackCmd::Mode(None));
        assert_eq!(parse_args("mode auto"), FeedbackCmd::Mode(Some(Mode::Auto)));
        assert_eq!(parse_args("mode OFF"), FeedbackCmd::Mode(Some(Mode::Off)));
        assert!(matches!(parse_args("mode maybe"), FeedbackCmd::Usage(_)));
        assert_eq!(parse_args("recent"), FeedbackCmd::Recent(10));
        assert_eq!(parse_args("recent 3"), FeedbackCmd::Recent(3));
        assert!(matches!(parse_args("recent 0"), FeedbackCmd::Usage(_)));
        assert_eq!(parse_args("revise a4"), FeedbackCmd::Revise("a4".into()));
        assert_eq!(parse_args("revise 12"), FeedbackCmd::Revise("12".into()));
        assert!(matches!(parse_args("revise"), FeedbackCmd::Usage(_)));
        assert!(matches!(parse_args("bogus"), FeedbackCmd::Usage(_)));
    }

    #[test]
    fn questions_and_replies() {
        let f = AgentFacts {
            agent_id: "a1".into(),
            task_description: "tidy the parser".into(),
            model: Some("hidden-model".into()),
            account: Some("hidden-acct".into()),
            duration_secs: Some(300),
            ..Default::default()
        };
        for lang in [Lang::Zh, Lang::En] {
            let qs = rate_questions(&f, lang);
            assert_eq!(qs.len(), 1);
            assert_eq!(qs[0].options.len(), 4);
            let all = format!("{qs:?}");
            assert!(!all.contains("hidden-model") && !all.contains("hidden-acct"));
        }
        let mut a = BTreeMap::new();
        a.insert("verdict".to_string(), Answer { selected: vec!["not_solved".into()], other: None });
        a.insert("rationale".to_string(), Answer { selected: vec![], other: Some("  flaky ".into()) });
        assert_eq!(read_reply(&AskUserReply::Answered(a)), Some((Verdict::NotSolved, Some("flaky".into()))));
        assert_eq!(read_reply(&AskUserReply::Cancelled), None);
    }

    #[test]
    fn routing_respects_mode_and_min_duration() {
        let f = AgentFacts { duration_secs: Some(200), ..Default::default() };
        let mut cfg = FeedbackSettings::default();
        assert_eq!(route(&cfg, &f, true), Some(true));
        assert_eq!(route(&cfg, &f, false), Some(false), "non-interactive → reviewer");
        assert_eq!(route(&cfg, &AgentFacts { duration_secs: Some(30), ..f.clone() }, true), None);
        cfg.mode = Some(Mode::Auto);
        assert_eq!(route(&cfg, &f, true), Some(false));
        cfg.mode = Some(Mode::Off);
        assert_eq!(route(&cfg, &f, true), None);
    }

    #[test]
    fn revise_questions_carry_rationale_and_no_routing() {
        for lang in [Lang::Zh, Lang::En] {
            let qs = revise_questions("tidy the parser", lang);
            assert_eq!(qs.len(), 2);
            assert_eq!(qs[1].id, "rationale");
            assert!(qs[1].allow_other);
            assert!(qs[0].question.contains("tidy the parser"));
        }
        // Skipping the rationale keeps the verdict, with no rationale.
        let mut a = BTreeMap::new();
        a.insert("verdict".to_string(), Answer { selected: vec!["solved".into()], other: None });
        a.insert("rationale".to_string(), Answer { selected: vec![SKIP.into()], other: None });
        let got = read_reply(&AskUserReply::Answered(a));
        assert!(matches!(got, Some((_, None))));
    }

    #[test]
    fn finish_headers() {
        fn parse(l: &str) -> Option<(&str, &str)> {
            let (h, _) = l.strip_prefix("[agent ")?.split_once(']')?;
            h.split_once(" finished: ")
        }
        let ids = finished_ids("[agent a1 finished: done] ok\n\n[agent a12 finished: failed] x\nnoise", parse);
        assert_eq!(ids, vec!["a1", "a12"]);
    }
}
