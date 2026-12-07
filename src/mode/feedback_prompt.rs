//! `/feedback` argument parsing (`crate::feedback`).
//!
//! Ratings come from the orchestrator's `review_agent` tool; the slash
//! command only lists them and lets the user correct one:
//! `/feedback revise <id|agent-id> <verdict> [rationale]` stores a
//! revision with rater `user`. `/feedback models` summarises ratings per
//! model (the ratings evaluate models, not agent ids, which are reused).
//! `/feedback on|off` flips the recording switch (`crate::feedback::enabled`);
//! `/feedback` alone shows its status.

use crate::feedback::Verdict;

/// `/feedback …`
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FeedbackCmd {
    Status,
    /// `on` / `off`: persist `[feedback] enabled`.
    Switch(bool),
    Recent(usize),
    /// `models [n | --since YYYY-MM-DD]`: per-model summary over the last
    /// `n` ratings, or those created since a date; all ratings by default.
    Models(ModelsScope),
    /// `revise <ref>` without a verdict: show the rating and how to revise it.
    Show(String),
    Revise { reference: String, verdict: Verdict, rationale: Option<String> },
    Usage(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModelsScope {
    All,
    Last(usize),
    Since(String),
}

pub(crate) const USAGE: &str =
    "usage: /feedback [on | off | recent [n] | models [n | --since YYYY-MM-DD] | revise <id|agent-id> <solved|solved_with_regressions|not_solved|unsure> [rationale]]";

fn valid_date(d: &str) -> bool {
    chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok() && d.len() == 10
}

pub(crate) fn parse_args(arg: &str) -> FeedbackCmd {
    let words: Vec<&str> = arg.split_whitespace().collect();
    match words.as_slice() {
        [] | ["status"] => FeedbackCmd::Status,
        ["on"] => FeedbackCmd::Switch(true),
        ["off"] => FeedbackCmd::Switch(false),
        ["recent"] => FeedbackCmd::Recent(10),
        ["recent", n] => match n.parse::<usize>() {
            Ok(n) if n > 0 => FeedbackCmd::Recent(n.min(500)),
            _ => FeedbackCmd::Usage(format!("`{n}` is not a positive number — {USAGE}")),
        },
        ["models"] => FeedbackCmd::Models(ModelsScope::All),
        ["models", "--since", d] => match valid_date(d) {
            true => FeedbackCmd::Models(ModelsScope::Since((*d).to_string())),
            false => FeedbackCmd::Usage(format!("`{d}` is not a YYYY-MM-DD date — {USAGE}")),
        },
        ["models", n] => match n.parse::<usize>() {
            Ok(n) if n > 0 => FeedbackCmd::Models(ModelsScope::Last(n)),
            _ => FeedbackCmd::Usage(format!("`{n}` is not a positive number — {USAGE}")),
        },
        ["revise", r] => FeedbackCmd::Show((*r).to_string()),
        ["revise", r, v, rest @ ..] => match Verdict::parse(v) {
            Some(verdict) => {
                let rationale = (!rest.is_empty()).then(|| rest.join(" "));
                FeedbackCmd::Revise { reference: (*r).to_string(), verdict, rationale }
            }
            None => FeedbackCmd::Usage(format!("unknown verdict `{v}` — {USAGE}")),
        },
        _ => FeedbackCmd::Usage(USAGE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_args() {
        assert_eq!(parse_args(""), FeedbackCmd::Status);
        assert_eq!(parse_args("status"), FeedbackCmd::Status);
        assert_eq!(parse_args("on"), FeedbackCmd::Switch(true));
        assert_eq!(parse_args(" off "), FeedbackCmd::Switch(false));
        assert!(matches!(parse_args("off now"), FeedbackCmd::Usage(_)));
        assert!(USAGE.contains("on | off"));
        assert_eq!(parse_args("recent"), FeedbackCmd::Recent(10));
        assert_eq!(parse_args("recent 3"), FeedbackCmd::Recent(3));
        assert_eq!(parse_args("recent 9999"), FeedbackCmd::Recent(500));
        assert!(matches!(parse_args("recent 0"), FeedbackCmd::Usage(_)));
        assert!(matches!(parse_args("recent x"), FeedbackCmd::Usage(_)));
        assert_eq!(parse_args("models"), FeedbackCmd::Models(ModelsScope::All));
        assert_eq!(parse_args("models 20"), FeedbackCmd::Models(ModelsScope::Last(20)));
        assert_eq!(parse_args("models --since 2026-12-01"), FeedbackCmd::Models(ModelsScope::Since("2026-12-01".into())));
        assert!(matches!(parse_args("models 0"), FeedbackCmd::Usage(_)));
        assert!(matches!(parse_args("models x"), FeedbackCmd::Usage(_)));
        assert!(matches!(parse_args("models --since"), FeedbackCmd::Usage(_)));
        assert!(matches!(parse_args("models --since 2026-13-40"), FeedbackCmd::Usage(m) if m.contains("YYYY-MM-DD")));
        assert!(matches!(parse_args("models --since 2026-1-1"), FeedbackCmd::Usage(_)));
        assert!(matches!(parse_args("models 3 4"), FeedbackCmd::Usage(_)));
        assert!(USAGE.contains("models [n | --since YYYY-MM-DD]"));
        assert_eq!(parse_args("revise a4"), FeedbackCmd::Show("a4".into()));
        assert_eq!(
            parse_args("revise 12 not_solved"),
            FeedbackCmd::Revise { reference: "12".into(), verdict: Verdict::NotSolved, rationale: None }
        );
        assert_eq!(
            parse_args("revise a4 solved_with_regressions  broke the  parser"),
            FeedbackCmd::Revise {
                reference: "a4".into(),
                verdict: Verdict::SolvedWithRegressions,
                rationale: Some("broke the parser".into())
            }
        );
        assert!(matches!(parse_args("revise a4 great"), FeedbackCmd::Usage(m) if m.contains("unknown verdict")));
        assert!(matches!(parse_args("revise"), FeedbackCmd::Usage(_)));
        assert!(matches!(parse_args("bogus"), FeedbackCmd::Usage(_)));
        // The retired `mode` subcommand is just a usage error now.
        assert!(matches!(parse_args("mode ask"), FeedbackCmd::Usage(_)));
        assert!(!USAGE.contains("mode ") && !USAGE.contains("| mode "));
    }
}
