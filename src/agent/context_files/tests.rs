use super::*;

fn tmpdir() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("nanopi-ctx-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn none_when_no_context_file() {
    let dir = tmpdir();
    assert!(load_from_dir(&dir).is_none());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn agents_md_wins_over_claude_md() {
    let dir = tmpdir();
    std::fs::write(dir.join("AGENTS.md"), "from agents").unwrap();
    std::fs::write(dir.join("CLAUDE.md"), "from claude").unwrap();
    let cf = load_from_dir(&dir).unwrap();
    assert_eq!(cf.content, "from agents");
    assert!(cf.path.ends_with("AGENTS.md"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn claude_md_used_when_no_agents_md() {
    let dir = tmpdir();
    std::fs::write(dir.join("CLAUDE.md"), "from claude").unwrap();
    let cf = load_from_dir(&dir).unwrap();
    assert_eq!(cf.content, "from claude");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn ancestor_order_is_root_first_cwd_last() {
    // <root>/AGENTS.md and <root>/sub/AGENTS.md — cwd = <root>/sub.
    let root = tmpdir();
    let sub = root.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(root.join("AGENTS.md"), "root-level").unwrap();
    std::fs::write(sub.join("AGENTS.md"), "sub-level").unwrap();

    let files = load_project_context_files(&sub, None);
    assert_eq!(files.len(), 2);
    // root-most first, cwd last.
    assert_eq!(files[0].content, "root-level");
    assert_eq!(files[1].content, "sub-level");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn global_scope_loads_first() {
    let home = tmpdir();
    let proj = tmpdir();
    std::fs::write(home.join("AGENTS.md"), "global").unwrap();
    std::fs::write(proj.join("AGENTS.md"), "project").unwrap();

    let files = load_project_context_files(&proj, Some(&home));
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].content, "global");
    assert_eq!(files[1].content, "project");
    std::fs::remove_dir_all(&home).ok();
    std::fs::remove_dir_all(&proj).ok();
}

#[test]
fn same_path_loaded_once() {
    // agent_dir == cwd: the one file must not appear twice.
    let dir = tmpdir();
    std::fs::write(dir.join("AGENTS.md"), "only-once").unwrap();
    let files = load_project_context_files(&dir, Some(&dir));
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].content, "only-once");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn format_empty_is_empty_string() {
    assert_eq!(format_context_files(&[]), "");
}

#[test]
fn format_wraps_each_file_with_path() {
    let files = vec![
        ContextFile {
            path: PathBuf::from("/a/AGENTS.md"),
            content: "hello".into(),
        },
        ContextFile {
            path: PathBuf::from("/b/CLAUDE.md"),
            content: "world".into(),
        },
    ];
    let out = format_context_files(&files);
    assert!(out.contains("<project_context>"));
    assert!(out.contains("</project_context>"));
    assert!(out
        .contains("<project_instructions path=\"/a/AGENTS.md\">\nhello\n</project_instructions>"));
    assert!(out
        .contains("<project_instructions path=\"/b/CLAUDE.md\">\nworld\n</project_instructions>"));
}
