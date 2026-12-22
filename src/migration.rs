//! Conservative import of global legacy profiles. `legacy_compat` keeps the
//! original connection settings live; importing never changes a chat endpoint.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use toml_edit::{value, DocumentMut, Item, Table};

use crate::account::{Account, AccountStore, ModelRef, FILE_NAME};
use crate::{config::Config, profile};

#[derive(Default)]
pub struct MigrationReport {
    pub notes: Vec<String>,
    pub errors: Vec<String>,
}

struct Import {
    name: String,
    path: PathBuf,
    original: String,
    doc: DocumentMut,
    model: String,
    account: Account,
    key_path: Option<PathBuf>,
    inline_key: Option<String>,
}

/// Scope is the user config root only. Dry-run reads configuration and
/// metadata, never opens legacy key files, and never writes anything.
pub fn migrate_in(home: &Path, dry_run: bool) -> MigrationReport {
    let mut report = MigrationReport::default();
    let imports = candidates(home, &mut report);
    if imports.is_empty() {
        return report;
    }
    if dry_run {
        apply(home, imports, true, &mut report);
        return report;
    }

    // Re-plan under the lock: several nanopi processes (including children)
    // may start at once. Keep the lock inode stable, including on errors.
    let result = (|| -> io::Result<()> {
        let _lock = lock_accounts(home)?;
        report = MigrationReport::default();
        let imports = candidates(home, &mut report);
        apply(home, imports, false, &mut report);
        Ok(())
    })();
    if let Err(e) = result {
        report
            .errors
            .push(format!("cannot lock account migration: {e}"));
    }
    report
}

fn candidates(home: &Path, report: &mut MigrationReport) -> Vec<Import> {
    profile::list_in(home)
        .into_iter()
        .filter_map(|name| {
            let path = profile::config_path_in(home, &name);
            match candidate(home, name.clone(), path) {
                Ok(v) => v,
                Err(e) => {
                    report
                        .errors
                        .push(format!("profile `{name}` not imported: {e}"));
                    None
                }
            }
        })
        .collect()
}

fn candidate(home: &Path, name: String, path: PathBuf) -> Result<Option<Import>, String> {
    let original = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read config: {e}")),
    };
    let doc: DocumentMut = original.parse().map_err(|_| "invalid TOML")?;
    if doc.contains_key("orchestrator") {
        return Ok(None);
    }
    let cfg: Config = toml::from_str(&original).map_err(|_| "invalid config")?;
    let Some(model) = cfg.model else {
        return Ok(None);
    };
    if format!("default/{model}").parse::<ModelRef>().is_err() || model == "*" {
        return Ok(None);
    }

    // No stable source to import: the legacy process supplies this credential
    // from its environment, possibly only when run from a particular shell.
    if cfg.api_key.is_none() && cfg.api_key_file.is_none() {
        return Ok(None);
    }
    let key_path = if cfg.api_key.is_none() {
        let p = crate::paths::expand_home_in(&cfg.api_key_file.unwrap().to_string_lossy(), home);
        // Legacy relative paths are relative to each invocation's cwd.
        if !p.is_absolute() {
            return Ok(None);
        }
        if !p.is_file() {
            return Err("legacy api_key_file is unavailable".into());
        }
        Some(p)
    } else {
        None
    };
    let account = Account {
        base_url: cfg
            .base_url
            .unwrap_or_else(|| "https://api.openai.com/v1".into()),
        vendor: cfg.provider,
        api_kind: cfg.api_kind,
        key_source: None,
        key_file: Some("accounts/pending.key".into()),
        key_env: None,
        keychain_service: None,
        key: None,
        max_concurrency: None,
        discovery: None,
        discovery_ttl_hours: None,
        prompt_cache: None,
        balance: None,
        enabled: None,
        models: Default::default(),
    };
    if account.validate().is_err() {
        return Ok(None);
    }
    if fs::symlink_metadata(&path)
        .map_err(|e| e.to_string())?
        .is_symlink()
    {
        return Err("won't rewrite a symlinked profile".into());
    }
    Ok(Some(Import {
        name,
        path,
        original,
        doc,
        model,
        account,
        key_path,
        inline_key: cfg.api_key,
    }))
}

fn apply(home: &Path, imports: Vec<Import>, dry_run: bool, report: &mut MigrationReport) {
    if imports.is_empty() {
        return;
    }
    let path = home.join(FILE_NAME);
    let existing = match read_existing(&path) {
        Ok(v) => v,
        Err(e) => {
            report.errors.push(format!("cannot import accounts: {e}"));
            return;
        }
    };
    let mut accounts = match existing.as_ref() {
        Some(s) => match s.parse::<DocumentMut>() {
            Ok(doc) => doc,
            Err(_) => {
                report.errors.push("cannot edit accounts.toml".into());
                return;
            }
        },
        None => DocumentMut::new(),
    };
    let mut previous = existing;
    for import in imports {
        let name = import.name.clone();
        if let Err(e) = apply_one(
            home,
            &path,
            &mut accounts,
            &mut previous,
            import,
            dry_run,
            report,
        ) {
            report
                .errors
                .push(format!("profile `{name}` not imported: {e}"));
        }
    }
}

fn read_existing(path: &Path) -> Result<Option<String>, String> {
    match fs::symlink_metadata(path) {
        Ok(m) if !m.is_file() => return Err("accounts.toml is not a regular file".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot stat accounts.toml: {e}")),
        _ => {}
    }
    let s = fs::read_to_string(path).map_err(|e| format!("cannot read accounts.toml: {e}"))?;
    AccountStore::parse_file(&s)?;
    Ok(Some(s))
}

fn apply_one(
    home: &Path,
    accounts_path: &Path,
    doc: &mut DocumentMut,
    previous: &mut Option<String>,
    mut import: Import,
    dry_run: bool,
    report: &mut MigrationReport,
) -> Result<(), String> {
    let mut next = doc.clone();
    if !next.contains_key("accounts") {
        next["accounts"] = Item::Table(Table::new());
    }
    let inline = next["accounts"].is_inline_table();
    let accounts = next["accounts"]
        .as_table_like_mut()
        .ok_or("invalid accounts table")?;
    let (id, key) = (1..=10_000)
        .find_map(|i| {
            let id = if i == 1 {
                import.name.clone()
            } else {
                let suffix = format!("-{i}");
                format!(
                    "{}{suffix}",
                    &import.name[..import.name.len().min(64 - suffix.len())]
                )
            };
            let key = PathBuf::from(format!("accounts/{id}.key"));
            (!accounts.contains_key(&id)
                && home
                    .join(&key)
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound))
            .then_some((id, key))
        })
        .ok_or("no available account id or key path")?;
    import.account.key_file = Some(key.clone());
    let entry =
        toml_edit::ser::to_document(&import.account).map_err(|_| "cannot serialize account")?;
    accounts.insert(
        &id,
        if inline || accounts.is_dotted() {
            Item::Value(toml_edit::Value::InlineTable(
                entry.into_table().into_inline_table(),
            ))
        } else {
            Item::Table(entry.into_table())
        },
    );
    let body = next.to_string();
    AccountStore::parse_file(&body)?;
    let mut section = Table::new();
    section.insert("model", value(format!("{id}/{}", import.model)));
    section.insert("legacy_compat", value(true));
    import.doc["orchestrator"] = Item::Table(section);

    let note = format!(
        "profile `{}`: {} account `{id}` (legacy settings retained)",
        import.name,
        if dry_run { "would import" } else { "imported" }
    );
    if dry_run {
        *doc = next;
        report.notes.push(note);
        return Ok(());
    }

    // First back up every existing target. Publish key then accounts table,
    // then profile last. A failed profile rewrite cannot break legacy startup.
    backup(&import.path, &import.original).map_err(|e| format!("cannot back up profile: {e}"))?;
    if let Some(s) = previous {
        backup_preserving_existing(accounts_path, s)
            .map_err(|e| format!("cannot back up accounts.toml: {e}"))?;
    }
    let target = home.join(key);
    let dir = home.join("accounts");
    profile::create_private_dir(&dir).map_err(|e| format!("cannot create accounts/: {e}"))?;
    if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err("accounts/ must not be a symlink".into());
    }
    let mut dest = private_options()
        .create_new(true)
        .open(&target)
        .map_err(|e| format!("cannot create key file: {e}"))?;
    let result = (|| -> io::Result<()> {
        if let Some(path) = import.key_path {
            io::copy(&mut File::open(path)?, &mut dest)?;
        } else if let Some(key) = import.inline_key {
            dest.write_all(key.as_bytes())?;
        }
        dest.sync_all()
    })();
    drop(dest);
    if let Err(e) = result.and_then(|_| replace(accounts_path, &body)) {
        let _ = fs::remove_file(&target);
        return Err(format!("cannot save imported account/key file: {e}"));
    }
    *doc = next;
    *previous = Some(body);
    replace(&import.path, &import.doc.to_string())
        .map_err(|e| format!("account `{id}` saved, but could not update profile: {e}"))?;
    report.notes.push(note);
    Ok(())
}

pub(crate) fn lock_accounts(home: &Path) -> io::Result<File> {
    let lock = private_options()
        .create(true)
        .truncate(false)
        .open(home.join(".accounts-migrate.lock"))?;
    lock.lock()?;
    Ok(lock)
}

fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

fn backup(path: &Path, body: &str) -> io::Result<()> {
    let mut name = path.as_os_str().to_owned();
    name.push(".bak");
    let path = PathBuf::from(name);
    if let Ok(meta) = path.symlink_metadata() {
        if meta.is_file() && fs::read_to_string(&path)? == body {
            return Ok(());
        }
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "existing .bak differs; leaving it intact",
        ));
    }
    publish(&path, body, false)
}

/// Numbered `<stem>.toml.<uuidv7>.bak` siblings kept per config file.
pub const NUMBERED_BACKUPS_KEPT: usize = 5;

/// Do not overwrite older backups when rewriting the same config again.
pub(crate) fn backup_preserving_existing(path: &Path, body: &str) -> io::Result<()> {
    match backup(path, body) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let numbered = path.with_extension(format!("toml.{}", crate::util::uuid::v7()));
            let result = backup(&numbered, body);
            if result.is_ok() {
                prune_numbered_backups(path, NUMBERED_BACKUPS_KEPT);
            }
            result
        }
        other => other,
    }
}

/// Best-effort cleanup of old numbered backups of `path`: keeps the
/// newest `keep` names of the form `<file name>.<uuidv7>.bak` (uuid v7
/// sorts by time), never touches the plain `<file>.bak` or anything else.
/// Errors are ignored so a prune never fails the save.
pub(crate) fn prune_numbered_backups(path: &Path, keep: usize) {
    let Some(dir) = path.parent() else {
        return;
    };
    let Some(prefix) = numbered_prefix(path) else {
        return;
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if numbered_backup_matches(name, &prefix) {
            names.push(name.to_string());
        }
    }
    if names.len() <= keep {
        return;
    }
    names.sort_unstable();
    let remove = names.len() - keep;
    for name in &names[..remove] {
        let _ = fs::remove_file(dir.join(name));
    }
}

/// `<file name>.<stem>.toml.` — the shared prefix of numbered backups.
fn numbered_prefix(path: &Path) -> Option<String> {
    let name = path.with_extension("toml");
    let name = name.file_name()?.to_str()?;
    Some(format!("{name}."))
}

fn numbered_backup_matches(name: &str, prefix: &str) -> bool {
    let Some(rest) = name.strip_prefix(prefix) else {
        return false;
    };
    let Some(id) = rest.strip_suffix(".bak") else {
        return false;
    };
    id.len() == 36 && crate::util::uuid::parse(id).is_ok()
}

fn replace(path: &Path, body: &str) -> io::Result<()> {
    publish(path, body, true)
}

pub(crate) fn publish(path: &Path, body: &str, replace: bool) -> io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", crate::util::uuid::v7()));
    let mut f = private_options().create_new(true).open(&tmp)?;
    let result = (|| {
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
        drop(f);
        if replace {
            fs::rename(&tmp, path)
        } else {
            fs::hard_link(&tmp, path)
        }
    })();
    let _ = fs::remove_file(&tmp);
    result
}

/// Which step of [`edit_toml_held`] failed; callers map each to their own
/// user-visible message.
#[derive(Debug)]
pub(crate) enum EditFail {
    Lock,
    Inspect,
    NotRegular,
    Read(io::Error),
    Parse,
    Backup,
    Save,
}

/// Which text a validation callback is looking at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Checked {
    /// The file as read, before the edit.
    Original,
    /// The edited document, before it replaces the file.
    Edited,
}

/// Knobs for [`edit_toml_locked`] / [`edit_toml_held`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct EditPolicy {
    /// Keep a backup of the previous body before replacing an existing file.
    pub backup: bool,
    /// Leave the file alone when the edit changed nothing.
    pub skip_unchanged: bool,
}

/// Edit a TOML file under the accounts write lock: take the lock, then
/// [`edit_toml_held`]. `home` must already exist.
pub(crate) fn edit_toml_locked<T>(
    home: &Path,
    path: &Path,
    policy: EditPolicy,
    fail: impl Fn(EditFail) -> String,
    check: impl Fn(&str, Checked) -> Result<(), String>,
    edit: impl FnOnce(&mut DocumentMut) -> Result<T, String>,
) -> Result<T, String> {
    let lock = lock_accounts(home).map_err(|_| fail(EditFail::Lock))?;
    edit_toml_held(&lock, path, policy, fail, check, edit)
}

/// The shared write-safety envelope for config-like TOML files: refuse a
/// symlink or non-regular target, read, validate, edit with `toml_edit`
/// (comments survive), re-validate the result, optionally back up the old
/// body, then publish atomically (temp file + rename). A missing file is
/// edited as an empty document. `_lock` proves the caller holds the
/// accounts lock, so callers that already hold it (a sweep over many
/// profiles) do not take it twice.
pub(crate) fn edit_toml_held<T>(
    _lock: &File,
    path: &Path,
    policy: EditPolicy,
    fail: impl Fn(EditFail) -> String,
    check: impl Fn(&str, Checked) -> Result<(), String>,
    edit: impl FnOnce(&mut DocumentMut) -> Result<T, String>,
) -> Result<T, String> {
    let original = match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => {
            Some(fs::read_to_string(path).map_err(|e| fail(EditFail::Read(e)))?)
        }
        Ok(_) => return Err(fail(EditFail::NotRegular)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return Err(fail(EditFail::Inspect)),
    };
    let text = original.as_deref().unwrap_or("");
    check(text, Checked::Original)?;
    let mut doc = text
        .parse::<DocumentMut>()
        .map_err(|_| fail(EditFail::Parse))?;
    let result = edit(&mut doc)?;
    let updated = doc.to_string();
    if policy.skip_unchanged && updated == text {
        return Ok(result);
    }
    check(&updated, Checked::Edited)?;
    if let (true, Some(body)) = (policy.backup, &original) {
        backup_preserving_existing(path, body).map_err(|_| fail(EditFail::Backup))?;
    }
    publish(path, &updated, true).map_err(|_| fail(EditFail::Save))?;
    Ok(result)
}

#[cfg(test)]
mod tests;
