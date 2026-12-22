//! Session work personality (todo-0.19.1 #7).
//!
//! Two modes the user can set per session with `/personality`:
//!
//! - [`Personality::Efficient`]: record results and blockers along the
//!   way, merge checks, and run them together at the end.
//! - [`Personality::Cautious`]: verifiable evidence at risk boundaries;
//!   verify scope and backups before writes and deletes — a backup is
//!   not authorization.
//!
//! Unset (`None` everywhere) is the default and keeps the previous
//! behavior byte-for-byte: no system-prompt section, no brief strategy
//! paragraph, no footer field. The mode is prompt-level strategy only —
//! it never changes `WorkPreference`, tool permissions, or confirmation
//! rules.
//!
//! One mode per dispatch: the value is read from the launch spec when a
//! dispatch is prepared and written into that agent's brief (front
//! matter plus a strategy paragraph). A later `/personality` switch
//! affects only future dispatches; a running agent keeps the mode its
//! brief pinned.

/// The session's work personality. `parse` accepts the canonical lower
/// case names and their three-letter footer forms, so a session file
/// written by any version replays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Personality {
    Efficient,
    Cautious,
}

impl Personality {
    /// Parse the serialized form (`as_str`, or the short footer form).
    /// Anything else — including an empty string — is `None`, which the
    /// session replay treats as "unset".
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "efficient" | "eff" => Some(Self::Efficient),
            "cautious" | "cau" => Some(Self::Cautious),
            _ => None,
        }
    }

    /// Canonical serialized form (session entries, brief front matter).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Efficient => "efficient",
            Self::Cautious => "cautious",
        }
    }

    /// Human label (command output, wide footer).
    pub fn label(self) -> &'static str {
        match self {
            Self::Efficient => "Efficient",
            Self::Cautious => "Cautious",
        }
    }

    /// Narrow-footer form: short enough to survive a small terminal,
    /// still telling the two modes apart.
    pub fn short_footer(self) -> &'static str {
        match self {
            Self::Efficient => "eff",
            Self::Cautious => "caut",
        }
    }
}

/// The strategy paragraph appended to the system prompt for a session
/// with this mode. Short by design: it nudges verification style, it
/// does not restate permissions.
pub fn system_prompt_section(p: Personality) -> &'static str {
    match p {
        Personality::Efficient => {
            "\n\nWork personality: Efficient — record results and blockers as you \
             go; batch verification (builds, tests, lint) and run it once at the \
             end instead of after every edit."
        }
        Personality::Cautious => {
            "\n\nWork personality: Cautious — at risk boundaries require \
             verifiable evidence; before any write or delete, verify the exact \
             scope and that a backup or rollback exists. A backup is not \
             authorization: existing permission and confirmation rules still \
             apply."
        }
    }
}

/// The evidence requirement a dispatched worker sees in its brief. The
/// wording states the mode is FIXED for this dispatch, so a later
/// `/personality` switch in the parent cannot be read as retroactively
/// changing an agent already running.
pub fn brief_strategy(p: Personality) -> &'static str {
    match p {
        Personality::Efficient => {
            "Personality (Efficient, fixed for this dispatch): record \
             intermediate results and blockers as you go; merge checks and run \
             them together in one pass at the end instead of after each step."
        }
        Personality::Cautious => {
            "Personality (Cautious, fixed for this dispatch): at risk boundaries \
             provide verifiable evidence; before writing or deleting, verify \
             the scope and that a backup exists. A backup is not authorization \
             — existing permission and confirmation rules still apply."
        }
    }
}

/// `task` with the dispatch's strategy paragraph appended; the task
/// unchanged (byte-identical) when no mode is set.
pub fn with_brief_strategy(task: &str, p: Option<Personality>) -> String {
    match p {
        Some(p) => format!("{}\n\n{}", task.trim_end(), brief_strategy(p)),
        None => task.to_owned(),
    }
}

#[cfg(test)]
mod tests;
