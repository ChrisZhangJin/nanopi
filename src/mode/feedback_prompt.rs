//! `/feedback` argument parsing (`crate::feedback`).
//!
//! Ratings come from the orchestrator's `review_agent` tool; the slash
//! command only lists them and lets the user correct one:
//! `/feedback revise <id|agent-id> <verdict> [rationale]` stores a
//! revision with rater `user`.

use crate::feedback::Verdict;

/// `/feedback …`
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FeedbackCmd {
    Status,
    Recent(usize),
    /// `revise <ref>` without a verdict: show the rating and how to revise it.
    Show(String),
    Revise { reference: String, verdict: Verdict, rationale: Option<String> },
    Usage(String),
}

pub(crate) const USAGE: &str =
    "usage: /feedback [recent [n] | revise <id|agent-id> <solved|solved_with_regressions|not_solved|unsure> [rationale]]";

pub(crate) fn parse_args(arg: &str) -> FeedbackCmd {
    let words: Vec<&str> = arg.split_whitespace().collect();
    match words.as_slice() {
        [] => FeedbackCmd::Status,
        ["recent"] => FeedbackCmd::Recent(10),
        ["recent", n] => match n.parse::<usize>() {
            Ok(n) if n > 0 => FeedbackCmd::Recent(n.min(500)),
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
        assert_eq!(parse_args("recent"), FeedbackCmd::Recent(10));
        assert_eq!(parse_args("recent 3"), FeedbackCmd::Recent(3));
        assert_eq!(parse_args("recent 9999"), FeedbackCmd::Recent(500));
        assert!(matches!(parse_args("recent 0"), FeedbackCmd::Usage(_)));
        assert!(matches!(parse_args("recent x"), FeedbackCmd::Usage(_)));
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
        assert!(!USAGE.contains("mode"));
    }
}
