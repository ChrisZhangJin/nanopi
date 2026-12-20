use super::*;
use crate::agent::brief::{render_brief_with_meta, BriefMeta, BriefSpec};
use std::path::Path;

fn write_brief(dir: &Path, state: &str, id: &str, role: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let spec = BriefSpec {
        task: "t".into(),
        role: Some(role.into()),
        tools: vec![],
        model: None,
        plan: None,
    };
    let meta = BriefMeta {
        route: Default::default(),
        id: id.into(),
        state: state.into(),
        started: "2026-10-04T10:00:00+08:00".into(),
        parent: "run".into(),
        label: None,
        worktree: None,
        branch: None,
        personality: None,
        name: None,
    };
    std::fs::write(dir.join("brief.md"), render_brief_with_meta(&spec, &meta)).unwrap();
}

#[test]
fn new_run_id_matches_format() {
    let id = new_run_id();
    let re_ok = {
        let parts: Vec<&str> = id.splitn(3, '-').collect();
        parts.len() == 3
            && parts[0].len() == 8
            && parts[0].chars().all(|c| c.is_ascii_digit())
            && parts[1].len() == 6
            && parts[1].chars().all(|c| c.is_ascii_digit())
            && parts[2].len() == 8
            && parts[2].chars().all(|c| c.is_ascii_hexdigit())
    };
    assert!(re_ok, "{id}");
    assert!(run_started(&id).is_some());
}

#[test]
fn terminal_states_classification() {
    for s in TERMINAL_STATES {
        assert!(is_terminal_state(s));
    }
    assert!(!is_terminal_state("queued"));
    assert!(!is_terminal_state("running"));
    assert!(!is_terminal_state("waiting_permission"));
}

#[test]
fn set_agent_state_rewrites_state_and_regenerates_index() {
    let tmp = tempfile::tempdir().unwrap();
    let run_dir = tmp.path().join("run1");
    let agent_dir = run_dir.join("a1");
    write_brief(&agent_dir, "queued", "a1", "reviewer");

    set_agent_state(&agent_dir, "running").unwrap();

    let content = std::fs::read_to_string(agent_dir.join("brief.md")).unwrap();
    assert_eq!(
        front_matter_get(&content, "state"),
        Some("running".to_string())
    );
    // rest of brief unchanged
    assert!(front_matter_get(&content, "role") == Some("reviewer".to_string()));

    let index = std::fs::read_to_string(run_dir.join("index.md")).unwrap();
    assert!(index.contains("a1"));
    assert!(index.contains("running"));
}

#[test]
fn set_agent_state_missing_brief_is_ok_noop() {
    let tmp = tempfile::tempdir().unwrap();
    let agent_dir = tmp.path().join("run1").join("a1");
    std::fs::create_dir_all(&agent_dir).unwrap();
    assert!(set_agent_state(&agent_dir, "running").is_ok());
    assert!(!agent_dir.join("brief.md").exists());
}

#[test]
fn index_mode_is_0600_on_unix_and_fully_rebuilt() {
    let tmp = tempfile::tempdir().unwrap();
    let run_dir = tmp.path().join("run1");
    write_brief(&run_dir.join("a1"), "running", "a1", "r1");
    write_brief(&run_dir.join("a2"), "done", "a2", "r2");
    regenerate_index(&run_dir).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(run_dir.join("index.md"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // delete a2's dir, regenerate: its row must be gone
    std::fs::remove_dir_all(run_dir.join("a2")).unwrap();
    regenerate_index(&run_dir).unwrap();
    let index = std::fs::read_to_string(run_dir.join("index.md")).unwrap();
    assert!(index.contains("a1"));
    assert!(!index.contains("a2"));
}

#[test]
fn legacy_brief_without_front_matter_is_skipped_not_crashed() {
    let tmp = tempfile::tempdir().unwrap();
    let run_dir = tmp.path().join("run1");
    let legacy_dir = run_dir.join("a1");
    std::fs::create_dir_all(&legacy_dir).unwrap();
    std::fs::write(legacy_dir.join("brief.md"), "# Brief\n\nno front matter\n").unwrap();
    // must not panic
    regenerate_index(&run_dir).unwrap();
    let index = std::fs::read_to_string(run_dir.join("index.md")).unwrap();
    assert!(!index.contains("no front matter"));
}

#[test]
fn write_and_check_run_pid_liveness() {
    let tmp = tempfile::tempdir().unwrap();
    write_run_pid(tmp.path()).unwrap();
    assert!(run_is_live(tmp.path()));
}

#[test]
fn run_is_live_false_for_missing_or_garbled() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(!run_is_live(tmp.path()));
    std::fs::write(tmp.path().join("run.pid"), "not-a-pid").unwrap();
    assert!(!run_is_live(tmp.path()));
}

#[test]
fn mark_interrupted_rewrites_non_terminal_only() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let run_a = root.join("run-a");
    write_brief(&run_a.join("a1"), "queued", "a1", "r");
    write_brief(&run_a.join("a2"), "running", "a2", "r");
    write_brief(&run_a.join("a3"), "waiting_permission", "a3", "r");
    write_brief(&run_a.join("a4"), "done", "a4", "r");

    let current_run = "run-current";
    std::fs::create_dir_all(root.join(current_run)).unwrap();
    write_brief(&root.join(current_run).join("a1"), "running", "a1", "r");

    let count = mark_interrupted(root, current_run).unwrap();
    assert_eq!(count, 3);

    for id in ["a1", "a2", "a3"] {
        let c = std::fs::read_to_string(run_a.join(id).join("brief.md")).unwrap();
        assert_eq!(
            front_matter_get(&c, "state"),
            Some("interrupted".to_string())
        );
    }
    let done = std::fs::read_to_string(run_a.join("a4").join("brief.md")).unwrap();
    assert_eq!(front_matter_get(&done, "state"), Some("done".to_string()));

    // current run untouched
    let cur = std::fs::read_to_string(root.join(current_run).join("a1").join("brief.md")).unwrap();
    assert_eq!(front_matter_get(&cur, "state"), Some("running".to_string()));

    // index of run-a regenerated
    assert!(run_a.join("index.md").exists());
}

#[test]
fn mark_interrupted_skips_live_run() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let run_b = root.join("run-b");
    write_brief(&run_b.join("a1"), "running", "a1", "r");
    write_run_pid(&run_b).unwrap();

    let count = mark_interrupted(root, "run-current").unwrap();
    assert_eq!(count, 0);
    let c = std::fs::read_to_string(run_b.join("a1").join("brief.md")).unwrap();
    assert_eq!(front_matter_get(&c, "state"), Some("running".to_string()));
}

#[test]
fn mark_interrupted_missing_root_is_ok_zero() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("does-not-exist");
    assert_eq!(mark_interrupted(&missing, "run").unwrap(), 0);
}

#[test]
fn mark_interrupted_skips_legacy_briefs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let run_a = root.join("run-a");
    let legacy = run_a.join("a1");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("brief.md"), "no front matter here\n").unwrap();
    // must not panic/crash
    let count = mark_interrupted(root, "run-current").unwrap();
    assert_eq!(count, 0);
}

#[test]
fn gitignore_noop_outside_git_repo() {
    let tmp = tempfile::tempdir().unwrap();
    let result = ensure_gitignore(tmp.path()).unwrap();
    assert!(!result);
    assert!(!tmp.path().join(".gitignore").exists());
}

#[test]
fn gitignore_appends_once_then_noop() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
    // existing file with no trailing newline
    std::fs::write(tmp.path().join(".gitignore"), "node_modules").unwrap();

    let first = ensure_gitignore(tmp.path()).unwrap();
    assert!(first);
    let content = std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
    assert!(
        content.contains("node_modules\n.nanopi/agents/\n"),
        "{content}"
    );

    let second = ensure_gitignore(tmp.path()).unwrap();
    assert!(!second);
    let content2 = std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
    assert_eq!(content, content2);
}

#[test]
fn gitignore_existing_covering_lines_count_as_present() {
    for existing in [
        "/.nanopi/agents/",
        ".nanopi/agents",
        ".nanopi/",
        "/.nanopi/",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
        std::fs::write(tmp.path().join(".gitignore"), format!("{existing}\n")).unwrap();
        let result = ensure_gitignore(tmp.path()).unwrap();
        assert!(!result, "existing form {existing} should count as covered");
    }
}

#[test]
fn gitignore_subdir_appends_relative_entry_to_repo_root() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
    let sub = tmp.path().join("sub");
    std::fs::create_dir_all(&sub).unwrap();

    let result = ensure_gitignore(&sub).unwrap();
    assert!(result);
    assert!(!sub.join(".gitignore").exists());
    let content = std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
    assert!(content.contains("sub/.nanopi/agents/"), "{content}");
}

#[test]
fn gitignore_git_as_file_counts_as_repo_root() {
    let tmp = tempfile::tempdir().unwrap();
    // worktree/submodule: .git is a file, not a dir
    std::fs::write(tmp.path().join(".git"), "gitdir: /elsewhere\n").unwrap();
    let result = ensure_gitignore(tmp.path()).unwrap();
    assert!(result);
    assert!(tmp.path().join(".gitignore").exists());
}

fn run_id_days_ago(days: i64, tail: &str) -> String {
    let ts = (chrono::Local::now() - chrono::Duration::days(days)).format("%Y%m%d-%H%M%S");
    format!("{ts}-{tail}")
}

fn make_run(root: &Path, run_id: &str) -> PathBuf {
    let dir = root.join(run_id);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn clean_runs_older_than_days_keeps_current_and_recent() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let old5 = run_id_days_ago(5, "aaaaaaaa");
    let old3 = run_id_days_ago(3, "bbbbbbbb");
    let recent1 = run_id_days_ago(1, "cccccccc");
    let current = run_id_days_ago(0, "dddddddd");
    make_run(root, &old5);
    make_run(root, &old3);
    make_run(root, &recent1);
    make_run(root, &current);

    let report = clean_runs(root, &current, CleanMode::OlderThanDays(2)).unwrap();
    assert_eq!(report.removed_runs, 2);
    assert!(!root.join(&old5).exists());
    assert!(!root.join(&old3).exists());
    assert!(root.join(&recent1).exists());
    assert!(root.join(&current).exists());
}

#[test]
fn clean_runs_all_but_current_removes_all_others() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let old5 = run_id_days_ago(5, "aaaaaaaa");
    let old3 = run_id_days_ago(3, "bbbbbbbb");
    let recent1 = run_id_days_ago(1, "cccccccc");
    let current = run_id_days_ago(0, "dddddddd");
    make_run(root, &old5);
    make_run(root, &old3);
    make_run(root, &recent1);
    make_run(root, &current);

    let report = clean_runs(root, &current, CleanMode::AllButCurrent).unwrap();
    assert_eq!(report.removed_runs, 3);
    assert!(root.join(&current).exists());
    assert!(!root.join(&old5).exists());
    assert!(!root.join(&old3).exists());
    assert!(!root.join(&recent1).exists());
}

#[test]
fn clean_runs_keep_recent_keeps_newest_non_current() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let old5 = run_id_days_ago(5, "aaaaaaaa");
    let old3 = run_id_days_ago(3, "bbbbbbbb");
    let recent1 = run_id_days_ago(1, "cccccccc");
    let current = run_id_days_ago(0, "dddddddd");
    make_run(root, &old5);
    make_run(root, &old3);
    make_run(root, &recent1);
    make_run(root, &current);

    let report = clean_runs(root, &current, CleanMode::KeepRecent(1)).unwrap();
    assert_eq!(report.removed_runs, 2);
    assert!(root.join(&current).exists());
    assert!(
        root.join(&recent1).exists(),
        "newest non-current run must be kept"
    );
    assert!(!root.join(&old5).exists());
    assert!(!root.join(&old3).exists());
}

#[test]
fn clean_runs_skips_live_pid_and_non_terminal_brief() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let current = run_id_days_ago(0, "dddddddd");
    make_run(root, &current);

    let live_run_id = run_id_days_ago(5, "11111111");
    let live_dir = make_run(root, &live_run_id);
    write_run_pid(&live_dir).unwrap();

    let running_run_id = run_id_days_ago(5, "22222222");
    let running_dir = make_run(root, &running_run_id);
    write_brief(&running_dir.join("a1"), "running", "a1", "r");

    let report = clean_runs(root, &current, CleanMode::AllButCurrent).unwrap();
    assert_eq!(report.removed_runs, 0);
    assert!(root.join(&live_run_id).exists());
    assert!(root.join(&running_run_id).exists());
    assert!(report.skipped_live.contains(&live_run_id));
    assert!(report.skipped_live.contains(&running_run_id));
}

#[test]
fn clean_runs_reports_removed_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let current = run_id_days_ago(0, "dddddddd");
    make_run(root, &current);
    let old = run_id_days_ago(5, "aaaaaaaa");
    let old_dir = make_run(root, &old);
    std::fs::write(old_dir.join("f.txt"), vec![0u8; 100]).unwrap();

    let report = clean_runs(root, &current, CleanMode::AllButCurrent).unwrap();
    assert_eq!(report.removed_runs, 1);
    assert_eq!(report.removed_bytes, 100);
}

#[test]
fn clean_runs_ignores_non_run_id_shaped_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let current = run_id_days_ago(0, "dddddddd");
    make_run(root, &current);
    std::fs::create_dir_all(root.join("not-a-run")).unwrap();

    let report = clean_runs(root, &current, CleanMode::AllButCurrent).unwrap();
    assert_eq!(report.removed_runs, 0);
    assert!(root.join("not-a-run").exists());
}

#[test]
fn clean_runs_missing_root_is_empty_report() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("does-not-exist");
    let report = clean_runs(&missing, "current", CleanMode::AllButCurrent).unwrap();
    assert_eq!(report, CleanReport::default());
}

/// Deleting a run must delete the run's per-worker cargo build dirs
/// (`nanopi-target-<run>-*` under the temp dir), including one for an
/// agent id whose characters were cleaned (`/` → `_`), and must leave
/// other runs' build dirs, a user-set dir, and the current run's dirs
/// alone.
#[test]
fn clean_runs_removes_removed_runs_cargo_target_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let current = run_id_days_ago(0, "dddddddd");
    make_run(root, &current);
    let old = run_id_days_ago(5, "aaaaaaaa");
    make_run(root, &old);
    let kept = run_id_days_ago(1, "cccccccc");
    make_run(root, &kept);

    let target_tmp = tempfile::tempdir().unwrap();
    let temp = target_tmp.path();
    let target = |run: &str, id: &str| {
        temp.join(format!(
            "{}{}",
            crate::tool::agent::worker_target_dir_prefix(run),
            id
        ))
    };
    let mk = |p: &Path| {
        std::fs::create_dir_all(p).unwrap();
        std::fs::write(p.join("mark"), b"x").unwrap();
    };
    // Removed run: plain id and a cleaned id (the `a/b` shape).
    mk(&target(&old, "a1"));
    mk(&target(&old, "a_2"));
    // Kept run and current run: must survive.
    mk(&target(&kept, "a1"));
    mk(&target(&current, "a1"));
    // Not ours: a user-set CARGO_TARGET_DIR and a non-matching name.
    let user_dir = temp.join("nanopi-target-mine");
    mk(&user_dir);
    let other = temp.join("cargo-nanopi-keepers");
    mk(&other);

    let report = clean_runs_in(root, &current, CleanMode::OlderThanDays(2), temp).unwrap();
    assert_eq!(report.removed_runs, 1);
    assert!(!root.join(&old).exists());
    assert!(root.join(&kept).exists());

    assert!(
        !target(&old, "a1").exists(),
        "removed run's plain target dir must go"
    );
    assert!(
        !target(&old, "a_2").exists(),
        "removed run's cleaned target dir must go"
    );
    assert!(target(&kept, "a1").is_dir());
    assert!(target(&current, "a1").is_dir());
    assert!(
        user_dir.is_dir(),
        "a dir outside the naming rule must never be deleted"
    );
    assert!(other.is_dir());
    // Everything lived under the injected temp root, which the TempDir
    // drop cleans up: the shared temp dir is never touched.
}

/// A `nanopi-target-<run>-*` symlink in the temp dir is never followed:
/// the link is left in place and its target is untouched (T-02-14).
#[cfg(unix)]
#[test]
fn clean_runs_never_follows_target_dir_symlinks() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let current = run_id_days_ago(0, "dddddddd");
    make_run(root, &current);
    let old = run_id_days_ago(5, "aaaaaaaa");
    make_run(root, &old);

    let victim = tempfile::tempdir().unwrap();
    let target_tmp = tempfile::tempdir().unwrap();
    let temp = target_tmp.path();
    let link = temp.join(format!(
        "{}{}",
        crate::tool::agent::worker_target_dir_prefix(&old),
        "a1"
    ));
    #[cfg(unix)]
    std::os::unix::fs::symlink(victim.path(), &link).unwrap();

    let report = clean_runs_in(root, &current, CleanMode::OlderThanDays(2), temp).unwrap();
    assert_eq!(report.removed_runs, 1);
    // The link itself must still be there (never followed, never unlinked).
    assert!(
        link.symlink_metadata().is_ok(),
        "symlink must be left in place"
    );
    assert!(victim.path().exists(), "symlink target must survive");
}

/// A protected (live `run.pid`) run is never removed, and its cargo
/// target dirs must survive with it.
#[test]
fn clean_runs_keeps_live_runs_cargo_target_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let current = run_id_days_ago(0, "dddddddd");
    make_run(root, &current);
    let live = run_id_days_ago(5, "11111111");
    let live_dir = make_run(root, &live);
    write_run_pid(&live_dir).unwrap();

    let target_tmp = tempfile::tempdir().unwrap();
    let temp = target_tmp.path();
    let target = temp.join(format!(
        "{}{}",
        crate::tool::agent::worker_target_dir_prefix(&live),
        "a1"
    ));
    std::fs::create_dir_all(&target).unwrap();

    let report = clean_runs_in(root, &current, CleanMode::OlderThanDays(2), temp).unwrap();
    assert_eq!(report.removed_runs, 0);
    assert!(root.join(&live).exists());
    assert!(
        target.is_dir(),
        "a live run's target dir must not be deleted"
    );
}

#[test]
fn auto_prune_zero_removes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let current = run_id_days_ago(0, "dddddddd");
    make_run(root, &current);
    let old = run_id_days_ago(10, "aaaaaaaa");
    make_run(root, &old);

    let report = auto_prune(root, &current, 0).unwrap();
    assert_eq!(report, CleanReport::default());
    assert!(root.join(&old).exists());
}

#[test]
fn auto_prune_delegates_to_older_than_days() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let current = run_id_days_ago(0, "dddddddd");
    make_run(root, &current);
    let old = run_id_days_ago(10, "aaaaaaaa");
    make_run(root, &old);

    let report = auto_prune(root, &current, 2).unwrap();
    assert_eq!(report.removed_runs, 0);
    assert_eq!(report.slimmed_runs, 1);
    assert!(root.join(&old).join(SLIM_MARKER).exists());
}

/// An expired run with every kind of archive file in it.
fn make_full_run(root: &Path, run_id: &str) -> PathBuf {
    let run = make_run(root, run_id);
    std::fs::write(run.join("index.md"), "# Run\n").unwrap();
    std::fs::write(run.join(".watchdog-tool_overrun-x-first0"), "").unwrap();
    let agent = run.join("a1");
    write_brief(&agent, "done", "a1", "worker");
    for f in [
        "transcript.jsonl",
        "timeline.jsonl",
        "report.md",
        "plan.json",
        "events.jsonl",
        "timeline.live",
        "cache-live.json",
        "tools.json",
        ".timeline.lock",
    ] {
        std::fs::write(agent.join(f), vec![b'x'; 100]).unwrap();
    }
    std::fs::create_dir_all(agent.join("steps")).unwrap();
    std::fs::write(agent.join("steps").join("1.md"), "s").unwrap();
    std::fs::create_dir_all(agent.join("scratch")).unwrap();
    std::fs::write(agent.join("scratch").join("big.bin"), vec![0u8; 1000]).unwrap();
    run
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

#[test]
fn auto_prune_slims_expired_runs_keeping_core_files() {
    let tmp = tempfile::tempdir().unwrap();
    let temp_root = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let current = run_id_days_ago(0, "dddddddd");
    make_run(root, &current);
    let old = run_id_days_ago(10, "aaaaaaaa");
    let run = make_full_run(root, &old);
    let recent = run_id_days_ago(1, "cccccccc");
    let recent_run = make_full_run(root, &recent);
    let before = names(&recent_run.join("a1"));

    let report = auto_prune_in(root, &current, 2, temp_root.path()).unwrap();
    assert_eq!(report.slimmed_runs, 1);
    assert_eq!(report.removed_runs, 0);
    assert!(report.removed_bytes >= 1000 + 5 * 100);
    assert_eq!(names(&run), vec![".slim", "a1", "index.md"]);
    assert_eq!(
        names(&run.join("a1")),
        vec![
            "brief.md",
            "plan.json",
            "report.md",
            "steps",
            "timeline.jsonl",
            "transcript.jsonl"
        ]
    );
    assert!(run.join("a1").join("steps").join("1.md").exists());
    // Not expired: untouched.
    assert_eq!(names(&recent_run.join("a1")), before);
    assert!(!recent_run.join(SLIM_MARKER).exists());

    // A slimmed run is not processed or counted again.
    let again = auto_prune_in(root, &current, 2, temp_root.path()).unwrap();
    assert_eq!(again, CleanReport::default());
    assert!(run.join("a1").join("transcript.jsonl").exists());
}

#[test]
fn explicit_clean_still_removes_slimmed_and_full_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let temp_root = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let current = run_id_days_ago(0, "dddddddd");
    make_run(root, &current);
    let old = run_id_days_ago(10, "aaaaaaaa");
    let old_run = make_full_run(root, &old);
    let other = run_id_days_ago(9, "bbbbbbbb");
    let other_run = make_full_run(root, &other);
    auto_prune_in(root, &current, 2, temp_root.path()).unwrap();
    assert!(old_run.join(SLIM_MARKER).exists());

    let report = clean_runs_in(
        root,
        &current,
        CleanMode::OlderThanDays(2),
        temp_root.path(),
    )
    .unwrap();
    assert_eq!(report.removed_runs, 2);
    assert_eq!(report.slimmed_runs, 0);
    assert!(!old_run.exists());
    assert!(!other_run.exists());
    assert!(root.join(&current).exists());
}

#[test]
fn auto_prune_never_slims_live_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let temp_root = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let current = run_id_days_ago(0, "dddddddd");
    let old = run_id_days_ago(10, "aaaaaaaa");
    let run = make_full_run(root, &old);
    write_brief(&run.join("a1"), "running", "a1", "worker");

    let report = auto_prune_in(root, &current, 2, temp_root.path()).unwrap();
    assert_eq!(report.slimmed_runs, 0);
    assert_eq!(report.skipped_live, vec![old.clone()]);
    assert!(run.join("a1").join("events.jsonl").exists());
    assert!(!run.join(SLIM_MARKER).exists());
}

#[test]
fn format_bytes_renders_expected_units() {
    assert_eq!(format_bytes(0), "0 B");
    assert_eq!(format_bytes(512), "512 B");
    assert_eq!(format_bytes(1536), "1.5 KiB");
    assert_eq!(format_bytes(1024 * 1024 * 3), "3.0 MiB");
    assert_eq!(format_bytes(1024u64 * 1024 * 1024 * 2), "2.0 GiB");
}
