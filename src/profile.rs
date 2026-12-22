//! Named config profiles.
//!
//! A profile is an independent global config file, optionally referencing
//! a provider account in `accounts.toml`. The layout
//! under the nanopi home (`~/.nanopi`, or `$NANOPI_HOME`):
//!
//! ```text
//! config.toml                  the "default" profile (the pre-profiles file)
//! api_key                      default's key file, as `nanopi init` writes it
//! profiles/work/config.toml    profile "work"
//! profiles/work/api_key        work's key file (written by the profile wizard)
//! profiles/local/config.toml   profile "local"
//! active_profile               name of the profile to use at startup (optional)
//! accounts.toml                shared provider accounts (optional)
//! ```
//!
//! New named profiles have their own folder so legacy wizard files live
//! next to their config. Legacy `profiles/<name>.toml` also works in place
//! when there is no nested config.
//!
//! The active profile only decides which file plays the role of the
//! GLOBAL config. Everything else is unchanged: the project-local
//! `<cwd>/.nanopi/config.toml` is still merged on top, CLI flags and
//! `OPENAI_*` env vars still win at startup, and `settings.toml`,
//! sessions, skills, trust and MCP stay shared across profiles.
//!
//! With no `profiles/` directory and no `active_profile` file, nothing
//! changes at all: the active profile is `default`, which is exactly
//! `config.toml`.
//!
//! Which profile a process uses, highest priority first:
//!   1. `--profile NAME` (this run only, not persisted)
//!   2. `NANOPI_PROFILE` (how agent children inherit their parent's)
//!   3. the `active_profile` file (written by `/profile use`)
//!   4. `default`

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use crate::config::Config;

/// Model On/Off (`/account` → Models) ↔ Profile link.
///
/// [`crate::account_gate::disabled_in`] is the shared candidate filter: a
/// model switched off in `accounts.toml` (or whose whole account is off)
/// never appears as an orchestrator/worker candidate in `/profile` or
/// `/model`, wherever candidates are listed. `sweep_all_in` runs when a model is switched
/// off: profiles referencing it are cleaned in place, keeping every other
/// key, comment and the formatting. Per the confirmed decision the
/// orchestrator/worker default field is emptied (the user re-picks in
/// `/profile`; no automatic replacement), only the matching entry is
/// removed from the worker pool (the pool keeps the rest), and nothing
/// records the old reference — setting the model back to On does not
/// restore it. Running sessions are not hot-switched; they pick the
/// change up like any other `/profile` refresh.
pub mod link {
    use std::path::Path;

    /// What a sweep changed in one profile, for the panel note.
    #[derive(Debug, Default, PartialEq, Eq, Clone)]
    pub struct Swept {
        /// `[orchestrator] model` was cleared.
        pub orchestrator_cleared: bool,
        /// `[workers] default` was cleared.
        pub worker_default_cleared: bool,
        /// Removed entries from `[workers] pool`.
        pub pool_removed: usize,
    }

    impl Swept {
        /// The human-readable summary, `None` when nothing changed.
        pub fn phrase(&self) -> Option<String> {
            let mut what: Vec<String> = Vec::new();
            if self.orchestrator_cleared {
                what.push("orchestrator model cleared (pick a new one with /profile)".into());
            }
            if self.worker_default_cleared {
                what.push("worker default cleared (pick a new one with /profile)".into());
            }
            if self.pool_removed > 0 {
                what.push(format!(
                    "{} worker pool member{} removed",
                    self.pool_removed,
                    if self.pool_removed == 1 { "" } else { "s" }
                ));
            }
            (!what.is_empty()).then(|| what.join(", "))
        }
    }

    /// Remove every reference to `account/model` from profile `name`'s
    /// saved config, in place. Returns what changed; `Ok(None)` means the
    /// profile does not exist. Only explicit `account/model` references
    /// are swept; a legacy profile's bare top-level `model` (which has no
    /// account to compare) is left alone. `toml_edit` keeps the rest of
    /// the file byte-for-byte and the result is parsed back before it is
    /// written, so a half-written config can never replace it.
    fn sweep_off_models_in(
        lock: &std::fs::File,
        home: &Path,
        name: &str,
        matches: impl Fn(&str, &str) -> bool,
    ) -> Result<Option<Swept>, String> {
        if !crate::profile::exists_in(home, name) {
            return Ok(None);
        }
        let path = crate::profile::config_path_in(home, name);
        use crate::migration::{Checked, EditFail};
        let shown = path.display().to_string();
        // No backup here: the sweep runs once per profile on every
        // switch-off, so backups would pile up. The envelope still refuses
        // symlinks, re-validates the edit and publishes atomically.
        let policy = crate::migration::EditPolicy {
            backup: false,
            skip_unchanged: true,
        };
        let swept = crate::migration::edit_toml_held(
            lock,
            &path,
            policy,
            |step| match step {
                EditFail::Read(e) => format!("cannot read {shown}: {e}"),
                EditFail::Parse => format!("invalid TOML in {shown}"),
                EditFail::NotRegular => format!("{shown} must be a regular file, not a symlink"),
                EditFail::Save => format!("cannot write {shown}"),
                EditFail::Lock | EditFail::Inspect | EditFail::Backup => {
                    format!("cannot update {shown}")
                }
            },
            |text, which| match which {
                Checked::Original => Ok(()),
                Checked::Edited => toml::from_str::<crate::config::Config>(text)
                    .map(drop)
                    .map_err(|_| format!("invalid configuration for profile `{name}`")),
            },
            |doc| {
                let mut swept = Swept::default();
                let mut changed = false;
                let hit = |s: &str| {
                    s.parse::<crate::account::ModelRef>()
                        .is_ok_and(|r| matches(r.account_or(""), r.model()))
                };
                let clear_str_key =
                    |table: &mut dyn toml_edit::TableLike, key: &str, flag: &mut bool| {
                        let matched = table
                            .get(key)
                            .and_then(toml_edit::Item::as_value)
                            .and_then(toml_edit::Value::as_str)
                            .is_some_and(hit);
                        if matched {
                            table.remove(key);
                            *flag = true;
                        }
                        matched
                    };
                if let Some(orch) = doc
                    .get_mut("orchestrator")
                    .and_then(toml_edit::Item::as_table_like_mut)
                {
                    changed |= clear_str_key(orch, "model", &mut swept.orchestrator_cleared);
                }
                if let Some(workers) = doc
                    .get_mut("workers")
                    .and_then(toml_edit::Item::as_table_like_mut)
                {
                    changed |= clear_str_key(workers, "default", &mut swept.worker_default_cleared);
                    if let Some(arr) = workers
                        .get_mut("pool")
                        .and_then(toml_edit::Item::as_value_mut)
                        .and_then(toml_edit::Value::as_array_mut)
                    {
                        let before = arr.len();
                        arr.retain(|v| v.as_str().is_none_or(|s| !hit(s)));
                        swept.pool_removed = before - arr.len();
                        changed |= swept.pool_removed > 0;
                    }
                }
                // Untouched document: the envelope skips the write.
                Ok(if changed { swept } else { Swept::default() })
            },
        )?;
        Ok(Some(swept))
    }

    /// Every off-switch cleanup for one `account`/`model` across all
    /// profiles of `home`, under the accounts write lock. Returns one
    /// note line per affected profile: `work: orchestrator model cleared
    /// (pick a new one with /profile), 1 worker pool member removed`.
    /// Only explicit `account/model` references are swept: a bare
    /// reference belongs to the profile's implicit account, which is a
    /// different model even when the id matches. A failing profile write
    /// aborts the whole sweep so the panel can show the error; earlier
    /// profiles stay cleaned.
    pub fn sweep_all_in(home: &Path, account: &str, model: &str) -> Result<Vec<String>, String> {
        let lock = crate::migration::lock_accounts(home)
            .map_err(|e| format!("cannot lock the nanopi home: {e}"))?;
        let matches = |a: &str, m: &str| a == account && m == model;
        let mut out = Vec::new();
        for name in crate::profile::list_in(home) {
            let swept = match sweep_off_models_in(&lock, home, &name, matches)? {
                Some(s) => s,
                None => continue,
            };
            if let Some(phrase) = swept.phrase() {
                out.push(format!("{name}: {phrase}"));
            }
        }
        Ok(out)
    }
}

/// The profile backed by the legacy `config.toml`.
pub const DEFAULT: &str = "default";

/// Env var carrying the profile into child processes.
pub const ENV: &str = "NANOPI_PROFILE";

/// Profile names become file names, so keep them boring: ASCII letters,
/// digits, `-` and `_`, at most 64 characters.
pub fn validate_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid profile name `{name}`: use 1-64 characters from A-Z a-z 0-9 - _"
        ))
    }
}

pub fn profiles_dir(home: &Path) -> PathBuf {
    home.join("profiles")
}

/// The folder holding `name`'s files. `default` is the nanopi home
/// itself, which is where its `config.toml` and `api_key` always lived.
pub fn dir_in(home: &Path, name: &str) -> PathBuf {
    if name == DEFAULT {
        home.to_path_buf()
    } else {
        profiles_dir(home).join(name)
    }
}

/// The config file backing `name`. `default` is the legacy file.
pub fn config_path_in(home: &Path, name: &str) -> PathBuf {
    let nested = dir_in(home, name).join("config.toml");
    if name != DEFAULT && validate_name(name).is_ok() && !nested.exists() {
        let flat = profiles_dir(home).join(format!("{name}.toml"));
        if flat.is_file() {
            return flat;
        }
    }
    nested
}

/// `default` always exists (a missing `config.toml` just means built-in
/// defaults, as it always has); any other profile exists when its file
/// does.
pub fn exists_in(home: &Path, name: &str) -> bool {
    name == DEFAULT || (validate_name(name).is_ok() && config_path_in(home, name).is_file())
}

/// Every profile: `default` first, then valid names sorted once each.
/// Both nested and legacy flat configs count.
pub fn list_in(home: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(profiles_dir(home))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let name = if path.is_file() && path.extension().is_some_and(|ext| ext == "toml") {
                path.file_stem()?.to_str()?
            } else {
                path.file_name()?.to_str()?
            };
            (name != DEFAULT && exists_in(home, name)).then(|| name.to_owned())
        })
        .collect();
    names.sort();
    names.dedup();
    names.insert(0, DEFAULT.to_string());
    names
}

/// Template written for a new profile when there is nothing to copy.
const STUB: &str = "# nanopi profile. Same keys as ~/.nanopi/config.toml;\n\
                    # see config.toml.example for the full list.\n\
                    #\n\
                    # model = \"gpt-4o-mini\"\n\
                    # base_url = \"https://api.openai.com/v1\"\n\
                    # api_key_file = \"~/.nanopi/api_key\"\n";

/// Make the folder for a NEW profile `name` and return it. Refuses
/// `default`, invalid names and profiles that already exist. A folder
/// left behind by a cancelled wizard (no `config.toml`) is reused.
/// The folder is owner-only: it will hold an API key.
pub fn prepare_dir_in(home: &Path, name: &str) -> Result<PathBuf, String> {
    validate_name(name)?;
    if name == DEFAULT {
        return Err("`default` always exists (it is ~/.nanopi/config.toml)".to_string());
    }
    let path = config_path_in(home, name);
    if path.exists() {
        return Err(format!(
            "profile `{name}` already exists ({})",
            path.display()
        ));
    }
    let dir = dir_in(home, name);
    create_private_dir(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    Ok(dir)
}

pub(crate) use crate::util::fsx::create_private_dir;

/// Create profile `name` WITHOUT the wizard. Its config starts as a
/// copy of `copy_from` when that file exists (so the new profile works
/// straight away and only the differences need editing), otherwise as
/// a commented stub. Refuses `default` and names that already exist.
pub fn create_in(home: &Path, name: &str, copy_from: Option<&Path>) -> Result<PathBuf, String> {
    let body = match copy_from.filter(|p| p.is_file()) {
        Some(src) => std::fs::read_to_string(src)
            .map_err(|e| format!("cannot read {}: {e}", src.display()))?,
        None => STUB.to_string(),
    };
    let dir = prepare_dir_in(home, name)?;
    let path = dir.join("config.toml");
    write_private(&path, &body).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path)
}

/// Copy the saved config verbatim, never the project layer or credential
/// files. Legacy key paths resolve against the invocation cwd (or home
/// expansion), not the profile's directory, so moving the config does not
/// require a path rewrite. An inline key remains inline in the private copy.
pub fn copy_as_new_in(home: &Path, source: &str, name: &str) -> Result<PathBuf, String> {
    use std::{fs, io::ErrorKind::NotFound};
    validate_name(source)?;
    validate_name(name)?;
    if name == DEFAULT {
        return Err("profile `default` already exists".into());
    }
    let source_path = config_path_in(home, source);
    if !source_path.is_file() {
        return Err(format!("no saved configuration for profile `{source}`"));
    }
    let body =
        fs::read_to_string(&source_path).map_err(|_| format!("cannot read profile `{source}`"))?;
    // Do not include TOML diagnostics: those can echo inline credentials.
    crate::config::load_profile_config(&source_path)
        .map_err(|_| format!("invalid configuration for profile `{source}`"))?;

    let root = profiles_dir(home);
    create_private_dir(&root).map_err(|e| format!("cannot create profiles directory: {e}"))?;
    if !fs::symlink_metadata(&root).is_ok_and(|m| m.is_dir()) {
        return Err("profiles directory is not a real directory".into());
    }
    let flat = root.join(format!("{name}.toml"));
    match fs::symlink_metadata(&flat) {
        Ok(_) => return Err(format!("profile `{name}` already exists")),
        Err(e) if e.kind() == NotFound => {}
        Err(e) => return Err(format!("cannot check destination: {e}")),
    }
    let dir = dir_in(home, name);
    #[cfg_attr(not(unix), allow(unused_mut))] // mut only for unix `mode`
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(&dir)
        .map_err(|e| format!("cannot create new profile `{name}`: {e}"))?;
    let path = dir.join("config.toml");
    if let Err(e) = crate::migration::publish(&path, &body, false) {
        let _ = fs::remove_dir(&dir);
        return Err(format!("cannot write profile `{name}`: {e}"));
    }
    Ok(path)
}

/// Check whether a profile can be deleted without changing any files.
/// The caller must separately check which profile is active in the process.
pub(crate) fn validate_delete_in(home: &Path, name: &str) -> Result<(), String> {
    delete_paths_in(home, name).map(|_| ())
}

/// Resolve nested and legacy deletion targets using the same checks for
/// preflight and removal. Do not follow symlinks to profile entries.
fn delete_paths_in(home: &Path, name: &str) -> Result<(Option<PathBuf>, Option<PathBuf>), String> {
    use std::{fs, io::ErrorKind::NotFound};

    validate_name(name)?;
    if name == DEFAULT {
        return Err("cannot delete the `default` profile".into());
    }
    let root = profiles_dir(home);
    let missing = || format!("no profile `{name}`");
    let inspect_error = |path: &Path, e| format!("cannot inspect {}: {e}", path.display());
    match fs::symlink_metadata(&root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(format!("{} is not a real directory", root.display())),
        Err(e) if e.kind() == NotFound => return Err(missing()),
        Err(e) => return Err(inspect_error(&root, e)),
    }
    let nested = root.join(name);
    let flat = root.join(format!("{name}.toml"));
    let entry = |path: &Path| match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("refusing to delete symlink {}", path.display()))
        }
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == NotFound => Ok(None),
        Err(e) => Err(inspect_error(path, e)),
    };
    let nested_exists = entry(&nested)?.is_some_and(|m| m.is_dir())
        && entry(&nested.join("config.toml"))?.is_some_and(|m| m.is_file());
    let flat_exists = entry(&flat)?.is_some_and(|m| m.is_file());
    if !nested_exists && !flat_exists {
        return Err(missing());
    }
    Ok((nested_exists.then_some(nested), flat_exists.then_some(flat)))
}

/// Remove a named profile and its private files. The caller must check
/// that the profile is not in use in this process before asking to delete it.
pub fn delete_in(home: &Path, name: &str) -> Result<(), String> {
    let (nested, flat) = delete_paths_in(home, name)?;
    let remove_error = |path: &Path, e| format!("cannot remove {}: {e}", path.display());
    // Remove a shadowed legacy file too, or it would become the profile again.
    if let Some(flat) = flat {
        std::fs::remove_file(&flat).map_err(|e| remove_error(&flat, e))?;
    }
    if let Some(nested) = nested {
        // remove_dir_all does not follow symlinks inside the directory.
        std::fs::remove_dir_all(&nested).map_err(|e| remove_error(&nested, e))?;
    }
    if read_persisted_in(home).as_deref() == Some(name) {
        persist_in(home, DEFAULT)
            .map_err(|e| format!("profile removed, but cannot clear active profile: {e}"))?;
    }
    Ok(())
}

/// Rename profile `old` to `new` on disk. Returns the new config path.
///
/// * Nested `profiles/<old>/` becomes `profiles/<new>/` with one
///   `rename`, so private files (`api_key`, a wizard draft) move too.
/// * Legacy flat `profiles/<old>.toml` becomes `profiles/<new>/config.toml`
///   in a fresh 0700 folder, and the file is made 0600. A leftover
///   `profiles/<old>/` folder without a config (a cancelled wizard)
///   moves along with it, so a key file inside it stays reachable.
/// * When both exist the flat file is shadowed. Renaming only the folder
///   would let that file resurrect `old`, and deleting it would destroy
///   data the user never asked to remove, so the rename is refused until
///   the user moves or deletes the shadowed file.
/// * A top-level `api_key_file` that points inside the moved folder (as
///   an absolute, `~/` or `$HOME/` path) is rewritten to the new folder
///   with toml_edit, keeping its form and the rest of the file. Relative
///   paths resolve against the working directory, never the profile
///   folder, so they are left alone.
/// * An `active_profile` file naming `old` is updated to `new`.
///
/// `default`, symlinked entries and a symlinked profiles root are refused.
/// The caller must handle a process that currently uses `old`.
pub fn rename_in(home: &Path, old: &str, new: &str) -> Result<PathBuf, String> {
    use std::{fs, io::ErrorKind::NotFound};

    validate_name(old)?;
    validate_name(new)?;
    if old == DEFAULT || new == DEFAULT {
        return Err("cannot rename to or from the `default` profile".into());
    }
    if old == new {
        return Err(format!("profile `{old}` already has that name"));
    }
    let root = profiles_dir(home);
    let missing = || format!("no profile `{old}`");
    match fs::symlink_metadata(&root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(format!("{} is not a real directory", root.display())),
        Err(e) if e.kind() == NotFound => return Err(missing()),
        Err(e) => return Err(format!("cannot inspect {}: {e}", root.display())),
    }
    // Serialise with the wizard and account migration, which edit profiles.
    let _lock = crate::migration::lock_accounts(home)
        .map_err(|e| format!("cannot lock the nanopi home: {e}"))?;
    let entry = |path: &Path| match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("refusing to rename symlink {}", path.display()))
        }
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == NotFound => Ok(None),
        Err(e) => Err(format!("cannot inspect {}: {e}", path.display())),
    };
    let old_dir = root.join(old);
    let old_flat = root.join(format!("{old}.toml"));
    let new_dir = root.join(new);
    let new_flat = root.join(format!("{new}.toml"));
    let new_config = new_dir.join("config.toml");

    let dir_meta = entry(&old_dir)?;
    let old_dir_is_dir = dir_meta.as_ref().is_some_and(|m| m.is_dir());
    let nested = old_dir_is_dir
        && match entry(&old_dir.join("config.toml"))? {
            Some(meta) if meta.is_file() => true,
            Some(_) => return Err(format!("profile `{old}` config is not a regular file")),
            None => false,
        };
    let flat = entry(&old_flat)?.is_some_and(|m| m.is_file());
    if !nested && !flat {
        return Err(missing());
    }
    if nested && flat {
        return Err(format!(
            "profile `{old}` also has a shadowed legacy file {}; move or delete it first, \
             or it would become `{old}` again after the rename",
            old_flat.display()
        ));
    }
    for target in [&new_dir, &new_flat] {
        if entry(target)?.is_some() {
            return Err(format!(
                "profile `{new}` already exists ({})",
                target.display()
            ));
        }
    }

    let active_path = active_file(home);
    let update_active = match entry(&active_path)? {
        Some(meta) if meta.is_file() => read_persisted_in(home).as_deref() == Some(old),
        Some(_) => return Err("active profile entry is not a regular file".into()),
        None => false,
    };
    // Plan the credential rewrite before moving anything.
    let source = if nested {
        old_dir.join("config.toml")
    } else {
        old_flat.clone()
    };
    let body = if old_dir_is_dir {
        fs::read_to_string(&source).map_err(|_| format!("cannot read profile `{old}`"))?
    } else {
        String::new()
    };
    let rewritten = rewrite_key_file_in(home, &body, &old_dir, &new_dir, old, new)
        .map_err(|()| format!("cannot safely update configuration for profile `{old}`; check the TOML and credential path"))?;

    // Undo the folder step: move a pre-existing folder back, or remove
    // the one this call created.
    let undo_dir = || {
        let _ = if old_dir_is_dir {
            fs::rename(&new_dir, &old_dir)
        } else {
            fs::remove_dir(&new_dir)
        };
    };
    if old_dir_is_dir {
        fs::rename(&old_dir, &new_dir)
            .map_err(|e| format!("cannot rename {}: {e}", old_dir.display()))?;
    } else {
        #[cfg_attr(not(unix), allow(unused_mut))] // mut only for unix `mode`
        let mut b = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(&new_dir)
            .map_err(|e| format!("cannot create {}: {e}", new_dir.display()))?;
    }
    if !nested {
        // Do not silently accept looser permissions on a legacy profile.
        let moved = (|| -> std::io::Result<()> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&new_dir, fs::Permissions::from_mode(0o700))?;
                fs::set_permissions(&old_flat, fs::Permissions::from_mode(0o600))?;
            }
            fs::rename(&old_flat, &new_config)
        })();
        if let Err(e) = moved {
            undo_dir();
            return Err(format!(
                "cannot move {} into a private folder: {e}",
                old_flat.display()
            ));
        }
    }

    let undo_move = || {
        if !nested {
            let _ = fs::rename(&new_config, &old_flat);
        }
        undo_dir();
    };
    if let Some(updated) = &rewritten {
        if let Err(e) = crate::migration::publish(&new_config, updated, true) {
            undo_move();
            return Err(format!(
                "cannot update api_key_file for profile `{new}`: {e}"
            ));
        }
    }

    if update_active {
        if let Err(e) = crate::migration::publish(&active_path, &format!("{new}\n"), true) {
            // Restore the original reference before moving its key back.
            if rewritten.is_some() && crate::migration::publish(&new_config, &body, true).is_err() {
                return Err(format!("profile moved to `{new}`, but cannot update the active profile file or roll back: {e}"));
            }
            undo_move();
            return Err(format!("cannot update the active profile file: {e}"));
        }
    }
    Ok(new_config)
}

/// The config `body` with a top-level `api_key_file` under `old_dir`
/// repointed to `new_dir`, or `None` when nothing needs to change.
/// `Err(())` means the TOML did not parse; callers must not print the
/// parser's diagnostics, which can quote inline keys.
fn rewrite_key_file_in(
    home: &Path,
    body: &str,
    old_dir: &Path,
    new_dir: &Path,
    old: &str,
    new: &str,
) -> Result<Option<String>, ()> {
    let mut doc = body.parse::<toml_edit::DocumentMut>().map_err(|_| ())?;
    let Some(value) = doc.get("api_key_file").and_then(toml_edit::Item::as_value) else {
        return Ok(None);
    };
    let Some(raw) = value.as_str() else {
        return Ok(None);
    };
    let expanded = crate::paths::expand_home_in(raw, home);
    // Do not rebase cwd-relative references. Home-prefixed paths can
    // expand to a relative path when NANOPI_HOME itself is relative.
    if !expanded.is_absolute() && expanded == Path::new(raw) {
        return Ok(None);
    }
    let expanded = std::path::absolute(expanded).map_err(|_| ())?;
    let old_dir = std::path::absolute(old_dir).map_err(|_| ())?;
    let Ok(rest) = expanded.strip_prefix(old_dir) else {
        return Ok(None);
    };
    let target = std::path::absolute(new_dir).map_err(|_| ())?.join(rest);
    // Keep the user's form (`~/.nanopi/profiles/<old>/api_key`, `$HOME/…`,
    // absolute) by swapping the last `profiles<sep><old>` component, and
    // fall back to the absolute path when that does not land on `target`.
    let swapped = ["profiles/", "profiles\\"].iter().find_map(|sep| {
        let needle = format!("{sep}{old}");
        raw.rmatch_indices(needle.as_str()).find_map(|(i, _)| {
            let end = i + needle.len();
            let boundary = raw[end..].is_empty() || raw[end..].starts_with(['/', '\\']);
            boundary.then(|| format!("{}{sep}{new}{}", &raw[..i], &raw[end..]))
        })
    });
    let replacement = swapped.filter(|s| {
        std::path::absolute(crate::paths::expand_home_in(s, home)).is_ok_and(|p| p == target)
    });
    let replacement = replacement
        .as_deref()
        .or_else(|| target.to_str())
        .ok_or(())?;
    let mut v = toml_edit::Value::from(replacement);
    *v.decor_mut() = value.decor().clone();
    if let Some(item) = doc.get_mut("api_key_file") {
        *item = toml_edit::Item::Value(v);
    }
    Ok(Some(doc.to_string()))
}

/// A profile may hold an inline `api_key`, so its file is owner-only.
/// Written to a private temp file first and then hard-linked into place,
/// so the config appears complete or not at all, and an existing file is
/// never clobbered (`AlreadyExists`).
fn write_private(path: &Path, body: &str) -> std::io::Result<()> {
    crate::migration::publish(path, body, false)
}

fn active_file(home: &Path) -> PathBuf {
    home.join("active_profile")
}

/// The persisted active profile, if the file names a valid one.
pub fn read_persisted_in(home: &Path) -> Option<String> {
    let s = std::fs::read_to_string(active_file(home)).ok()?;
    let name = s.trim().to_string();
    validate_name(&name).ok().map(|_| name)
}

/// Persist `name` as the active profile. Choosing `default` removes the
/// file, leaving the home exactly as it was before profiles existed.
pub fn persist_in(home: &Path, name: &str) -> std::io::Result<()> {
    let f = active_file(home);
    if name == DEFAULT {
        match std::fs::remove_file(&f) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    } else {
        std::fs::create_dir_all(home)?;
        std::fs::write(f, format!("{name}\n"))
    }
}

/// Which profile to start with, from the `--profile` flag, the env var
/// and the persisted file (in that order). Returns the name plus an
/// optional warning. An explicitly requested profile that does not exist
/// is an error; a stale persisted one only warns and falls back to
/// `default`, so a deleted profile file can never lock the user out.
pub fn resolve_startup(
    home: &Path,
    flag: Option<&str>,
    env: Option<&str>,
) -> Result<(String, Option<String>), String> {
    for (source, value) in [("--profile", flag), (ENV, env)] {
        let Some(name) = value.map(str::trim).filter(|v| !v.is_empty()) else {
            continue;
        };
        validate_name(name).map_err(|e| format!("{source}: {e}"))?;
        if !exists_in(home, name) {
            return Err(format!(
                "{source}: no profile `{name}` (expected {}). Profiles: {}",
                config_path_in(home, name).display(),
                list_in(home).join(", ")
            ));
        }
        return Ok((name.to_string(), None));
    }
    match read_persisted_in(home) {
        Some(name) if exists_in(home, &name) => Ok((name, None)),
        Some(name) => Ok((
            DEFAULT.to_string(),
            Some(format!(
                "active profile `{name}` no longer exists ({}); using `default`",
                config_path_in(home, &name).display()
            )),
        )),
        None => Ok((DEFAULT.to_string(), None)),
    }
}

/// The profile this process selected, tagged with the home it was
/// selected under. The tag keeps the selection from leaking into code
/// (tests) that points `NANOPI_HOME` somewhere else.
static CURRENT: RwLock<Option<(PathBuf, String)>> = RwLock::new(None);

fn home() -> Option<PathBuf> {
    crate::paths::nanopi_home()
}

/// Select `name` for the rest of this process (not persisted).
pub fn set_current(name: &str) {
    if let Some(h) = home() {
        *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Some((h, name.to_string()));
    }
}

/// The active profile: the process selection if one was made under the
/// current home, else the persisted one (if it still exists), else
/// `default`.
pub fn current() -> String {
    let Some(h) = home() else {
        return DEFAULT.to_string();
    };
    if let Some((sel_home, name)) = CURRENT.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if *sel_home == h {
            return name.clone();
        }
    }
    read_persisted_in(&h)
        .filter(|n| exists_in(&h, n))
        .unwrap_or_else(|| DEFAULT.to_string())
}

/// The global config file of the active profile.
pub fn current_config_path() -> Option<PathBuf> {
    home().map(|h| config_path_in(&h, &current()))
}

/// Every profile under the current home.
pub fn list() -> Vec<String> {
    home()
        .map(|h| list_in(&h))
        .unwrap_or_else(|| vec![DEFAULT.to_string()])
}

/// Create a profile under the current home, copying the active
/// profile's config file.
pub fn create(name: &str) -> Result<PathBuf, String> {
    let h = home().ok_or("cannot resolve ~/.nanopi")?;
    let from = config_path_in(&h, &current());
    create_in(&h, name, Some(&from))
}

/// Make `name` the active profile: persisted (survives restart) and
/// selected for this process. Fails, changing nothing, if it does not
/// exist.
pub fn switch(name: &str) -> Result<PathBuf, String> {
    let h = home().ok_or("cannot resolve ~/.nanopi")?;
    validate_name(name)?;
    if !exists_in(&h, name) {
        return Err(format!(
            "no profile `{name}`. Profiles: {} (create one with /profile create {name})",
            list_in(&h).join(", ")
        ));
    }
    persist_in(&h, name).map_err(|e| format!("cannot save active profile: {e}"))?;
    set_current(name);
    Ok(config_path_in(&h, name))
}

pub use crate::account::ResolvedEndpoint as Endpoint;

/// Profile-first endpoint resolution for switches. Environment variables are
/// fallbacks for legacy profiles, not startup overrides.
pub fn resolve_endpoint(
    cfg: &Config,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Endpoint, String> {
    let home = home();
    let name = current();
    if cfg.named_model().is_some() {
        let home = home.as_deref().ok_or("cannot resolve ~/.nanopi")?;
        return resolve_endpoint_in(home, &name, cfg, env);
    }
    crate::account::AccountStore::default().resolve_profile(&name, cfg, env, Default::default())
}

/// Same resolution, with explicit roots for callers switching or pinning
/// a profile before making it current.
pub fn resolve_endpoint_in(
    home: &Path,
    name: &str,
    cfg: &Config,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Endpoint, String> {
    let named = cfg.named_model().is_some();
    let store = if named {
        crate::account::AccountStore::load_in(home)?
    } else {
        Default::default()
    };
    store.resolve_profile(name, cfg, env, Default::default())
}

#[cfg(test)]
mod tests;
