use super::*;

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
pub(super) fn snapshot_bundle(home: &Path, plan: &ImportPlan) -> Result<Bundle, String> {
    let b = &plan.bundle;
    let mut w = Vec::new();
    let replaced = |g: Group, kind: &str| -> Vec<String> {
        plan.acts(g)
            .into_iter()
            .filter(|(k, _, a)| *k == kind && *a == Act::Replace)
            .map(|(_, n, _)| n)
            .collect()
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
                let raw = fsutil::read_regular(&path, MAX_CONFIG_BYTES)
                    .ok()
                    .flatten()
                    .and_then(|b| String::from_utf8(b).ok())
                    .unwrap_or_default();
                profiles.push(ProfileEntry {
                    name,
                    config: raw,
                    managed_key: false,
                    api_key: None,
                    accounts: Vec::new(),
                });
            }
        }
    }
    let accounts = replaced(Group::Profiles, "account")
        .into_iter()
        .filter_map(|id| {
            store
                .accounts()
                .get(&id)
                .map(|a| export_account(home, &id, a, true, &mut w))
        })
        .collect();
    let skill_names = replaced(Group::Skills, "skill");
    let skills = if skill_names.is_empty() {
        Vec::new()
    } else {
        export_skills(home, &skill_names, &mut w)?
    };
    let mut mcp_servers = Vec::new();
    let mcp_names = replaced(Group::Skills, "MCP server");
    if !mcp_names.is_empty() {
        let value = read_mcp(home)?.unwrap_or_default();
        for name in mcp_names {
            if let Some(server) = value
                .get("mcpServers")
                .and_then(|s| s.get(&name))
                .and_then(|raw| serde_json::from_value::<McpServer>(raw.clone()).ok())
            {
                mcp_servers.push(McpEntry { name, server });
            }
        }
    }
    let mut memory = Vec::new();
    for m in plan
        .memory
        .iter()
        .filter(|m| act(&m.local, plan.choices.resolved(Group::Memory)) == Some(Act::Replace))
    {
        let Some(path) = &m.existing else { continue };
        let text = fsutil::read_regular(path, MAX_MEMORY_ENTRY_BYTES)
            .ok()
            .flatten()
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_default();
        let kind = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("methods")
            .to_owned();
        memory.push(MemoryEntry {
            kind,
            id: b.memory[m.index].id.clone(),
            text,
        });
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

pub(super) fn write_snapshot(
    home: &Path,
    plan: &ImportPlan,
    to: &SnapshotTo,
) -> Result<PathBuf, String> {
    let bundle = snapshot_bundle(home, plan)?;
    let plain = Zeroizing::new(
        serde_json::to_vec(&bundle).map_err(|_| "cannot encode the rollback snapshot")?,
    );
    if plain.len() > MAX_BUNDLE_BYTES {
        return Err(
            "the rollback snapshot would exceed the bundle size limit; overwrite fewer sections"
                .into(),
        );
    }
    let packed = crypto::compress(&plain)?;
    let sealed = crypto::seal_packed(&packed, to.password, to.iterations)?;
    let dir = std::path::absolute(to.dir).map_err(|_| "cannot resolve the snapshot directory")?;
    if !std::fs::metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return Err(format!("{} is not a directory", dir.display()));
    }
    fsutil::write_unique(&dir, &timestamped("nanopi-rollback"), EXTENSION, &sealed)
}
