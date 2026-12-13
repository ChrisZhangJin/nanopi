use super::*;

/// Child argv (pure). No credentials; the transcript lives in the agent dir.
pub fn build_child_args(
    limits: &ChildLimits,
    dir: &Path,
    tools: &[String],
    endpoint: Option<&ResolvedEndpoint>,
) -> Vec<String> {
    // T-04-06: a control tool name can never reach a child, however it
    // got into `tools` (defense in depth on top of `validate_tools`,
    // which already rejects it as "unknown" since `standard()` never
    // registers these).
    let tools: Vec<&str> = tools
        .iter()
        .map(String::as_str)
        .filter(|t| !CONTROL_TOOLS.iter().any(|c| c.eq_ignore_ascii_case(t)))
        .collect();
    let mut a: Vec<String> = vec![
        "-p".into(),
        "--output".into(),
        "json".into(),
        "--brief".into(),
        dir.join("brief.md").to_string_lossy().into_owned(),
        "--session-file".into(),
        dir.join("transcript.jsonl").to_string_lossy().into_owned(),
        "--max-turns".into(),
        limits.max_turns.to_string(),
    ];
    if let Some(budget) = limits.token_budget {
        a.extend(["--token-budget".into(), budget.to_string()]);
    }
    if let Some(ep) = endpoint {
        let kind = match ep.effective_kind() {
            crate::provider::ApiKind::Openai => "openai",
            crate::provider::ApiKind::Anthropic => "anthropic",
        };
        a.extend([
            "--model".into(),
            ep.model.clone(),
            "--base-url".into(),
            ep.base_url.clone(),
            "--api-kind".into(),
            kind.into(),
            "--provider".into(),
            ep.vendor().id().into(),
            "--account".into(),
            ep.account_id.clone(),
        ]);
    }
    if !tools.is_empty() {
        a.extend(["--tools".into(), tools.join(",")]);
    }
    match limits.trust {
        Some(true) => a.push("--approve".into()),
        Some(false) | None => a.push("--distrust".into()),
    }
    a
}

/// Child environment additions (pure).
pub fn build_child_env(
    endpoint: Option<&ResolvedEndpoint>,
    agent_id: &str,
) -> Vec<(String, String)> {
    let mut e = vec![
        ("NANOPI_AGENT_ID".to_string(), agent_id.to_string()),
        ("NANOPI_ROLE".into(), "worker".into()),
        (
            "NANOPI_PARENT_PID".to_string(),
            std::process::id().to_string(),
        ),
    ];
    if let Some(ep) = endpoint {
        e.push(("OPENAI_API_KEY".to_string(), ep.api_key.clone()));
    }
    // Every child gets the path, granted or not: the parent decides who
    // may do what at the handshake (`mcp::ipc`), and a child with no grant
    // is refused there with a clear message rather than by a variable
    // that silently is not set. Absent when the session started no
    // channel (no MCP servers) and on platforms without Unix sockets,
    // where the child's lookup fails fast with the same kind of message.
    #[cfg(unix)]
    if let Some(server) = crate::mcp::ipc::global() {
        e.push((
            crate::mcp::ipc::SOCKET_ENV.to_string(),
            server.socket_path().to_string_lossy().into_owned(),
        ));
    }
    e
}

/// Names a child must keep even when `mcp.json` happens to reference
/// them: what it needs to run at all (`PATH`, the home and temp
/// directories), and the provider key, which it has to have to talk to
/// the model. Anything starting `NANOPI_` is kept too. Referencing one of
/// these in `mcp.json` therefore does *not* hide it from children.
pub(super) const CHILD_KEEPS: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TMPDIR",
    "TMP",
    "TEMP",
    "OPENAI_API_KEY",
];

/// The variables to take out of a child's inherited environment (pure):
/// every name `mcp.json` references (`referenced`), minus [`CHILD_KEEPS`]
/// and `NANOPI_*`, and minus anything `build_child_env` sets explicitly.
///
/// A secret the owner wrote as `${GATEWAY_TOKEN}` in a server's `headers`
/// or `url` is the *parent's* to hold: a child that inherited it could
/// call that server itself and step around the per-agent allowlist the
/// parent enforces. This does not clear the environment: a child needs
/// `PATH`, `HOME`, proxy settings and the rest of what it inherits today.
pub fn child_env_removals(referenced: &[String], sets: &[(String, String)]) -> Vec<String> {
    referenced
        .iter()
        .filter(|n| !n.starts_with("NANOPI_"))
        .filter(|n| !CHILD_KEEPS.iter().any(|k| k.eq_ignore_ascii_case(n)))
        .filter(|n| !sets.iter().any(|(k, _)| k == *n))
        .cloned()
        .collect()
}

/// Environment for a child about to be spawned: the additions of
/// [`build_child_env`] and the removals of [`child_env_removals`], from
/// the names the loaded `mcp.json` references. Every child spawn goes
/// through here (`prepare_run`, `prepare_continue`), so a new spawn site
/// cannot forget one half.
pub(crate) fn configure_child_env(
    command: &mut Command,
    spec: &ChildLaunchSpec,
    endpoint: Option<&ResolvedEndpoint>,
    id: &str,
) {
    let sets = build_child_env(endpoint, id);
    for name in child_env_removals(&crate::mcp::credentials::referenced_env_names(), &sets) {
        command.env_remove(name);
    }
    // Account credential names are removed even if they would be kept for
    // MCP (PATH, NANOPI_*, etc.). OPENAI_API_KEY is always cleared first.
    for name in &spec.account_key_envs {
        command.env_remove(name);
    }
    command.env_remove("OPENAI_API_KEY");
    command.env(
        crate::profile::ENV,
        spec.profile.clone().unwrap_or_else(crate::profile::current),
    );
    command
        .envs(sets)
        // CTL-06 T-04-06-04: a child never joins its parent's run — if it
        // did, it could mint ids colliding with its own parent's.
        .env_remove("NANOPI_RUN_ID");
}

/// Default `CARGO_TARGET_DIR` for a worker: one directory per run and
/// agent under the temp dir, so code-writing workers never wait on each
/// other's (or the user's) cargo build-directory lock. `None` when the
/// user set `CARGO_TARGET_DIR` explicitly (`inherited`): theirs wins.
/// The run is the agent directory's parent name (`agents/<run>/<id>`).
pub(crate) fn worker_cargo_target_dir(
    inherited: Option<&std::ffi::OsStr>,
    dir: &Path,
    id: &str,
) -> Option<PathBuf> {
    if inherited.is_some_and(|v| !v.is_empty()) {
        return None;
    }
    let clean = |s: &str| {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>()
    };
    let run = dir
        .parent()
        .and_then(Path::file_name)
        .map(|s| clean(&s.to_string_lossy()))
        .unwrap_or_else(|| "run".into());
    Some(std::env::temp_dir().join(format!("{}{}", worker_target_dir_prefix(&run), clean(id))))
}

/// Temp-dir name prefix shared by every per-worker cargo target dir of one
/// run (see [`worker_cargo_target_dir`]): `nanopi-target-<run>-`. The
/// archive prune deletes `<prefix>*` together with the run
/// (`crate::archive`), so the rule lives here in one place.
pub(crate) fn worker_target_dir_prefix(run: &str) -> String {
    format!("nanopi-target-{run}-")
}

/// Set the worker's [`worker_cargo_target_dir`] unless the user set one.
pub(super) fn set_worker_cargo_target_dir(command: &mut Command, dir: &Path, id: &str) {
    if let Some(target) =
        worker_cargo_target_dir(std::env::var_os("CARGO_TARGET_DIR").as_deref(), dir, id)
    {
        command.env("CARGO_TARGET_DIR", target);
    }
}

/// Max bytes of `report.md` returned to the parent model (D-06): the
/// parent sees only a capped excerpt plus a pointer to the full
/// `report.md` on disk, never the child's transcript.
pub(super) const PARENT_REPORT_CAP: usize = 8 * 1024;

/// Cap `text` to `PARENT_REPORT_CAP` bytes at a UTF-8 char boundary,
/// appending a truncation note naming `report_path` when cut (D-06).
/// Pure.
pub(super) fn cap_report(text: String, report_path: &Path) -> String {
    if text.len() <= PARENT_REPORT_CAP {
        return text;
    }
    let mut cut = PARENT_REPORT_CAP;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut capped = text;
    capped.truncate(cut);
    capped.push_str(&format!(
        "\n…(report truncated at {} KiB; full report: {})",
        PARENT_REPORT_CAP / 1024,
        report_path.display()
    ));
    capped
}
