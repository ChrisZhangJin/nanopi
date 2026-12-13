//! Versioned, encrypted backup of nanopi's global user data.
//!
//! `nanopi backup export|import` and the TUI's `/backup export|import`
//! both drive this module; neither has any backup logic of its own.
//!
//! **What is covered** (each a selectable section): profiles (their saved
//! config and their wizard-managed `api_key`), provider
//! accounts (always pulled in when a selected profile references them),
//! user skills (whole directories under `<home>/skills`), the global MCP
//! server list (`mcp.json`, as a typed projection), long-term memory
//! (the `memory/library` entries — never daily notes) and, only when asked
//! for, sessions (`sessions/<id>.jsonl` conversation files; never worker
//! transcripts, which live in agent folders).
//!
//! **Secrets.** Every bundle is encrypted and authenticated with a
//! password (see [`crypto`]); there is no plaintext format. Secret
//! *values* — key files, inline keys, literal MCP `env`/header values,
//! credentials in MCP URLs and environment-kind memory — are included by
//! default so a backup restores faithfully; `--without-secrets` leaves
//! them out (bundles from older versions never had them unless asked, and
//! cannot be repaired after the fact). Environment variables and
//! Keychain items are never read: accounts that use them keep the
//! reference and the summary says so. Only key files nanopi manages
//! (`accounts/…` for accounts, the profile folder's own `api_key` for
//! legacy profiles) are ever copied; any other referenced file stays a
//! reference.
//!
//! **Import is review-first** (see [`import`]). [`plan_import`] validates
//! every name and path, bounds every size, and compares every item with
//! what is already here *before* anything is written. Per group
//! (profiles+accounts, skills+MCP, memory, sessions) the user picks skip,
//! merge (add what is missing, keep what exists) or overwrite (replace
//! same-name items; never delete unrelated ones). [`ImportPlan::summary`]
//! is a fixed, redacted description of the result. [`apply_import`] first
//! saves an encrypted rollback snapshot of everything it will replace,
//! then writes, and restores every byte it touched if a later step fails.
//! Trust flags (`[trust]`, `[sudo]`,
//! memory disclosure grants) are never imported and no profile is
//! activated. Executable configuration — skills, MCP servers, and a
//! profile's hooks/extensions/verify commands — is installed to its normal
//! live location; the preview says so, and the user's typed confirmation
//! is the trust decision. Nothing is executed during import and running
//! sessions are never reloaded: it takes effect on the next reload/restart.

pub mod cli;
pub mod crypto;
mod fsutil;
pub mod import;

pub use import::{
    apply_import, apply_import_report, plan_import, Choice, Choices, Group, GroupCounts,
    ImportPlan, ImportReport, ItemStatus, Outcome, PlanItem, PlanTotals, SnapshotTo,
};

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::account::{Account, AccountStore, KeySource};
use crate::profile;

use fsutil::Kind;

const PAYLOAD_FORMAT: &str = "nanopi-backup-payload";
const PAYLOAD_VERSION: u32 = 1;

/// Hard bounds on untrusted (and exported) data.
const MAX_BUNDLE_BYTES: usize = 256 * 1024 * 1024;
const MAX_SESSION_BYTES: usize = 32 * 1024 * 1024;
const MAX_CONFIG_BYTES: usize = 256 * 1024;
const MAX_KEY_BYTES: usize = 64 * 1024;
const MAX_SKILL_FILE_BYTES: usize = 8 * 1024 * 1024;
const MAX_SKILL_FILES: usize = 10_000;
const MAX_MCP_BYTES: usize = 1024 * 1024;
const MAX_MEMORY_ENTRY_BYTES: usize = 32 * 1024;
const MAX_ITEMS: usize = 10_000;

/// Profile keys that are trust/permission grants: never exported or imported.
const TRUST_KEYS: &[&str] = &["trust", "sudo", "memory_disclosure", "memory_full_endpoint"];
/// Profile keys that make nanopi run something (called out in the preview).
const EXEC_KEYS: &[&str] = &["hooks", "extensions", "verify"];
const MEMORY_KINDS: &[&str] = &["environments", "troubleshooting", "methods"];

// ── selections ───────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sections {
    pub profiles: bool,
    pub accounts: bool,
    pub skills: bool,
    pub mcp: bool,
    pub memory: bool,
    /// Conversation files. Never part of `all`: export needs an explicit
    /// `--include-sessions` (or `--only sessions`).
    pub sessions: bool,
}

impl Default for Sections {
    fn default() -> Self {
        Self::all()
    }
}

impl Sections {
    pub const NAMES: &'static str = "profiles, accounts, skills, mcp, memory, sessions, all";

    /// Every section except sessions.
    pub fn all() -> Self {
        Self {
            profiles: true,
            accounts: true,
            skills: true,
            mcp: true,
            memory: true,
            sessions: false,
        }
    }

    /// Every section including sessions (what import considers by default).
    pub fn everything() -> Self {
        Self {
            sessions: true,
            ..Self::all()
        }
    }

    const NONE: Self = Self {
        profiles: false,
        accounts: false,
        skills: false,
        mcp: false,
        memory: false,
        sessions: false,
    };

    /// `profiles,skills` → just those. `all` selects everything but sessions.
    pub fn parse(list: &str) -> Result<Self, String> {
        let mut s = Self::NONE;
        for word in list.split(',').map(str::trim).filter(|w| !w.is_empty()) {
            match word {
                "all" => {
                    s = Self {
                        sessions: s.sessions,
                        ..Self::all()
                    }
                }
                "sessions" | "session" => s.sessions = true,
                "profiles" | "profile" => s.profiles = true,
                "accounts" | "account" => s.accounts = true,
                "skills" | "skill" => s.skills = true,
                "mcp" => s.mcp = true,
                "memory" => s.memory = true,
                other => {
                    return Err(format!(
                        "unknown backup section `{}` (use {})",
                        shown(other),
                        Self::NAMES
                    ))
                }
            }
        }
        if s == Self::NONE {
            return Err(format!("select at least one section ({})", Self::NAMES));
        }
        Ok(s)
    }
}

#[derive(Clone, Debug)]
pub struct ExportOptions {
    pub sections: Sections,
    /// Profile names to export; empty means all.
    pub profiles: Vec<String>,
    /// Top-level skill names to export; empty means all.
    pub skills: Vec<String>,
    /// Include secret values (the default: bundles are always encrypted,
    /// and a backup is only a faithful restore with its credentials).
    /// `--without-secrets` turns it off.
    pub include_secrets: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            sections: Sections::default(),
            profiles: Vec::new(),
            skills: Vec::new(),
            include_secrets: true,
        }
    }
}

impl ExportOptions {
    /// Defaults, but leaving every secret value out (`--without-secrets`).
    #[cfg(test)]
    pub fn without_secrets() -> Self {
        Self {
            include_secrets: false,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug)]
pub struct ImportOptions {
    /// Sections considered at all (`--only`); default: everything.
    pub sections: Sections,
    /// `(from, to)` profile renames, e.g. to import `default` under a new name.
    pub renames: Vec<(String, String)>,
    /// Per-group skip/merge/overwrite; `None` = ask (interactive) or merge.
    pub choices: Choices,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            sections: Sections::everything(),
            renames: Vec::new(),
            choices: Choices::default(),
        }
    }
}

/// Parse `from=to`.
pub fn parse_rename(s: &str) -> Result<(String, String), String> {
    let (a, b) = s.split_once('=').ok_or("use --rename-profile FROM=TO")?;
    profile::validate_name(a)?;
    profile::validate_name(b)?;
    Ok((a.to_owned(), b.to_owned()))
}

// ── bundle model ─────────────────────────────────────────────────────
//
// No `Debug` on anything holding a secret.

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    format: String,
    version: u32,
    created_at: String,
    nanopi_version: String,
    includes_secrets: bool,
    #[serde(default)]
    profiles: Vec<ProfileEntry>,
    #[serde(default)]
    accounts: Vec<AccountEntry>,
    #[serde(default)]
    skills: Vec<SkillEntry>,
    #[serde(default)]
    mcp_servers: Vec<McpEntry>,
    #[serde(default)]
    memory: Vec<MemoryEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sessions: Vec<SessionFile>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileEntry {
    name: String,
    /// Saved config text with trust keys removed (and inline `api_key`
    /// removed unless secrets were included).
    config: String,
    /// `api_key_file` pointed at the profile's own wizard-managed key.
    managed_key: bool,
    /// That key's content (only with secrets).
    api_key: Option<String>,
    /// Account ids this profile references.
    accounts: Vec<String>,
}

impl Drop for ProfileEntry {
    fn drop(&mut self) {
        self.config.zeroize();
        if let Some(k) = &mut self.api_key {
            k.zeroize();
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountEntry {
    id: String,
    /// Definition without any credential value or key file locator.
    account: Account,
    credential: KeySource,
    /// Key value for `file`/`plain` credentials (only with secrets).
    key: Option<String>,
}

impl Drop for AccountEntry {
    fn drop(&mut self) {
        if let Some(k) = &mut self.key {
            k.zeroize();
        }
        if let Some(k) = &mut self.account.key {
            k.zeroize();
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillEntry {
    name: String,
    /// A flat `<name>.md` file rather than a directory.
    single_file: bool,
    files: Vec<FileEntry>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileEntry {
    path: String,
    executable: bool,
    data: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct McpEntry {
    name: String,
    server: McpServer,
}

/// The typed projection of one `mcpServers` entry. Unknown keys in the
/// source file are dropped on export.
#[derive(Clone, Default, Serialize, Deserialize)]
struct McpServer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    transport: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    headers: BTreeMap<String, String>,
}

impl Drop for McpServer {
    fn drop(&mut self) {
        for v in self.env.values_mut().chain(self.headers.values_mut()) {
            v.zeroize();
        }
        if let Some(u) = &mut self.url {
            u.zeroize();
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MemoryEntry {
    kind: String,
    id: String,
    text: String,
}

impl Drop for MemoryEntry {
    fn drop(&mut self) {
        self.text.zeroize();
    }
}

/// One `sessions/<id>.jsonl` file, verbatim.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionFile {
    id: String,
    data: String,
}

impl Drop for SessionFile {
    fn drop(&mut self) {
        self.data.zeroize();
    }
}

/// A user-supplied or bundle-supplied name made safe to print: control
/// characters replaced and length capped.
fn shown(s: &str) -> String {
    let mut out: String = s
        .chars()
        .take(64)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    if s.chars().count() > 64 {
        out.push('…');
    }
    out
}

fn list(names: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    let v: Vec<String> = names.into_iter().map(|n| shown(n.as_ref())).collect();
    if v.is_empty() {
        "none".into()
    } else {
        v.join(", ")
    }
}

// ── export ───────────────────────────────────────────────────────────

/// What `export` produced, for display. Never contains a secret value.
/// The last line names the written file by its absolute path.
#[derive(Debug)]
pub struct ExportReport {
    pub path: PathBuf,
    pub lines: Vec<String>,
}

/// File name extension of backup bundles.
pub const EXTENSION: &str = "npbak";

/// One step of an export or import, reported as it starts. Sizes are
/// real byte counts known at that point; there are no percentages to fake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    // export
    Collecting,
    Compressing { bytes: usize },
    Encrypting { bytes: usize },
    Writing { bytes: usize },
    // import: reading the bundle
    Reading { bytes: usize },
    Decrypting { bytes: usize },
    Decompressing { bytes: usize },
    Checking,
    // import: applying
    Snapshot,
    Applying,
}

impl Phase {
    /// Steps in the export and in reading an import.
    pub const COUNT: usize = 4;

    /// 1-based position for `[n/4]`; `None` for the apply steps.
    pub fn step(self) -> Option<usize> {
        match self {
            Self::Collecting | Self::Reading { .. } => Some(1),
            Self::Compressing { .. } | Self::Decrypting { .. } => Some(2),
            Self::Encrypting { .. } | Self::Decompressing { .. } => Some(3),
            Self::Writing { .. } | Self::Checking => Some(4),
            Self::Snapshot | Self::Applying => None,
        }
    }

    /// e.g. `[2/4] Compressing 3.1 MiB…`
    pub fn describe(self) -> String {
        let what = match self {
            Self::Collecting => {
                "Collecting profiles, accounts, skills, MCP, memory and sessions…".to_string()
            }
            Self::Compressing { bytes } => format!("Compressing {}…", human_bytes(bytes)),
            Self::Encrypting { bytes } => {
                format!("Deriving key and encrypting {}…", human_bytes(bytes))
            }
            Self::Writing { bytes } => format!("Writing {}…", human_bytes(bytes)),
            Self::Reading { bytes } => format!("Reading {}…", human_bytes(bytes)),
            Self::Decrypting { bytes } => {
                format!("Deriving key and decrypting {}…", human_bytes(bytes))
            }
            Self::Decompressing { bytes } => format!("Decompressing {}…", human_bytes(bytes)),
            Self::Checking => "Validating contents and comparing with this machine…".to_string(),
            Self::Snapshot => "Saving the rollback snapshot…".to_string(),
            Self::Applying => "Applying the import…".to_string(),
        };
        match self.step() {
            Some(n) => format!("[{n}/{}] {what}", Self::COUNT),
            None => what,
        }
    }
}

pub(crate) fn human_bytes(n: usize) -> String {
    const KIB: f64 = 1024.0;
    let f = n as f64;
    if f < KIB {
        format!("{n} B")
    } else if f < KIB * KIB {
        format!("{:.1} KiB", f / KIB)
    } else {
        format!("{:.1} MiB", f / (KIB * KIB))
    }
}

/// `nanopi-backup-YYYYMMDD-HHMMSS` in local time.
fn default_stem() -> String {
    timestamped("nanopi-backup")
}

fn timestamped(prefix: &str) -> String {
    format!("{prefix}-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"))
}

/// Build, compress, encrypt and write a new backup into `dir` as
/// `<stem>[-N].npbak`; never replaces an existing file. `progress` hears
/// each phase as it starts. Returns a redacted summary ending with the
/// absolute path.
pub(crate) fn export_with_iterations(
    home: &Path,
    dir: &Path,
    stem: &str,
    opts: &ExportOptions,
    password: &str,
    iterations: u32,
    progress: &mut dyn FnMut(Phase),
) -> Result<ExportReport, String> {
    crypto::check_password(password)?;
    let dir = std::path::absolute(dir).map_err(|_| "cannot resolve the output directory")?;
    // The working directory itself may be reached through a symlink.
    if !std::fs::metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return Err(format!("{} is not a directory", dir.display()));
    }
    progress(Phase::Collecting);
    let (bundle, mut warnings) = collect(home, opts)?;
    let plain = Zeroizing::new(serde_json::to_vec(&bundle).map_err(|_| "cannot encode backup")?);
    if plain.len() > MAX_BUNDLE_BYTES {
        return Err(format!(
            "backup is larger than the {} limit; export fewer sections",
            human_bytes(MAX_BUNDLE_BYTES)
        ));
    }
    progress(Phase::Compressing { bytes: plain.len() });
    let packed = crypto::compress(&plain)?;
    drop(plain);
    progress(Phase::Encrypting {
        bytes: packed.len(),
    });
    let sealed = crypto::seal_packed(&packed, password, iterations)?;
    drop(packed);
    progress(Phase::Writing {
        bytes: sealed.len(),
    });
    let path = fsutil::write_unique(&dir, stem, EXTENSION, &sealed)?;
    let mut lines = bundle_summary(&bundle);
    lines.append(&mut warnings);
    lines.push(format!(
        "Backup written ({}, compressed and encrypted): {}",
        human_bytes(sealed.len()),
        path.display()
    ));
    Ok(ExportReport { path, lines })
}

fn collect(home: &Path, opts: &ExportOptions) -> Result<(Bundle, Vec<String>), String> {
    let mut warnings = Vec::new();
    let secrets = opts.include_secrets;
    let store = if opts.sections.profiles || opts.sections.accounts {
        AccountStore::load_in(home)?
    } else {
        AccountStore::default()
    };

    let mut profiles = Vec::new();
    let mut needed_accounts = BTreeSet::new();
    if opts.sections.profiles {
        let names = if opts.profiles.is_empty() {
            profile::list_in(home)
        } else {
            for n in &opts.profiles {
                profile::validate_name(n)?;
                if !profile::config_path_in(home, n).is_file() {
                    return Err(format!("no saved configuration for profile `{n}`"));
                }
            }
            opts.profiles.clone()
        };
        for name in names {
            let path = profile::config_path_in(home, &name);
            if !path.exists() {
                continue; // `default` without a config.toml: nothing to save
            }
            if let Some(entry) = export_profile(home, &name, &path, &store, secrets, &mut warnings)?
            {
                needed_accounts.extend(entry.accounts.iter().cloned());
                profiles.push(entry);
            }
        }
    }

    let mut accounts = Vec::new();
    let ids: Vec<String> = if opts.sections.accounts {
        store.accounts().keys().cloned().collect()
    } else {
        needed_accounts.iter().cloned().collect()
    };
    if !opts.sections.accounts && !ids.is_empty() {
        warnings.push(format!(
            "note: included accounts required by the selected profiles: {}",
            list(&ids)
        ));
    }
    let mut omitted = BTreeSet::new();
    for id in ids {
        let Some(account) = store.accounts().get(&id) else {
            continue;
        };
        if !secrets && credential_url(&account.base_url) {
            warnings.push(format!(
                "account `{id}` omitted: its base_url has a query or fragment (--without-secrets)"
            ));
            omitted.insert(id);
            continue;
        }
        accounts.push(export_account(home, &id, account, secrets, &mut warnings));
    }
    // A profile is only useful with its accounts.
    profiles.retain(|p| {
        let keep = !p.accounts.iter().any(|a| omitted.contains(a));
        if !keep {
            warnings.push(format!(
                "profile `{}` omitted: it depends on an omitted account",
                p.name
            ));
        }
        keep
    });
    if !opts.sections.accounts {
        let needed: BTreeSet<&String> = profiles.iter().flat_map(|p| &p.accounts).collect();
        accounts.retain(|a| needed.contains(&a.id));
    }

    let skills = if opts.sections.skills {
        export_skills(home, &opts.skills, &mut warnings)?
    } else {
        Vec::new()
    };
    let mcp_servers = if opts.sections.mcp {
        export_mcp(home, secrets, &mut warnings)?
    } else {
        Vec::new()
    };
    let memory = if opts.sections.memory {
        export_memory(home, secrets, &mut warnings)?
    } else {
        Vec::new()
    };
    let sessions = if opts.sections.sessions {
        export_sessions(home, &mut warnings)?
    } else {
        Vec::new()
    };
    if opts.sections.sessions {
        warnings.push(
            "WARNING: sessions are full conversation transcripts and may contain sensitive content (code, tool output, pasted secrets); \
             the backup password is their only protection. Worker transcripts are never included."
                .into(),
        );
    }

    Ok((
        Bundle {
            format: PAYLOAD_FORMAT.into(),
            version: PAYLOAD_VERSION,
            created_at: chrono::Local::now().to_rfc3339(),
            nanopi_version: env!("CARGO_PKG_VERSION").into(),
            includes_secrets: secrets,
            profiles,
            accounts,
            skills,
            mcp_servers,
            memory,
            sessions,
        },
        warnings,
    ))
}

/// Top-level `sessions/<id>.jsonl` files: user conversations. Worker
/// transcripts live in agent folders and are never read; the `active`
/// pointer file is machine-local and skipped.
fn export_sessions(home: &Path, warnings: &mut Vec<String>) -> Result<Vec<SessionFile>, String> {
    let root = home.join("sessions");
    match fsutil::kind(&root).map_err(|_| "cannot inspect the sessions directory")? {
        Kind::Missing => return Ok(Vec::new()),
        Kind::Dir => {}
        _ => return Err("the sessions directory is not a plain directory".into()),
    }
    let mut ids: Vec<String> = std::fs::read_dir(&root)
        .map_err(|_| "cannot read the sessions directory")?
        .flatten()
        .filter_map(|e| {
            e.file_name()
                .to_str()?
                .strip_suffix(".jsonl")
                .map(str::to_owned)
        })
        .filter(|id| crate::session::validate_session_id(id).is_ok())
        .collect();
    ids.sort();
    let mut out = Vec::new();
    for id in ids {
        let path = root.join(format!("{id}.jsonl"));
        let data = match fsutil::read_regular(&path, MAX_SESSION_BYTES) {
            Ok(Some(d)) => Zeroizing::new(d),
            Ok(None) => continue,
            Err(_) => {
                warnings.push(format!(
                    "session `{id}` skipped: not a regular file or larger than {}",
                    human_bytes(MAX_SESSION_BYTES)
                ));
                continue;
            }
        };
        let Ok(text) = std::str::from_utf8(&data) else {
            warnings.push(format!("session `{id}` skipped: not UTF-8"));
            continue;
        };
        if validate_session_text(text).is_err() {
            warnings.push(format!("session `{id}` skipped: no valid session header"));
            continue;
        }
        if out.len() >= MAX_ITEMS {
            return Err("too many sessions".into());
        }
        out.push(SessionFile {
            id,
            data: text.to_owned(),
        });
    }
    Ok(out)
}

/// A session file must start with a session header line.
fn validate_session_text(text: &str) -> Result<(), String> {
    let first = text.lines().next().unwrap_or("");
    match serde_json::from_str::<crate::session::SessionEntry>(first) {
        Ok(crate::session::SessionEntry::Header { .. }) if !text.contains('\0') => Ok(()),
        _ => Err("invalid session file".into()),
    }
}

/// Every string value in a TOML tree.
fn strings(v: &toml::Value, out: &mut Vec<String>) {
    match v {
        toml::Value::String(s) => out.push(s.clone()),
        toml::Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
        toml::Value::Table(t) => t.values().for_each(|x| strings(x, out)),
        _ => {}
    }
}

/// Account ids a profile references through `account/model` strings.
fn referenced_accounts(text: &str, known: &dyn Fn(&str) -> bool) -> Vec<String> {
    let Ok(value) = text.parse::<toml::Value>() else {
        return Vec::new();
    };
    let mut all = Vec::new();
    strings(&value, &mut all);
    let mut ids: BTreeSet<String> = BTreeSet::new();
    for s in all {
        if let Some((id, _)) = s.split_once('/') {
            if crate::account::validate_id(id).is_ok() && known(id) {
                ids.insert(id.to_owned());
            }
        }
    }
    ids.into_iter().collect()
}

fn export_profile(
    home: &Path,
    name: &str,
    path: &Path,
    store: &AccountStore,
    secrets: bool,
    warnings: &mut Vec<String>,
) -> Result<Option<ProfileEntry>, String> {
    let bad = || format!("profile `{name}`: cannot read a valid configuration");
    let bytes = Zeroizing::new(
        fsutil::read_following(path, MAX_CONFIG_BYTES)
            .map_err(|_| bad())?
            .ok_or_else(bad)?,
    );
    let text = Zeroizing::new(String::from_utf8(bytes.to_vec()).map_err(|_| bad())?);
    // Validate without surfacing TOML diagnostics (they echo source lines).
    toml::from_str::<crate::config::Config>(&text).map_err(|_| bad())?;
    let mut doc = text.parse::<toml_edit::DocumentMut>().map_err(|_| bad())?;
    for key in TRUST_KEYS {
        if doc.remove(key).is_some() {
            warnings.push(format!(
                "profile `{name}`: `{key}` is a trust setting and was not exported"
            ));
        }
    }
    if doc.contains_key("api_key") && !secrets {
        doc.remove("api_key");
        warnings.push(format!(
            "profile `{name}`: inline api_key omitted (--without-secrets)"
        ));
    }
    if !secrets {
        let value: toml::Value = doc.to_string().parse().map_err(|_| bad())?;
        if ambiguous_config(&value, "") {
            warnings.push(format!(
                "profile `{name}` omitted: it has a credential-like setting or a URL with credentials/query (--without-secrets)"
            ));
            return Ok(None);
        }
    }
    let mut managed_key = false;
    let mut api_key = None;
    if let Some(file) = doc
        .get("api_key_file")
        .and_then(|i| i.as_str())
        .map(str::to_owned)
    {
        let expanded = crate::paths::expand_home_in(&file, home);
        let managed = profile::dir_in(home, name).join("api_key");
        if expanded == managed && fsutil::kind(&managed).ok() == Some(Kind::File) {
            managed_key = true;
            if secrets {
                let key = fsutil::read_regular(&managed, MAX_KEY_BYTES)
                    .ok()
                    .flatten()
                    .and_then(|b| String::from_utf8(b).ok());
                match key {
                    Some(k) => api_key = Some(k.trim().to_owned()),
                    None => warnings.push(format!(
                        "profile `{name}`: its api_key file could not be read and was not exported"
                    )),
                }
            } else {
                warnings.push(format!(
                    "profile `{name}`: api_key file omitted (--without-secrets)"
                ));
            }
        } else {
            warnings.push(format!(
                "profile `{name}`: api_key_file points outside the profile folder; kept as a reference, the file was not copied"
            ));
        }
    }
    if EXEC_KEYS.iter().any(|k| doc.contains_key(k)) {
        warnings.push(format!("profile `{name}`: contains hooks/extensions/verify commands (installed live on import)"));
    }
    let accounts = referenced_accounts(&doc.to_string(), &|id| store.accounts().contains_key(id));
    Ok(Some(ProfileEntry {
        name: name.to_owned(),
        config: doc.to_string(),
        managed_key,
        api_key,
        accounts,
    }))
}

fn export_account(
    home: &Path,
    id: &str,
    account: &Account,
    secrets: bool,
    warnings: &mut Vec<String>,
) -> AccountEntry {
    let credential = account.source().unwrap_or(KeySource::File);
    let mut def = account.clone();
    def.key = None;
    def.key_file = None;
    let mut key = None;
    match credential {
        KeySource::File if secrets => match account.resolve_key(home, &|_| None) {
            Ok(k) => key = Some(k),
            Err(_) => warnings.push(format!(
                "account `{id}`: key file could not be read and was not exported"
            )),
        },
        KeySource::Plain if secrets => key = account.key.clone(),
        KeySource::File | KeySource::Plain => {
            warnings.push(format!("account `{id}`: key omitted (--without-secrets)"));
        }
        KeySource::Env => warnings.push(format!(
            "account `{id}`: uses environment variable {}; only the variable name is exported",
            shown(account.key_env.as_deref().unwrap_or(""))
        )),
        KeySource::Keychain => warnings.push(format!(
            "account `{id}`: uses a Keychain item; only the service name is exported"
        )),
    }
    AccountEntry {
        id: id.to_owned(),
        account: def,
        credential,
        key,
    }
}

fn export_skills(
    home: &Path,
    only: &[String],
    warnings: &mut Vec<String>,
) -> Result<Vec<SkillEntry>, String> {
    let root = home.join("skills");
    match fsutil::kind(&root).map_err(|_| "cannot inspect skills directory")? {
        Kind::Missing => {
            if !only.is_empty() {
                return Err("no user skills directory".into());
            }
            return Ok(Vec::new());
        }
        Kind::Dir => {}
        _ => return Err("skills directory is not a plain directory".into()),
    }
    let mut names: Vec<String> = std::fs::read_dir(&root)
        .map_err(|_| "cannot read skills directory")?
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .filter(|n| !n.starts_with('.') && n != "node_modules")
        .collect();
    names.sort();
    if !only.is_empty() {
        for n in only {
            if !names.contains(n) {
                return Err(format!("no user skill `{}`", shown(n)));
            }
        }
        names.retain(|n| only.contains(n));
    }
    let mut out = Vec::new();
    let mut total = 0usize;
    for name in names {
        if !fsutil::safe_component(&name) {
            warnings.push(format!(
                "skill `{}` has an unsupported name and was skipped",
                shown(&name)
            ));
            continue;
        }
        let path = root.join(&name);
        match fsutil::kind(&path).map_err(|_| "cannot inspect skill")? {
            Kind::Dir => {
                let mut files = Vec::new();
                walk_skill(&path, "", 0, &mut files, &mut total, &name, warnings)?;
                out.push(SkillEntry {
                    name,
                    single_file: false,
                    files,
                });
            }
            Kind::File if name.ends_with(".md") => {
                let data = read_skill_file(&path)?;
                total += 1;
                out.push(SkillEntry {
                    files: vec![FileEntry {
                        path: name.clone(),
                        executable: false,
                        data: B64.encode(data),
                    }],
                    name,
                    single_file: true,
                });
            }
            Kind::File => {}
            _ => warnings.push(format!(
                "skill `{}` is a symlink or special file and was skipped",
                shown(&name)
            )),
        }
    }
    Ok(out)
}

fn read_skill_file(path: &Path) -> Result<Vec<u8>, String> {
    fsutil::read_regular(path, MAX_SKILL_FILE_BYTES)
        .map_err(|e| format!("cannot read skill file {}: {e}", path.display()))?
        .ok_or_else(|| format!("skill file {} disappeared", path.display()))
}

fn walk_skill(
    dir: &Path,
    rel: &str,
    depth: usize,
    files: &mut Vec<FileEntry>,
    total: &mut usize,
    skill: &str,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    if depth >= 15 {
        return Err(format!("skill `{}` is nested too deeply", shown(skill)));
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .map_err(|_| format!("cannot read skill `{}`", shown(skill)))?
        .flatten()
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let Some(name) = e.file_name().to_str().map(str::to_owned) else {
            warnings.push(format!(
                "skill `{}`: skipped a file with a non-UTF-8 name",
                shown(skill)
            ));
            continue;
        };
        if !fsutil::safe_component(&name) {
            warnings.push(format!(
                "skill `{}`: skipped an unsupported file name",
                shown(skill)
            ));
            continue;
        }
        let child_rel = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        let path = e.path();
        let meta = std::fs::symlink_metadata(&path).map_err(|_| "cannot inspect skill file")?;
        if meta.file_type().is_symlink() {
            warnings.push(format!(
                "skill `{}`: symlink {} not exported",
                shown(skill),
                shown(&child_rel)
            ));
        } else if meta.is_dir() {
            walk_skill(&path, &child_rel, depth + 1, files, total, skill, warnings)?;
        } else if meta.is_file() {
            *total += 1;
            if *total > MAX_SKILL_FILES {
                return Err("too many skill files to back up".into());
            }
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt;
                meta.permissions().mode() & 0o111 != 0
            };
            #[cfg(not(unix))]
            let executable = false;
            let data = read_skill_file(&path)?;
            files.push(FileEntry {
                path: format!("{skill}/{child_rel}"),
                executable,
                data: B64.encode(data),
            });
        }
    }
    Ok(())
}

/// A value made only of `${VAR}` references (optionally after an auth
/// scheme word) carries no secret itself.
fn reference_only(v: &str) -> bool {
    let re = regex::Regex::new(r"\$\{[A-Za-z_][A-Za-z0-9_]*\}").unwrap();
    if !re.is_match(v) {
        return false;
    }
    let rest = re.replace_all(v, "");
    let rest = rest.trim();
    rest.is_empty()
        || ["bearer", "basic", "token"]
            .iter()
            .any(|s| rest.eq_ignore_ascii_case(s))
}

/// A URL carrying userinfo, a query or a fragment. Tokens ride in all
/// three, and telling a credential from a harmless parameter is a guess,
/// so without `--include-secrets` such a value is never exported.
fn credential_url(s: &str) -> bool {
    let Some(i) = s.find("://") else { return false };
    let rest = &s[i + 3..];
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    rest[..auth_end].contains('@') || rest.contains(['?', '#'])
}

/// Keys that name a credential *locator*, not a credential.
const LOCATOR_KEYS: &[&str] = &[
    "api_key_file",
    "key_file",
    "key_env",
    "keychain_service",
    "key_source",
];

/// Whether a saved config holds something that may be a secret: a string
/// under a credential-like key, or a credential-bearing URL anywhere.
fn ambiguous_config(v: &toml::Value, key: &str) -> bool {
    match v {
        toml::Value::String(s) => {
            credential_url(s)
                || (!s.is_empty()
                    && !LOCATOR_KEYS.contains(&key)
                    && crate::mcp::credentials::is_credential_name(key))
        }
        toml::Value::Array(a) => a.iter().any(|x| ambiguous_config(x, key)),
        toml::Value::Table(t) => t.iter().any(|(k, x)| ambiguous_config(x, k)),
        _ => false,
    }
}

fn export_mcp(
    home: &Path,
    secrets: bool,
    warnings: &mut Vec<String>,
) -> Result<Vec<McpEntry>, String> {
    let path = home.join("mcp.json");
    let Some(bytes) =
        fsutil::read_following(&path, MAX_MCP_BYTES).map_err(|_| "cannot read mcp.json")?
    else {
        return Ok(Vec::new());
    };
    let bytes = Zeroizing::new(bytes);
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|_| "mcp.json is not valid JSON; fix it or skip the mcp section")?;
    let Some(servers) = value.get("mcpServers").and_then(|v| v.as_object()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for (name, raw) in servers {
        if !safe_server_name(name) {
            warnings.push(format!(
                "MCP server `{}` has an unsupported name and was skipped",
                shown(name)
            ));
            continue;
        }
        let Ok(mut server) = serde_json::from_value::<McpServer>(raw.clone()) else {
            warnings.push(format!(
                "MCP server `{}` is malformed and was skipped",
                shown(name)
            ));
            continue;
        };
        if !secrets {
            let mut dropped = Vec::new();
            for (field, map) in [("env", &mut server.env), ("header", &mut server.headers)] {
                let literal: Vec<String> = map
                    .iter()
                    .filter(|(_, v)| !reference_only(v))
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in literal {
                    if let Some(mut v) = map.remove(&k) {
                        v.zeroize();
                    }
                    dropped.push(format!("{field} {}", shown(&k)));
                }
            }
            let risky_url = server.url.as_deref().is_some_and(credential_url);
            let risky_arg = server
                .args
                .iter()
                .any(|a| crate::mcp::credentials::redact_arg(a) != *a);
            if risky_url || risky_arg {
                warnings.push(format!(
                    "MCP server `{}` omitted: its {} may carry a credential (--without-secrets)",
                    shown(name),
                    if risky_url { "URL" } else { "arguments" }
                ));
                continue;
            }
            if !dropped.is_empty() {
                warnings.push(format!(
                    "MCP server `{}`: omitted literal values ({}); --without-secrets keeps only ${{VAR}} references",
                    shown(name),
                    dropped.join(", ")
                ));
            }
        }
        out.push(McpEntry {
            name: name.clone(),
            server,
        });
    }
    Ok(out)
}

fn safe_server_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 128 && !name.chars().any(char::is_control)
}

fn export_memory(
    home: &Path,
    secrets: bool,
    warnings: &mut Vec<String>,
) -> Result<Vec<MemoryEntry>, String> {
    let lib = home.join("memory").join("library");
    if fsutil::kind(&lib).map_err(|_| "cannot inspect memory")? == Kind::Missing {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut withheld = 0;
    for kind in MEMORY_KINDS {
        let dir = lib.join(kind);
        if fsutil::kind(&dir).map_err(|_| "cannot inspect memory")? != Kind::Dir {
            continue;
        }
        let mut entries: Vec<_> = std::fs::read_dir(&dir)
            .map_err(|_| "cannot read memory")?
            .flatten()
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let Some(id) = e
                .file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".md"))
                .map(str::to_owned)
            else {
                continue;
            };
            if !crate::memory::valid_id(&id) {
                continue;
            }
            let Ok(Some(bytes)) = fsutil::read_regular(&e.path(), MAX_MEMORY_ENTRY_BYTES) else {
                continue;
            };
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };
            if crate::memory::Entry::parse(&text, e.path()).is_none() {
                continue;
            }
            if *kind == "environments" && !secrets {
                withheld += 1;
                continue;
            }
            out.push(MemoryEntry {
                kind: (*kind).into(),
                id,
                text,
            });
            if out.len() > MAX_ITEMS {
                return Err("too many memory entries".into());
            }
        }
    }
    if withheld > 0 {
        warnings.push(format!(
            "memory: {withheld} environment entries withheld (--without-secrets)"
        ));
    }
    Ok(out)
}

/// Shown for a bundle made without secrets.
pub(crate) const NO_SECRETS_NOTE: &str = "  This backup carries no keys (made with --without-secrets, or by an older nanopi that left them out by default). \
     They cannot be recovered from it: set keys after import (`account edit`, profile wizard), or export again on the source machine.";

/// Fixed-format, redacted summary of a bundle: names and counts only.
fn bundle_summary(b: &Bundle) -> Vec<String> {
    let mut lines = vec![format!(
        "Contents (format v{}, nanopi {}, created {}; secrets {}):",
        b.version,
        shown(&b.nanopi_version),
        shown(&b.created_at),
        if b.includes_secrets {
            "INCLUDED"
        } else {
            "NOT included"
        }
    )];
    lines.push(format!(
        "  profiles ({}): {}",
        b.profiles.len(),
        list(b.profiles.iter().map(|p| &p.name))
    ));
    lines.push(format!(
        "  accounts ({}): {}",
        b.accounts.len(),
        list(b.accounts.iter().map(|a| &a.id))
    ));
    lines.push(format!(
        "  skills ({}): {}",
        b.skills.len(),
        list(b.skills.iter().map(|s| &s.name))
    ));
    lines.push(format!(
        "  MCP servers ({}): {}",
        b.mcp_servers.len(),
        list(b.mcp_servers.iter().map(|m| &m.name))
    ));
    lines.push(format!("  memory entries: {}", b.memory.len()));
    if !b.sessions.is_empty() {
        lines.push(format!(
            "  sessions: {} (conversation transcripts; may contain sensitive content)",
            b.sessions.len()
        ));
    }
    if !b.includes_secrets {
        lines.push(NO_SECRETS_NOTE.into());
        lines.push("  (secret-free means known credential fields, literal MCP env/header values and credential-bearing URLs were left out; free-form text such as hook commands, skill files and memory is not scanned and is protected only by the encryption)".into());
    }
    lines
}

// ── import ───────────────────────────────────────────────────────────

/// Read, authenticate, decrypt and structurally validate a backup file,
/// reporting each [`Phase`] as it starts.
pub fn read_bundle_with(
    path: &Path,
    password: &str,
    progress: &mut dyn FnMut(Phase),
) -> Result<Bundle, String> {
    // v1 files are at most MAX_BUNDLE_BYTES plus framing; v2 files at most
    // the DEFLATE bound of that. Decompression is capped separately.
    let limit = crypto::sealed_bound(MAX_BUNDLE_BYTES);
    if let Ok(m) = std::fs::symlink_metadata(path) {
        progress(Phase::Reading {
            bytes: m.len().min(limit as u64) as usize,
        });
    }
    let data = fsutil::read_regular(path, limit)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?
        .ok_or_else(|| format!("{} does not exist", path.display()))?;
    let plain = crypto::open_with(&data, password, MAX_BUNDLE_BYTES, progress)?;
    progress(Phase::Checking);
    let bundle: Bundle =
        serde_json::from_slice(&plain).map_err(|_| "backup contents are malformed")?;
    if bundle.format != PAYLOAD_FORMAT {
        return Err("backup contents are malformed".into());
    }
    if bundle.version != PAYLOAD_VERSION {
        return Err(format!(
            "unsupported backup contents version {}",
            bundle.version
        ));
    }
    if [
        bundle.profiles.len(),
        bundle.accounts.len(),
        bundle.skills.len(),
        bundle.mcp_servers.len(),
        bundle.memory.len(),
        bundle.sessions.len(),
    ]
    .iter()
    .any(|n| *n > MAX_ITEMS)
    {
        return Err("backup has too many entries".into());
    }
    Ok(bundle)
}

#[cfg(test)]
mod tests;
