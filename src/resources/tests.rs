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

// -- when-files --

fn cond_skill(dir: &Path, name: &str, when: &str, body: &str) -> Skill {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: d {name}\nwhen-files: {when}\n---\n{body}\n"),
    )
    .unwrap();
    let r = load_skills_from_dir(dir, SkillSource::User);
    r.skills.into_iter().next().expect("skill")
}

#[test]
fn when_files_parses_comma_and_bracket_forms() {
    assert_eq!(
        parse_when_files("Cargo.toml, rust-toolchain.toml"),
        vec!["Cargo.toml", "rust-toolchain.toml"]
    );
    assert_eq!(
        parse_when_files("[\"Cargo.toml\", 'go.mod']"),
        vec!["Cargo.toml", "go.mod"]
    );
    assert!(parse_when_files("").is_empty());
    assert!(parse_when_files("[]").is_empty());

    let root = tmp();
    let s = cond_skill(&root.join("a"), "a", "Cargo.toml, rust-toolchain.toml", "B");
    assert_eq!(s.when_files, vec!["Cargo.toml", "rust-toolchain.toml"]);
    std::fs::create_dir_all(root.join("b")).unwrap();
    std::fs::write(
        root.join("b/SKILL.md"),
        "---\nname: b\ndescription: d\nwhen_files: [x.toml]\n---\nB\n",
    )
    .unwrap();
    let r = load_skills_from_dir(&root.join("b"), SkillSource::User);
    assert_eq!(r.skills[0].when_files, vec!["x.toml"]);
    let plain = write_skill(&root.join("c"), "c", "d", "B");
    let r = load_skills_from_dir(plain.parent().unwrap(), SkillSource::User);
    assert!(r.skills[0].when_files.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn when_files_walks_up_to_git_root_only() {
    let root = tmp();
    let s = cond_skill(&root.join("skills/r"), "r", "Cargo.toml", "B");
    let repo = root.join("outer/repo");
    let deep = repo.join("src/sub");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    // Only above the git root: no match.
    std::fs::write(root.join("outer/Cargo.toml"), "").unwrap();
    assert_eq!(when_files_match(&deep, &s), None);
    assert!(filter_by_project(std::slice::from_ref(&s), &deep).is_empty());
    // At the git root: match from a subdirectory.
    std::fs::write(repo.join("Cargo.toml"), "").unwrap();
    assert_eq!(when_files_match(&deep, &s).as_deref(), Some("Cargo.toml"));
    assert_eq!(filter_by_project(std::slice::from_ref(&s), &deep).len(), 1);
    // No git root anywhere: only cwd itself is checked.
    let nogit = root.join("nogit");
    std::fs::create_dir_all(nogit.join("child")).unwrap();
    std::fs::write(nogit.join("Cargo.toml"), "").unwrap();
    assert_eq!(when_files_match(&nogit.join("child"), &s), None);
    assert!(when_files_match(&nogit, &s).is_some());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn unconditional_skills_format_is_byte_identical() {
    let root = tmp();
    write_skill(&root.join("a"), "a", "alpha", "A");
    write_skill(&root.join("b"), "b", "beta", "B");
    let r = load_skills_from_dir(&root, SkillSource::User);
    assert_eq!(r.skills.len(), 2);
    for delegating in [false, true] {
        assert_eq!(
            format_skills_for_prompt_cwd(&r.skills, delegating, &root),
            format_skills_for_prompt_mode(&r.skills, delegating)
        );
        assert!(filter_by_project(&r.skills, &root).len() == 2);
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn matched_skill_is_injected_once_and_unmatched_is_dropped() {
    let root = tmp();
    let plain = {
        write_skill(&root.join("sk/p"), "p", "plain", "P");
        load_skills_from_dir(&root.join("sk/p"), SkillSource::User).skills
    };
    let rust = cond_skill(&root.join("sk/r"), "r", "Cargo.toml", "RUST BODY");
    let cwd = root.join("proj");
    std::fs::create_dir_all(&cwd).unwrap();
    let all = vec![plain[0].clone(), rust.clone()];

    // Not matched: same as listing only the plain skill.
    assert_eq!(
        format_skills_for_prompt_cwd(&all, false, &cwd),
        format_skills_for_prompt_mode(&plain, false)
    );

    std::fs::write(cwd.join("Cargo.toml"), "").unwrap();
    let out = format_skills_for_prompt_cwd(&all, false, &cwd);
    assert!(out.starts_with(&format_skills_for_prompt_mode(&plain, false)));
    assert!(!out.contains("<name>r</name>"), "{out}");
    assert_eq!(out.matches("RUST BODY").count(), 1);
    assert!(out.contains("<skill_instructions name=\"r\" reason=\"Cargo.toml found\">"));
    assert!(out.contains("This skill is already loaded; do not read its file again."));

    // Only the conditional skill: no empty <available_skills> block.
    let only = format_skills_for_prompt_cwd(std::slice::from_ref(&rust), false, &cwd);
    assert!(!only.contains("<available_skills>"), "{only}");
    assert!(only.contains("RUST BODY"));

    // Orchestrator: listed with marker, body never injected.
    let orch = format_skills_for_prompt_cwd(&all, true, &cwd);
    assert!(orch.contains("<name>r</name>"));
    assert!(orch.contains("<description>[matched: Cargo.toml] d r</description>"));
    assert!(!orch.contains("RUST BODY"));
    assert!(!orch.contains("<skill_instructions"));

    // /skill:r after injection → short notice, not the body again.
    let e = expand_skill_command_in("/skill:r go", &all, Some(&out)).expect("expanded");
    assert!(!e.expanded_text.contains("RUST BODY"));
    assert!(e.expanded_text.contains("already loaded"));
    assert!(e.expanded_text.ends_with("go"));
    // ...but a filtered-out / not-injected skill still expands fully.
    let e = expand_skill_command_in("/skill:r", &all, Some("no marker")).expect("expanded");
    assert!(e.expanded_text.contains("RUST BODY"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn injected_body_is_capped_at_8kb() {
    let root = tmp();
    let big = "é".repeat(6000); // 12000 bytes
    let s = cond_skill(&root.join("sk/big"), "big", "marker.txt", &big);
    std::fs::write(root.join("marker.txt"), "").unwrap();
    let out = format_skills_for_prompt_cwd(std::slice::from_ref(&s), false, &root);
    assert!(out.contains("[truncated at 8 KB; full file: "));
    assert!(out.contains(&s.file_path.display().to_string()));
    assert!(out.len() < MAX_INJECTED_SKILL_BYTES + 1024);
    let _ = std::fs::remove_dir_all(&root);
}
