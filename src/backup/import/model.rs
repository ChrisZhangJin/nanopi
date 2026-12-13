use super::*;

// ── plan model ───────────────────────────────────────────────────────

/// How one bundle item compares with this machine (front-end view).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItemStatus {
    New,
    /// Same name/id exists here and differs.
    Conflict,
    Identical,
    /// Exists here and is never replaced, for this reason.
    Protected(String),
}

/// What happens to one item under its group's current choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Added,
    Replaced,
    Kept,
    Skipped,
}

/// Redacted description of one bundle item for a review UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanItem {
    pub kind: &'static str,
    pub name: String,
    pub status: ItemStatus,
    pub outcome: Outcome,
    /// Skill, MCP server, or profile with hooks/extensions/verify commands.
    pub executable: bool,
    /// Bundle carries no usable credential for it.
    pub missing_credential: bool,
    /// Short redacted note (key included, rename source, kept settings…).
    pub note: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GroupCounts {
    pub new: usize,
    pub conflict: usize,
    pub identical: usize,
    pub protected: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlanTotals {
    pub adds: usize,
    pub replaces: usize,
    pub kept: usize,
    pub skipped_groups: usize,
    pub skipped_items: usize,
}

/// Result of [`apply_import_report`].
#[derive(Clone, Debug)]
pub struct ImportReport {
    /// Absolute path of the rollback snapshot, when anything was replaced.
    pub snapshot: Option<PathBuf>,
    /// The same lines [`apply_import`] returns.
    pub lines: Vec<String>,
}

/// How a bundle item relates to what is already here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Local {
    Absent,
    /// Same name/id exists (and differs).
    Present,
    /// Same name/id exists and replacing it would change nothing.
    Identical,
    /// Same name/id exists but is never replaced, for this reason.
    Locked(String),
}

/// What happens to one item under a group's choice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Act {
    Add,
    Replace,
    /// Local item stays as it is, for this reason.
    Keep(String),
}

pub(super) fn act(local: &Local, choice: Choice) -> Option<Act> {
    Some(match (choice, local) {
        (Choice::Skip, _) => return None,
        (_, Local::Absent) => Act::Add,
        (_, Local::Identical) => Act::Keep("identical here; unchanged".into()),
        (_, Local::Locked(why)) => Act::Keep(why.clone()),
        (Choice::Merge, Local::Present) => Act::Keep("exists here; kept (merge)".into()),
        (Choice::Overwrite, Local::Present) => Act::Replace,
    })
}

pub(super) struct ProfileItem {
    pub(super) index: usize,
    pub(super) target: String,
    pub(super) local: Local,
    /// Config text for a new profile.
    pub(super) config: String,
    /// Config text replacing the local one (local trust settings and, if
    /// the bundle has none, local credential settings carried over).
    pub(super) replace_config: Option<String>,
    pub(super) kept_local: Vec<&'static str>,
    pub(super) key: Option<Zeroizing<String>>,
    pub(super) executable: bool,
}

pub(super) struct AccountItem {
    pub(super) id: String,
    pub(super) local: Local,
    pub(super) account: Account,
    pub(super) key: Option<Zeroizing<String>>,
    /// Replacement definition (local credential kept when the bundle omits it).
    pub(super) replace: Option<(Account, Option<Zeroizing<String>>, bool)>,
}

impl Drop for AccountItem {
    fn drop(&mut self) {
        if let Some(k) = &mut self.account.key {
            k.zeroize();
        }
        if let Some((a, _, _)) = &mut self.replace {
            if let Some(k) = &mut a.key {
                k.zeroize();
            }
        }
    }
}

pub(super) struct Indexed {
    pub(super) index: usize,
    pub(super) local: Local,
    /// Memory: where the same id lives now (its kind may differ).
    pub(super) existing: Option<PathBuf>,
}

/// A fully validated import, compared with this machine. Nothing is
/// written until [`apply_import`]; the choices can be changed until then.
pub struct ImportPlan {
    pub(super) bundle: Bundle,
    pub(super) choices: Choices,
    pub(super) profiles: Vec<ProfileItem>,
    pub(super) accounts: Vec<AccountItem>,
    pub(super) skills: Vec<Indexed>,
    pub(super) mcp: Vec<Indexed>,
    pub(super) memory: Vec<Indexed>,
    pub(super) sessions: Vec<Indexed>,
    pub(super) notes: Vec<String>,
}

pub(super) fn exists(path: &Path) -> Result<bool, String> {
    Ok(
        fsutil::kind(path).map_err(|_| format!("cannot inspect {}", path.display()))?
            != Kind::Missing,
    )
}

/// Session ids named in `sessions/active`: the live session of every
/// directory (the TUI, print mode and agents keep it current).
pub(super) fn active_sessions(home: &Path) -> BTreeSet<String> {
    let dir = home.join("sessions");
    let Ok(Some(text)) = fsutil::read_regular(&dir.join("active"), 4 * 1024 * 1024) else {
        return BTreeSet::new();
    };
    String::from_utf8_lossy(&text)
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter_map(|(_, v)| {
            let p = crate::session::active_target(&dir, v);
            (p.parent() == Some(dir.as_path()))
                .then(|| p.file_stem()?.to_str().map(str::to_owned))
                .flatten()
        })
        .collect()
}
