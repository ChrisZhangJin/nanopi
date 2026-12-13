use super::*;

fn tmp() -> crate::ScratchPath {
    crate::ScratchPath::dir("nanopi-agents-")
}

fn write_agent(dir: &Path, file: &str, body: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let p = dir.join(file);
    std::fs::write(&p, body).unwrap();
    p
}

#[test]
fn parses_valid_agent() {
    let dir = tmp();
    let p = write_agent(
        &dir,
        "scout.md",
        "---\nname: scout\ndescription: Fast recon\ntools: read, grep\nmodel: m1\n---\nYou are scout.\n",
    );
    let cfg = parse_agent_file(&p, AgentSource::User).unwrap();
    assert_eq!(cfg.name, "scout");
    assert_eq!(cfg.description, "Fast recon");
    assert_eq!(cfg.tools, Some(vec!["read".into(), "grep".into()]));
    assert_eq!(cfg.model, Some("m1".into()));
    assert_eq!(cfg.system_prompt, "You are scout.");
    assert_eq!(cfg.source, AgentSource::User);
}

#[test]
fn tools_string_vs_array() {
    let s = normalize_tools("read, grep, find").unwrap();
    assert_eq!(s, vec!["read", "grep", "find"]);
    let a = normalize_tools("[read, grep]").unwrap();
    assert_eq!(a, vec!["read", "grep"]);
    // quotes + empties dropped
    let q = normalize_tools("[\"read\", '', grep, ]").unwrap();
    assert_eq!(q, vec!["read", "grep"]);
    assert_eq!(normalize_tools("   "), None);
}

#[test]
fn missing_name_or_description_skipped() {
    let dir = tmp();
    let no_name = write_agent(&dir, "a.md", "---\ndescription: x\n---\nbody\n");
    assert!(parse_agent_file(&no_name, AgentSource::User).is_none());
    let no_desc = write_agent(&dir, "b.md", "---\nname: a\n---\nbody\n");
    assert!(parse_agent_file(&no_desc, AgentSource::User).is_none());
}

#[test]
fn malformed_file_does_not_abort_discovery() {
    let dir = tmp();
    // one good, one malformed (no frontmatter at all)
    write_agent(
        &dir,
        "good.md",
        "---\nname: good\ndescription: ok\n---\nbody\n",
    );
    write_agent(&dir, "bad.md", "not frontmatter, just text\n");
    let agents = load_agents_from_dir(&dir, AgentSource::Project);
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].name, "good");
}

#[test]
fn general_purpose_is_well_formed() {
    let cfg = AgentConfig::general_purpose();
    assert_eq!(cfg.name, GENERAL_PURPOSE_NAME);
    assert_eq!(cfg.name, "general-purpose");
    assert_eq!(cfg.tools, None);
    assert_eq!(cfg.model, None);
    assert_eq!(cfg.source, AgentSource::User);
    assert!(!cfg.system_prompt.is_empty());
    assert!(cfg.system_prompt.to_lowercase().contains("autonomously"));
    // Slimmed report contract: four sections, no restating of step
    // details, 40-line cap, no checklist, `final` marker exemption.
    assert!(cfg.system_prompt.contains("exactly four sections"));
    assert!(cfg
        .system_prompt
        .contains("final verification's real exit code"));
    assert!(cfg.system_prompt.contains("files changed"));
    assert!(cfg.system_prompt.contains("deviations from the brief"));
    assert!(cfg.system_prompt.contains("open issues"));
    assert!(cfg
        .system_prompt
        .contains("Never repeat details a step summary already records"));
    assert!(cfg.system_prompt.contains("at most 40 lines"));
    assert!(cfg.system_prompt.contains("do not write a checklist"));
    assert!(cfg.system_prompt.contains("a lone line `final`"));
    assert!(cfg.system_prompt.contains("counts as the report delivered"));
    assert!(cfg
        .system_prompt
        .contains("an interruption still requires the full report"));
}

#[test]
fn project_overrides_user_in_both_scope() {
    let root = tmp();
    // Isolated NANOPI_HOME under the shared test lock (restored on drop).
    let scratch_home = crate::TempNanopiHome::new();
    let home = scratch_home.path().to_owned();
    let user_dir = home.join("agents");
    write_agent(
        &user_dir,
        "scout.md",
        "---\nname: scout\ndescription: user version\n---\nuser body\n",
    );
    write_agent(
        &user_dir,
        "solo.md",
        "---\nname: solo\ndescription: only user\n---\nb\n",
    );

    let cwd = root.join("proj");
    let proj_dir = cwd.join(".nanopi").join("agents");
    write_agent(
        &proj_dir,
        "scout.md",
        "---\nname: scout\ndescription: project version\n---\nproject body\n",
    );

    let result = discover_agents(&cwd, AgentScope::Both);
    drop(scratch_home);

    let scout = result
        .agents
        .iter()
        .find(|a| a.name == "scout")
        .expect("scout present");
    assert_eq!(scout.description, "project version");
    assert_eq!(scout.source, AgentSource::Project);
    // user-only agent survives
    assert!(result.agents.iter().any(|a| a.name == "solo"));
    assert_eq!(result.project_agents_dir, Some(proj_dir));
}
