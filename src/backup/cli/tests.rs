use super::*;

fn words(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_owned).collect()
}

#[test]
fn parser_is_shared_and_strict() {
    let cwd = Path::new("/work");
    match parse_words(&words("export --without-secrets"), cwd).unwrap() {
        Request::Export { opts, .. } => assert!(!opts.include_secrets),
        _ => panic!(),
    }
    let removed = parse_words(&words("export --include-secrets"), cwd).unwrap_err();
    assert!(
        removed.contains("included by default") && removed.contains("--without-secrets"),
        "{removed}"
    );
    match parse_words(
        &words("export --only profiles,accounts --profile work"),
        cwd,
    )
    .unwrap()
    {
        Request::Export { dir, opts, .. } => {
            assert_eq!(dir, cwd);
            assert!(opts.include_secrets && opts.sections.profiles && !opts.sections.skills);
            assert_eq!(opts.profiles, ["work"]);
        }
        _ => panic!(),
    }
    match parse_words(
        &words("import /b --dry-run --rename-profile default=laptop"),
        cwd,
    )
    .unwrap()
    {
        Request::Import {
            file,
            opts,
            dry_run,
            yes,
            ..
        } => {
            assert_eq!(file, Path::new("/b"));
            assert!(dry_run && !yes);
            assert_eq!(
                opts.renames,
                [("default".to_string(), "laptop".to_string())]
            );
        }
        _ => panic!(),
    }
    assert!(matches!(
        parse_words(&words("export"), cwd).unwrap(),
        Request::Export { .. }
    ));
    assert!(parse_words(&words("export --password hunter2"), cwd)
        .unwrap_err()
        .contains("never accepted"));
    assert!(parse_words(&words("import f --include-secrets"), cwd).is_err());
    assert!(parse_words(&words("import f --without-secrets"), cwd).is_err());
    assert!(
        parse_words(&words("import f --install-executable"), cwd).is_err(),
        "removed option"
    );
    assert!(parse_words(&words("import"), cwd)
        .unwrap_err()
        .contains("missing <FILE>"));
    assert!(parse_words(&words("restore f"), cwd).is_err());
    assert!(parse_words(&words("export --profile ../x"), cwd).is_err());
    match parse_words(
        &words("import f --profiles overwrite --sessions SKIP --skills m"),
        cwd,
    )
    .unwrap()
    {
        Request::Import { opts, dir, .. } => {
            assert_eq!(dir, cwd);
            assert_eq!(opts.choices.get(Group::Profiles), Some(Choice::Overwrite));
            assert_eq!(opts.choices.get(Group::Sessions), Some(Choice::Skip));
            assert_eq!(opts.choices.get(Group::Skills), Some(Choice::Merge));
            assert_eq!(
                opts.choices.get(Group::Memory),
                None,
                "omitted: asked, or merge with --yes"
            );
            assert!(
                opts.sections.sessions,
                "import considers sessions unless --only says otherwise"
            );
        }
        _ => panic!(),
    }
    assert!(parse_words(&words("import f --memory maybe"), cwd)
        .unwrap_err()
        .contains("--memory"));
    assert!(
        parse_words(&words("import f --include-sessions"), cwd).is_err(),
        "export-only option"
    );
    assert!(
        parse_words(&words("export --profiles overwrite"), cwd).is_err(),
        "import-only option"
    );
    match parse_words(&words("export --include-sessions"), cwd).unwrap() {
        Request::Export { opts, .. } => assert!(opts.sections.sessions && opts.sections.profiles),
        _ => panic!(),
    }
    match parse_words(&words("export"), cwd).unwrap() {
        Request::Export { opts, .. } => assert!(!opts.sections.sessions, "sessions are opt-in"),
        _ => panic!(),
    }
    // The output name is never chosen by the user.
    for w in [
        "export out.bak",
        "export --without-secrets out.bak",
        "export --only profiles x",
    ] {
        assert!(
            parse_words(&words(w), cwd)
                .unwrap_err()
                .contains("does not take a file name"),
            "{w}"
        );
    }
}

#[test]
fn prompt_flow_masks_passwords_and_requires_typed_confirmation() {
    let src = tempfile::tempdir().unwrap();
    std::fs::write(src.path().join("config.toml"), "model = \"m\"\n").unwrap();
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("b.npbak");
    let req = parse_words(&["export".into()], out.path()).unwrap();
    let mut p = Prompt::new(src.path(), req)
        .with_iterations(crypto::MIN_ITERATIONS)
        .with_stem("b");
    assert!(p.masked());
    assert!(matches!(p.answer("short"), Reply::Ask(_)));
    assert!(matches!(p.answer("synthetic-pass-1"), Reply::Ask(_)));
    assert!(
        matches!(p.answer("different-pass-1"), Reply::Ask(_)),
        "mismatch restarts"
    );
    assert!(matches!(p.answer("synthetic-pass-1"), Reply::Ask(_)));
    let mut phases = Vec::new();
    match p.answer_with_progress("synthetic-pass-1", &mut |ph| phases.push(ph.step())) {
        Reply::Done { ok, lines } => {
            assert!(ok, "{lines:?}");
            assert!(!lines.join("\n").contains("synthetic-pass-1"));
            assert!(
                lines.last().unwrap().ends_with(&file.display().to_string()),
                "absolute path last: {lines:?}"
            );
        }
        _ => panic!(),
    }
    assert_eq!(
        phases,
        [Some(1), Some(2), Some(3), Some(4)],
        "each phase once, in order"
    );
    assert!(file.is_file());

    let dst = tempfile::tempdir().unwrap();
    let req = parse_words(
        &["import".into(), file.display().to_string()],
        Path::new("/"),
    )
    .unwrap();
    let mut p = Prompt::new(dst.path(), req);
    match p.answer("wrong-password!") {
        Reply::Done { ok, lines } => assert!(!ok && lines[0].contains("wrong password")),
        _ => panic!(),
    }
    let req = parse_words(
        &["import".into(), file.display().to_string()],
        Path::new("/"),
    )
    .unwrap();
    let mut p = Prompt::new(dst.path(), req);
    assert!(matches!(p.answer("synthetic-pass-1"), Reply::Ask(_)));
    assert!(!p.masked());
    assert_eq!(
        p.step,
        Step::Choose(Group::Profiles),
        "the only group present is asked about"
    );
    assert!(matches!(p.answer(""), Reply::Ask(_)), "Enter = merge");
    assert_eq!(p.step, Step::ConfirmApply);
    assert!(
        matches!(p.answer("yes"), Reply::Done { ok: false, .. }),
        "only the exact word applies"
    );
    assert!(!dst.path().join("config.toml").exists());

    let req = parse_words(
        &["import".into(), file.display().to_string()],
        Path::new("/"),
    )
    .unwrap();
    let mut p = Prompt::new(dst.path(), req);
    assert!(matches!(p.answer("synthetic-pass-1"), Reply::Ask(_)));
    assert!(matches!(p.answer("merge"), Reply::Ask(_)));
    assert!(matches!(p.answer("import"), Reply::Done { ok: true, .. }));
    assert!(dst.path().join("config.toml").is_file());
}

#[test]
fn interactive_import_asks_per_group_and_snapshots_before_overwriting() {
    let src = tempfile::tempdir().unwrap();
    std::fs::write(src.path().join("config.toml"), "model = \"from-backup\"\n").unwrap();
    std::fs::create_dir_all(src.path().join("skills/s1")).unwrap();
    std::fs::write(
        src.path().join("skills/s1/SKILL.md"),
        "---\nname: s1\ndescription: d\n---\n",
    )
    .unwrap();
    let out = tempfile::tempdir().unwrap();
    let mut p = Prompt::new(
        src.path(),
        parse_words(&["export".into()], out.path()).unwrap(),
    )
    .with_iterations(crypto::MIN_ITERATIONS)
    .with_stem("b");
    p.answer("synthetic-pass-1");
    assert!(matches!(
        p.answer("synthetic-pass-1"),
        Reply::Done { ok: true, .. }
    ));
    let file = out.path().join("b.npbak").display().to_string();

    let dst = tempfile::tempdir().unwrap();
    std::fs::write(dst.path().join("config.toml"), "model = \"mine\"\n").unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let req = parse_words(&["import".into(), file], cwd.path()).unwrap();
    let mut p = Prompt::new(dst.path(), req).with_iterations(crypto::MIN_ITERATIONS);
    let mut phases = Vec::new();
    let Reply::Ask(lines) = p.answer_with_progress("synthetic-pass-1", &mut |ph| phases.push(ph))
    else {
        panic!()
    };
    assert!(
        matches!(
            phases[..],
            [
                Phase::Reading { .. },
                Phase::Decrypting { .. },
                Phase::Decompressing { .. },
                Phase::Checking
            ]
        ),
        "{phases:?}"
    );
    let text = lines.join("\n");
    assert!(
        text.contains("Compared with this machine") && text.contains("already here"),
        "{text}"
    );
    assert_eq!(p.step, Step::Choose(Group::Profiles));
    assert!(p.prompt().contains("skip, merge or overwrite"));
    assert!(
        matches!(p.answer("bogus"), Reply::Ask(ref l) if l[0].contains("not one of")),
        "invalid answers re-ask"
    );
    assert_eq!(p.step, Step::Choose(Group::Profiles));
    assert!(matches!(p.answer("overwrite"), Reply::Ask(_)));
    assert_eq!(p.step, Step::Choose(Group::Skills));
    let Reply::Ask(lines) = p.answer("s") else {
        panic!()
    };
    let plan = lines.join("\n");
    assert!(
        plan.contains("~ profile `default` replaced")
            && plan.contains("Skills & MCP servers — skip"),
        "{plan}"
    );
    assert_eq!(p.step, Step::ConfirmApply);
    let mut phases = Vec::new();
    let Reply::Done { ok: true, lines } =
        p.answer_with_progress("import", &mut |ph| phases.push(ph))
    else {
        panic!()
    };
    assert_eq!(phases, [Phase::Snapshot, Phase::Applying]);
    let snap = std::fs::read_dir(cwd.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(lines[0].contains(&snap.display().to_string()), "{lines:?}");
    assert!(std::fs::read_to_string(dst.path().join("config.toml"))
        .unwrap()
        .contains("from-backup"));
    assert!(
        !dst.path().join("skills").exists(),
        "skipped group writes nothing"
    );
    assert!(!lines.join("\n").contains("synthetic-pass-1"));
}
