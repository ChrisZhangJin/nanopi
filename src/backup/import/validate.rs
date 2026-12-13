use super::*;

// ── validation helpers ───────────────────────────────────────────────

/// The config text for an imported profile, and whether it carries
/// executable settings (hooks/extensions/verify).
pub(super) fn profile_config_for(target: &str, p: &ProfileEntry) -> Result<(String, bool), String> {
    let bad = || {
        format!(
            "profile `{}` in the backup has an invalid configuration",
            p.name
        )
    };
    let mut doc = p
        .config
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| bad())?;
    for key in TRUST_KEYS {
        doc.remove(key);
    }
    if p.managed_key {
        let file = if target == profile::DEFAULT {
            "~/.nanopi/api_key".to_owned()
        } else {
            format!("~/.nanopi/profiles/{target}/api_key")
        };
        doc["api_key_file"] = toml_edit::value(file);
    }
    let text = doc.to_string();
    toml::from_str::<crate::config::Config>(&text).map_err(|_| bad())?;
    Ok((text, EXEC_KEYS.iter().any(|k| doc.contains_key(k))))
}

pub(super) fn account_for_import(
    entry: &AccountEntry,
) -> Result<(Account, Option<Zeroizing<String>>), String> {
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
                account.key_file = Some(
                    Path::new("accounts").join(format!("{id}-{}.key", crate::util::uuid::v7())),
                );
            }
        },
        KeySource::Plain => match &entry.key {
            Some(k) if k.len() <= MAX_KEY_BYTES => account.key = Some(k.clone()),
            Some(_) => return Err(format!("account `{id}`: key is too large")),
            None => {
                let var: String = id
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() {
                            c.to_ascii_uppercase()
                        } else {
                            '_'
                        }
                    })
                    .collect();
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
    check
        .validate()
        .map_err(|e| format!("account `{id}` in the backup is invalid: {e}"))?;
    if let Some(k) = &mut check.key {
        k.zeroize();
    }
    Ok((account, key))
}

pub(super) fn validate_skill(s: &SkillEntry) -> Result<(), String> {
    let bad = || format!("skill `{}` in the backup is invalid", shown(&s.name));
    if !fsutil::safe_component(&s.name) || s.name.starts_with('.') || s.files.is_empty() {
        return Err(bad());
    }
    if s.single_file
        && (!s.name.ends_with(".md") || s.files.len() != 1 || s.files[0].path != s.name)
    {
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

pub(super) fn validate_memory(m: &MemoryEntry) -> Result<(), String> {
    let bad = || "backup contains an invalid memory entry".to_string();
    if !MEMORY_KINDS.contains(&m.kind.as_str())
        || !crate::memory::valid_id(&m.id)
        || m.text.len() > MAX_MEMORY_ENTRY_BYTES
    {
        return Err(bad());
    }
    let entry = crate::memory::Entry::parse(&m.text, PathBuf::from(format!("{}.md", m.id)))
        .ok_or_else(bad)?;
    let dir = match entry.kind {
        crate::memory::Kind::Environment => "environments",
        crate::memory::Kind::Troubleshooting => "troubleshooting",
        crate::memory::Kind::Method => "methods",
    };
    if dir != m.kind
        || m.text.contains(crate::memory::ENV_OPEN)
        || m.text.contains(crate::memory::ENV_CLOSE)
    {
        return Err(bad());
    }
    Ok(())
}

pub(super) fn read_mcp(home: &Path) -> Result<Option<serde_json::Value>, String> {
    let Some(bytes) = fsutil::read_regular(&home.join("mcp.json"), MAX_MCP_BYTES)
        .map_err(|_| "cannot read mcp.json")?
    else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| "the existing mcp.json is not valid JSON".into())
}

pub(super) fn live_mcp_names(home: &Path) -> Result<BTreeSet<String>, String> {
    Ok(read_mcp(home)?
        .and_then(|v| {
            v.get("mcpServers")
                .and_then(|v| v.as_object())
                .map(|o| o.keys().cloned().collect())
        })
        .unwrap_or_default())
}
