//! Backup tests. Every fixture lives in a fresh temp directory passed
//! explicitly as the nanopi home; no real home, config or credential is
//! read, and every "secret" is a synthetic marker string.

use super::*;
use std::fs;

fn read_bundle(path: &Path, password: &str) -> Result<Bundle, String> {
    read_bundle_with(path, password, &mut |_| {})
}

const PW: &str = "synthetic-password-1";
const DEFAULT_KEY: &str = "SYNTHETIC-DEFAULT-PROFILE-KEY";
const ACCOUNT_KEY: &str = "SYNTHETIC-ACCOUNT-KEY";
const MCP_TOKEN: &str = "SYNTHETIC-MCP-TOKEN";
const URL_SECRET: &str = "SYNTHETIC-URL-SECRET";
const ENV_MEMORY: &str = "SYNTHETIC-ENV-MEMORY";

fn private_file(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn memory_entry(id: &str, kind: &str, title: &str) -> String {
    format!("---\nid: {id}\nkind: {kind}\ntitle: {title}\nstatus: active\naliases: \nprojects: \ntags: \npinned: none\ncreated: 2026-01-01\nlast_verified: n/a\nsources: \n---\n\n## Summary\n{title}\n")
}

/// A populated source home.
fn source_home() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let h = dir.path();
    private_file(
        &h.join("config.toml"),
        "model = \"m-default\"\nbase_url = \"https://default.example.invalid/v1\"\napi_key_file = \"~/.nanopi/api_key\"\nmemory_disclosure = \"full\"\n\n[trust]\ndefault = \"always\"\n",
    );
    private_file(&h.join("api_key"), DEFAULT_KEY);
    private_file(
        &h.join("profiles/work/config.toml"),
        "[orchestrator]\nmodel = \"acme/model-x\"\n\n[[hooks.tool_execution_start]]\nmatcher = \"^bash$\"\ncommand = \"echo synthetic-hook\"\n",
    );
    private_file(
        &h.join("profiles/ext/config.toml"),
        "model = \"m\"\napi_key_file = \"/elsewhere/synthetic/key\"\n",
    );
    private_file(&h.join("accounts/acme-1.key"), ACCOUNT_KEY);
    private_file(
        &h.join("accounts.toml"),
        "[accounts.acme]\nbase_url = \"https://acme.example.invalid/v1\"\nkey_source = \"file\"\nkey_file = \"accounts/acme-1.key\"\n\n[accounts.envy]\nbase_url = \"https://envy.example.invalid/v1\"\nkey_env = \"SYNTHETIC_ENVY_VAR\"\n",
    );
    private_file(
        &h.join("skills/alpha/SKILL.md"),
        "---\nname: alpha\ndescription: synthetic\n---\nbody\n",
    );
    private_file(
        &h.join("skills/alpha/scripts/run.sh"),
        "#!/bin/sh\necho hi\n",
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            h.join("skills/alpha/scripts/run.sh"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink("/etc/hostname", h.join("skills/alpha/link")).unwrap();
    }
    private_file(
        &h.join("skills/flat.md"),
        "---\nname: flat\ndescription: synthetic\n---\n",
    );
    private_file(
        &h.join("mcp.json"),
        &format!(
            r#"{{"mcpServers": {{
                "local": {{"command": "synthetic-server", "args": ["--flag"], "env": {{"TOKEN": "{MCP_TOKEN}", "REF": "${{SYNTH_REF}}"}}, "extra": 1}},
                "remote": {{"type": "http", "url": "https://user:{URL_SECRET}@mcp.example.invalid/x?k={URL_SECRET}", "headers": {{"Authorization": "Bearer ${{SYNTH_TOKEN}}"}}}},
                "queryonly": {{"type": "http", "url": "https://mcp.example.invalid/x?k={URL_SECRET}"}},
                "argtoken": {{"command": "srv", "args": ["--api-key={URL_SECRET}"]}},
                "clean": {{"type": "http", "url": "https://mcp.example.invalid/mcp", "headers": {{"Authorization": "Bearer ${{SYNTH_TOKEN}}", "X-Literal": "{MCP_TOKEN}"}}}}
            }}}}"#
        ),
    );
    private_file(
        &h.join("memory/library/methods/use-tool.md"),
        &memory_entry("use-tool", "method", "Use the tool"),
    );
    private_file(
        &h.join("memory/library/environments/host-net.md"),
        &memory_entry("host-net", "environment", ENV_MEMORY),
    );
    private_file(
        &h.join("memory/daily/2026-01-01/p.md"),
        "transcript-like daily note\n",
    );
    dir
}

fn export(src: &Path, opts: &ExportOptions) -> (tempfile::TempDir, PathBuf, Vec<String>) {
    let out_dir = tempfile::tempdir().unwrap();
    let report = export_with_iterations(
        src,
        out_dir.path(),
        "b",
        opts,
        PW,
        crypto::MIN_ITERATIONS,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(report.path, out_dir.path().join("b.npbak"));
    (out_dir, report.path, report.lines)
}

fn export_in(src: &Path, dir: &Path, stem: &str, password: &str) -> Result<ExportReport, String> {
    export_with_iterations(
        src,
        dir,
        stem,
        &ExportOptions::without_secrets(),
        password,
        crypto::MIN_ITERATIONS,
        &mut |_| {},
    )
}

fn entries(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        let m = fs::symlink_metadata(&p).unwrap();
        if m.is_dir() {
            v.extend(walk(&p));
        } else if m.is_file() {
            v.push(p);
        }
    }
    v
}

fn contains(hay: &[u8], needle: &str) -> bool {
    hay.windows(needle.len()).any(|w| w == needle.as_bytes())
}

fn import(dst: &Path, file: &Path, opts: ImportOptions) -> Result<Vec<String>, String> {
    let cwd = tempfile::tempdir().unwrap();
    import_at(dst, file, opts, cwd.path())
}

/// Plan with merge for undecided groups and apply; snapshots go to `cwd`.
fn import_at(
    dst: &Path,
    file: &Path,
    opts: ImportOptions,
    cwd: &Path,
) -> Result<Vec<String>, String> {
    let mut plan = plan_import(dst, read_bundle(file, PW)?, opts)?;
    plan.default_choices();
    apply(dst, plan, cwd)
}

fn apply(dst: &Path, plan: ImportPlan, cwd: &Path) -> Result<Vec<String>, String> {
    apply_import(
        dst,
        plan,
        &SnapshotTo {
            dir: cwd,
            password: PW,
            iterations: crypto::MIN_ITERATIONS,
        },
        &mut |_| {},
    )
}

fn choose(pairs: &[(Group, Choice)]) -> ImportOptions {
    let mut opts = ImportOptions::default();
    for (g, c) in pairs {
        opts.choices.set(*g, *c);
    }
    opts
}

const SESSION_ID: &str = "01a2b3c4-0000-7000-8000-000000000001";

fn session_text(id: &str, body: &str) -> String {
    format!(
        "{{\"type\":\"session\",\"version\":2,\"id\":\"{id}\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"cwd\":\"/w\",\"model\":\"m\",\"base_url\":\"https://x.invalid\"}}\n{body}\n"
    )
}

/// Files under `dir`, ignoring the `.bak` copies config writers keep and
/// the (empty, deliberately persistent) lock files of the stores.
fn walk_no_bak(dir: &Path) -> Vec<PathBuf> {
    walk(dir)
        .into_iter()
        .filter(|p| {
            let s = p.to_string_lossy();
            !s.contains(".bak") && !s.ends_with(".lock")
        })
        .collect()
}

#[test]
fn export_without_secrets_omits_every_secret_value_and_reports_references() {
    let src = source_home();
    let (_d, file, lines) = export(src.path(), &ExportOptions::without_secrets());
    let raw = fs::read(&file).unwrap();
    for s in [
        DEFAULT_KEY,
        ACCOUNT_KEY,
        MCP_TOKEN,
        URL_SECRET,
        ENV_MEMORY,
        "model-x",
    ] {
        assert!(!contains(&raw, s), "plaintext {s} in encrypted file");
    }
    let text = lines.join("\n");
    for s in [DEFAULT_KEY, ACCOUNT_KEY, MCP_TOKEN, URL_SECRET, ENV_MEMORY] {
        assert!(!text.contains(s), "summary leaked {s}");
    }
    assert!(
        text.contains("SYNTHETIC_ENVY_VAR"),
        "env reference should be named: {text}"
    );
    assert!(text.contains("outside the profile folder"));
    assert!(text.contains("withheld"));

    let bundle = read_bundle(&file, PW).unwrap();
    let json = serde_json::to_string(&bundle).unwrap();
    for s in [
        DEFAULT_KEY,
        ACCOUNT_KEY,
        MCP_TOKEN,
        URL_SECRET,
        ENV_MEMORY,
        "transcript-like",
        "always",
    ] {
        assert!(
            !json.contains(s),
            "decrypted bundle unexpectedly contains {s}"
        );
    }
    assert!(json.contains("${SYNTH_REF}") && json.contains("Bearer ${SYNTH_TOKEN}"));
    assert!(!json.contains("memory_disclosure"));
    assert!(
        !json.contains("\"extra\""),
        "unknown MCP keys must be dropped"
    );
    let names: Vec<&str> = bundle.mcp_servers.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(
        names,
        ["clean", "local"],
        "credential-bearing URLs/args omit the whole server"
    );
    assert!(
        text.contains("`remote` omitted")
            && text.contains("`queryonly` omitted")
            && text.contains("`argtoken` omitted")
    );
    assert!(
        text.contains("X-Literal"),
        "omitted literal header is named, not shown"
    );
    assert!(text.contains("not scanned"));
}

#[test]
fn ambiguous_profiles_and_accounts_are_omitted_without_secrets() {
    let src = source_home();
    let h = src.path();
    private_file(
        &h.join("profiles/tok/config.toml"),
        &format!("model = \"m\"\n[experimental]\nauth_token = \"{URL_SECRET}\"\n"),
    );
    private_file(
        &h.join("profiles/qurl/config.toml"),
        &format!("model = \"m\"\nbase_url = \"https://x.example.invalid/v1?key={URL_SECRET}\"\n"),
    );
    private_file(
        &h.join("profiles/dep/config.toml"),
        "[orchestrator]\nmodel = \"qacct/m\"\n",
    );
    let accounts = fs::read_to_string(h.join("accounts.toml")).unwrap();
    private_file(&h.join("accounts.toml"), &format!("{accounts}\n[accounts.qacct]\nbase_url = \"https://q.example.invalid/v1?k={URL_SECRET}\"\nkey_env = \"SYNTH_Q\"\n"));
    let (_d, file, lines) = export(h, &ExportOptions::without_secrets());
    let text = lines.join("\n");
    let bundle = read_bundle(&file, PW).unwrap();
    let json = serde_json::to_string(&bundle).unwrap();
    assert!(!json.contains(URL_SECRET) && !text.contains(URL_SECRET));
    let names: Vec<&str> = bundle.profiles.iter().map(|p| p.name.as_str()).collect();
    for omitted in ["tok", "qurl", "dep"] {
        assert!(
            !names.contains(&omitted),
            "{omitted} should be omitted: {names:?}"
        );
        assert!(
            text.contains(&format!("profile `{omitted}` omitted")),
            "{text}"
        );
    }
    assert!(names.contains(&"work"));
    assert!(!bundle.accounts.iter().any(|a| a.id == "qacct"));
    // With secrets everything comes along.
    let (_d, file, _) = export(h, &ExportOptions::default());
    let bundle = read_bundle(&file, PW).unwrap();
    assert!(
        bundle.profiles.iter().any(|p| p.name == "tok")
            && bundle.accounts.iter().any(|a| a.id == "qacct")
    );
}

#[test]
fn merge_adds_missing_items_and_keeps_every_conflict_unchanged() {
    let src = source_home();
    let (_d, file, _) = export(src.path(), &ExportOptions::default());
    let dst = tempfile::tempdir().unwrap();
    let d = dst.path();
    private_file(&d.join("memory/archive/use-tool.md"), "archived");
    private_file(&d.join("skills/alpha/SKILL.md"), "mine");
    private_file(
        &d.join("mcp.json"),
        r#"{"mcpServers": {"local": {"command": "mine"}}}"#,
    );
    private_file(&d.join("profiles/work/config.toml"), "model = \"mine\"\n");
    let plan = plan_import(d, read_bundle(&file, PW).unwrap(), ImportOptions::default()).unwrap();
    let overview = plan.overview().join("\n");
    assert!(
        overview.contains("Skills & MCP servers: ") && overview.contains("already here"),
        "{overview}"
    );
    assert_eq!(
        plan.undecided(),
        [Group::Profiles, Group::Skills, Group::Memory],
        "sessions absent: not asked"
    );
    let details = plan.group_details(Group::Skills).join("\n");
    assert!(
        details.contains("skill `alpha`") && details.contains("MCP server `local`"),
        "{details}"
    );
    let cwd = tempfile::tempdir().unwrap();
    let mut plan = plan;
    plan.default_choices();
    let summary = plan.summary().join("\n");
    assert!(
        summary.contains("= skill `alpha`: exists here; kept (merge)"),
        "{summary}"
    );
    assert!(
        summary.contains("`use-tool`: archived or in the trash here; kept"),
        "{summary}"
    );
    assert!(summary.contains("0 to replace"), "{summary}");
    apply(d, plan, cwd.path()).unwrap();
    assert_eq!(
        fs::read_to_string(d.join("skills/alpha/SKILL.md")).unwrap(),
        "mine"
    );
    assert_eq!(
        fs::read_to_string(d.join("profiles/work/config.toml")).unwrap(),
        "model = \"mine\"\n"
    );
    assert_eq!(
        fs::read_to_string(d.join("memory/archive/use-tool.md")).unwrap(),
        "archived"
    );
    assert!(!d.join("memory/library/methods/use-tool.md").exists());
    let mcp: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(d.join("mcp.json")).unwrap()).unwrap();
    assert_eq!(mcp["mcpServers"]["local"]["command"], "mine");
    assert!(
        mcp["mcpServers"]["remote"].is_object(),
        "missing servers are added"
    );
    assert!(d.join("skills/flat.md").is_file() && d.join("config.toml").is_file());
    assert!(
        entries(cwd.path()).is_empty(),
        "no snapshot when nothing is replaced"
    );
}

#[test]
fn executable_config_is_installed_live_for_the_next_startup_without_running() {
    let src = source_home();
    let (_d, file, _) = export(src.path(), &ExportOptions::default());
    let dst = tempfile::tempdir().unwrap();
    import(dst.path(), &file, ImportOptions::default()).unwrap();
    let d = dst.path();
    // What the next startup discovers.
    let found = crate::resources::load_skills_from_dir(
        &d.join("skills"),
        crate::resources::SkillSource::User,
    );
    assert_eq!(found.skills.len(), 2);
    let mcp = crate::mcp::config::load_with(&d.join("mcp.json"), &|_| Some("synthetic".into()));
    assert!(mcp.servers.iter().any(|s| s.name == "local"));
    let cfg = crate::config::load_profile_config(&d.join("profiles/work/config.toml")).unwrap();
    assert_eq!(cfg.hooks.tool_execution_start.len(), 1);
    // Nothing ran: the hook would only echo, and no staging area exists.
    assert!(!d.join("backup-staging").exists());
}

#[test]
fn wrong_password_and_short_password_fail_cleanly() {
    let src = source_home();
    let (_d, file, _) = export(src.path(), &ExportOptions::without_secrets());
    assert_eq!(
        read_bundle(&file, "not-the-password").err().unwrap(),
        crypto::OPEN_FAILED
    );
    let out = tempfile::tempdir().unwrap();
    assert!(export_in(src.path(), out.path(), "x", "short").is_err());
    assert!(
        entries(out.path()).is_empty(),
        "nothing written for a refused password"
    );
}

#[test]
fn export_picks_a_fresh_timestamped_name_and_never_overwrites() {
    let src = source_home();
    let out = tempfile::tempdir().unwrap();
    fs::write(
        out.path().join("nanopi-backup-20261204-101500.npbak"),
        "someone else's file",
    )
    .unwrap();
    let a = export_in(src.path(), out.path(), "nanopi-backup-20261204-101500", PW).unwrap();
    let b = export_in(src.path(), out.path(), "nanopi-backup-20261204-101500", PW).unwrap();
    assert_eq!(
        a.path,
        out.path().join("nanopi-backup-20261204-101500-2.npbak")
    );
    assert_eq!(
        b.path,
        out.path().join("nanopi-backup-20261204-101500-3.npbak")
    );
    assert!(a.path.is_absolute());
    assert_eq!(
        fs::read_to_string(out.path().join("nanopi-backup-20261204-101500.npbak")).unwrap(),
        "someone else's file"
    );
    assert!(
        a.lines
            .last()
            .unwrap()
            .ends_with(&a.path.display().to_string()),
        "path is the last line"
    );
    assert_eq!(
        entries(out.path()).len(),
        3,
        "no temporary files remain: {:?}",
        entries(out.path())
    );
    read_bundle(&b.path, PW).unwrap();
    // The real default stem has the documented shape.
    let stem = default_stem();
    let ts = stem.strip_prefix("nanopi-backup-").unwrap();
    assert!(
        ts.len() == 15
            && ts.as_bytes()[8] == b'-'
            && ts.chars().filter(char::is_ascii_digit).count() == 14,
        "{stem}"
    );
}

#[test]
fn export_reports_phases_in_order_and_compresses() {
    let src = source_home();
    let out = tempfile::tempdir().unwrap();
    let mut seen = Vec::new();
    let r = export_with_iterations(
        src.path(),
        out.path(),
        "p",
        &ExportOptions::without_secrets(),
        PW,
        crypto::MIN_ITERATIONS,
        &mut |ph| seen.push(ph),
    )
    .unwrap();
    assert_eq!(
        seen.iter().map(|p| p.step()).collect::<Vec<_>>(),
        [Some(1), Some(2), Some(3), Some(4)]
    );
    let (Phase::Compressing { bytes: plain }, Phase::Writing { bytes: written }) =
        (seen[1], seen[3])
    else {
        panic!("{seen:?}")
    };
    assert_eq!(written as u64, fs::metadata(&r.path).unwrap().len());
    assert!(
        written < plain,
        "JSON payload compresses ({written} vs {plain})"
    );
    assert!(seen[1].describe().starts_with("[2/4] Compressing "));
    // Reading it back reports the import steps in order.
    let mut seen = Vec::new();
    read_bundle_with(&r.path, PW, &mut |ph| seen.push(ph)).unwrap();
    assert!(
        matches!(
            seen[..],
            [
                Phase::Reading { .. },
                Phase::Decrypting { .. },
                Phase::Decompressing { .. },
                Phase::Checking
            ]
        ),
        "{seen:?}"
    );
}

#[test]
fn failed_export_leaves_nothing_behind() {
    let src = source_home();
    fs::write(src.path().join("mcp.json"), "{ not json").unwrap();
    let out = tempfile::tempdir().unwrap();
    assert!(export_in(src.path(), out.path(), "f", PW)
        .unwrap_err()
        .contains("mcp.json"));
    assert!(entries(out.path()).is_empty());
    assert!(export_in(src.path(), &out.path().join("missing"), "f", PW)
        .unwrap_err()
        .contains("not a directory"));
}

#[test]
fn version_one_bundles_from_before_compression_still_import() {
    let src = source_home();
    let (_d, file, _) = export(src.path(), &ExportOptions::default());
    // Re-seal the same payload the way v1 (uncompressed) exports did.
    let payload = serde_json::to_vec(&read_bundle(&file, PW).unwrap()).unwrap();
    let old = tempfile::tempdir().unwrap();
    let v1 = old.path().join("old.npbak");
    fs::write(
        &v1,
        crypto::seal_v1(&payload, PW, crypto::MIN_ITERATIONS).unwrap(),
    )
    .unwrap();
    assert!(
        fs::metadata(&v1).unwrap().len() > fs::metadata(&file).unwrap().len(),
        "v1 is uncompressed"
    );
    let dst = tempfile::tempdir().unwrap();
    import(dst.path(), &v1, ImportOptions::default()).unwrap();
    assert!(dst.path().join("config.toml").is_file());
    assert_eq!(
        read_bundle(&v1, "not-the-password").err().unwrap(),
        crypto::OPEN_FAILED
    );
}

#[test]
fn round_trip_with_secrets_restores_profiles_accounts_and_keys() {
    let src = source_home();
    let opts = ExportOptions::default();
    let (_d, file, _) = export(src.path(), &opts);
    let dst = tempfile::tempdir().unwrap();
    let lines = import(dst.path(), &file, ImportOptions::default()).unwrap();
    let d = dst.path();
    assert_eq!(fs::read_to_string(d.join("api_key")).unwrap(), DEFAULT_KEY);
    let cfg = fs::read_to_string(d.join("config.toml")).unwrap();
    assert!(cfg.contains("api_key_file = \"~/.nanopi/api_key\""));
    assert!(
        !cfg.contains("trust") && !cfg.contains("memory_disclosure"),
        "trust flags must not be imported: {cfg}"
    );
    // Accounts: the managed key was rewritten into a fresh private file.
    let store = AccountStore::load_in(d).unwrap();
    let acme = &store.accounts()["acme"];
    assert_eq!(acme.resolve_key(d, &|_| None).unwrap(), ACCOUNT_KEY);
    assert_eq!(
        store.accounts()["envy"].key_env.as_deref(),
        Some("SYNTHETIC_ENVY_VAR")
    );
    // Executable config is installed live.
    let work = fs::read_to_string(d.join("profiles/work/config.toml")).unwrap();
    assert!(work.contains("synthetic-hook") && work.contains("acme/model-x"));
    assert!(d.join("skills/alpha/SKILL.md").is_file() && d.join("mcp.json").is_file());
    assert!(text_has_reload_note(&lines));
    // Profile is never activated.
    assert!(!d.join("active_profile").exists());
    // Environment memory comes along only with secrets; daily notes never.
    assert!(d.join("memory/library/environments/host-net.md").is_file());
    assert!(d.join("memory/library/methods/use-tool.md").is_file());
    assert!(!d.join("memory/daily").join("2026-01-01").exists());
    assert!(fs::read_to_string(d.join("memory/MEMORY.md"))
        .unwrap()
        .contains("use-tool"));
    let text = lines.join("\n");
    for s in [DEFAULT_KEY, ACCOUNT_KEY, MCP_TOKEN, ENV_MEMORY] {
        assert!(!text.contains(s));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(d.join("api_key"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[test]
fn import_installs_skills_and_merges_mcp_without_symlinks() {
    let src = source_home();
    let opts = ExportOptions::default();
    let (_d, file, _) = export(src.path(), &opts);
    let dst = tempfile::tempdir().unwrap();
    private_file(
        &dst.path().join("mcp.json"),
        r#"{"mcpServers": {"existing": {"command": "x"}}, "other": true}"#,
    );
    import(dst.path(), &file, ImportOptions::default()).unwrap();
    let d = dst.path();
    assert!(d.join("skills/alpha/SKILL.md").is_file());
    assert!(d.join("skills/flat.md").is_file());
    assert!(
        fs::symlink_metadata(d.join("skills/alpha/link")).is_err(),
        "symlinks are never exported"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(d.join("skills/alpha/scripts/run.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    let mcp: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(d.join("mcp.json")).unwrap()).unwrap();
    let servers = mcp["mcpServers"].as_object().unwrap();
    assert!(
        servers.contains_key("existing")
            && servers.contains_key("local")
            && servers.contains_key("remote")
    );
    assert_eq!(mcp["other"], true);
    assert_eq!(servers["local"]["env"]["TOKEN"], MCP_TOKEN);
    let work = fs::read_to_string(d.join("profiles/work/config.toml")).unwrap();
    assert!(work.contains("synthetic-hook"));
}

fn text_has_reload_note(lines: &[String]) -> bool {
    lines.iter().any(|l| l.contains("next reload/restart"))
}

#[test]
fn existing_default_profile_is_kept_on_merge_and_rename_imports_alongside() {
    let src = source_home();
    let (_d, file, _) = export(src.path(), &ExportOptions::without_secrets());
    let dst = tempfile::tempdir().unwrap();
    private_file(&dst.path().join("config.toml"), "model = \"mine\"\n");
    import(dst.path(), &file, ImportOptions::default()).unwrap();
    assert_eq!(
        fs::read_to_string(dst.path().join("config.toml")).unwrap(),
        "model = \"mine\"\n"
    );
    let opts = ImportOptions {
        renames: vec![("default".into(), "laptop".into())],
        ..Default::default()
    };
    import(dst.path(), &file, opts).unwrap();
    assert_eq!(
        fs::read_to_string(dst.path().join("config.toml")).unwrap(),
        "model = \"mine\"\n"
    );
    let laptop = fs::read_to_string(dst.path().join("profiles/laptop/config.toml")).unwrap();
    assert!(laptop.contains("~/.nanopi/profiles/laptop/api_key"));
    // Importing again merges: everything already here is kept, byte for byte.
    let before: Vec<(PathBuf, Vec<u8>)> = walk_no_bak(dst.path())
        .into_iter()
        .map(|p| {
            let b = fs::read(&p).unwrap();
            (p, b)
        })
        .collect();
    let opts = ImportOptions {
        renames: vec![("default".into(), "laptop".into())],
        ..Default::default()
    };
    import(dst.path(), &file, opts).unwrap();
    let after: Vec<(PathBuf, Vec<u8>)> = walk_no_bak(dst.path())
        .into_iter()
        .map(|p| {
            let b = fs::read(&p).unwrap();
            (p, b)
        })
        .collect();
    assert_eq!(after, before);
}

#[test]
fn overwrite_replaces_same_name_items_saves_a_snapshot_and_keeps_local_trust_and_credentials() {
    let src = source_home();
    let (_d, file, _) = export(src.path(), &ExportOptions::without_secrets()); // no secrets
    let dst = tempfile::tempdir().unwrap();
    let d = dst.path();
    let mine =
        "model = \"mine\"\napi_key_file = \"~/.nanopi/api_key\"\n\n[trust]\ndefault = \"never\"\n";
    private_file(&d.join("config.toml"), mine);
    private_file(&d.join("api_key"), "LOCAL-SYNTHETIC-KEY");
    private_file(&d.join("skills/alpha/SKILL.md"), "mine");
    private_file(&d.join("skills/alpha/old-only.txt"), "old");
    private_file(&d.join("skills/unrelated/SKILL.md"), "keep me");
    private_file(
        &d.join("mcp.json"),
        r#"{"mcpServers": {"local": {"command": "mine"}, "unrelated": {"command": "u"}}}"#,
    );
    let cwd = tempfile::tempdir().unwrap();
    let opts = choose(&[
        (Group::Profiles, Choice::Overwrite),
        (Group::Skills, Choice::Overwrite),
        (Group::Memory, Choice::Skip),
    ]);
    let mut plan = plan_import(d, read_bundle(&file, PW).unwrap(), opts).unwrap();
    assert!(plan.undecided().is_empty());
    let summary = plan.summary().join("\n");
    assert!(
        summary.contains("~ profile `default` replaced")
            && summary.contains("local trust settings kept"),
        "{summary}"
    );
    assert!(
        summary.contains("~ skill `alpha` replaced") && summary.contains("Memory — skip"),
        "{summary}"
    );
    assert!(summary.contains("rollback snapshot"), "{summary}");
    plan.default_choices();
    let lines = apply(d, plan, cwd.path()).unwrap();
    // Replaced, with the local trust table kept and the key file untouched.
    let cfg = fs::read_to_string(d.join("config.toml")).unwrap();
    assert!(
        cfg.contains("m-default") && cfg.contains("[trust]") && cfg.contains("never"),
        "{cfg}"
    );
    assert!(
        !cfg.contains("memory_disclosure"),
        "imported trust keys stay out: {cfg}"
    );
    assert_eq!(
        fs::read_to_string(d.join("api_key")).unwrap(),
        "LOCAL-SYNTHETIC-KEY"
    );
    // The skill folder was swapped as a whole; unrelated items stay.
    assert!(
        d.join("skills/alpha/scripts/run.sh").is_file()
            && !d.join("skills/alpha/old-only.txt").exists()
    );
    assert_eq!(
        fs::read_to_string(d.join("skills/unrelated/SKILL.md")).unwrap(),
        "keep me"
    );
    assert!(
        !fs::read_dir(d.join("skills")).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".nanopi-")),
        "no staging left"
    );
    let mcp: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(d.join("mcp.json")).unwrap()).unwrap();
    assert_eq!(mcp["mcpServers"]["local"]["command"], "synthetic-server");
    assert_eq!(mcp["mcpServers"]["unrelated"]["command"], "u");
    // The snapshot holds the replaced local versions and nothing else.
    let snaps = entries(cwd.path());
    assert_eq!(snaps.len(), 1, "{snaps:?}");
    assert!(snaps[0].starts_with("nanopi-rollback-") && snaps[0].ends_with(".npbak"));
    let snap_path = cwd.path().join(&snaps[0]);
    assert!(
        lines[0].contains(&snap_path.display().to_string()),
        "{lines:?}"
    );
    let snap = read_bundle(&snap_path, PW).unwrap();
    assert!(snap.includes_secrets);
    assert_eq!(snap.profiles.len(), 1);
    assert!(snap.profiles[0].config.contains("mine"));
    assert_eq!(
        snap.profiles[0].api_key.as_deref(),
        Some("LOCAL-SYNTHETIC-KEY")
    );
    assert_eq!(
        snap.skills
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        ["alpha"]
    );
    assert_eq!(
        snap.mcp_servers
            .iter()
            .map(|m| m.name.as_str())
            .collect::<Vec<_>>(),
        ["local"]
    );
    // Restoring the snapshot with overwrite puts the local versions back.
    let opts = choose(&[
        (Group::Profiles, Choice::Overwrite),
        (Group::Skills, Choice::Overwrite),
    ]);
    import_at(d, &snap_path, opts, cwd.path()).unwrap();
    assert!(fs::read_to_string(d.join("config.toml"))
        .unwrap()
        .contains("mine"));
    assert_eq!(
        fs::read_to_string(d.join("skills/alpha/SKILL.md")).unwrap(),
        "mine"
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&fs::read_to_string(d.join("mcp.json")).unwrap())
            .unwrap()["mcpServers"]["local"]["command"],
        "mine"
    );
}

#[test]
fn failed_import_restores_everything_and_drops_the_snapshot() {
    let src = source_home();
    private_file(
        &src.path()
            .join("sessions")
            .join(format!("{SESSION_ID}.jsonl")),
        &session_text(SESSION_ID, "{}"),
    );
    let opts = ExportOptions {
        include_secrets: true,
        sections: Sections::everything(),
        ..ExportOptions::default()
    };
    let (_d, file, _) = export(src.path(), &opts);
    let dst = tempfile::tempdir().unwrap();
    let d = dst.path();
    private_file(&d.join("config.toml"), "model = \"mine\"\n");
    private_file(&d.join("skills/alpha/SKILL.md"), "mine");
    private_file(
        &d.join("accounts.toml"),
        "[accounts.acme]\nbase_url = \"https://other.example.invalid/v1\"\nkey_env = \"X\"\n",
    );
    private_file(
        &d.join("memory/library/methods/use-tool.md"),
        &memory_entry("use-tool", "method", "Mine"),
    );
    private_file(
        &d.join("mcp.json"),
        r#"{"mcpServers": {"local": {"command": "mine"}}}"#,
    );
    let snapshot_of = |dir: &Path| -> Vec<(PathBuf, Vec<u8>)> {
        walk_no_bak(dir)
            .into_iter()
            .map(|p| {
                let b = fs::read(&p).unwrap();
                (p, b)
            })
            .collect()
    };
    let before = snapshot_of(d);
    let all = [
        Group::Profiles,
        Group::Skills,
        Group::Memory,
        Group::Sessions,
    ]
    .map(|g| (g, Choice::Overwrite));
    let plan = plan_import(d, read_bundle(&file, PW).unwrap(), choose(&all)).unwrap();
    // Sessions are applied last; make that step fail after everything else.
    fs::write(d.join("sessions"), "not a directory").unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let err = apply(d, plan, cwd.path()).unwrap_err();
    assert!(err.contains("rolled back"), "{err}");
    fs::remove_file(d.join("sessions")).unwrap();
    assert_eq!(
        snapshot_of(d),
        before,
        "every replaced byte restored, every new file removed"
    );
    assert!(
        entries(cwd.path()).is_empty(),
        "the unneeded snapshot is removed"
    );
    assert!(!fs::read_dir(d.join("skills")).unwrap().any(|e| e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with('.')));
}

#[test]
fn account_conflicts_follow_the_choice_and_keep_the_local_credential() {
    let src = source_home();
    let opts = ExportOptions {
        sections: Sections::parse("accounts").unwrap(),
        ..ExportOptions::without_secrets()
    };
    let (_d, file, _) = export(src.path(), &opts); // no secrets: acme's key is omitted
    let dst = tempfile::tempdir().unwrap();
    let d = dst.path();
    private_file(
        &d.join("accounts.toml"),
        "[accounts.acme]\nbase_url = \"https://other.example.invalid/v1\"\nkey_env = \"X\"\n",
    );
    import(d, &file, ImportOptions::default()).unwrap();
    let store = AccountStore::load_in(d).unwrap();
    assert_eq!(
        store.accounts()["acme"].base_url,
        "https://other.example.invalid/v1",
        "merge keeps the local account"
    );
    assert!(
        store.accounts().contains_key("envy"),
        "missing accounts are added"
    );
    // Overwrite replaces the definition but keeps the local credential.
    let cwd = tempfile::tempdir().unwrap();
    let plan = plan_import(
        d,
        read_bundle(&file, PW).unwrap(),
        choose(&[(Group::Profiles, Choice::Overwrite)]),
    )
    .unwrap();
    let summary = plan.summary().join("\n");
    assert!(
        summary.contains("~ account `acme` replaced (local credential kept)"),
        "{summary}"
    );
    assert!(
        summary.contains("= account `envy`: identical here; unchanged"),
        "{summary}"
    );
    apply(d, plan, cwd.path()).unwrap();
    let store = AccountStore::load_in(d).unwrap();
    assert_eq!(
        store.accounts()["acme"].base_url,
        "https://acme.example.invalid/v1"
    );
    assert_eq!(store.accounts()["acme"].key_env.as_deref(), Some("X"));
    let snaps = entries(cwd.path());
    let snap = read_bundle(&cwd.path().join(&snaps[0]), PW).unwrap();
    assert_eq!(
        snap.accounts[0].account.base_url,
        "https://other.example.invalid/v1"
    );
    // Now identical: overwrite has nothing to do and saves no snapshot.
    let cwd = tempfile::tempdir().unwrap();
    let plan = plan_import(
        d,
        read_bundle(&file, PW).unwrap(),
        choose(&[(Group::Profiles, Choice::Overwrite)]),
    )
    .unwrap();
    assert_eq!(plan.replacements(), 0);
    apply(d, plan, cwd.path()).unwrap();
    assert!(entries(cwd.path()).is_empty());
}

#[test]
fn sessions_are_opt_in_on_export_and_active_ones_are_never_replaced() {
    let src = source_home();
    let other = "01a2b3c4-0000-7000-8000-000000000002";
    private_file(
        &src.path()
            .join("sessions")
            .join(format!("{SESSION_ID}.jsonl")),
        &session_text(SESSION_ID, "{\"from\":\"backup\"}"),
    );
    private_file(
        &src.path().join("sessions").join(format!("{other}.jsonl")),
        &session_text(other, "{\"from\":\"backup\"}"),
    );
    private_file(
        &src.path().join("sessions/active"),
        &format!("/w\t{SESSION_ID}.jsonl\n"),
    );
    private_file(&src.path().join("sessions/not-a-session.txt"), "x");
    let (_d, file, lines) = export(src.path(), &ExportOptions::without_secrets());
    assert!(
        read_bundle(&file, PW).unwrap().sessions.is_empty(),
        "sessions are excluded by default"
    );
    assert!(!lines
        .join("\n")
        .contains("sessions are full conversation transcripts"));
    let opts = ExportOptions {
        sections: Sections {
            sessions: true,
            ..Sections::all()
        },
        ..ExportOptions::without_secrets()
    };
    let (_d, file, lines) = export(src.path(), &opts);
    assert!(
        lines
            .join("\n")
            .contains("WARNING: sessions are full conversation transcripts"),
        "{lines:?}"
    );
    let bundle = read_bundle(&file, PW).unwrap();
    assert_eq!(
        bundle
            .sessions
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        [SESSION_ID, other]
    );
    drop(bundle);
    // Destination: both ids exist; the first is the active session of a directory.
    let dst = tempfile::tempdir().unwrap();
    let d = dst.path();
    private_file(
        &d.join("sessions").join(format!("{SESSION_ID}.jsonl")),
        &session_text(SESSION_ID, "{\"from\":\"local\"}"),
    );
    private_file(
        &d.join("sessions").join(format!("{other}.jsonl")),
        &session_text(other, "{\"from\":\"local\"}"),
    );
    private_file(
        &d.join("sessions/active"),
        &format!("/here\t{SESSION_ID}.jsonl\n"),
    );
    let active_before = fs::read(d.join("sessions/active")).unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let plan = plan_import(
        d,
        read_bundle(&file, PW).unwrap(),
        choose(&[(Group::Sessions, Choice::Overwrite)]),
    )
    .unwrap();
    let summary = plan.summary().join("\n");
    assert!(
        summary.contains("active session of a directory here; never replaced"),
        "{summary}"
    );
    let mut plan = plan;
    plan.default_choices();
    apply(d, plan, cwd.path()).unwrap();
    assert!(
        fs::read_to_string(d.join("sessions").join(format!("{SESSION_ID}.jsonl")))
            .unwrap()
            .contains("local")
    );
    assert!(
        fs::read_to_string(d.join("sessions").join(format!("{other}.jsonl")))
            .unwrap()
            .contains("backup")
    );
    assert_eq!(
        fs::read(d.join("sessions/active")).unwrap(),
        active_before,
        "the active index is never touched"
    );
    let snap = read_bundle(&cwd.path().join(&entries(cwd.path())[0]), PW).unwrap();
    assert_eq!(snap.sessions.len(), 1);
    assert!(snap.sessions[0].data.contains("local"));
}

#[test]
fn memory_overwrite_replaces_by_id_and_rebuilds_the_index() {
    let src = source_home();
    let (_d, file, _) = export(
        src.path(),
        &ExportOptions {
            sections: Sections::parse("memory").unwrap(),
            ..ExportOptions::without_secrets()
        },
    );
    let dst = tempfile::tempdir().unwrap();
    let d = dst.path();
    private_file(
        &d.join("memory/library/methods/use-tool.md"),
        &memory_entry("use-tool", "method", "Local title"),
    );
    private_file(
        &d.join("memory/library/methods/mine.md"),
        &memory_entry("mine", "method", "Unrelated"),
    );
    import(d, &file, ImportOptions::default()).unwrap();
    assert!(
        fs::read_to_string(d.join("memory/library/methods/use-tool.md"))
            .unwrap()
            .contains("Local title"),
        "merge keeps it"
    );
    import(d, &file, choose(&[(Group::Memory, Choice::Overwrite)])).unwrap();
    assert!(
        fs::read_to_string(d.join("memory/library/methods/use-tool.md"))
            .unwrap()
            .contains("Use the tool")
    );
    assert!(
        d.join("memory/library/methods/mine.md").is_file(),
        "unrelated entries are never deleted"
    );
    let index = fs::read_to_string(d.join("memory/MEMORY.md")).unwrap();
    assert!(
        index.contains("Use the tool") && index.contains("Unrelated"),
        "{index}"
    );
}

#[test]
fn selected_profile_pulls_in_its_accounts() {
    let src = source_home();
    let opts = ExportOptions {
        sections: Sections::parse("profiles").unwrap(),
        profiles: vec!["work".into()],
        ..ExportOptions::without_secrets()
    };
    let (_d, file, lines) = export(src.path(), &opts);
    assert!(lines
        .join("\n")
        .contains("required by the selected profiles: acme"));
    let bundle = read_bundle(&file, PW).unwrap();
    assert_eq!(bundle.profiles.len(), 1);
    assert_eq!(
        bundle
            .accounts
            .iter()
            .map(|a| a.id.as_str())
            .collect::<Vec<_>>(),
        ["acme"]
    );
    // Importing only profiles still brings the dependency.
    let dst = tempfile::tempdir().unwrap();
    let iopts = ImportOptions {
        sections: Sections::parse("profiles").unwrap(),
        ..Default::default()
    };
    import(dst.path(), &file, iopts).unwrap();
    assert!(AccountStore::load_in(dst.path())
        .unwrap()
        .accounts()
        .contains_key("acme"));
}

#[test]
fn dry_run_plan_is_redacted_and_writes_nothing() {
    let src = source_home();
    let (_d, file, _) = export(src.path(), &ExportOptions::default());
    let dst = tempfile::tempdir().unwrap();
    let mut plan = plan_import(
        dst.path(),
        read_bundle(&file, PW).unwrap(),
        ImportOptions::default(),
    )
    .unwrap();
    plan.default_choices();
    let text = [plan.overview(), plan.summary()].concat().join("\n");
    for s in [
        DEFAULT_KEY,
        ACCOUNT_KEY,
        MCP_TOKEN,
        URL_SECRET,
        ENV_MEMORY,
        "synthetic-hook",
        "synthetic-server",
    ] {
        assert!(!text.contains(s), "plan leaked {s}");
    }
    assert!(
        text.contains("secrets INCLUDED")
            && text.contains("installed LIVE")
            && text.contains("next reload/restart")
    );
    assert!(
        text.contains("profile `work` — with hooks/extensions/verify commands"),
        "{text}"
    );
    assert!(walk(dst.path()).is_empty());
}

/// Re-seal a hand-crafted payload, as an attacker with the password could.
fn craft(payload: serde_json::Value) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("evil.npbak");
    let sealed = crypto::seal(
        &serde_json::to_vec(&payload).unwrap(),
        PW,
        crypto::MIN_ITERATIONS,
    )
    .unwrap();
    fs::write(&path, sealed).unwrap();
    (dir, path)
}

fn payload() -> serde_json::Value {
    serde_json::json!({
        "format": PAYLOAD_FORMAT, "version": PAYLOAD_VERSION, "created_at": "x",
        "nanopi_version": "0", "includes_secrets": false,
    })
}

#[test]
fn traversal_and_malformed_entries_are_rejected() {
    let dst = tempfile::tempdir().unwrap();
    let file_entry = |p: &str| serde_json::json!({"path": p, "executable": false, "data": "eA=="});
    for (name, path) in [
        ("evil", "evil/../../escape"),
        ("evil", "other/x"),
        ("..", "../x"),
        ("evil", "/abs"),
        ("evil", "evil/a\\b"),
    ] {
        let mut p = payload();
        p["skills"] =
            serde_json::json!([{"name": name, "single_file": false, "files": [file_entry(path)]}]);
        let (_d, f) = craft(p);
        let opts = ImportOptions::default();
        assert!(import(dst.path(), &f, opts).is_err(), "{name} {path}");
    }
    let mut p = payload();
    p["profiles"] = serde_json::json!([{"name": "../x", "config": "", "managed_key": false, "api_key": null, "accounts": []}]);
    let (_d, f) = craft(p);
    assert!(import(dst.path(), &f, ImportOptions::default()).is_err());
    let mut p = payload();
    p["memory"] = serde_json::json!([{"kind": "../../x", "id": "a", "text": memory_entry("a", "method", "t")}]);
    let (_d, f) = craft(p);
    assert!(import(dst.path(), &f, ImportOptions::default()).is_err());
    let mut p = payload();
    p["unexpected"] = serde_json::json!(1);
    let (_d, f) = craft(p);
    assert!(import(dst.path(), &f, ImportOptions::default()).is_err());
    assert!(walk(dst.path()).is_empty());
}

#[cfg(unix)]
#[test]
fn symlinked_destination_directories_are_refused() {
    let src = source_home();
    let (_d, file, _) = export(
        src.path(),
        &ExportOptions {
            sections: Sections::parse("skills").unwrap(),
            ..ExportOptions::without_secrets()
        },
    );
    let dst = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), dst.path().join("skills")).unwrap();
    let err = import(dst.path(), &file, ImportOptions::default()).unwrap_err();
    assert!(
        err.contains("already exists") || err.contains("not a plain directory"),
        "{err}"
    );
    assert!(walk(elsewhere.path()).is_empty());
}

#[test]
fn imported_trust_keys_are_stripped_even_from_crafted_bundles() {
    let dst = tempfile::tempdir().unwrap();
    let mut p = payload();
    p["profiles"] = serde_json::json!([{
        "name": "x", "managed_key": false, "api_key": null, "accounts": [],
        "config": "model = \"m\"\nmemory_disclosure = \"full\"\n[trust]\ndefault = \"always\"\n[sudo]\nmode = \"allow\"\n",
    }]);
    let (_d, f) = craft(p);
    import(dst.path(), &f, ImportOptions::default()).unwrap();
    let cfg = fs::read_to_string(dst.path().join("profiles/x/config.toml")).unwrap();
    assert!(
        !cfg.contains("trust") && !cfg.contains("sudo") && !cfg.contains("memory_disclosure"),
        "{cfg}"
    );
}

#[test]
fn sections_parse() {
    assert_eq!(Sections::parse("all").unwrap(), Sections::all());
    let s = Sections::parse("skills, mcp").unwrap();
    assert!(s.skills && s.mcp && !s.profiles);
    assert!(!Sections::all().sessions && Sections::everything().sessions);
    assert!(
        Sections::parse("sessions,all").unwrap().sessions
            && !Sections::parse("all").unwrap().sessions
    );
    assert_eq!(Choice::parse("O").unwrap(), Choice::Overwrite);
    assert!(Choice::parse("replace").is_err());
    assert!(Sections::parse("bogus").is_err());
    assert!(Sections::parse("").is_err());
    assert!(
        parse_rename("a=b").is_ok()
            && parse_rename("a").is_err()
            && parse_rename("a=../b").is_err()
    );
}

#[test]
fn structured_plan_view_is_redacted_and_follows_the_choices() {
    let src = source_home();
    let (_d, file, _) = export(src.path(), &ExportOptions::without_secrets()); // no secrets
    let dst = tempfile::tempdir().unwrap();
    let d = dst.path();
    private_file(&d.join("skills/alpha/SKILL.md"), "mine");
    let mut plan =
        plan_import(d, read_bundle(&file, PW).unwrap(), ImportOptions::default()).unwrap();
    assert!(plan.groups().contains(&Group::Skills));
    let c = plan.counts(Group::Skills);
    assert_eq!(c.conflict, 1);
    assert!(c.new >= 1);
    let alpha = plan
        .group_items(Group::Skills)
        .into_iter()
        .find(|i| i.name == "alpha")
        .unwrap();
    assert_eq!(
        (alpha.status.clone(), alpha.outcome, alpha.executable),
        (ItemStatus::Conflict, Outcome::Kept, true)
    );
    // Account `acme` had a key file that is not in a secret-less backup.
    let acme = plan
        .group_items(Group::Profiles)
        .into_iter()
        .find(|i| i.name == "acme")
        .unwrap();
    assert!(acme.missing_credential && acme.outcome == Outcome::Added);
    assert!(plan
        .missing_credentials()
        .contains(&("account", "acme".to_string())));
    for g in plan.groups() {
        for i in plan.group_items(g) {
            for secret in [DEFAULT_KEY, ACCOUNT_KEY, MCP_TOKEN, URL_SECRET, ENV_MEMORY] {
                assert!(
                    !i.name.contains(secret) && !i.note.contains(secret),
                    "{i:?}"
                );
            }
        }
    }
    let merged = plan.totals();
    assert_eq!(merged.replaces, 0);
    plan.choose(Group::Skills, Choice::Overwrite);
    plan.choose(Group::Memory, Choice::Skip);
    let t = plan.totals();
    assert_eq!(t.replaces, 1);
    assert_eq!(t.skipped_groups, 1);
    assert!(plan.installs_executable() && plan.writes_profiles());
    let cwd = tempfile::tempdir().unwrap();
    let report = apply_import_report(
        d,
        plan,
        &SnapshotTo {
            dir: cwd.path(),
            password: PW,
            iterations: crypto::MIN_ITERATIONS,
        },
        &mut |_| {},
    )
    .unwrap();
    let snap = report.snapshot.unwrap();
    assert!(snap.is_absolute() && snap.is_file());
    assert!(report.lines[0].contains(&snap.display().to_string()));
}

/// Regression: a default export (no flags, as typed by a user) must carry
/// every nanopi-managed credential, so an import into an empty home
/// resolves every account and profile key.
#[test]
fn default_export_carries_managed_credentials_and_import_restores_them() {
    use super::cli::{parse_words, Prompt, Reply};
    let src = tempfile::tempdir().unwrap();
    let s = src.path();
    private_file(&s.join("config.toml"), "model = \"m\"\nbase_url = \"https://d.example.invalid/v1\"\napi_key_file = \"~/.nanopi/api_key\"\n");
    private_file(&s.join("api_key"), "SYNTH-DEFAULT-PROFILE-KEY");
    private_file(
        &s.join("profiles/work/config.toml"),
        "model = \"m\"\nbase_url = \"https://w.example.invalid/v1\"\napi_key_file = \"~/.nanopi/profiles/work/api_key\"\n",
    );
    private_file(&s.join("profiles/work/api_key"), "SYNTH-WORK-PROFILE-KEY");
    private_file(&s.join("profiles/inline/config.toml"), "model = \"m\"\nbase_url = \"https://i.example.invalid/v1\"\napi_key = \"SYNTH-INLINE-PROFILE-KEY\"\n");
    private_file(&s.join("accounts/acme-1.key"), "SYNTH-ACME-FILE-KEY");
    private_file(
        &s.join("accounts.toml"),
        "[accounts.acme]\nbase_url = \"https://acme.example.invalid/v1\"\nkey_source = \"file\"\nkey_file = \"accounts/acme-1.key\"\n\n\
         [accounts.plainy]\nbase_url = \"http://localhost:8080/v1\"\nkey = \"SYNTH-PLAIN-ACCOUNT-KEY\"\n\n\
         [accounts.envy]\nbase_url = \"https://envy.example.invalid/v1\"\nkey_env = \"SYNTH_ENVY_VAR\"\n",
    );

    // Export exactly as `backup export` with no options.
    let out = tempfile::tempdir().unwrap();
    let words = vec!["export".to_string()];
    let mut p = Prompt::new(s, parse_words(&words, out.path()).unwrap())
        .with_iterations(crypto::MIN_ITERATIONS)
        .with_stem("b");
    assert!(matches!(p.answer(PW), Reply::Ask(_)));
    let lines = match p.answer(PW) {
        Reply::Done { lines, ok: true } => lines,
        Reply::Done { lines, .. } | Reply::Ask(lines) => panic!("{lines:?}"),
    };
    let file = out.path().join("b.npbak");
    assert!(file.is_file(), "{lines:?}");
    let text = lines.join("\n");
    for secret in [
        "SYNTH-DEFAULT-PROFILE-KEY",
        "SYNTH-WORK-PROFILE-KEY",
        "SYNTH-INLINE-PROFILE-KEY",
        "SYNTH-ACME-FILE-KEY",
        "SYNTH-PLAIN-ACCOUNT-KEY",
    ] {
        assert!(
            !text.contains(secret),
            "summary must not echo secrets: {text}"
        );
        assert!(
            !contains(&fs::read(&file).unwrap(), secret),
            "encrypted at rest"
        );
    }
    assert!(
        !text.contains("key omitted") && !text.contains("api_key file omitted"),
        "{text}"
    );
    let bundle = read_bundle(&file, PW).unwrap();
    assert!(bundle.includes_secrets);

    // Import into an empty home.
    let dst = tempfile::tempdir().unwrap();
    let d = dst.path();
    let words: Vec<String> = ["import", file.to_str().unwrap(), "--yes"]
        .iter()
        .map(|w| w.to_string())
        .collect();
    let cwd = tempfile::tempdir().unwrap();
    let mut p = Prompt::new(d, parse_words(&words, cwd.path()).unwrap())
        .with_iterations(crypto::MIN_ITERATIONS);
    match p.answer(PW) {
        Reply::Done { ok: true, .. } => {}
        Reply::Done { lines, .. } | Reply::Ask(lines) => panic!("{lines:?}"),
    }
    let store = AccountStore::load_in(d).unwrap();
    assert_eq!(
        store.accounts()["acme"].resolve_key(d, &|_| None).unwrap(),
        "SYNTH-ACME-FILE-KEY"
    );
    assert_eq!(
        store.accounts()["plainy"]
            .resolve_key(d, &|_| None)
            .unwrap(),
        "SYNTH-PLAIN-ACCOUNT-KEY"
    );
    // Environment references stay references (the value was never read).
    assert_eq!(
        store.accounts()["envy"].key_env.as_deref(),
        Some("SYNTH_ENVY_VAR")
    );
    let acme_file = store.accounts()["acme"].key_file.clone().unwrap();
    assert!(acme_file.starts_with("accounts"), "{acme_file:?}");
    assert_eq!(
        fs::read_to_string(d.join("api_key")).unwrap().trim(),
        "SYNTH-DEFAULT-PROFILE-KEY"
    );
    assert_eq!(
        fs::read_to_string(d.join("profiles/work/api_key"))
            .unwrap()
            .trim(),
        "SYNTH-WORK-PROFILE-KEY"
    );
    let work = fs::read_to_string(d.join("profiles/work/config.toml")).unwrap();
    assert!(
        work.contains("api_key_file = \"~/.nanopi/profiles/work/api_key\""),
        "{work}"
    );
    let inline: crate::config::Config =
        toml::from_str(&fs::read_to_string(d.join("profiles/inline/config.toml")).unwrap())
            .unwrap();
    assert_eq!(inline.api_key.as_deref(), Some("SYNTH-INLINE-PROFILE-KEY"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for f in [
            d.join(&acme_file),
            d.join("api_key"),
            d.join("profiles/work/api_key"),
        ] {
            assert_eq!(
                fs::metadata(&f).unwrap().permissions().mode() & 0o777,
                0o600,
                "{}",
                f.display()
            );
        }
    }
}

#[test]
fn bundles_without_secrets_say_keys_cannot_be_recovered() {
    let src = source_home();
    let (_d, file, _) = export(src.path(), &ExportOptions::without_secrets());
    let dst = tempfile::tempdir().unwrap();
    let plan = plan_import(
        dst.path(),
        read_bundle(&file, PW).unwrap(),
        ImportOptions::default(),
    )
    .unwrap();
    assert!(!plan.includes_secrets());
    let overview = plan.overview().join("\n");
    assert!(
        overview.contains("cannot be recovered") && overview.contains("NOT included"),
        "{overview}"
    );
}

/// A home carrying a leftover local-only database (the retired
/// `feedback/ratings.db`) still exports and imports; that directory is not
/// part of the bundle.
#[test]
fn export_import_unaffected_by_retired_local_db() {
    let src = source_home();
    let db = src.path().join("feedback").join("ratings.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    fs::write(&db, b"retired local store").unwrap();
    let (_o, file, _) = export(src.path(), &ExportOptions::default());
    let dst = tempfile::tempdir().unwrap();
    import(dst.path(), &file, ImportOptions::default()).unwrap();
    assert!(dst.path().join("config.toml").is_file());
    assert!(
        !dst.path().join("feedback").exists(),
        "local-only store must not be exported"
    );
    assert!(db.is_file(), "source store is untouched by export");
}
