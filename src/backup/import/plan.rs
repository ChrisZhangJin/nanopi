use super::*;

// ── planning ─────────────────────────────────────────────────────────

/// Validate a decrypted bundle against `home` and compare every item with
/// what exists. Fails on invalid content or unresolvable references,
/// never on a mere name collision (that is what the choices decide).
pub fn plan_import(home: &Path, bundle: Bundle, opts: ImportOptions) -> Result<ImportPlan, String> {
    let mut notes = Vec::new();
    let renames: BTreeMap<&str, &str> = opts
        .renames
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    for from in renames.keys() {
        if !bundle.profiles.iter().any(|p| p.name == *from) {
            return Err(format!(
                "--rename-profile: the backup has no profile `{from}`"
            ));
        }
    }
    let store = AccountStore::load_in(home)?;
    let bundle_accounts: BTreeMap<&str, usize> = bundle
        .accounts
        .iter()
        .enumerate()
        .map(|(i, a)| (a.id.as_str(), i))
        .collect();
    if bundle_accounts.len() != bundle.accounts.len() {
        return Err("backup lists an account twice".into());
    }

    // Profiles.
    let mut profiles = Vec::new();
    let mut wanted_accounts: BTreeSet<String> = BTreeSet::new();
    let mut targets = BTreeSet::new();
    if opts.sections.profiles {
        for (index, p) in bundle.profiles.iter().enumerate() {
            profile::validate_name(&p.name)
                .map_err(|_| "backup contains an invalid profile name")?;
            let target = renames
                .get(p.name.as_str())
                .map_or(p.name.clone(), |t| (*t).to_owned());
            profile::validate_name(&target)?;
            if !targets.insert(target.clone()) {
                return Err(format!("two profiles would be imported as `{target}`"));
            }
            if p.config.len() > MAX_CONFIG_BYTES
                || p.api_key.as_ref().is_some_and(|k| k.len() > MAX_KEY_BYTES)
            {
                return Err(format!("profile `{}` is too large", p.name));
            }
            let (config, executable) = profile_config_for(&target, p)?;
            for id in &p.accounts {
                crate::account::validate_id(id)
                    .map_err(|_| "backup contains an invalid account reference")?;
                if !bundle_accounts.contains_key(id.as_str()) && !store.accounts().contains_key(id)
                {
                    return Err(format!(
                        "profile `{}` needs account `{id}`, which is neither in the backup nor configured here",
                        p.name
                    ));
                }
                wanted_accounts.insert(id.clone());
            }
            let key = p
                .api_key
                .clone()
                .filter(|_| p.managed_key)
                .map(Zeroizing::new);
            let mut local = profile_local(home, &target)?;
            let (mut replace_config, mut kept_local) = (None, Vec::new());
            if local == Local::Present {
                match replacement_config(home, &target, &config, key.is_some()) {
                    Ok((text, kept)) => (replace_config, kept_local) = (Some(text), kept),
                    Err(_) => {
                        local = Local::Locked(
                            "its local settings cannot be combined with the imported ones; kept"
                                .into(),
                        )
                    }
                }
            }
            if p.managed_key && key.is_none() {
                notes.push(format!("note: profile `{target}` had a key file that is not in this backup; a new profile needs one from the profile wizard"));
            }
            profiles.push(ProfileItem {
                index,
                target,
                local,
                config,
                replace_config,
                kept_local,
                key,
                executable,
            });
        }
    }

    // Accounts: the whole section, plus every dependency of an imported profile.
    if opts.sections.accounts {
        wanted_accounts.extend(bundle.accounts.iter().map(|a| a.id.clone()));
    } else if !wanted_accounts.is_empty() {
        notes.push(format!(
            "note: accounts required by the imported profiles are included: {}",
            list(&wanted_accounts)
        ));
    }
    let mut accounts = Vec::new();
    for id in &wanted_accounts {
        let Some(&i) = bundle_accounts.get(id.as_str()) else {
            continue;
        }; // configured here only
        let entry = &bundle.accounts[i];
        crate::account::validate_id(&entry.id)
            .map_err(|_| "backup contains an invalid account id")?;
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
                    (
                        Local::Present,
                        Some((def, key.clone(), !bundle_has_credential)),
                    )
                }
            }
        };
        accounts.push(AccountItem {
            id: id.clone(),
            local,
            account,
            key,
            replace,
        });
    }

    // Skills.
    let mut skills = Vec::new();
    if opts.sections.skills && !bundle.skills.is_empty() {
        let root = home.join("skills");
        if !matches!(
            fsutil::kind(&root).map_err(|_| "cannot inspect the skills directory")?,
            Kind::Missing | Kind::Dir
        ) {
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
            let local =
                match fsutil::kind(&root.join(&s.name)).map_err(|_| "cannot inspect a skill")? {
                    Kind::Missing => Local::Absent,
                    Kind::Dir | Kind::File => Local::Present,
                    Kind::Other => {
                        Local::Locked("not a plain file or directory here (symlink?); kept".into())
                    }
                };
            skills.push(Indexed {
                index,
                local,
                existing: None,
            });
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
                return Err(format!(
                    "MCP server `{}` must have exactly one of command or url",
                    shown(&m.name)
                ));
            }
            let local = if live.contains(&m.name) {
                Local::Present
            } else {
                Local::Absent
            };
            mcp.push(Indexed {
                index,
                local,
                existing: None,
            });
        }
    }

    // Memory.
    let mut memory = Vec::new();
    if opts.sections.memory && !bundle.memory.is_empty() {
        let store = crate::memory::Store::at(home);
        let forgotten = if exists(&store.root)? {
            store.forgotten()
        } else {
            BTreeSet::new()
        };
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
            } else if exists(&store.root.join("archive").join(&file))?
                || exists(&store.root.join("trash").join(&file))?
            {
                local = Local::Locked("archived or in the trash here; kept".into());
            } else {
                for kind in MEMORY_KINDS {
                    let path = store.root.join("library").join(kind).join(&file);
                    match fsutil::kind(&path).map_err(|_| "cannot inspect memory")? {
                        Kind::Missing => {}
                        Kind::File => {
                            let same = fsutil::read_regular(&path, MAX_MEMORY_ENTRY_BYTES)
                                .ok()
                                .flatten()
                                .is_some_and(|b| b == m.text.as_bytes());
                            local = if same && *kind == m.kind {
                                Local::Identical
                            } else {
                                Local::Present
                            };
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
            memory.push(Indexed {
                index,
                local,
                existing,
            });
        }
    }

    // Sessions.
    let mut sessions = Vec::new();
    if opts.sections.sessions && !bundle.sessions.is_empty() {
        let root = home.join("sessions");
        if !matches!(
            fsutil::kind(&root).map_err(|_| "cannot inspect the sessions directory")?,
            Kind::Missing | Kind::Dir
        ) {
            return Err(format!("{} is not a plain directory", root.display()));
        }
        let active = active_sessions(home);
        let mut seen = BTreeSet::new();
        for (index, f) in bundle.sessions.iter().enumerate() {
            crate::session::validate_session_id(&f.id)
                .map_err(|_| "backup contains an invalid session id")?;
            if f.data.len() > MAX_SESSION_BYTES || validate_session_text(&f.data).is_err() {
                return Err(format!(
                    "session `{}` in the backup is invalid",
                    shown(&f.id)
                ));
            }
            if !seen.insert(f.id.clone()) {
                return Err("backup lists a session twice".into());
            }
            let path = root.join(format!("{}.jsonl", f.id));
            let local = match fsutil::kind(&path).map_err(|_| "cannot inspect a session")? {
                Kind::Missing => Local::Absent,
                Kind::File if active.contains(&f.id) => {
                    Local::Locked("the active session of a directory here; never replaced".into())
                }
                Kind::File => {
                    let same = fsutil::read_regular(&path, MAX_SESSION_BYTES)
                        .ok()
                        .flatten()
                        .is_some_and(|b| b == f.data.as_bytes());
                    if same {
                        Local::Identical
                    } else {
                        Local::Present
                    }
                }
                _ => Local::Locked("not a regular file here; kept".into()),
            };
            sessions.push(Indexed {
                index,
                local,
                existing: None,
            });
        }
    }

    let mut choices = opts.choices;
    // A group with nothing in it needs no decision.
    let mut plan = ImportPlan {
        bundle,
        choices,
        profiles,
        accounts,
        skills,
        mcp,
        memory,
        sessions,
        notes,
    };
    for g in Group::ALL {
        if !plan.has(g) && choices.get(g).is_none() {
            choices.set(g, Choice::Skip);
        }
    }
    plan.choices = choices;
    Ok(plan)
}

/// What exists here under a profile name.
pub(super) fn profile_local(home: &Path, target: &str) -> Result<Local, String> {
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
            return Ok(Local::Locked(
                "its config.toml or api_key here is not a regular file (symlink?); kept".into(),
            ));
        }
        return Ok(Local::Present);
    }
    let dir = profile::profiles_dir(home).join(target);
    if exists(&profile::profiles_dir(home).join(format!("{target}.toml")))? {
        return Ok(Local::Locked(
            "stored as a legacy profiles/<name>.toml file here; kept".into(),
        ));
    }
    match fsutil::kind(&dir).map_err(|_| format!("cannot inspect {}", dir.display()))? {
        Kind::Missing => Ok(Local::Absent),
        Kind::Dir if file_ok(&dir.join("config.toml"))? && file_ok(&dir.join("api_key"))? => {
            Ok(Local::Present)
        }
        _ => Ok(Local::Locked(
            "not a plain profile folder here (symlink?); kept".into(),
        )),
    }
}

/// The imported config with the local trust settings (never imported,
/// never dropped) and — when the bundle brings no credential — the local
/// credential settings carried over.
pub(super) fn replacement_config(
    home: &Path,
    target: &str,
    imported: &str,
    bundle_key: bool,
) -> Result<(String, Vec<&'static str>), String> {
    let mut doc = imported
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| "invalid imported configuration")?;
    let path = profile::dir_in(home, target).join("config.toml");
    let mut kept = Vec::new();
    let local = match fsutil::read_regular(&path, MAX_CONFIG_BYTES) {
        Ok(Some(b)) => String::from_utf8(b)
            .ok()
            .and_then(|t| t.parse::<toml_edit::DocumentMut>().ok()),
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
        let bundle_credential =
            bundle_key || doc.contains_key("api_key") || doc.contains_key("api_key_file");
        if !bundle_credential
            && (local.contains_key("api_key") || local.contains_key("api_key_file"))
        {
            for key in ["api_key", "api_key_file"] {
                if let Some(item) = local.get(key) {
                    doc.insert(key, item.clone());
                }
            }
            kept.push("local credential kept");
        }
    }
    let text = doc.to_string();
    toml::from_str::<crate::config::Config>(&text)
        .map_err(|_| format!("profile `{target}`: the merged configuration is invalid"))?;
    Ok((text, kept))
}
