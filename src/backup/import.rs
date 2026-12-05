//! Review-first import with per-group skip / merge / overwrite.
//!
//! [`plan_import`] validates a decrypted bundle (names, paths, sizes,
//! references) and compares every item with this machine, writing
//! nothing. Items are grouped the way they depend on each other:
//!
//! | group                  | items                                   | identity          |
//! |------------------------|-----------------------------------------|-------------------|
//! | [`Group::Profiles`]    | profiles and the accounts they use      | profile name / id |
//! | [`Group::Skills`]      | skills and MCP servers                  | name              |
//! | [`Group::Memory`]      | long-term memory entries                | stable id         |
//! | [`Group::Sessions`]    | conversation files                      | session id        |
//!
//! For each group the user picks a [`Choice`]: **skip** imports nothing;
//! **merge** (the default) adds what is missing and keeps every local item
//! that has the same name/id, listing it as a kept conflict; **overwrite**
//! replaces only same-name/same-id items. Unrelated local items are never
//! deleted. Some local items are never replaced whatever the choice
//! (the active session of any directory, archived/forgotten memory,
//! symlinks, legacy flat profile files) and the plan says why.
//!
//! Overwriting preserves what an import must never touch: a profile's
//! local `[trust]`/`[sudo]`/memory-disclosure settings, and the local
//! credential of a profile or account when the bundle carries none.
//!
//! [`apply_import`] saves an encrypted, compressed **rollback snapshot**
//! of every item it is about to replace (as a normal backup bundle in the
//! current directory, sealed with the same password) before writing
//! anything, then writes with an undo log: if any step fails, every file
//! it created is removed and every file or skill it replaced is restored
//! byte for byte (and the then-unneeded snapshot is deleted).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use zeroize::{Zeroize, Zeroizing};

use super::fsutil::{self, Kind};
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

    fn resolved(&self, g: Group) -> Choice {
        self.get(g).unwrap_or_default()
    }
}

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
enum Local {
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
enum Act {
    Add,
    Replace,
    /// Local item stays as it is, for this reason.
    Keep(String),
}

fn act(local: &Local, choice: Choice) -> Option<Act> {
    Some(match (choice, local) {
        (Choice::Skip, _) => return None,
        (_, Local::Absent) => Act::Add,
        (_, Local::Identical) => Act::Keep("identical here; unchanged".into()),
        (_, Local::Locked(why)) => Act::Keep(why.clone()),
        (Choice::Merge, Local::Present) => Act::Keep("exists here; kept (merge)".into()),
        (Choice::Overwrite, Local::Present) => Act::Replace,
    })
}

struct ProfileItem {
    index: usize,
    target: String,
    local: Local,
    /// Config text for a new profile.
    config: String,
    /// Config text replacing the local one (local trust settings and, if
    /// the bundle has none, local credential settings carried over).
    replace_config: Option<String>,
    kept_local: Vec<&'static str>,
    key: Option<Zeroizing<String>>,
    executable: bool,
}

struct AccountItem {
    id: String,
    local: Local,
    account: Account,
    key: Option<Zeroizing<String>>,
    /// Replacement definition (local credential kept when the bundle omits it).
    replace: Option<(Account, Option<Zeroizing<String>>, bool)>,
}

impl Drop for AccountItem {
    fn drop(&mut self) {
        if let Some(k) = &mut self.account.key { k.zeroize(); }
        if let Some((a, _, _)) = &mut self.replace {
            if let Some(k) = &mut a.key { k.zeroize(); }
        }
    }
}

struct Indexed {
    index: usize,
    local: Local,
    /// Memory: where the same id lives now (its kind may differ).
    existing: Option<PathBuf>,
}

/// A fully validated import, compared with this machine. Nothing is
/// written until [`apply_import`]; the choices can be changed until then.
pub struct ImportPlan {
    bundle: Bundle,
    choices: Choices,
    profiles: Vec<ProfileItem>,
    accounts: Vec<AccountItem>,
    skills: Vec<Indexed>,
    mcp: Vec<Indexed>,
    memory: Vec<Indexed>,
    sessions: Vec<Indexed>,
    notes: Vec<String>,
}

fn exists(path: &Path) -> Result<bool, String> {
    Ok(fsutil::kind(path).map_err(|_| format!("cannot inspect {}", path.display()))? != Kind::Missing)
}

/// Session ids named in `sessions/active`: the live session of every
/// directory (the TUI, print mode and agents keep it current).
fn active_sessions(home: &Path) -> BTreeSet<String> {
    let dir = home.join("sessions");
    let Ok(Some(text)) = fsutil::read_regular(&dir.join("active"), 4 * 1024 * 1024) else { return BTreeSet::new() };
    String::from_utf8_lossy(&text)
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter_map(|(_, v)| {
            let p = crate::session::active_target(&dir, v);
            (p.parent() == Some(dir.as_path())).then(|| p.file_stem()?.to_str().map(str::to_owned)).flatten()
        })
        .collect()
}

// ── planning ─────────────────────────────────────────────────────────

/// Validate a decrypted bundle against `home` and compare every item with
/// what exists. Fails on invalid content or unresolvable references,
/// never on a mere name collision (that is what the choices decide).
pub fn plan_import(home: &Path, bundle: Bundle, opts: ImportOptions) -> Result<ImportPlan, String> {
    let mut notes = Vec::new();
    let renames: BTreeMap<&str, &str> = opts.renames.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    for from in renames.keys() {
        if !bundle.profiles.iter().any(|p| p.name == *from) {
            return Err(format!("--rename-profile: the backup has no profile `{from}`"));
        }
    }
    let store = AccountStore::load_in(home)?;
    let bundle_accounts: BTreeMap<&str, usize> = bundle.accounts.iter().enumerate().map(|(i, a)| (a.id.as_str(), i)).collect();
    if bundle_accounts.len() != bundle.accounts.len() {
        return Err("backup lists an account twice".into());
    }

    // Profiles.
    let mut profiles = Vec::new();
    let mut wanted_accounts: BTreeSet<String> = BTreeSet::new();
    let mut targets = BTreeSet::new();
    if opts.sections.profiles {
        for (index, p) in bundle.profiles.iter().enumerate() {
            profile::validate_name(&p.name).map_err(|_| "backup contains an invalid profile name")?;
            let target = renames.get(p.name.as_str()).map_or(p.name.clone(), |t| (*t).to_owned());
            profile::validate_name(&target)?;
            if !targets.insert(target.clone()) {
                return Err(format!("two profiles would be imported as `{target}`"));
            }
            if p.config.len() > MAX_CONFIG_BYTES || p.api_key.as_ref().is_some_and(|k| k.len() > MAX_KEY_BYTES) {
                return Err(format!("profile `{}` is too large", p.name));
            }
            let (config, executable) = profile_config_for(&target, p)?;
            for id in &p.accounts {
                crate::account::validate_id(id).map_err(|_| "backup contains an invalid account reference")?;
                if !bundle_accounts.contains_key(id.as_str()) && !store.accounts().contains_key(id) {
                    return Err(format!(
                        "profile `{}` needs account `{id}`, which is neither in the backup nor configured here",
                        p.name
                    ));
                }
                wanted_accounts.insert(id.clone());
            }
            let key = p.api_key.clone().filter(|_| p.managed_key).map(Zeroizing::new);
            let mut local = profile_local(home, &target)?;
            let (mut replace_config, mut kept_local) = (None, Vec::new());
            if local == Local::Present {
                match replacement_config(home, &target, &config, key.is_some()) {
                    Ok((text, kept)) => (replace_config, kept_local) = (Some(text), kept),
                    Err(_) => local = Local::Locked("its local settings cannot be combined with the imported ones; kept".into()),
                }
            }
            if p.managed_key && key.is_none() {
                notes.push(format!("note: profile `{target}` had a key file that is not in this backup; a new profile needs one from the profile wizard"));
            }
            profiles.push(ProfileItem { index, target, local, config, replace_config, kept_local, key, executable });
        }
    }

    // Accounts: the whole section, plus every dependency of an imported profile.
    if opts.sections.accounts {
        wanted_accounts.extend(bundle.accounts.iter().map(|a| a.id.clone()));
    } else if !wanted_accounts.is_empty() {
        notes.push(format!("note: accounts required by the imported profiles are included: {}", list(&wanted_accounts)));
    }
    let mut accounts = Vec::new();
    for id in &wanted_accounts {
        let Some(&i) = bundle_accounts.get(id.as_str()) else { continue }; // configured here only
        let entry = &bundle.accounts[i];
        crate::account::validate_id(&entry.id).map_err(|_| "backup contains an invalid account id")?;
        let (account, key) = account_for_import(entry)?;
        let (local, replace) = match store.accounts().get(id) {
            None => (Local::Absent, None),
            Some(existing) => {
                let bundle_has_credential = key.is_some()
                    || account.key.is_some()
                    || matches!(entry.credential, KeySource::Env | KeySource::Keychain);
                let mut def = account.clone();
                if !bundle_has_credential {
                    def.key_source = existing.key_source;
                    def.key_file = existing.key_file.clone();
                    def.key_env = existing.key_env.clone();
                    def.keychain_service = existing.keychain_service.clone();
                    def.key = existing.key.clone();
                }
                if key.is_none() && def == *existing {
                    (Local::Identical, None)
                } else {
                    (Local::Present, Some((def, key.clone(), !bundle_has_credential)))
                }
            }
        };
        accounts.push(AccountItem { id: id.clone(), local, account, key, replace });
    }

    // Skills.
    let mut skills = Vec::new();
    if opts.sections.skills && !bundle.skills.is_empty() {
        let root = home.join("skills");
        if !matches!(fsutil::kind(&root).map_err(|_| "cannot inspect the skills directory")?, Kind::Missing | Kind::Dir) {
            return Err(format!("{} is not a plain directory", root.display()));
        }
        let mut seen = BTreeSet::new();
        let mut files = 0;
        for (index, s) in bundle.skills.iter().enumerate() {
            validate_skill(s)?;
            if !seen.insert(s.name.clone()) {
                return Err(format!("backup lists skill `{}` twice", shown(&s.name)));
            }
            files += s.files.len();
            if files > MAX_SKILL_FILES {
                return Err("backup has too many skill files".into());
            }
            let local = match fsutil::kind(&root.join(&s.name)).map_err(|_| "cannot inspect a skill")? {
                Kind::Missing => Local::Absent,
                Kind::Dir | Kind::File => Local::Present,
                Kind::Other => Local::Locked("not a plain file or directory here (symlink?); kept".into()),
            };
            skills.push(Indexed { index, local, existing: None });
        }
    }

    // MCP.
    let mut mcp = Vec::new();
    if opts.sections.mcp && !bundle.mcp_servers.is_empty() {
        let live = live_mcp_names(home)?;
        let mut seen = BTreeSet::new();
        for (index, m) in bundle.mcp_servers.iter().enumerate() {
            if !safe_server_name(&m.name) || !seen.insert(m.name.clone()) {
                return Err("backup contains an invalid or repeated MCP server name".into());
            }
            if m.server.command.is_none() == m.server.url.is_none() {
                return Err(format!("MCP server `{}` must have exactly one of command or url", shown(&m.name)));
            }
            let local = if live.contains(&m.name) { Local::Present } else { Local::Absent };
            mcp.push(Indexed { index, local, existing: None });
        }
    }

    // Memory.
    let mut memory = Vec::new();
    if opts.sections.memory && !bundle.memory.is_empty() {
        let store = crate::memory::Store::at(home);
        let forgotten = if exists(&store.root)? { store.forgotten() } else { BTreeSet::new() };
        let mut seen = BTreeSet::new();
        for (index, m) in bundle.memory.iter().enumerate() {
            validate_memory(m)?;
            if !seen.insert(m.id.clone()) {
                return Err("backup lists a memory entry twice".into());
            }
            let file = format!("{}.md", m.id);
            let mut local = Local::Absent;
            let mut existing = None;
            if forgotten.contains(&m.id) {
                local = Local::Locked("forgotten here; never re-imported".into());
            } else if exists(&store.root.join("archive").join(&file))? || exists(&store.root.join("trash").join(&file))? {
                local = Local::Locked("archived or in the trash here; kept".into());
            } else {
                for kind in MEMORY_KINDS {
                    let path = store.root.join("library").join(kind).join(&file);
                    match fsutil::kind(&path).map_err(|_| "cannot inspect memory")? {
                        Kind::Missing => {}
                        Kind::File => {
                            let same = fsutil::read_regular(&path, MAX_MEMORY_ENTRY_BYTES).ok().flatten().is_some_and(|b| b == m.text.as_bytes());
                            local = if same && *kind == m.kind { Local::Identical } else { Local::Present };
                            existing = Some(path);
                            break;
                        }
                        _ => {
                            local = Local::Locked("not a regular file here; kept".into());
                            break;
                        }
                    }
                }
            }
            memory.push(Indexed { index, local, existing });
        }
    }

    // Sessions.
    let mut sessions = Vec::new();
    if opts.sections.sessions && !bundle.sessions.is_empty() {
        let root = home.join("sessions");
        if !matches!(fsutil::kind(&root).map_err(|_| "cannot inspect the sessions directory")?, Kind::Missing | Kind::Dir) {
            return Err(format!("{} is not a plain directory", root.display()));
        }
        let active = active_sessions(home);
        let mut seen = BTreeSet::new();
        for (index, f) in bundle.sessions.iter().enumerate() {
            crate::session::validate_session_id(&f.id).map_err(|_| "backup contains an invalid session id")?;
            if f.data.len() > MAX_SESSION_BYTES || validate_session_text(&f.data).is_err() {
                return Err(format!("session `{}` in the backup is invalid", shown(&f.id)));
            }
            if !seen.insert(f.id.clone()) {
                return Err("backup lists a session twice".into());
            }
            let path = root.join(format!("{}.jsonl", f.id));
            let local = match fsutil::kind(&path).map_err(|_| "cannot inspect a session")? {
                Kind::Missing => Local::Absent,
                Kind::File if active.contains(&f.id) => Local::Locked("the active session of a directory here; never replaced".into()),
                Kind::File => {
                    let same = fsutil::read_regular(&path, MAX_SESSION_BYTES).ok().flatten().is_some_and(|b| b == f.data.as_bytes());
                    if same { Local::Identical } else { Local::Present }
                }
                _ => Local::Locked("not a regular file here; kept".into()),
            };
            sessions.push(Indexed { index, local, existing: None });
        }
    }

    let mut choices = opts.choices;
    // A group with nothing in it needs no decision.
    let mut plan = ImportPlan { bundle, choices, profiles, accounts, skills, mcp, memory, sessions, notes };
    for g in Group::ALL {
        if !plan.has(g) && choices.get(g).is_none() {
            choices.set(g, Choice::Skip);
        }
    }
    plan.choices = choices;
    Ok(plan)
}

/// What exists here under a profile name.
fn profile_local(home: &Path, target: &str) -> Result<Local, String> {
    let file_ok = |p: &Path| -> Result<bool, String> {
        match fsutil::kind(p).map_err(|_| format!("cannot inspect {}", p.display()))? {
            Kind::Missing | Kind::File => Ok(true),
            _ => Ok(false),
        }
    };
    if target == profile::DEFAULT {
        let (cfg, key) = (home.join("config.toml"), home.join("api_key"));
        if !exists(&cfg)? && !exists(&key)? {
            return Ok(Local::Absent);
        }
        if !file_ok(&cfg)? || !file_ok(&key)? {
            return Ok(Local::Locked("its config.toml or api_key here is not a regular file (symlink?); kept".into()));
        }
        return Ok(Local::Present);
    }
    let dir = profile::profiles_dir(home).join(target);
    if exists(&profile::profiles_dir(home).join(format!("{target}.toml")))? {
        return Ok(Local::Locked("stored as a legacy profiles/<name>.toml file here; kept".into()));
    }
    match fsutil::kind(&dir).map_err(|_| format!("cannot inspect {}", dir.display()))? {
        Kind::Missing => Ok(Local::Absent),
        Kind::Dir if file_ok(&dir.join("config.toml"))? && file_ok(&dir.join("api_key"))? => Ok(Local::Present),
        _ => Ok(Local::Locked("not a plain profile folder here (symlink?); kept".into())),
    }
}

/// The imported config with the local trust settings (never imported,
/// never dropped) and — when the bundle brings no credential — the local
/// credential settings carried over.
fn replacement_config(home: &Path, target: &str, imported: &str, bundle_key: bool) -> Result<(String, Vec<&'static str>), String> {
    let mut doc = imported.parse::<toml_edit::DocumentMut>().map_err(|_| "invalid imported configuration")?;
    let path = profile::dir_in(home, target).join("config.toml");
    let mut kept = Vec::new();
    let local = match fsutil::read_regular(&path, MAX_CONFIG_BYTES) {
        Ok(Some(b)) => String::from_utf8(b).ok().and_then(|t| t.parse::<toml_edit::DocumentMut>().ok()),
        _ => None,
    };
    if let Some(local) = local {
        if TRUST_KEYS.iter().any(|k| local.contains_key(k)) {
            kept.push("local trust settings kept");
        }
        for key in TRUST_KEYS {
            if let Some(item) = local.get(key) {
                doc.insert(key, item.clone());
            }
        }
        let bundle_credential = bundle_key || doc.contains_key("api_key") || doc.contains_key("api_key_file");
        if !bundle_credential && (local.contains_key("api_key") || local.contains_key("api_key_file")) {
            for key in ["api_key", "api_key_file"] {
                if let Some(item) = local.get(key) {
                    doc.insert(key, item.clone());
                }
            }
            kept.push("local credential kept");
        }
    }
    let text = doc.to_string();
    toml::from_str::<crate::config::Config>(&text).map_err(|_| format!("profile `{target}`: the merged configuration is invalid"))?;
    Ok((text, kept))
}

// ── plan queries ─────────────────────────────────────────────────────

impl ImportPlan {
    /// Whether the bundle has anything (selected) in this group.
    pub fn has(&self, g: Group) -> bool {
        match g {
            Group::Profiles => !self.profiles.is_empty() || !self.accounts.is_empty(),
            Group::Skills => !self.skills.is_empty() || !self.mcp.is_empty(),
            Group::Memory => !self.memory.is_empty(),
            Group::Sessions => !self.sessions.is_empty(),
        }
    }

    /// Present groups whose choice has not been made yet, in order.
    pub fn undecided(&self) -> Vec<Group> {
        Group::ALL.into_iter().filter(|g| self.has(*g) && self.choices.get(*g).is_none()).collect()
    }

    pub fn choose(&mut self, g: Group, c: Choice) {
        self.choices.set(g, c);
    }

    /// Merge for every undecided group (`--yes`, `--dry-run`).
    pub fn default_choices(&mut self) {
        for g in self.undecided() {
            self.choices.set(g, Choice::Merge);
        }
    }

    /// `(kind, name, local)` for every item in a group.
    fn items(&self, g: Group) -> Vec<(&'static str, String, &Local)> {
        let b = &self.bundle;
        match g {
            Group::Profiles => self
                .profiles
                .iter()
                .map(|p| ("profile", p.target.clone(), &p.local))
                .chain(self.accounts.iter().map(|a| ("account", a.id.clone(), &a.local)))
                .collect(),
            Group::Skills => self
                .skills
                .iter()
                .map(|s| ("skill", b.skills[s.index].name.clone(), &s.local))
                .chain(self.mcp.iter().map(|m| ("MCP server", b.mcp_servers[m.index].name.clone(), &m.local)))
                .collect(),
            Group::Memory => self.memory.iter().map(|m| ("memory entry", b.memory[m.index].id.clone(), &m.local)).collect(),
            Group::Sessions => self.sessions.iter().map(|s| ("session", b.sessions[s.index].id.clone(), &s.local)).collect(),
        }
    }

    /// Bundle contents plus a one-line comparison per present group.
    pub fn overview(&self) -> Vec<String> {
        let mut lines = bundle_summary(&self.bundle);
        lines.push("Compared with this machine:".into());
        for g in Group::ALL.into_iter().filter(|g| self.has(*g)) {
            let items = self.items(g);
            let count = |f: fn(&Local) -> bool| items.iter().filter(|(_, _, l)| f(l)).count();
            let (new, here, same, locked) = (
                count(|l| *l == Local::Absent),
                count(|l| *l == Local::Present),
                count(|l| *l == Local::Identical),
                count(|l| matches!(l, Local::Locked(_))),
            );
            let mut parts = vec![format!("{new} new")];
            if here > 0 { parts.push(format!("{here} already here")); }
            if same > 0 { parts.push(format!("{same} identical")); }
            if locked > 0 { parts.push(format!("{locked} never replaced")); }
            lines.push(format!("  {}: {}", g.label(), parts.join(", ")));
        }
        lines
    }

    /// Detail shown before asking about one group: conflicts by name.
    pub fn group_details(&self, g: Group) -> Vec<String> {
        let items = self.items(g);
        let names = |f: &dyn Fn(&Local) -> bool| capped(items.iter().filter(|(_, _, l)| f(l)).map(|(k, n, _)| format!("{k} `{}`", shown(n))));
        let mut lines = vec![format!("{}:", g.label())];
        let new = names(&|l| *l == Local::Absent);
        if !new.is_empty() { lines.push(format!("  new: {new}")); }
        let here = names(&|l| *l == Local::Present);
        if !here.is_empty() { lines.push(format!("  already here (merge keeps yours, overwrite replaces them): {here}")); }
        let same = names(&|l| *l == Local::Identical);
        if !same.is_empty() { lines.push(format!("  identical: {same}")); }
        for (k, n, l) in &items {
            if let Local::Locked(why) = l {
                lines.push(format!("  never replaced: {k} `{}` — {why}", shown(n)));
            }
        }
        lines
    }

    /// The choice in effect for a group (merge when undecided).
    pub fn choice(&self, g: Group) -> Choice {
        self.choices.resolved(g)
    }

    /// Present groups, in order.
    pub fn groups(&self) -> Vec<Group> {
        Group::ALL.into_iter().filter(|g| self.has(*g)).collect()
    }

    /// Redacted per-item view of a group under its current choice: names,
    /// status and flags only — never config text or credentials.
    pub fn group_items(&self, g: Group) -> Vec<PlanItem> {
        let c = self.choices.resolved(g);
        self.items(g)
            .into_iter()
            .map(|(kind, name, local)| {
                let status = match local {
                    Local::Absent => ItemStatus::New,
                    Local::Present => ItemStatus::Conflict,
                    Local::Identical => ItemStatus::Identical,
                    Local::Locked(why) => ItemStatus::Protected(why.clone()),
                };
                let outcome = match act(local, c) {
                    None => Outcome::Skipped,
                    Some(Act::Add) => Outcome::Added,
                    Some(Act::Replace) => Outcome::Replaced,
                    Some(Act::Keep(_)) => Outcome::Kept,
                };
                let note = act(local, c).map(|a| self.item_note(kind, &name, &a)).unwrap_or_default();
                let mut note = note.trim().to_string();
                if let Some(rest) = note.strip_prefix("— ") {
                    note = rest.to_owned();
                } else if note.starts_with('(') && note.ends_with(')') && !note.contains(") — ") {
                    note = note[1..note.len() - 1].to_owned();
                }
                let executable = match kind {
                    "skill" | "MCP server" => true,
                    "profile" => self.profiles.iter().any(|p| p.target == name && p.executable),
                    _ => false,
                };
                // Only an item being added can end up without a credential.
                let missing_credential = outcome == Outcome::Added && self.lacks_credential(kind, &name);
                PlanItem { kind, name, status, outcome, executable, missing_credential, note }
            })
            .collect()
    }

    /// Item counts of a group by how they compare with this machine.
    pub fn counts(&self, g: Group) -> GroupCounts {
        let mut n = GroupCounts::default();
        for (_, _, l) in self.items(g) {
            match l {
                Local::Absent => n.new += 1,
                Local::Present => n.conflict += 1,
                Local::Identical => n.identical += 1,
                Local::Locked(_) => n.protected += 1,
            }
        }
        n
    }

    /// Totals of what [`apply_import`] would do under the current choices.
    pub fn totals(&self) -> PlanTotals {
        let mut t = PlanTotals::default();
        for g in self.groups() {
            if self.choices.resolved(g) == Choice::Skip {
                t.skipped_groups += 1;
                t.skipped_items += self.items(g).len();
                continue;
            }
            for (_, _, a) in self.acts(g) {
                match a {
                    Act::Add => t.adds += 1,
                    Act::Replace => t.replaces += 1,
                    Act::Keep(_) => t.kept += 1,
                }
            }
        }
        t
    }

    /// Whether executable configuration (skills, MCP servers, profile
    /// hooks/extensions/verify commands) would be installed live.
    pub fn installs_executable(&self) -> bool {
        self.executable()
    }

    /// Whether profiles are being imported (none is activated, no trust
    /// setting is imported).
    pub fn writes_profiles(&self) -> bool {
        self.has(Group::Profiles) && self.choices.resolved(Group::Profiles) != Choice::Skip
    }

    /// `(kind, name)` of items that will be added without a usable
    /// credential and need one afterwards.
    pub fn missing_credentials(&self) -> Vec<(&'static str, String)> {
        let c = self.choices.resolved(Group::Profiles);
        let mut out = Vec::new();
        for p in &self.profiles {
            if act(&p.local, c) == Some(Act::Add) && self.lacks_credential("profile", &p.target) {
                out.push(("profile", p.target.clone()));
            }
        }
        for a in &self.accounts {
            if act(&a.local, c) == Some(Act::Add) && self.lacks_credential("account", &a.id) {
                out.push(("account", a.id.clone()));
            }
        }
        out
    }

    /// Whether the bundle carries secret values (see [`super::NO_SECRETS_NOTE`]).
    pub fn includes_secrets(&self) -> bool {
        self.bundle.includes_secrets
    }

    /// Free-form planning notes (already redacted).
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    fn lacks_credential(&self, kind: &str, name: &str) -> bool {
        match kind {
            "profile" => self
                .profiles
                .iter()
                .find(|p| p.target == name)
                .is_some_and(|p| self.bundle.profiles[p.index].managed_key && p.key.is_none()),
            "account" => self.accounts.iter().find(|a| a.id == name).is_some_and(|a| {
                a.key.is_none() && a.account.key.is_none() && !matches!(a.account.source(), Ok(KeySource::Env | KeySource::Keychain))
            }),
            _ => false,
        }
    }

    fn acts(&self, g: Group) -> Vec<(&'static str, String, Act)> {
        let c = self.choices.resolved(g);
        self.items(g).into_iter().filter_map(|(k, n, l)| act(l, c).map(|a| (k, n, a))).collect()
    }

    /// Number of local items that will be replaced.
    pub fn replacements(&self) -> usize {
        Group::ALL.into_iter().map(|g| self.acts(g).iter().filter(|(_, _, a)| *a == Act::Replace).count()).sum()
    }

    /// Fixed, redacted description of what [`apply_import`] will do.
    pub fn summary(&self) -> Vec<String> {
        let mut lines = vec!["Import plan:".to_string()];
        let (mut adds, mut replaces, mut kept) = (0, 0, 0);
        for g in Group::ALL.into_iter().filter(|g| self.has(*g)) {
            let c = self.choices.resolved(g);
            if c == Choice::Skip {
                lines.push(format!("  {} — skip: nothing imported", g.label()));
                continue;
            }
            lines.push(format!("  {} — {}:", g.label(), c.as_str()));
            let acts = self.acts(g);
            adds += acts.iter().filter(|(_, _, a)| *a == Act::Add).count();
            replaces += acts.iter().filter(|(_, _, a)| *a == Act::Replace).count();
            kept += acts.iter().filter(|(_, _, a)| matches!(a, Act::Keep(_))).count();
            let bulky = matches!(g, Group::Memory | Group::Sessions);
            if bulky {
                let names = |want: fn(&Act) -> bool| capped(acts.iter().filter(|(_, _, a)| want(a)).map(|(_, n, _)| format!("`{}`", shown(n))));
                let n = |want: fn(&Act) -> bool| acts.iter().filter(|(_, _, a)| want(a)).count();
                let what = if g == Group::Memory { "memory entries" } else { "sessions" };
                if n(|a| *a == Act::Add) > 0 { lines.push(format!("    + {} {what} added", n(|a| *a == Act::Add))); }
                if n(|a| *a == Act::Replace) > 0 { lines.push(format!("    ~ replaced: {}", names(|a| *a == Act::Replace))); }
                for (_, name, a) in &acts {
                    if let Act::Keep(why) = a {
                        lines.push(format!("    = `{}`: {why}", shown(name)));
                    }
                }
                if g == Group::Memory && n(|a| matches!(a, Act::Add | Act::Replace)) > 0 {
                    lines.push("    (the memory index is rebuilt)".into());
                }
                continue;
            }
            for (kind, name, a) in &acts {
                let extra = self.item_note(kind, name, a);
                match a {
                    Act::Add => lines.push(format!("    + {kind} `{}`{extra}", shown(name))),
                    Act::Replace => lines.push(format!("    ~ {kind} `{}` replaced{extra}", shown(name))),
                    Act::Keep(why) => lines.push(format!("    = {kind} `{}`: {why}", shown(name))),
                }
            }
        }
        lines.push(format!("Totals: {adds} to add, {replaces} to replace, {kept} kept unchanged. Nothing local is deleted."));
        if replaces > 0 {
            lines.push(
                "Before replacing anything, an encrypted rollback snapshot of the replaced items (sealed with this backup's password) \
                 is saved in the current directory."
                    .into(),
            );
        }
        if self.executable() {
            lines.push(
                "WARNING: executable configuration (skills, MCP servers, profile hooks/extensions/verify commands) will be installed LIVE. \
                 Nothing runs during import; it takes effect on the next reload/restart. Only import backups you trust."
                    .into(),
            );
        }
        if self.has(Group::Profiles) && self.choices.resolved(Group::Profiles) != Choice::Skip {
            lines.push("No profile is activated and no trust/sudo/memory-disclosure setting is imported.".into());
        }
        lines.extend(self.notes.iter().cloned());
        lines
    }

    fn item_note(&self, kind: &str, name: &str, a: &Act) -> String {
        let mut extra: Vec<&str> = Vec::new();
        match kind {
            "profile" => {
                if let Some(p) = self.profiles.iter().find(|p| p.target == name) {
                    let src = &self.bundle.profiles[p.index].name;
                    if p.key.is_some() { extra.push("with its key file"); }
                    if p.executable { extra.push("with hooks/extensions/verify commands"); }
                    if *a == Act::Replace { extra.extend(p.kept_local.iter().copied()); }
                    extra.push("not activated");
                    let from = if src != name { format!(" (from `{}`)", shown(src)) } else { String::new() };
                    return format!("{from} — {}", extra.join("; "));
                }
            }
            "account" => {
                if let Some(acc) = self.accounts.iter().find(|x| x.id == name) {
                    let cred = match (a, &acc.replace) {
                        (Act::Replace, Some((_, _, true))) => "local credential kept",
                        _ if acc.key.is_some() || acc.account.key.is_some() => "key included",
                        _ => match acc.account.source() {
                            Ok(KeySource::Env) => "environment variable reference",
                            Ok(KeySource::Keychain) => "Keychain reference",
                            _ => "no key: run `nanopi account edit` afterwards",
                        },
                    };
                    return format!(" ({cred})");
                }
            }
            "skill" | "MCP server" if matches!(a, Act::Add | Act::Replace) => return " (live after the next reload/restart)".into(),
            _ => {}
        }
        String::new()
    }

    fn executable(&self) -> bool {
        let live = |g: Group| self.acts(g).iter().any(|(k, _, a)| matches!(a, Act::Add | Act::Replace) && (*k == "skill" || *k == "MCP server"));
        let exec_profile = self.choices.resolved(Group::Profiles) != Choice::Skip
            && self.profiles.iter().any(|p| p.executable && matches!(act(&p.local, self.choices.resolved(Group::Profiles)), Some(Act::Add | Act::Replace)));
        live(Group::Skills) || exec_profile
    }

    /// Every account referenced by a profile being written resolves after
    /// the import (it is here, or is being added/replaced).
    fn check_references(&self, home: &Path) -> Result<(), String> {
        let c = self.choices.resolved(Group::Profiles);
        let store = AccountStore::load_in(home)?;
        let incoming: BTreeSet<&str> = self
            .accounts
            .iter()
            .filter(|a| matches!(act(&a.local, c), Some(Act::Add | Act::Replace)))
            .map(|a| a.id.as_str())
            .collect();
        for p in &self.profiles {
            if !matches!(act(&p.local, c), Some(Act::Add | Act::Replace)) {
                continue;
            }
            for id in &self.bundle.profiles[p.index].accounts {
                if !incoming.contains(id.as_str()) && !store.accounts().contains_key(id) {
                    return Err(format!("profile `{}` needs account `{id}`, which would not exist after this import", p.target));
                }
            }
        }
        Ok(())
    }
}

/// `a, b, c` capped at 12 names.
fn capped(names: impl Iterator<Item = String>) -> String {
    let all: Vec<String> = names.collect();
    let mut s = all.iter().take(12).cloned().collect::<Vec<_>>().join(", ");
    if all.len() > 12 {
        s.push_str(&format!(", … ({} more)", all.len() - 12));
    }
    s
}

// ── validation helpers ───────────────────────────────────────────────

/// The config text for an imported profile, and whether it carries
/// executable settings (hooks/extensions/verify).
fn profile_config_for(target: &str, p: &ProfileEntry) -> Result<(String, bool), String> {
    let bad = || format!("profile `{}` in the backup has an invalid configuration", p.name);
    let mut doc = p.config.parse::<toml_edit::DocumentMut>().map_err(|_| bad())?;
    for key in TRUST_KEYS {
        doc.remove(key);
    }
    if p.managed_key {
        let file = if target == profile::DEFAULT { "~/.nanopi/api_key".to_owned() } else { format!("~/.nanopi/profiles/{target}/api_key") };
        doc["api_key_file"] = toml_edit::value(file);
    }
    let text = doc.to_string();
    toml::from_str::<crate::config::Config>(&text).map_err(|_| bad())?;
    Ok((text, EXEC_KEYS.iter().any(|k| doc.contains_key(k))))
}

fn account_for_import(entry: &AccountEntry) -> Result<(Account, Option<Zeroizing<String>>), String> {
    let id = &entry.id;
    let mut account = entry.account.clone();
    account.key = None;
    account.key_file = None;
    let mut key = None;
    match entry.credential {
        KeySource::File => match &entry.key {
            Some(k) if k.len() <= MAX_KEY_BYTES => key = Some(Zeroizing::new(k.clone())),
            Some(_) => return Err(format!("account `{id}`: key is too large")),
            None => {
                // Valid definition whose file does not exist yet.
                account.key_source = Some(KeySource::File);
                account.key_file = Some(Path::new("accounts").join(format!("{id}-{}.key", crate::util::uuid::v7())));
            }
        },
        KeySource::Plain => match &entry.key {
            Some(k) if k.len() <= MAX_KEY_BYTES => account.key = Some(k.clone()),
            Some(_) => return Err(format!("account `{id}`: key is too large")),
            None => {
                let var: String = id.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
                account.key_source = Some(KeySource::Env);
                account.key_env = Some(format!("NANOPI_{var}_API_KEY"));
            }
        },
        KeySource::Env | KeySource::Keychain => {}
    }
    let mut check = account.clone();
    if key.is_some() {
        check.key_source = Some(KeySource::File);
        check.key_file = Some("accounts/check.key".into());
    }
    check.validate().map_err(|e| format!("account `{id}` in the backup is invalid: {e}"))?;
    if let Some(k) = &mut check.key { k.zeroize(); }
    Ok((account, key))
}

fn validate_skill(s: &SkillEntry) -> Result<(), String> {
    let bad = || format!("skill `{}` in the backup is invalid", shown(&s.name));
    if !fsutil::safe_component(&s.name) || s.name.starts_with('.') || s.files.is_empty() {
        return Err(bad());
    }
    if s.single_file && (!s.name.ends_with(".md") || s.files.len() != 1 || s.files[0].path != s.name) {
        return Err(bad());
    }
    let mut paths = BTreeSet::new();
    for f in &s.files {
        let parts = fsutil::safe_rel_path(&f.path).map_err(|_| bad())?;
        if parts[0] != s.name || (!s.single_file && parts.len() < 2) {
            return Err(bad());
        }
        if !paths.insert(f.path.as_str()) {
            return Err(bad());
        }
        if f.data.len() > MAX_SKILL_FILE_BYTES / 3 * 4 + 4 {
            return Err(bad());
        }
    }
    // A file may not also be used as a directory.
    for p in &paths {
        let prefix = format!("{p}/");
        if paths.iter().any(|q| q.starts_with(&prefix)) {
            return Err(bad());
        }
    }
    Ok(())
}

fn validate_memory(m: &MemoryEntry) -> Result<(), String> {
    let bad = || "backup contains an invalid memory entry".to_string();
    if !MEMORY_KINDS.contains(&m.kind.as_str()) || !crate::memory::valid_id(&m.id) || m.text.len() > MAX_MEMORY_ENTRY_BYTES {
        return Err(bad());
    }
    let entry = crate::memory::Entry::parse(&m.text, PathBuf::from(format!("{}.md", m.id))).ok_or_else(bad)?;
    let dir = match entry.kind {
        crate::memory::Kind::Environment => "environments",
        crate::memory::Kind::Troubleshooting => "troubleshooting",
        crate::memory::Kind::Method => "methods",
    };
    if dir != m.kind || m.text.contains(crate::memory::ENV_OPEN) || m.text.contains(crate::memory::ENV_CLOSE) {
        return Err(bad());
    }
    Ok(())
}

fn read_mcp(home: &Path) -> Result<Option<serde_json::Value>, String> {
    let Some(bytes) = fsutil::read_regular(&home.join("mcp.json"), MAX_MCP_BYTES).map_err(|_| "cannot read mcp.json")? else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes).map(Some).map_err(|_| "the existing mcp.json is not valid JSON".into())
}

fn live_mcp_names(home: &Path) -> Result<BTreeSet<String>, String> {
    Ok(read_mcp(home)?
        .and_then(|v| v.get("mcpServers").and_then(|v| v.as_object()).map(|o| o.keys().cloned().collect()))
        .unwrap_or_default())
}

// ── rollback snapshot ────────────────────────────────────────────────

/// Where and how to seal the rollback snapshot of replaced items.
pub struct SnapshotTo<'a> {
    /// Directory for `nanopi-rollback-YYYYMMDD-HHMMSS.npbak` (the cwd).
    pub dir: &'a Path,
    /// The imported bundle's password (the user just typed it).
    pub password: &'a str,
    pub iterations: u32,
}

/// A normal bundle holding the current local version of every item the
/// plan replaces, with secrets, so `backup import <snapshot>` with
/// "overwrite" puts them back.
fn snapshot_bundle(home: &Path, plan: &ImportPlan) -> Result<Bundle, String> {
    let b = &plan.bundle;
    let mut w = Vec::new();
    let replaced = |g: Group, kind: &str| -> Vec<String> {
        plan.acts(g).into_iter().filter(|(k, _, a)| *k == kind && *a == Act::Replace).map(|(_, n, _)| n).collect()
    };
    let store = AccountStore::load_in(home)?;
    let mut profiles = Vec::new();
    for name in replaced(Group::Profiles, "profile") {
        let path = profile::dir_in(home, &name).join("config.toml");
        if !path.is_file() {
            continue; // only a key file here; it is kept, not replaced
        }
        match export_profile(home, &name, &path, &store, true, &mut w) {
            Ok(Some(p)) => profiles.push(p),
            _ => {
                // Not a valid config: keep its bytes anyway.
                let raw = fsutil::read_regular(&path, MAX_CONFIG_BYTES).ok().flatten().and_then(|b| String::from_utf8(b).ok()).unwrap_or_default();
                profiles.push(ProfileEntry { name, config: raw, managed_key: false, api_key: None, accounts: Vec::new() });
            }
        }
    }
    let accounts = replaced(Group::Profiles, "account")
        .into_iter()
        .filter_map(|id| store.accounts().get(&id).map(|a| export_account(home, &id, a, true, &mut w)))
        .collect();
    let skill_names = replaced(Group::Skills, "skill");
    let skills = if skill_names.is_empty() { Vec::new() } else { export_skills(home, &skill_names, &mut w)? };
    let mut mcp_servers = Vec::new();
    let mcp_names = replaced(Group::Skills, "MCP server");
    if !mcp_names.is_empty() {
        let value = read_mcp(home)?.unwrap_or_default();
        for name in mcp_names {
            if let Some(server) = value.get("mcpServers").and_then(|s| s.get(&name)).and_then(|raw| serde_json::from_value::<McpServer>(raw.clone()).ok()) {
                mcp_servers.push(McpEntry { name, server });
            }
        }
    }
    let mut memory = Vec::new();
    for m in plan.memory.iter().filter(|m| act(&m.local, plan.choices.resolved(Group::Memory)) == Some(Act::Replace)) {
        let Some(path) = &m.existing else { continue };
        let text = fsutil::read_regular(path, MAX_MEMORY_ENTRY_BYTES).ok().flatten().and_then(|b| String::from_utf8(b).ok()).unwrap_or_default();
        let kind = path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("methods").to_owned();
        memory.push(MemoryEntry { kind, id: b.memory[m.index].id.clone(), text });
    }
    let mut sessions = Vec::new();
    for id in replaced(Group::Sessions, "session") {
        let path = home.join("sessions").join(format!("{id}.jsonl"));
        let data = fsutil::read_regular(&path, MAX_SESSION_BYTES)
            .map_err(|_| format!("cannot read session `{id}` for the rollback snapshot"))?
            .and_then(|b| String::from_utf8(b).ok())
            .ok_or_else(|| format!("cannot read session `{id}` for the rollback snapshot"))?;
        sessions.push(SessionFile { id, data });
    }
    Ok(Bundle {
        format: PAYLOAD_FORMAT.into(),
        version: PAYLOAD_VERSION,
        created_at: chrono::Local::now().to_rfc3339(),
        nanopi_version: env!("CARGO_PKG_VERSION").into(),
        includes_secrets: true,
        profiles,
        accounts,
        skills,
        mcp_servers,
        memory,
        sessions,
    })
}

fn write_snapshot(home: &Path, plan: &ImportPlan, to: &SnapshotTo) -> Result<PathBuf, String> {
    let bundle = snapshot_bundle(home, plan)?;
    let plain = Zeroizing::new(serde_json::to_vec(&bundle).map_err(|_| "cannot encode the rollback snapshot")?);
    if plain.len() > MAX_BUNDLE_BYTES {
        return Err("the rollback snapshot would exceed the bundle size limit; overwrite fewer sections".into());
    }
    let packed = crypto::compress(&plain)?;
    let sealed = crypto::seal_packed(&packed, to.password, to.iterations)?;
    let dir = std::path::absolute(to.dir).map_err(|_| "cannot resolve the snapshot directory")?;
    if !std::fs::metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return Err(format!("{} is not a directory", dir.display()));
    }
    fsutil::write_unique(&dir, &timestamped("nanopi-rollback"), EXTENSION, &sealed)
}

// ── apply ────────────────────────────────────────────────────────────

/// Undo log for a partially applied import.
enum Undo {
    /// Created: remove.
    File(PathBuf),
    /// Created directory: remove recursively.
    Tree(PathBuf),
    /// Replaced: put the old bytes back.
    Restore(PathBuf, Zeroizing<Vec<u8>>),
    /// Replaced skill: `aside` holds the original; remove `live`, move it back.
    Swap { live: PathBuf, aside: PathBuf },
}

/// Undo in reverse order. Returns whether every step succeeded.
fn rollback(undo: Vec<Undo>) -> bool {
    let mut ok = true;
    for u in undo.into_iter().rev() {
        let r = match u {
            Undo::File(p) => std::fs::remove_file(p).map_err(|_| ()),
            Undo::Tree(p) => std::fs::remove_dir_all(p).map_err(|_| ()),
            Undo::Restore(p, body) => fsutil::replace_file(&p, &body).map_err(|_| ()),
            Undo::Swap { live, aside } => {
                let removed = match fsutil::kind(&live) {
                    Ok(Kind::Dir) => std::fs::remove_dir_all(&live),
                    Ok(Kind::Missing) => Ok(()),
                    _ => std::fs::remove_file(&live),
                };
                removed.and_then(|_| std::fs::rename(&aside, &live)).map_err(|_| ())
            }
        };
        ok &= r.is_ok();
    }
    ok
}

fn read_old(path: &Path, limit: usize) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
    Ok(fsutil::read_regular(path, limit).map_err(|e| format!("cannot read {}: {e}", path.display()))?.map(Zeroizing::new))
}

/// Replace `path` atomically, recording how to undo it.
fn put(path: &Path, data: &[u8], limit: usize, undo: &mut Vec<Undo>) -> Result<(), String> {
    match read_old(path, limit)? {
        Some(old) => {
            fsutil::replace_file(path, data)?;
            undo.push(Undo::Restore(path.to_owned(), old));
        }
        None => {
            fsutil::write_new(path, data, false)?;
            undo.push(Undo::File(path.to_owned()));
        }
    }
    Ok(())
}

/// Write everything in `plan`. Before replacing anything, saves a rollback
/// snapshot (see [`SnapshotTo`]). On failure everything written is undone.
pub fn apply_import(home: &Path, plan: ImportPlan, to: &SnapshotTo, progress: &mut dyn FnMut(Phase)) -> Result<Vec<String>, String> {
    apply_import_report(home, plan, to, progress).map(|r| r.lines)
}

/// [`apply_import`], also returning the rollback snapshot path.
pub fn apply_import_report(home: &Path, plan: ImportPlan, to: &SnapshotTo, progress: &mut dyn FnMut(Phase)) -> Result<ImportReport, String> {
    plan.check_references(home)?;
    let mut lines = Vec::new();
    let snapshot = if plan.replacements() > 0 {
        progress(Phase::Snapshot);
        let path = write_snapshot(home, &plan, to)?;
        lines.push(format!(
            "Rollback snapshot of the {} replaced item(s) (encrypted with this backup's password): {}",
            plan.replacements(),
            path.display()
        ));
        Some(path)
    } else {
        None
    };
    progress(Phase::Applying);
    let mut undo = Vec::new();
    let mut asides = Vec::new();
    match apply_inner(home, &plan, &mut undo, &mut asides) {
        Ok(done) => {
            for a in asides {
                let _ = if a.is_dir() { std::fs::remove_dir_all(&a) } else { std::fs::remove_file(&a) };
            }
            lines.extend(done);
            Ok(ImportReport { snapshot, lines })
        }
        Err(e) => {
            if rollback(undo) {
                if let Some(p) = snapshot {
                    let _ = std::fs::remove_file(p);
                }
                Err(format!("{e} (import rolled back; nothing was changed)"))
            } else {
                let keep = snapshot.map_or(String::new(), |p| format!("; the rollback snapshot {} holds the replaced items", p.display()));
                Err(format!("{e} (rollback was incomplete{keep})"))
            }
        }
    }
}

fn apply_inner(home: &Path, plan: &ImportPlan, undo: &mut Vec<Undo>, asides: &mut Vec<PathBuf>) -> Result<Vec<String>, String> {
    let b = &plan.bundle;
    let mut lines = Vec::new();
    fsutil::ensure_dir(home)?;
    let choice = |g| plan.choices.resolved(g);

    // Accounts first: profiles may reference them.
    let c = choice(Group::Profiles);
    let mut entries = Vec::new();
    let mut replace = BTreeSet::new();
    for a in &plan.accounts {
        match act(&a.local, c) {
            Some(Act::Add) => entries.push((a.id.clone(), a.account.clone(), a.key.as_ref().map(|k| k.to_string()))),
            Some(Act::Replace) => {
                let (def, key, _) = a.replace.as_ref().ok_or("internal: missing replacement account")?;
                entries.push((a.id.clone(), def.clone(), key.as_ref().map(|k| k.to_string())));
                replace.insert(a.id.clone());
            }
            _ => {}
        }
    }
    if !entries.is_empty() {
        let path = home.join("accounts.toml");
        let original = read_old(&path, 4 * 1024 * 1024)?;
        let ids: Vec<String> = entries.iter().map(|e| e.0.clone()).collect();
        let keys = AccountStore::import_replacing_in(home, entries, &replace)?;
        undo.push(match original {
            Some(body) => Undo::Restore(path, body),
            None => Undo::File(path),
        });
        undo.extend(keys.into_iter().map(Undo::File));
        let added: Vec<&String> = ids.iter().filter(|i| !replace.contains(*i)).collect();
        if !added.is_empty() { lines.push(format!("Imported accounts: {}", list(added))); }
        if !replace.is_empty() { lines.push(format!("Replaced accounts: {}", list(&replace))); }
    }

    for p in &plan.profiles {
        let a = act(&p.local, c);
        if !matches!(a, Some(Act::Add | Act::Replace)) {
            continue;
        }
        let dir = profile::dir_in(home, &p.target);
        if p.target != profile::DEFAULT {
            fsutil::ensure_dir(&profile::profiles_dir(home))?;
            if a == Some(Act::Add) {
                fsutil::create_dir(&dir)?;
                undo.push(Undo::Tree(dir.clone()));
            }
        }
        if let Some(key) = &p.key {
            put(&dir.join("api_key"), key.as_bytes(), MAX_KEY_BYTES, undo)?;
        }
        let config = if a == Some(Act::Replace) { p.replace_config.as_deref().ok_or("internal: missing replacement config")? } else { &p.config };
        put(&dir.join("config.toml"), config.as_bytes(), MAX_CONFIG_BYTES, undo)?;
        let verb = if a == Some(Act::Replace) { "Replaced" } else { "Imported" };
        lines.push(format!("{verb} profile `{}` (not activated).", p.target));
    }

    // Memory, under its lock, then the index.
    let c = choice(Group::Memory);
    let todo: Vec<(&Indexed, Act)> = plan.memory.iter().filter_map(|m| act(&m.local, c).filter(|a| matches!(a, Act::Add | Act::Replace)).map(|a| (m, a))).collect();
    if !todo.is_empty() {
        let store = crate::memory::Store::at(home);
        let _lock = store.lock(".lock").map_err(|e| format!("cannot lock memory: {e}"))?;
        let (mut added, mut replaced) = (0, 0);
        for (m, a) in todo {
            let e = &b.memory[m.index];
            let path = store.root.join("library").join(&e.kind).join(format!("{}.md", e.id));
            match (a, &m.existing) {
                (Act::Replace, Some(old)) if *old != path => {
                    fsutil::write_new(&path, e.text.as_bytes(), false)?;
                    undo.push(Undo::File(path));
                    let body = read_old(old, MAX_MEMORY_ENTRY_BYTES)?.ok_or("memory entry vanished during import")?;
                    std::fs::remove_file(old).map_err(|_| format!("cannot replace memory entry `{}`", e.id))?;
                    undo.push(Undo::Restore(old.clone(), body));
                    replaced += 1;
                }
                (Act::Replace, _) => {
                    put(&path, e.text.as_bytes(), MAX_MEMORY_ENTRY_BYTES, undo)?;
                    replaced += 1;
                }
                _ => {
                    fsutil::write_new(&path, e.text.as_bytes(), false)?;
                    undo.push(Undo::File(path));
                    added += 1;
                }
            }
        }
        let index = store.root.join("MEMORY.md");
        match read_old(&index, 16 * 1024 * 1024)? {
            Some(old) => undo.push(Undo::Restore(index, old)),
            None => undo.push(Undo::File(index)),
        }
        store.write_index_with(&store.state(), &crate::memory::Policy::default()).map_err(|e| format!("cannot update memory index: {e}"))?;
        lines.push(format!("Memory: {added} entries added, {replaced} replaced; index rebuilt."));
    }

    // Skills: new ones are written in place; replaced ones are staged
    // complete, then swapped in with two renames.
    let c = choice(Group::Skills);
    let skill_todo: Vec<(&SkillEntry, Act)> = plan.skills.iter().filter_map(|s| act(&s.local, c).filter(|a| matches!(a, Act::Add | Act::Replace)).map(|a| (&b.skills[s.index], a))).collect();
    if !skill_todo.is_empty() {
        let root = home.join("skills");
        fsutil::ensure_dir(&root)?;
        let (mut added, mut replaced) = (Vec::new(), Vec::new());
        for (s, a) in skill_todo {
            if a == Act::Add {
                write_skill(&root, s, undo)?;
                added.push(s.name.clone());
                continue;
            }
            let stage = root.join(format!(".nanopi-import-{}", crate::util::uuid::v7()));
            fsutil::create_dir(&stage)?;
            // The stage is removed as a whole on failure; no undo log needed.
            if let Err(e) = write_skill(&stage, s, &mut Vec::new()) {
                let _ = std::fs::remove_dir_all(&stage);
                return Err(e);
            }
            let live = root.join(&s.name);
            let aside = root.join(format!(".nanopi-replaced-{}", crate::util::uuid::v7()));
            let swapped = std::fs::rename(&live, &aside).and_then(|_| {
                std::fs::rename(stage.join(&s.name), &live).inspect_err(|_| {
                    let _ = std::fs::rename(&aside, &live);
                })
            });
            let _ = std::fs::remove_dir_all(&stage);
            swapped.map_err(|e| format!("cannot replace skill `{}`: {e}", shown(&s.name)))?;
            undo.push(Undo::Swap { live, aside: aside.clone() });
            asides.push(aside);
            replaced.push(s.name.clone());
        }
        if !added.is_empty() { lines.push(format!("Installed skills: {} (available after the next reload/restart)", list(&added))); }
        if !replaced.is_empty() { lines.push(format!("Replaced skills: {} (available after the next reload/restart)", list(&replaced))); }
    }

    let servers: Vec<(&McpEntry, bool)> = plan
        .mcp
        .iter()
        .filter_map(|m| match act(&m.local, c) {
            Some(Act::Add) => Some((&b.mcp_servers[m.index], false)),
            Some(Act::Replace) => Some((&b.mcp_servers[m.index], true)),
            _ => None,
        })
        .collect();
    if !servers.is_empty() {
        install_mcp(home, &servers, undo)?;
        let names = |r: bool| servers.iter().filter(|(_, x)| *x == r).map(|(m, _)| m.name.clone()).collect::<Vec<_>>();
        if !names(false).is_empty() { lines.push(format!("Added MCP servers to mcp.json: {} (connect after the next reload/restart)", list(names(false)))); }
        if !names(true).is_empty() { lines.push(format!("Replaced MCP servers in mcp.json: {} (connect after the next reload/restart)", list(names(true)))); }
    }

    // Sessions.
    let c = choice(Group::Sessions);
    let todo: Vec<(&SessionFile, Act)> = plan.sessions.iter().filter_map(|s| act(&s.local, c).filter(|a| matches!(a, Act::Add | Act::Replace)).map(|a| (&b.sessions[s.index], a))).collect();
    if !todo.is_empty() {
        let root = home.join("sessions");
        fsutil::ensure_dir(&root)?;
        // Re-check: a session may have become active since planning.
        let active = active_sessions(home);
        let (mut added, mut replaced) = (0, 0);
        for (f, a) in todo {
            let path = root.join(format!("{}.jsonl", f.id));
            if a == Act::Replace {
                if active.contains(&f.id) {
                    return Err(format!("session `{}` became active during the import; it is never replaced", f.id));
                }
                put(&path, f.data.as_bytes(), MAX_SESSION_BYTES, undo)?;
                replaced += 1;
            } else {
                fsutil::write_new(&path, f.data.as_bytes(), false)?;
                undo.push(Undo::File(path));
                added += 1;
            }
        }
        lines.push(format!("Sessions: {added} added, {replaced} replaced (listed by /resume in their original directories)."));
    }

    lines.push("The running session was not reloaded; imported data takes effect on the next reload/restart. No profile was activated.".into());
    Ok(lines)
}

/// Write one skill's files under `root` (a directory skill gets its own
/// new folder), recording undo steps.
fn write_skill(root: &Path, s: &SkillEntry, undo: &mut Vec<Undo>) -> Result<(), String> {
    let top = root.join(&s.name);
    if !s.single_file {
        fsutil::create_dir(&top)?;
        undo.push(Undo::Tree(top));
    }
    for f in &s.files {
        let parts = fsutil::safe_rel_path(&f.path)?;
        let data = Zeroizing::new(B64.decode(f.data.as_bytes()).map_err(|_| format!("skill `{}` has corrupt data", shown(&s.name)))?);
        if data.len() > MAX_SKILL_FILE_BYTES {
            return Err(format!("skill `{}` has an oversized file", shown(&s.name)));
        }
        let path = fsutil::prepare_parents(root, &parts)?;
        fsutil::write_new(&path, &data, f.executable)?;
        if s.single_file {
            undo.push(Undo::File(path));
        }
    }
    Ok(())
}

/// Add (or, when flagged, replace) servers by name in `mcp.json`; every
/// other entry and key is kept.
fn install_mcp(home: &Path, servers: &[(&McpEntry, bool)], undo: &mut Vec<Undo>) -> Result<(), String> {
    let path = home.join("mcp.json");
    let original = read_old(&path, MAX_MCP_BYTES)?;
    let mut value: serde_json::Value = match &original {
        Some(bytes) => serde_json::from_slice(bytes).map_err(|_| "the existing mcp.json is not valid JSON")?,
        None => serde_json::json!({}),
    };
    let obj = value.as_object_mut().ok_or("the existing mcp.json is not a JSON object")?;
    let list = obj.entry("mcpServers").or_insert_with(|| serde_json::json!({}));
    let list = list.as_object_mut().ok_or("mcpServers in mcp.json is not an object")?;
    for (m, replace) in servers {
        if list.contains_key(&m.name) && !replace {
            return Err(format!("MCP server `{}` already exists in mcp.json", shown(&m.name)));
        }
        list.insert(m.name.clone(), serde_json::to_value(&m.server).map_err(|_| "cannot encode an MCP server")?);
    }
    let text = Zeroizing::new(serde_json::to_string_pretty(&value).map_err(|_| "cannot encode mcp.json")?);
    match original {
        Some(body) => {
            let old = std::str::from_utf8(&body).map_err(|_| "mcp.json is not UTF-8")?;
            crate::migration::backup_preserving_existing(&path, old).map_err(|_| "cannot back up mcp.json")?;
            fsutil::replace_file(&path, text.as_bytes())?;
            undo.push(Undo::Restore(path, body));
        }
        None => {
            fsutil::write_new(&path, text.as_bytes(), false)?;
            undo.push(Undo::File(path));
        }
    }
    Ok(())
}
