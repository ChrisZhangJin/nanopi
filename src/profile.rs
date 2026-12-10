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
        if flat.is_file() { return flat; }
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
        return Err(format!("profile `{name}` already exists ({})", path.display()));
    }
    let dir = dir_in(home, name);
    create_private_dir(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    Ok(dir)
}

pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
}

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
    let body = fs::read_to_string(&source_path)
        .map_err(|_| format!("cannot read profile `{source}`"))?;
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
        Err(e) if e.kind() == NotFound => {},
        Err(e) => return Err(format!("cannot check destination: {e}")),
    }
    let dir = dir_in(home, name);
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir).map_err(|e| format!("cannot create new profile `{name}`: {e}"))?;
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
        persist_in(home, DEFAULT).map_err(|e| format!("profile removed, but cannot clear active profile: {e}"))?;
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
    let nested = old_dir_is_dir && match entry(&old_dir.join("config.toml"))? {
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
            return Err(format!("profile `{new}` already exists ({})", target.display()));
        }
    }

    let active_path = active_file(home);
    let update_active = match entry(&active_path)? {
        Some(meta) if meta.is_file() => read_persisted_in(home).as_deref() == Some(old),
        Some(_) => return Err("active profile entry is not a regular file".into()),
        None => false,
    };
    // Plan the credential rewrite before moving anything.
    let source = if nested { old_dir.join("config.toml") } else { old_flat.clone() };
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
        let _ = if old_dir_is_dir { fs::rename(&new_dir, &old_dir) } else { fs::remove_dir(&new_dir) };
    };
    if old_dir_is_dir {
        fs::rename(&old_dir, &new_dir)
            .map_err(|e| format!("cannot rename {}: {e}", old_dir.display()))?;
    } else {
        let mut b = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(&new_dir).map_err(|e| format!("cannot create {}: {e}", new_dir.display()))?;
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
            return Err(format!("cannot move {} into a private folder: {e}", old_flat.display()));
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
            return Err(format!("cannot update api_key_file for profile `{new}`: {e}"));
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
    let Some(raw) = value.as_str() else { return Ok(None) };
    let expanded = crate::paths::expand_home_in(raw, home);
    // Do not rebase cwd-relative references. Home-prefixed paths can
    // expand to a relative path when NANOPI_HOME itself is relative.
    if !expanded.is_absolute() && expanded == Path::new(raw) {
        return Ok(None);
    }
    let expanded = std::path::absolute(expanded).map_err(|_| ())?;
    let old_dir = std::path::absolute(old_dir).map_err(|_| ())?;
    let Ok(rest) = expanded.strip_prefix(old_dir) else { return Ok(None) };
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
    let replacement = swapped
        .filter(|s| std::path::absolute(crate::paths::expand_home_in(s, home)).is_ok_and(|p| p == target));
    let replacement = replacement.as_deref().or_else(|| target.to_str()).ok_or(())?;
    let mut v = toml_edit::Value::from(replacement);
    *v.decor_mut() = value.decor().clone();
    if let Some(item) = doc.get_mut("api_key_file") {
        *item = toml_edit::Item::Value(v);
    }
    Ok(Some(doc.to_string()))
}

/// Move profiles written by the first version of this feature, one flat
/// file per profile (`profiles/<name>.toml`), into their own folder
/// (`profiles/<name>/config.toml`). Returns one line per file moved.
/// A file whose folder already has a config is left alone and reported.
/// This older API is not used at startup: flat profiles are now first-class
/// inputs to the account migration (which backs up files before rewriting).
pub fn migrate_flat_in(home: &Path) -> Vec<String> {
    let mut notes = Vec::new();
    let Ok(rd) = std::fs::read_dir(profiles_dir(home)) else {
        return notes;
    };
    let mut flat: Vec<(String, PathBuf)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|x| x.to_str()) == Some("toml"))
        .filter_map(|p| {
            let stem = p.file_stem()?.to_str()?.to_string();
            (stem != DEFAULT && validate_name(&stem).is_ok()).then_some((stem, p))
        })
        .collect();
    flat.sort();
    for (name, old) in flat {
        let new = dir_in(home, &name).join("config.toml");
        if new.exists() {
            notes.push(format!(
                "profile `{name}`: {} not moved, {} already exists",
                old.display(),
                new.display()
            ));
            continue;
        }
        let moved = create_private_dir(&dir_in(home, &name)).and_then(|()| std::fs::rename(&old, &new));
        notes.push(match moved {
            Ok(()) => format!("profile `{name}`: moved {} to {}", old.display(), new.display()),
            Err(e) => format!("profile `{name}`: could not move {}: {e}", old.display()),
        });
    }
    notes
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
    home().map(|h| list_in(&h)).unwrap_or_else(|| vec![DEFAULT.to_string()])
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
pub fn resolve_endpoint(cfg: &Config, env: impl Fn(&str) -> Option<String>) -> Result<Endpoint, String> {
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
pub fn resolve_endpoint_in(home: &Path, name: &str, cfg: &Config, env: impl Fn(&str) -> Option<String>) -> Result<Endpoint, String> {
    let named = cfg.named_model().is_some();
    let store = if named { crate::account::AccountStore::load_in(home)? } else { Default::default() };
    store.resolve_profile(name, cfg, env, Default::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::load_config_from;

    /// `create_in` writes the profile config in one atomic step at
    /// 0o600 and still refuses to clobber an existing file.
    #[test]
    fn write_private_is_atomic_owner_only_and_never_clobbers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let body = "model = \"m\"\napi_key = \"secret\"\n";
        write_private(&path, body).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let err = write_private(&path, "other").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["config.toml".to_string()], "no temp files left");
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    /// A home with the legacy config.toml plus two profiles that differ
    /// in every connection setting and in an `[agent]` limit.
    fn home_with_two_profiles() -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::write(
            h.join("config.toml"),
            "model = \"legacy-model\"\nbase_url = \"https://legacy.example/v1\"\napi_key = \"k-legacy\"\n",
        )
        .unwrap();
        let work = create_in(h, "work", None).unwrap();
        std::fs::write(
            &work,
            "model = \"work-model\"\nbase_url = \"https://work.example/v1\"\napi_key = \"k-work\"\n\
             [agent]\nmax_turns = 7\n",
        )
        .unwrap();
        let local = create_in(h, "local", None).unwrap();
        std::fs::write(
            &local,
            "model = \"local-model\"\nbase_url = \"http://localhost:11434/v1\"\napi_key = \"k-local\"\n\
             api_kind = \"openai\"\n",
        )
        .unwrap();
        home
    }

    /// Load the active profile's config the way `load_config` does,
    /// against an empty project directory.
    fn load_active(home: &Path, cwd: &Path) -> Config {
        let name = resolve_startup(home, None, None).unwrap().0;
        load_config_from(Some(&config_path_in(home, &name)), cwd).unwrap()
    }

    #[test]
    fn names_are_validated() {
        for ok in ["work", "a", "my-profile_2", &"x".repeat(64)] {
            assert!(validate_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", "../etc", "a/b", "a b", "a.toml", "émoji", &"x".repeat(65)] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn create_list_and_refusals() {
        let home = home_with_two_profiles();
        let h = home.path();
        assert_eq!(list_in(h), vec!["default", "local", "work"]);
        assert!(create_in(h, "work", None).unwrap_err().contains("already exists"));
        assert!(create_in(h, DEFAULT, None).is_err());
        assert!(create_in(h, "../x", None).is_err());
        // Stray files, invalid names and folders without a config.toml
        // (a cancelled wizard) are not profiles.
        std::fs::write(profiles_dir(h).join("notes.txt"), "").unwrap();
        std::fs::create_dir_all(profiles_dir(h).join("bad name")).unwrap();
        std::fs::write(profiles_dir(h).join("bad name/config.toml"), "").unwrap();
        let half = prepare_dir_in(h, "half").unwrap();
        assert_eq!(list_in(h), vec!["default", "local", "work"]);
        assert!(!exists_in(h, "half"));
        // ...and the wizard can reuse that folder.
        assert_eq!(prepare_dir_in(h, "half").unwrap(), half);
        assert!(prepare_dir_in(h, "work").unwrap_err().contains("already exists"));
    }

    #[test]
    fn delete_removes_nested_and_flat_profiles_without_touching_shared_accounts() {
        let home = home_with_two_profiles();
        let h = home.path();
        let accounts = h.join("accounts.toml");
        std::fs::write(&accounts, "shared").unwrap();
        std::fs::write(dir_in(h, "work").join("api_key"), "private").unwrap();
        let shadowed = profiles_dir(h).join("work.toml");
        let flat = profiles_dir(h).join("old.toml");
        std::fs::write(&shadowed, "legacy").unwrap();
        std::fs::write(&flat, "legacy").unwrap();
        persist_in(h, "work").unwrap();

        delete_in(h, "old").unwrap();
        assert!(!flat.exists());
        assert_eq!(read_persisted_in(h).as_deref(), Some("work"));
        delete_in(h, "work").unwrap();
        assert!(!dir_in(h, "work").exists());
        assert!(!shadowed.exists());
        assert!(!active_file(h).exists());
        assert_eq!(list_in(h), [DEFAULT, "local"]);
        assert_eq!(std::fs::read_to_string(accounts).unwrap(), "shared");
    }

    #[test]
    fn delete_rejects_default_traversal_and_missing_names() {
        let home = home_with_two_profiles();
        let h = home.path();
        for bad in [DEFAULT, "../work", "work/../../config.toml", "no-such-profile"] {
            assert!(delete_in(h, bad).is_err(), "{bad:?}");
        }
        assert_eq!(list_in(h), [DEFAULT, "local", "work"]);
        assert!(config_path_in(h, DEFAULT).is_file());
    }

    #[cfg(unix)]
    #[test]
    fn delete_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;
        let home = home_with_two_profiles();
        let h = home.path();
        let outside = tempfile::tempdir().unwrap();
        let config = outside.path().join("config.toml");
        std::fs::write(&config, "outside").unwrap();
        symlink(outside.path(), dir_in(h, "linked")).unwrap();
        symlink(&config, profiles_dir(h).join("linkedfile.toml")).unwrap();
        let nested_config = prepare_dir_in(h, "linkedconfig").unwrap().join("config.toml");
        symlink(&config, &nested_config).unwrap();
        assert!(validate_delete_in(h, "linkedconfig").unwrap_err().contains("symlink"));
        assert!(delete_in(h, "linkedconfig").unwrap_err().contains("symlink"));
        assert!(nested_config.is_symlink());
        symlink(outside.path(), dir_in(h, "work").join("link")).unwrap();
        assert!(delete_in(h, "linked").is_err());
        assert!(delete_in(h, "linkedfile").is_err());
        delete_in(h, "work").unwrap();
        let other_home = tempfile::tempdir().unwrap();
        symlink(profiles_dir(h), profiles_dir(other_home.path())).unwrap();
        assert!(delete_in(other_home.path(), "local").is_err());
        assert!(exists_in(h, "local"));
        assert_eq!(std::fs::read_to_string(config).unwrap(), "outside");
    }

    #[test]
    fn each_profile_is_a_folder() {
        let home = home_with_two_profiles();
        let h = home.path();
        assert_eq!(dir_in(h, "work"), h.join("profiles/work"));
        assert_eq!(config_path_in(h, "work"), h.join("profiles/work/config.toml"));
        assert!(h.join("profiles/work/config.toml").is_file());
        assert_eq!(dir_in(h, DEFAULT), h);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir_in(h, "work")).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "the folder holds a key file");
        }
    }

    /// Flat files from the first version move into folders, keeping
    /// their contents; one whose folder already exists is left alone.
    #[test]
    fn flat_profile_files_migrate_into_folders() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::create_dir_all(profiles_dir(h)).unwrap();
        std::fs::write(profiles_dir(h).join("office.toml"), "model = \"office-m\"\n").unwrap();
        std::fs::write(profiles_dir(h).join("test01.toml"), "model = \"t-m\"\n").unwrap();
        create_in(h, "both", None).unwrap();
        std::fs::write(profiles_dir(h).join("both.toml"), "model = \"old\"\n").unwrap();
        std::fs::write(profiles_dir(h).join("notes.txt"), "").unwrap();

        let notes = migrate_flat_in(h);
        assert_eq!(notes.len(), 3, "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("`both`") && n.contains("not moved")));
        assert_eq!(list_in(h), vec!["default", "both", "office", "test01"]);
        let c = load_config_from(Some(&config_path_in(h, "office")), h).unwrap();
        assert_eq!(c.model.as_deref(), Some("office-m"));
        assert!(!profiles_dir(h).join("office.toml").exists());
        assert!(profiles_dir(h).join("both.toml").exists());
        assert!(migrate_flat_in(h).iter().all(|n| n.contains("`both`")), "idempotent");
    }

    #[test]
    fn flat_profiles_work_even_without_migration() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::create_dir_all(profiles_dir(h)).unwrap();
        let flat = profiles_dir(h).join("office.toml");
        std::fs::write(&flat, "model = \"office-m\"\n").unwrap();
        assert_eq!(list_in(h), vec!["default", "office"]);
        assert_eq!(resolve_startup(h, Some("office"), None).unwrap().0, "office");
        assert_eq!(config_path_in(h, "office"), flat);
        let c = load_config_from(Some(&flat), h).unwrap();
        assert_eq!(c.model.as_deref(), Some("office-m"));
    }

    #[test]
    fn named_copy_keeps_saved_bytes_and_references_without_activating() {
        let home = home_with_two_profiles();
        let h = home.path();
        let source = profiles_dir(h).join("old.toml");
        let body = "api_key_file = 'keys/from-cwd'\ndisabled_models = ['a/no']\n[orchestrator]\nmodel = 'a/main'\npreference = 'auto'\n[orchestrator.decision]\nbase_url = 'http://127.0.0.1:9'\nmodel = 'jev-1.13.0'\n[workers]\npool = ['a/work']\n";
        std::fs::write(&source, body).unwrap();
        persist_in(h, "work").unwrap();
        let dest = copy_as_new_in(h, "old", "new").unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), body);
        assert_eq!(std::fs::read_to_string(&source).unwrap(), body);
        assert_eq!(read_persisted_in(h).as_deref(), Some("work"));
        assert!(!dest.with_file_name("api_key").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(dest.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        }
        for (src, dst) in [("old", "new"), ("old", "old"), ("old", "default"), ("missing", "fresh"), ("../old", "fresh")] {
            assert!(copy_as_new_in(h, src, dst).is_err(), "{src} -> {dst}");
        }
        std::fs::write(source, "api_key = [ 'do-not-print-me' ]").unwrap();
        let error = copy_as_new_in(h, "old", "fresh").unwrap_err();
        assert!(!error.contains("do-not-print-me"));
        std::fs::remove_file(h.join("config.toml")).unwrap();
        assert!(copy_as_new_in(h, DEFAULT, "fresh").is_err());
        assert!(!dir_in(h, "fresh").exists());
    }

    #[test]
    fn rename_moves_a_nested_profile_with_its_private_files() {
        let home = home_with_two_profiles();
        let h = home.path();
        std::fs::write(dir_in(h, "work").join("api_key"), "private").unwrap();
        persist_in(h, "local").unwrap();
        let path = rename_in(h, "work", "office").unwrap();
        assert_eq!(path, h.join("profiles/office/config.toml"));
        assert!(!dir_in(h, "work").exists());
        assert_eq!(std::fs::read_to_string(dir_in(h, "office").join("api_key")).unwrap(), "private");
        let cfg = load_config_from(Some(&path), h).unwrap();
        assert_eq!(cfg.model.as_deref(), Some("work-model"));
        assert_eq!(list_in(h), [DEFAULT, "local", "office"]);
        assert_eq!(read_persisted_in(h).as_deref(), Some("local"), "an unrelated active file stays");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(dir_in(h, "office")).unwrap().permissions().mode() & 0o777, 0o700);
        }
    }

    #[test]
    fn rename_moves_a_legacy_flat_profile_into_a_private_folder() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::create_dir_all(profiles_dir(h)).unwrap();
        let flat = profiles_dir(h).join("old.toml");
        let body = "# keep me\nmodel = \"m\"\napi_key_file = 'keys/rel'\n";
        std::fs::write(&flat, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&flat, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let path = rename_in(h, "old", "new").unwrap();
        assert_eq!(path, h.join("profiles/new/config.toml"));
        assert!(!flat.exists() && !dir_in(h, "old").exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body, "relative key paths are not rewritten");
        assert_eq!(list_in(h), [DEFAULT, "new"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        }
    }

    #[test]
    fn rename_refuses_collisions_default_missing_and_shadowed_legacy_files() {
        let home = home_with_two_profiles();
        let h = home.path();
        std::fs::write(profiles_dir(h).join("flat.toml"), "model = 'f'\n").unwrap();
        for (old, new, reason) in [
            ("work", "local", "already exists"),
            ("work", "flat", "already exists"),
            ("flat", "work", "already exists"),
            ("work", DEFAULT, "default"),
            (DEFAULT, "fresh", "default"),
            ("work", "work", "already has that name"),
            ("missing", "fresh", "no profile `missing`"),
            ("../work", "fresh", "invalid profile name"),
            ("work", "a/b", "invalid profile name"),
        ] {
            let e = rename_in(h, old, new).unwrap_err();
            assert!(e.contains(reason), "{old} -> {new}: {e}");
        }
        // A cancelled wizard's empty folder still blocks the new name.
        prepare_dir_in(h, "half").unwrap();
        assert!(rename_in(h, "work", "half").unwrap_err().contains("already exists"));
        // A shadowed legacy file would resurrect `work`: refuse, touch nothing.
        let shadowed = profiles_dir(h).join("work.toml");
        std::fs::write(&shadowed, "model = 'legacy'\n").unwrap();
        assert!(rename_in(h, "work", "fresh").unwrap_err().contains("shadowed"));
        assert!(shadowed.is_file() && config_path_in(h, "work").ends_with("work/config.toml"));
        assert!(!dir_in(h, "fresh").exists());
        assert_eq!(list_in(h), [DEFAULT, "flat", "local", "work"]);
        // Inline keys never leak through an error.
        std::fs::remove_file(&shadowed).unwrap();
        std::fs::write(dir_in(h, "work").join("config.toml"), "api_key = [ 'do-not-print-me'").unwrap();
        let e = rename_in(h, "work", "fresh").unwrap_err();
        assert!(!e.contains("do-not-print-me"), "{e}");
        assert!(dir_in(h, "work").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn rename_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;
        let home = home_with_two_profiles();
        let h = home.path();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("config.toml"), "outside").unwrap();
        symlink(outside.path(), dir_in(h, "linked")).unwrap();
        symlink(outside.path().join("config.toml"), profiles_dir(h).join("linkedfile.toml")).unwrap();
        let nested_config = prepare_dir_in(h, "linkedconfig").unwrap().join("config.toml");
        symlink(outside.path().join("config.toml"), &nested_config).unwrap();
        for name in ["linked", "linkedfile", "linkedconfig"] {
            assert!(rename_in(h, name, "fresh").unwrap_err().contains("symlink"), "{name}");
        }
        symlink(outside.path(), dir_in(h, "target")).unwrap();
        assert!(rename_in(h, "work", "target").unwrap_err().contains("symlink"));
        let other_home = tempfile::tempdir().unwrap();
        symlink(profiles_dir(h), profiles_dir(other_home.path())).unwrap();
        assert!(rename_in(other_home.path(), "local", "fresh").is_err());
        assert!(exists_in(h, "local") && exists_in(h, "work"));
        assert_eq!(std::fs::read_to_string(outside.path().join("config.toml")).unwrap(), "outside");
    }

    #[test]
    fn rename_updates_the_active_profile_file() {
        let home = home_with_two_profiles();
        let h = home.path();
        persist_in(h, "work").unwrap();
        rename_in(h, "work", "office").unwrap();
        assert_eq!(read_persisted_in(h).as_deref(), Some("office"));
        assert_eq!(resolve_startup(h, None, None).unwrap(), ("office".to_string(), None));
    }

    #[test]
    fn rename_repoints_an_api_key_file_inside_the_profile_folder() {
        let home = home_with_two_profiles();
        let h = home.path();
        let old_key = dir_in(h, "work").join("api_key");
        std::fs::write(&old_key, "secret-key\n").unwrap();
        let outside = h.join("shared_key");
        for (written, expected) in [
            (old_key.display().to_string(), dir_in(h, "office").join("api_key").display().to_string()),
            ("~/.nanopi/profiles/work/api_key".into(), "~/.nanopi/profiles/office/api_key".into()),
            ("$HOME/.nanopi/profiles/work/api_key".into(), "$HOME/.nanopi/profiles/office/api_key".into()),
            (outside.display().to_string(), outside.display().to_string()),
            ("keys/work/api_key".into(), "keys/work/api_key".into()),
        ] {
            let body = format!(
                "# header comment\nmodel = \"work-model\"\napi_key_file   =   \"{written}\"   # where the key lives\n\n[agent]\nmax_turns = 7\n"
            );
            std::fs::write(config_path_in(h, "work"), &body).unwrap();
            // `~/.nanopi` expands to the nanopi home given to rename_in.
            let path = rename_in(h, "work", "office").unwrap();
            let after = std::fs::read_to_string(&path).unwrap();
            assert_eq!(after, body.replace(&written, &expected), "{written}");
            assert!(!after.contains("secret-key"));
            assert_eq!(std::fs::read_to_string(dir_in(h, "office").join("api_key")).unwrap(), "secret-key\n");
            rename_in(h, "office", "work").unwrap();
        }
        // The same for a flat profile whose key lives in a leftover folder.
        let flat_key = prepare_dir_in(h, "flat").unwrap().join("api_key");
        std::fs::write(&flat_key, "flat-key").unwrap();
        std::fs::write(profiles_dir(h).join("flat.toml"), format!("model = 'f'\napi_key_file = \"{}\"\n", flat_key.display())).unwrap();
        let path = rename_in(h, "flat", "renamed").unwrap();
        let cfg = load_config_from(Some(&path), h).unwrap();
        let key = dir_in(h, "renamed").join("api_key");
        assert_eq!(cfg.api_key_file.as_deref(), Some(key.as_path()));
        assert_eq!(std::fs::read_to_string(key).unwrap(), "flat-key");
    }

    #[test]
    fn create_copies_the_source_config() {
        let home = home_with_two_profiles();
        let h = home.path();
        let p = create_in(h, "copy", Some(&config_path_in(h, "work"))).unwrap();
        let cfg = load_config_from(Some(&p), home.path()).unwrap();
        assert_eq!(cfg.model.as_deref(), Some("work-model"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "a profile can hold an api key");
        }
    }

    /// Two profiles, switched back and forth: each switch loads exactly
    /// that profile's settings, and nothing carries over from the other
    /// (a key only `work` sets is gone after switching to `local`).
    #[test]
    fn switching_back_and_forth_keeps_profiles_isolated() {
        let home = home_with_two_profiles();
        let h = home.path();
        let cwd = tempfile::tempdir().unwrap();

        for _ in 0..2 {
            persist_in(h, "work").unwrap();
            let c = load_active(h, cwd.path());
            assert_eq!(c.model.as_deref(), Some("work-model"));
            assert_eq!(c.agent_config().max_turns, 7);
            assert_eq!(c.api_kind, None);
            let e = resolve_endpoint(&c, no_env).unwrap();
            assert_eq!(
                (e.base_url.as_str(), e.api_key.as_str()),
                ("https://work.example/v1", "k-work")
            );

            persist_in(h, "local").unwrap();
            let c = load_active(h, cwd.path());
            assert_eq!(c.model.as_deref(), Some("local-model"));
            assert_eq!(c.api_kind.as_deref(), Some("openai"));
            assert_eq!(
                c.agent_config().max_turns,
                crate::config::AgentConfig::default().max_turns,
                "work's [agent] max_turns must not leak into local"
            );
            let e = resolve_endpoint(&c, no_env).unwrap();
            assert_eq!(
                (e.base_url.as_str(), e.api_key.as_str()),
                ("http://localhost:11434/v1", "k-local")
            );
        }

        // Editing one profile leaves the other untouched.
        std::fs::write(config_path_in(h, "work"), "model = \"work-v2\"\n").unwrap();
        persist_in(h, "local").unwrap();
        assert_eq!(load_active(h, cwd.path()).model.as_deref(), Some("local-model"));
        persist_in(h, "work").unwrap();
        assert_eq!(load_active(h, cwd.path()).model.as_deref(), Some("work-v2"));
    }

    /// The persisted choice survives a "restart" (a fresh resolve from
    /// disk with no in-process state), `--profile` overrides it without
    /// changing it, and choosing `default` removes the file.
    #[test]
    fn active_profile_persists_across_reload() {
        let home = home_with_two_profiles();
        let h = home.path();
        assert_eq!(resolve_startup(h, None, None).unwrap().0, DEFAULT);

        persist_in(h, "work").unwrap();
        assert_eq!(resolve_startup(h, None, None).unwrap().0, "work");
        assert_eq!(resolve_startup(h, Some("local"), None).unwrap().0, "local");
        assert_eq!(resolve_startup(h, None, Some("local")).unwrap().0, "local");
        assert_eq!(resolve_startup(h, Some("work"), Some("local")).unwrap().0, "work");
        assert_eq!(read_persisted_in(h).as_deref(), Some("work"), "--profile is not persisted");

        persist_in(h, DEFAULT).unwrap();
        assert!(!h.join("active_profile").exists());
        assert_eq!(resolve_startup(h, None, None).unwrap().0, DEFAULT);
    }

    #[test]
    fn missing_profiles_error_or_fall_back() {
        let home = home_with_two_profiles();
        let h = home.path();
        let e = resolve_startup(h, Some("nope"), None).unwrap_err();
        assert!(e.contains("nope") && e.contains("work"), "{e}");
        assert!(resolve_startup(h, Some("../x"), None).is_err());
        // A persisted profile that was deleted warns and uses default.
        persist_in(h, "work").unwrap();
        std::fs::remove_file(config_path_in(h, "work")).unwrap();
        let (name, warn) = resolve_startup(h, None, None).unwrap();
        assert_eq!(name, DEFAULT);
        assert!(warn.unwrap().contains("work"));
    }

    /// With no profiles at all the legacy file is the global config,
    /// byte for byte the pre-profiles behaviour, and the project file is
    /// still merged over whichever profile is active.
    #[test]
    fn legacy_config_is_the_default_profile() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::write(h.join("config.toml"), "model = \"legacy-model\"\n").unwrap();
        assert_eq!(list_in(h), vec![DEFAULT]);
        assert_eq!(config_path_in(h, DEFAULT), h.join("config.toml"));
        let cwd = tempfile::tempdir().unwrap();
        assert_eq!(load_active(h, cwd.path()).model.as_deref(), Some("legacy-model"));

        // Project-local config still layers on top of a profile.
        std::fs::create_dir_all(cwd.path().join(".nanopi")).unwrap();
        std::fs::write(cwd.path().join(".nanopi/config.toml"), "base_url = \"https://proj/v1\"\n")
            .unwrap();
        create_in(h, "work", Some(&h.join("config.toml"))).unwrap();
        persist_in(h, "work").unwrap();
        let c = load_active(h, cwd.path());
        assert_eq!(c.model.as_deref(), Some("legacy-model"));
        assert_eq!(c.base_url.as_deref(), Some("https://proj/v1"));
    }

    #[test]
    fn endpoint_prefers_the_profile_and_falls_back_to_env() {
        let env = |k: &str| match k {
            "OPENAI_MODEL" => Some("env-model".to_string()),
            "OPENAI_API_KEY" => Some("env-key".to_string()),
            _ => None,
        };
        let cfg: Config = toml::from_str("model = \"p-model\"\napi_key = \"p-key\"").unwrap();
        let e = resolve_endpoint(&cfg, env).unwrap();
        assert_eq!((e.model.as_str(), e.api_key.as_str()), ("p-model", "p-key"));
        assert_eq!(e.base_url, "https://api.openai.com/v1");

        let empty: Config = toml::from_str("").unwrap();
        let e = resolve_endpoint(&empty, env).unwrap();
        assert_eq!((e.model.as_str(), e.api_key.as_str()), ("env-model", "env-key"));
        assert!(resolve_endpoint(&empty, no_env).unwrap_err().contains("model"));

        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key");
        std::fs::write(&key, "file-key\n").unwrap();
        let cfg: Config = toml::from_str(&format!(
            "model = \"m\"\napi_key_file = \"{}\"",
            key.display()
        ))
        .unwrap();
        assert_eq!(resolve_endpoint(&cfg, no_env).unwrap().api_key, "file-key");
    }

    /// The process-wide wiring: `switch` persists and selects, and
    /// `global_config_path` (which every loader uses) follows it.
    #[test]
    fn switch_moves_the_global_config_path() {
        let g = crate::TempNanopiHome::new();
        let h = g.path().to_path_buf();
        create_in(&h, "work", None).unwrap();
        assert_eq!(crate::paths::global_config_path(), Some(h.join("config.toml")));
        assert!(switch("nope").is_err());
        assert_eq!(current(), DEFAULT, "a failed switch changes nothing");

        switch("work").unwrap();
        assert_eq!(current(), "work");
        assert_eq!(read_persisted_in(&h).as_deref(), Some("work"));
        assert_eq!(crate::paths::global_config_path(), Some(config_path_in(&h, "work")));

        switch(DEFAULT).unwrap();
        assert_eq!(crate::paths::global_config_path(), Some(h.join("config.toml")));
    }
}
