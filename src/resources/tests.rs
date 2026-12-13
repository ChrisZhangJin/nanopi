use super::*;

fn tmp() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("nanopi-res-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn write_skill(dir: &Path, name: &str, desc: &str, body: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let p = dir.join("SKILL.md");
    std::fs::write(
        &p,
        format!("---\nname: {name}\ndescription: {desc}\n---\n{body}\n"),
    )
    .unwrap();
    p
}

#[test]
fn missing_dir_returns_empty() {
    let r = load_skills_from_dir(Path::new("/nonexistent/xyz"), SkillSource::User);
    assert!(r.skills.is_empty());
    assert!(r.diagnostics.is_empty());
}

#[test]
fn flat_md_root_is_loaded_at_top_level() {
    let dir = tmp();
    std::fs::write(
        dir.join("greet.md"),
        "---\nname: greet\ndescription: greet the user\n---\nBody.\n",
    )
    .unwrap();
    let r = load_skills_from_dir(&dir, SkillSource::User);
    assert_eq!(r.skills.len(), 1);
    assert_eq!(r.skills[0].name, "greet");
    assert_eq!(r.skills[0].source, SkillSource::User);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn skill_md_dir_wins_over_flat_md() {
    let dir = tmp();
    // Flat sibling file that should still be picked up too.
    std::fs::write(
        dir.join("flat.md"),
        "---\nname: flat\ndescription: d\n---\n",
    )
    .unwrap();
    // A subdir with SKILL.md — the subdir stops recursion.
    write_skill(&dir.join("subskill"), "sub", "d", "body");
    let r = load_skills_from_dir(&dir, SkillSource::User);
    let names: Vec<_> = r.skills.iter().map(|s| s.name.clone()).collect();
    assert!(names.contains(&"flat".to_string()));
    assert!(names.contains(&"sub".to_string()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nested_recursion_finds_skill_md() {
    let dir = tmp();
    write_skill(&dir.join("outer").join("inner"), "deep", "d", "body");
    let r = load_skills_from_dir(&dir, SkillSource::User);
    assert_eq!(r.skills.len(), 1);
    assert_eq!(r.skills[0].name, "deep");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn skill_md_dir_stops_recursion() {
    let dir = tmp();
    // outer/SKILL.md exists AND outer/inner/SKILL.md also exists.
    // Only outer should be picked; inner is not recursed into.
    write_skill(&dir.join("outer"), "outer", "d", "body");
    write_skill(&dir.join("outer").join("inner"), "inner", "d", "body");
    let r = load_skills_from_dir(&dir, SkillSource::User);
    let names: Vec<_> = r.skills.iter().map(|s| s.name.clone()).collect();
    assert_eq!(names, vec!["outer".to_string()]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dotdirs_and_node_modules_skipped() {
    let dir = tmp();
    write_skill(&dir.join(".hidden"), "hidden", "d", "body");
    write_skill(&dir.join("node_modules").join("pkg"), "pkg", "d", "body");
    write_skill(&dir.join("real"), "real", "d", "body");
    let r = load_skills_from_dir(&dir, SkillSource::User);
    let names: Vec<_> = r.skills.iter().map(|s| s.name.clone()).collect();
    assert_eq!(names, vec!["real".to_string()]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_description_drops_skill_with_diagnostic() {
    let dir = tmp();
    std::fs::write(dir.join("bad.md"), "---\nname: bad\n---\nno description\n").unwrap();
    let r = load_skills_from_dir(&dir, SkillSource::User);
    assert!(r.skills.is_empty());
    assert!(!r.diagnostics.is_empty());
    assert!(r.diagnostics[0].message.contains("description"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invalid_name_chars_warns_but_loads() {
    let dir = tmp();
    std::fs::write(
        dir.join("x.md"),
        "---\nname: BadName\ndescription: d\n---\nbody\n",
    )
    .unwrap();
    let r = load_skills_from_dir(&dir, SkillSource::User);
    assert_eq!(r.skills.len(), 1);
    assert!(r
        .diagnostics
        .iter()
        .any(|d| d.message.contains("invalid characters")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn consecutive_hyphens_warns() {
    let dir = tmp();
    std::fs::write(
        dir.join("x.md"),
        "---\nname: a--b\ndescription: d\n---\nbody\n",
    )
    .unwrap();
    let r = load_skills_from_dir(&dir, SkillSource::User);
    assert!(r
        .diagnostics
        .iter()
        .any(|d| d.message.contains("consecutive")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn name_falls_back_to_parent_dir() {
    let dir = tmp();
    let sub = dir.join("fallback-name");
    std::fs::create_dir_all(&sub).unwrap();
    // no `name:` field
    std::fs::write(sub.join("SKILL.md"), "---\ndescription: d\n---\nbody\n").unwrap();
    let r = load_skills_from_dir(&dir, SkillSource::User);
    assert_eq!(r.skills.len(), 1);
    assert_eq!(r.skills[0].name, "fallback-name");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn disable_model_invocation_hidden_from_prompt() {
    let dir = tmp();
    std::fs::write(
        dir.join("hidden.md"),
        "---\nname: hidden\ndescription: d\ndisable-model-invocation: true\n---\nbody\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("visible.md"),
        "---\nname: visible\ndescription: d\n---\nbody\n",
    )
    .unwrap();
    let r = load_skills_from_dir(&dir, SkillSource::User);
    let s = format_skills_for_prompt(&r.skills);
    assert!(s.contains("<name>visible</name>"));
    assert!(!s.contains("<name>hidden</name>"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn collision_keeps_first_and_warns() {
    let user = tmp();
    let proj = tmp();
    std::fs::write(
        user.join("dup.md"),
        "---\nname: dup\ndescription: from user\n---\nu\n",
    )
    .unwrap();
    std::fs::write(
        proj.join("dup.md"),
        "---\nname: dup\ndescription: from project\n---\np\n",
    )
    .unwrap();
    let r = load_skills(LoadSkillsOptions {
        user_dir: Some(user.clone()),
        project_dir: Some(proj.clone()),
        ..Default::default()
    });
    assert_eq!(r.skills.len(), 1);
    assert_eq!(r.skills[0].description, "from user");
    assert!(r
        .diagnostics
        .iter()
        .any(|d| d.level == DiagnosticLevel::Collision));
    let _ = std::fs::remove_dir_all(&user);
    let _ = std::fs::remove_dir_all(&proj);
}

#[test]
fn no_discovery_still_loads_cli() {
    let user = tmp();
    std::fs::write(user.join("x.md"), "---\nname: x\ndescription: d\n---\nb\n").unwrap();
    let extra = tmp();
    let extra_file = extra.join("y.md");
    std::fs::write(&extra_file, "---\nname: y\ndescription: d\n---\nb\n").unwrap();
    let r = load_skills(LoadSkillsOptions {
        user_dir: Some(user.clone()),
        cli_paths: vec![extra_file.clone()],
        no_discovery: true,
        ..Default::default()
    });
    let names: Vec<_> = r.skills.iter().map(|s| s.name.clone()).collect();
    assert_eq!(names, vec!["y".to_string()]);
    let _ = std::fs::remove_dir_all(&user);
    let _ = std::fs::remove_dir_all(&extra);
}

#[test]
fn nonexistent_cli_path_produces_diagnostic() {
    let r = load_skills(LoadSkillsOptions {
        cli_paths: vec![PathBuf::from("/nonexistent/skills/nope.md")],
        ..Default::default()
    });
    assert!(r.skills.is_empty());
    assert!(r
        .diagnostics
        .iter()
        .any(|d| d.message.contains("does not exist")));
}

#[test]
fn format_skills_empty_returns_empty_string() {
    assert_eq!(format_skills_for_prompt(&[]), "");
}

#[test]
fn expand_skill_command_produces_block() {
    let dir = tmp();
    let sub = dir.join("greet");
    write_skill(&sub, "greet", "greet", "Say hi to the user.");
    let r = load_skills_from_dir(&dir, SkillSource::User);
    let e = expand_skill_command("/skill:greet please", &r.skills).expect("expanded");
    assert_eq!(e.name, "greet");
    assert_eq!(e.user_args.as_deref(), Some("please"));
    assert!(e.expanded_text.contains("<skill name=\"greet\""));
    assert!(e.expanded_text.contains("Say hi to the user."));
    assert!(e.expanded_text.ends_with("please"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn expand_skill_command_without_args() {
    let dir = tmp();
    write_skill(&dir.join("s"), "s", "d", "body only");
    let r = load_skills_from_dir(&dir, SkillSource::User);
    let e = expand_skill_command("/skill:s", &r.skills).expect("expanded");
    assert!(e.user_args.is_none());
    assert!(e.expanded_text.ends_with("</skill>"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn expand_unknown_skill_returns_none() {
    assert!(expand_skill_command("/skill:missing hi", &[]).is_none());
}

#[test]
fn expand_non_skill_returns_none() {
    assert!(expand_skill_command("hello world", &[]).is_none());
    assert!(expand_skill_command("/other", &[]).is_none());
}

#[test]
fn splits_frontmatter_roundtrip() {
    let s = "---\nname: x\ndescription: y\n---\nbody";
    let (fm, body) = split_frontmatter(s);
    assert!(fm.contains("name: x"));
    assert_eq!(body, "body");
}

// -- flat frontmatter parser (v0.9.2 PI-parity leniency) --

#[test]
fn description_with_unquoted_colon_loads() {
    let dir = tmp();
    write_skill(
        &dir.join("s"),
        "s",
        "Office skillhub: publish, query, download",
        "body",
    );
    let r = load_skills_from_dir(&dir, SkillSource::User);
    assert_eq!(r.skills.len(), 1);
    assert_eq!(
        r.skills[0].description,
        "Office skillhub: publish, query, download"
    );
    assert!(
        r.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        r.diagnostics
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn quoted_description_is_dequoted() {
    let dir = tmp();
    std::fs::write(
        dir.join("s.md"),
        "---\nname: s\ndescription: \"Foo: bar\"\n---\nbody\n",
    )
    .unwrap();
    let r = load_skills_from_dir(&dir, SkillSource::User);
    assert_eq!(r.skills.len(), 1);
    assert_eq!(r.skills[0].description, "Foo: bar");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn single_quoted_description_is_dequoted() {
    let dir = tmp();
    std::fs::write(
        dir.join("s.md"),
        "---\nname: s\ndescription: 'has # in it'\n---\nbody\n",
    )
    .unwrap();
    let r = load_skills_from_dir(&dir, SkillSource::User);
    assert_eq!(r.skills[0].description, "has # in it");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unknown_frontmatter_keys_ignored() {
    let dir = tmp();
    std::fs::write(
        dir.join("s.md"),
        "---\nname: s\ndescription: d\ncustom: whatever\nversion: 1.2.0\n---\nbody\n",
    )
    .unwrap();
    let r = load_skills_from_dir(&dir, SkillSource::User);
    assert_eq!(r.skills.len(), 1);
    assert!(r.diagnostics.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn comments_and_blank_lines_skipped() {
    let dir = tmp();
    std::fs::write(
        dir.join("s.md"),
        "---\n# top comment\nname: s\n\n# mid comment\ndescription: d\n---\nbody\n",
    )
    .unwrap();
    let r = load_skills_from_dir(&dir, SkillSource::User);
    assert_eq!(r.skills.len(), 1);
    assert_eq!(r.skills[0].name, "s");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn disable_model_invocation_bool_from_string() {
    let dir = tmp();
    std::fs::write(
        dir.join("s.md"),
        "---\nname: s\ndescription: d\ndisable-model-invocation: true\n---\nbody\n",
    )
    .unwrap();
    let r = load_skills_from_dir(&dir, SkillSource::User);
    assert_eq!(r.skills.len(), 1);
    assert!(r.skills[0].disable_model_invocation);
    let _ = std::fs::remove_dir_all(&dir);
}
