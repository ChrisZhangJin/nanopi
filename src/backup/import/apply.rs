use super::*;

// ── apply ────────────────────────────────────────────────────────────

/// Undo log for a partially applied import.
pub(super) enum Undo {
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
pub(super) fn rollback(undo: Vec<Undo>) -> bool {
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
                removed
                    .and_then(|_| std::fs::rename(&aside, &live))
                    .map_err(|_| ())
            }
        };
        ok &= r.is_ok();
    }
    ok
}

pub(super) fn read_old(path: &Path, limit: usize) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
    Ok(fsutil::read_regular(path, limit)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?
        .map(Zeroizing::new))
}

/// Replace `path` atomically, recording how to undo it.
pub(super) fn put(
    path: &Path,
    data: &[u8],
    limit: usize,
    undo: &mut Vec<Undo>,
) -> Result<(), String> {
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
pub fn apply_import(
    home: &Path,
    plan: ImportPlan,
    to: &SnapshotTo,
    progress: &mut dyn FnMut(Phase),
) -> Result<Vec<String>, String> {
    apply_import_report(home, plan, to, progress).map(|r| r.lines)
}

/// [`apply_import`], also returning the rollback snapshot path.
pub fn apply_import_report(
    home: &Path,
    plan: ImportPlan,
    to: &SnapshotTo,
    progress: &mut dyn FnMut(Phase),
) -> Result<ImportReport, String> {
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
                let _ = if a.is_dir() {
                    std::fs::remove_dir_all(&a)
                } else {
                    std::fs::remove_file(&a)
                };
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
                let keep = snapshot.map_or(String::new(), |p| {
                    format!(
                        "; the rollback snapshot {} holds the replaced items",
                        p.display()
                    )
                });
                Err(format!("{e} (rollback was incomplete{keep})"))
            }
        }
    }
}

pub(super) fn apply_inner(
    home: &Path,
    plan: &ImportPlan,
    undo: &mut Vec<Undo>,
    asides: &mut Vec<PathBuf>,
) -> Result<Vec<String>, String> {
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
            Some(Act::Add) => entries.push((
                a.id.clone(),
                a.account.clone(),
                a.key.as_ref().map(|k| k.to_string()),
            )),
            Some(Act::Replace) => {
                let (def, key, _) = a
                    .replace
                    .as_ref()
                    .ok_or("internal: missing replacement account")?;
                entries.push((
                    a.id.clone(),
                    def.clone(),
                    key.as_ref().map(|k| k.to_string()),
                ));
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
        if !added.is_empty() {
            lines.push(format!("Imported accounts: {}", list(added)));
        }
        if !replace.is_empty() {
            lines.push(format!("Replaced accounts: {}", list(&replace)));
        }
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
        let config = if a == Some(Act::Replace) {
            p.replace_config
                .as_deref()
                .ok_or("internal: missing replacement config")?
        } else {
            &p.config
        };
        put(
            &dir.join("config.toml"),
            config.as_bytes(),
            MAX_CONFIG_BYTES,
            undo,
        )?;
        let verb = if a == Some(Act::Replace) {
            "Replaced"
        } else {
            "Imported"
        };
        lines.push(format!("{verb} profile `{}` (not activated).", p.target));
    }

    // Memory, under its lock, then the index.
    let c = choice(Group::Memory);
    let todo: Vec<(&Indexed, Act)> = plan
        .memory
        .iter()
        .filter_map(|m| {
            act(&m.local, c)
                .filter(|a| matches!(a, Act::Add | Act::Replace))
                .map(|a| (m, a))
        })
        .collect();
    if !todo.is_empty() {
        let store = crate::memory::Store::at(home);
        let _lock = store
            .lock(".lock")
            .map_err(|e| format!("cannot lock memory: {e}"))?;
        let (mut added, mut replaced) = (0, 0);
        for (m, a) in todo {
            let e = &b.memory[m.index];
            let path = store
                .root
                .join("library")
                .join(&e.kind)
                .join(format!("{}.md", e.id));
            match (a, &m.existing) {
                (Act::Replace, Some(old)) if *old != path => {
                    fsutil::write_new(&path, e.text.as_bytes(), false)?;
                    undo.push(Undo::File(path));
                    let body = read_old(old, MAX_MEMORY_ENTRY_BYTES)?
                        .ok_or("memory entry vanished during import")?;
                    std::fs::remove_file(old)
                        .map_err(|_| format!("cannot replace memory entry `{}`", e.id))?;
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
        store
            .write_index_with(&store.state(), &crate::memory::Policy::default())
            .map_err(|e| format!("cannot update memory index: {e}"))?;
        lines.push(format!(
            "Memory: {added} entries added, {replaced} replaced; index rebuilt."
        ));
    }

    // Skills: new ones are written in place; replaced ones are staged
    // complete, then swapped in with two renames.
    let c = choice(Group::Skills);
    let skill_todo: Vec<(&SkillEntry, Act)> = plan
        .skills
        .iter()
        .filter_map(|s| {
            act(&s.local, c)
                .filter(|a| matches!(a, Act::Add | Act::Replace))
                .map(|a| (&b.skills[s.index], a))
        })
        .collect();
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
            undo.push(Undo::Swap {
                live,
                aside: aside.clone(),
            });
            asides.push(aside);
            replaced.push(s.name.clone());
        }
        if !added.is_empty() {
            lines.push(format!(
                "Installed skills: {} (available after the next reload/restart)",
                list(&added)
            ));
        }
        if !replaced.is_empty() {
            lines.push(format!(
                "Replaced skills: {} (available after the next reload/restart)",
                list(&replaced)
            ));
        }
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
        let names = |r: bool| {
            servers
                .iter()
                .filter(|(_, x)| *x == r)
                .map(|(m, _)| m.name.clone())
                .collect::<Vec<_>>()
        };
        if !names(false).is_empty() {
            lines.push(format!(
                "Added MCP servers to mcp.json: {} (connect after the next reload/restart)",
                list(names(false))
            ));
        }
        if !names(true).is_empty() {
            lines.push(format!(
                "Replaced MCP servers in mcp.json: {} (connect after the next reload/restart)",
                list(names(true))
            ));
        }
    }

    // Sessions.
    let c = choice(Group::Sessions);
    let todo: Vec<(&SessionFile, Act)> = plan
        .sessions
        .iter()
        .filter_map(|s| {
            act(&s.local, c)
                .filter(|a| matches!(a, Act::Add | Act::Replace))
                .map(|a| (&b.sessions[s.index], a))
        })
        .collect();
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
                    return Err(format!(
                        "session `{}` became active during the import; it is never replaced",
                        f.id
                    ));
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
pub(super) fn write_skill(root: &Path, s: &SkillEntry, undo: &mut Vec<Undo>) -> Result<(), String> {
    let top = root.join(&s.name);
    if !s.single_file {
        fsutil::create_dir(&top)?;
        undo.push(Undo::Tree(top));
    }
    for f in &s.files {
        let parts = fsutil::safe_rel_path(&f.path)?;
        let data = Zeroizing::new(
            B64.decode(f.data.as_bytes())
                .map_err(|_| format!("skill `{}` has corrupt data", shown(&s.name)))?,
        );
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
pub(super) fn install_mcp(
    home: &Path,
    servers: &[(&McpEntry, bool)],
    undo: &mut Vec<Undo>,
) -> Result<(), String> {
    let path = home.join("mcp.json");
    let original = read_old(&path, MAX_MCP_BYTES)?;
    let mut value: serde_json::Value = match &original {
        Some(bytes) => {
            serde_json::from_slice(bytes).map_err(|_| "the existing mcp.json is not valid JSON")?
        }
        None => serde_json::json!({}),
    };
    let obj = value
        .as_object_mut()
        .ok_or("the existing mcp.json is not a JSON object")?;
    let list = obj
        .entry("mcpServers")
        .or_insert_with(|| serde_json::json!({}));
    let list = list
        .as_object_mut()
        .ok_or("mcpServers in mcp.json is not an object")?;
    for (m, replace) in servers {
        if list.contains_key(&m.name) && !replace {
            return Err(format!(
                "MCP server `{}` already exists in mcp.json",
                shown(&m.name)
            ));
        }
        list.insert(
            m.name.clone(),
            serde_json::to_value(&m.server).map_err(|_| "cannot encode an MCP server")?,
        );
    }
    let text =
        Zeroizing::new(serde_json::to_string_pretty(&value).map_err(|_| "cannot encode mcp.json")?);
    match original {
        Some(body) => {
            let old = std::str::from_utf8(&body).map_err(|_| "mcp.json is not UTF-8")?;
            crate::migration::backup_preserving_existing(&path, old)
                .map_err(|_| "cannot back up mcp.json")?;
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
