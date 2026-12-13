use super::*;

// ── choices ──────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Choice {
    Skip,
    #[default]
    Merge,
    Overwrite,
}

impl Choice {
    pub const NAMES: &'static str = "skip, merge or overwrite";

    /// `skip|merge|overwrite` (or `s|m|o`), case-insensitive.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "skip" | "s" => Ok(Self::Skip),
            "merge" | "m" => Ok(Self::Merge),
            "overwrite" | "o" => Ok(Self::Overwrite),
            other => Err(format!("`{}` is not one of {}", shown(other), Self::NAMES)),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Merge => "merge",
            Self::Overwrite => "overwrite",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    Profiles,
    Skills,
    Memory,
    Sessions,
}

impl Group {
    pub const ALL: [Self; 4] = [Self::Profiles, Self::Skills, Self::Memory, Self::Sessions];

    pub fn label(self) -> &'static str {
        match self {
            Self::Profiles => "Profiles & accounts",
            Self::Skills => "Skills & MCP servers",
            Self::Memory => "Memory",
            Self::Sessions => "Sessions",
        }
    }

    /// The non-interactive option that sets this group's choice.
    pub fn flag(self) -> &'static str {
        match self {
            Self::Profiles => "--profiles",
            Self::Skills => "--skills",
            Self::Memory => "--memory",
            Self::Sessions => "--sessions",
        }
    }

    pub fn from_flag(flag: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|g| g.flag() == flag)
    }
}

/// One optional [`Choice`] per [`Group`]; `None` means "not decided yet"
/// (asked interactively, or merge with `--yes`/`--dry-run`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Choices([Option<Choice>; 4]);

impl Choices {
    pub fn get(&self, g: Group) -> Option<Choice> {
        self.0[g as usize]
    }

    pub fn set(&mut self, g: Group, c: Choice) {
        self.0[g as usize] = Some(c);
    }

    pub(super) fn resolved(&self, g: Group) -> Choice {
        self.get(g).unwrap_or_default()
    }
}
