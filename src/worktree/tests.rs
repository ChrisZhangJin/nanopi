use super::*;
use std::fs;

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// tempdir, `git init`, local user.name/email, one commit.
fn init_fixture_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-q"]);
    run(&["config", "user.name", "nanopi-test"]);
    run(&["config", "user.email", "nanopi-test@example.com"]);
    fs::write(dir.path().join("README.md"), "init\n").expect("write README");
    run(&["add", "-A"]);
    run(&["commit", "-q", "-m", "init"]);
    dir
}

/// M5: several agents finishing at once must not race on the main
/// tree's index/HEAD. Every branch lands and the tree ends clean.
#[test]
fn concurrent_finishes_are_serialized() {
    if !git_available() {
        eprintln!("skip: git not available");
        return;
    }
    let repo = init_fixture_repo();
    let n = 6;
    let wts: Vec<Worktree> = (0..n)
        .map(|i| {
            let wt = create(repo.path(), "race", &format!("a{i}")).expect("create");
            fs::write(wt.path.join(format!("f{i}.txt")), format!("{i}\n")).expect("write");
            wt
        })
        .collect();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(n));
    let handles: Vec<_> = wts
        .into_iter()
        .enumerate()
        .map(|(i, wt)| {
            let b = barrier.clone();
            std::thread::spawn(move || {
                b.wait();
                finish(&wt, &format!("a{i}"))
            })
        })
        .collect();
    for h in handles {
        let out = h.join().expect("thread");
        assert!(matches!(out, WorktreeOutcome::Merged { .. }), "{out:?}");
    }
    for i in 0..n {
        assert!(
            repo.path().join(format!("f{i}.txt")).exists(),
            "f{i} missing"
        );
    }
    let status = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .args(["status", "--porcelain", "--untracked-files=no"])
        .output()
        .expect("status");
    assert!(
        status.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );
}

#[test]
fn detect_returns_root_inside_repo() {
    if !git_available() {
        eprintln!("skip: git not available");
        return;
    }
    let repo = init_fixture_repo();
    let root = detect(repo.path()).expect("should detect repo");
    // Resolve symlinks (macOS /tmp -> /private/tmp) before comparing.
    let expected = fs::canonicalize(repo.path()).expect("canonicalize");
    let actual = fs::canonicalize(&root).expect("canonicalize");
    assert_eq!(actual, expected);
}

#[test]
fn detect_returns_none_outside_repo() {
    if !git_available() {
        eprintln!("skip: git not available");
        return;
    }
    let non_repo = tempfile::tempdir().expect("tempdir");
    assert_eq!(detect(non_repo.path()), None);
}

#[test]
fn create_makes_path_and_branch() {
    if !git_available() {
        eprintln!("skip: git not available");
        return;
    }
    let repo = init_fixture_repo();
    let wt = create(repo.path(), "r1", "a1").expect("create worktree");
    assert_eq!(
        wt.path,
        repo.path().join(".nanopi").join("worktrees").join("r1-a1")
    );
    assert_eq!(wt.branch, "nanopi/r1/a1");
    assert!(wt.path.exists());

    let branch_list = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .arg("branch")
        .arg("--list")
        .arg("nanopi/r1/a1")
        .output()
        .expect("git branch --list");
    assert!(!String::from_utf8_lossy(&branch_list.stdout)
        .trim()
        .is_empty());
}

#[test]
fn create_rejects_bad_run_or_id() {
    if !git_available() {
        eprintln!("skip: git not available");
        return;
    }
    let repo = init_fixture_repo();
    assert!(create(repo.path(), "r/1", "a1").is_err());
    assert!(create(repo.path(), "r1", "..").is_err());
    assert!(create(repo.path(), "r1", "a 1").is_err());
}

#[test]
fn unchanged_worktree_removed_with_branch() {
    if !git_available() {
        eprintln!("skip: git not available");
        return;
    }
    let repo = init_fixture_repo();
    let wt = create(repo.path(), "r2", "a1").expect("create worktree");
    let outcome = finish(&wt, "a1");
    assert_eq!(outcome, WorktreeOutcome::Removed);
    assert!(!wt.path.exists());
    let branch_list = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .arg("branch")
        .arg("--list")
        .arg(&wt.branch)
        .output()
        .expect("git branch --list");
    assert!(String::from_utf8_lossy(&branch_list.stdout)
        .trim()
        .is_empty());
}

#[test]
fn committed_then_reverted_counts_as_changed() {
    if !git_available() {
        eprintln!("skip: git not available");
        return;
    }
    let repo = init_fixture_repo();
    let wt = create(repo.path(), "r3", "a1").expect("create worktree");

    // Add a file and commit it.
    fs::write(wt.path.join("new.txt"), "temp\n").expect("write file");
    let run = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(&wt.path)
            .args(args)
            .output()
            .expect("spawn git")
    };
    run(&["add", "-A"]);
    let out = run(&["commit", "-q", "-m", "add"]);
    assert!(out.status.success());

    // Revert the tree to net-empty while keeping the commit.
    fs::remove_file(wt.path.join("new.txt")).expect("remove file");
    run(&["add", "-A"]);
    let out = run(&["commit", "-q", "-m", "revert"]);
    assert!(out.status.success());

    // Net-empty tree, but 1+ commits ahead of base => treated as
    // changed (Addendum 3): finish merges rather than removing.
    let outcome = finish(&wt, "a1");
    match outcome {
        WorktreeOutcome::Merged { .. } => {}
        other => panic!("expected Merged, got {other:?}"),
    }
}

#[test]
fn merge_no_conflict() {
    if !git_available() {
        eprintln!("skip: git not available");
        return;
    }
    let repo = init_fixture_repo();
    let wt = create(repo.path(), "r4", "a1").expect("create worktree");

    fs::write(wt.path.join("feature.txt"), "feature\n").expect("write file");

    let outcome = finish(&wt, "a1");
    assert_eq!(
        outcome,
        WorktreeOutcome::Merged {
            branch: wt.branch.clone()
        }
    );
    assert!(repo.path().join("feature.txt").exists());
    assert!(!wt.path.exists());
    let branch_list = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .arg("branch")
        .arg("--list")
        .arg(&wt.branch)
        .output()
        .expect("git branch --list");
    assert!(String::from_utf8_lossy(&branch_list.stdout)
        .trim()
        .is_empty());
}

#[test]
fn merge_conflict_keeps_both() {
    if !git_available() {
        eprintln!("skip: git not available");
        return;
    }
    let repo = init_fixture_repo();
    let wt = create(repo.path(), "r5", "a1").expect("create worktree");

    // Edit the same line in the worktree.
    fs::write(wt.path.join("README.md"), "worktree change\n").expect("write file");

    // Edit + commit the same line in main tree.
    fs::write(repo.path().join("README.md"), "main change\n").expect("write file");
    let run = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(args)
            .output()
            .expect("spawn git")
    };
    run(&["add", "-A"]);
    let out = run(&["commit", "-q", "-m", "main edit"]);
    assert!(out.status.success());

    let outcome = finish(&wt, "a1");
    match &outcome {
        WorktreeOutcome::Conflict { branch, path, .. } => {
            assert_eq!(branch, &wt.branch);
            assert_eq!(path, &wt.path);
        }
        other => panic!("expected Conflict, got {other:?}"),
    }
    // No merge in progress in main tree.
    let status = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .arg("status")
        .output()
        .expect("git status");
    let status_text = String::from_utf8_lossy(&status.stdout);
    assert!(!status_text.contains("You have unmerged paths"));
    // Worktree and branch still exist.
    assert!(wt.path.exists());
    let branch_list = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .arg("branch")
        .arg("--list")
        .arg(&wt.branch)
        .output()
        .expect("git branch --list");
    assert!(!String::from_utf8_lossy(&branch_list.stdout)
        .trim()
        .is_empty());

    let report = wt.report_line(&outcome);
    assert!(report.contains(&wt.branch));
    assert!(report.contains(&wt.path.display().to_string()));
}

fn git_ok(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn branch_exists(repo: &Path, branch: &str) -> bool {
    let o = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["branch", "--list", branch])
        .output()
        .expect("git");
    !String::from_utf8_lossy(&o.stdout).trim().is_empty()
}

/// M5: the user's uncommitted edits block the merge as `Pending`, not
/// `Conflict`; their edit is untouched and the branch is kept. Once
/// the tree is clean, `retry` lands it.
#[test]
fn dirty_main_tree_is_pending_then_merges_on_retry() {
    if !git_available() {
        eprintln!("skip: git not available");
        return;
    }
    let repo = init_fixture_repo();
    let wt = create(repo.path(), "r6", "a1").expect("create worktree");
    fs::write(wt.path.join("README.md"), "worktree change\n").expect("write file");
    // Even an unrelated tracked edit keeps the user's WIP out of merges.
    fs::write(repo.path().join("notes.txt"), "x\n").expect("write");
    git_ok(repo.path(), &["add", "notes.txt"]);
    git_ok(repo.path(), &["commit", "-q", "-m", "notes"]);
    fs::write(repo.path().join("notes.txt"), "user is editing\n").expect("write");

    let outcome = finish(&wt, "a1");
    match &outcome {
        WorktreeOutcome::Pending { branch, detail, .. } => {
            assert_eq!(branch, &wt.branch);
            assert!(detail.contains("notes.txt"), "{detail}");
        }
        other => panic!("expected Pending (dirty main tree), got {other:?}"),
    }
    assert_eq!(outcome.key(), "pending");
    assert!(wt.report_line(&outcome).contains("PENDING"));
    assert!(wt.path.exists());
    assert!(branch_exists(repo.path(), &wt.branch));
    assert_eq!(
        fs::read_to_string(repo.path().join("notes.txt")).unwrap(),
        "user is editing\n"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("README.md")).unwrap(),
        "init\n"
    );

    // Still dirty: retry stays pending.
    assert!(matches!(
        retry(&wt, "a1", &MergeOptions::default()),
        WorktreeOutcome::Pending { .. }
    ));
    // User commits their work; the retry now merges.
    git_ok(repo.path(), &["commit", "-qam", "user work"]);
    let out = retry(&wt, "a1", &MergeOptions::default());
    assert_eq!(
        out,
        WorktreeOutcome::Merged {
            branch: wt.branch.clone()
        }
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("README.md")).unwrap(),
        "worktree change\n"
    );
    assert!(!wt.path.exists());
    assert!(!branch_exists(repo.path(), &wt.branch));
}

/// Untracked files the merge would overwrite: git refuses, mapped to
/// `Pending` (the user's file is not lost and no merge state remains).
#[test]
fn untracked_file_in_the_way_is_pending() {
    if !git_available() {
        eprintln!("skip: git not available");
        return;
    }
    let repo = init_fixture_repo();
    let wt = create(repo.path(), "r7", "a1").expect("create worktree");
    fs::write(wt.path.join("new.txt"), "agent\n").expect("write");
    fs::write(repo.path().join("new.txt"), "user\n").expect("write");
    let outcome = finish(&wt, "a1");
    assert!(
        matches!(outcome, WorktreeOutcome::Pending { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("new.txt")).unwrap(),
        "user\n"
    );
    assert!(!repo.path().join(".git/MERGE_HEAD").exists());
}

#[test]
fn pending_waiter_merges_once_clean_and_stops_when_told() {
    if !git_available() {
        eprintln!("skip: git not available");
        return;
    }
    let repo = init_fixture_repo();
    let wt = create(repo.path(), "r8", "a1").expect("create worktree");
    fs::write(wt.path.join("f.txt"), "agent\n").expect("write");
    fs::write(repo.path().join("README.md"), "dirty\n").expect("write");
    assert!(matches!(finish(&wt, "a1"), WorktreeOutcome::Pending { .. }));

    // Told to stop (e.g. `/agents merge` already handled it).
    let stopped = wait_pending(
        &wt,
        "a1",
        &MergeOptions::default(),
        Instant::now() + Duration::from_secs(5),
        Duration::from_millis(10),
        || false,
    );
    assert_eq!(stopped, None);
    // Window closes while still dirty: Pending.
    let expired = wait_pending(
        &wt,
        "a1",
        &MergeOptions::default(),
        Instant::now() + Duration::from_millis(50),
        Duration::from_millis(10),
        || true,
    );
    assert!(
        matches!(expired, Some(WorktreeOutcome::Pending { .. })),
        "{expired:?}"
    );
    // Tree becomes clean during the window: merged.
    let root = repo.path().to_path_buf();
    let cleaner = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        // The waiter runs `git status`/`merge` on the main tree under the
        // repo's merge lock; take it too, or both race on `.git/index.lock`.
        with_merge_lock(&root, || git_ok(&root, &["checkout", "--", "README.md"]));
    });
    let merged = wait_pending(
        &wt,
        "a1",
        &MergeOptions::default(),
        Instant::now() + Duration::from_secs(10),
        Duration::from_millis(20),
        || true,
    );
    cleaner.join().unwrap();
    assert_eq!(
        merged,
        Some(WorktreeOutcome::Merged {
            branch: wt.branch.clone()
        })
    );
    assert!(repo.path().join("f.txt").exists());
}

/// M5: a failing `[verify]` command keeps the change out of the main
/// tree; a passing one lets it merge. Verify runs inside the worktree.
#[test]
fn verify_failure_blocks_merge_and_success_allows_it() {
    if !git_available() {
        eprintln!("skip: git not available");
        return;
    }
    let repo = init_fixture_repo();
    let wt = create(repo.path(), "r9", "a1").expect("create worktree");
    fs::write(wt.path.join("bad.txt"), "broken\n").expect("write");
    let opts = MergeOptions {
        verify: Some("test ! -f bad.txt || { echo 'bad.txt present' >&2; exit 3; }".into()),
        verify_timeout: None,
    };
    let out = finish_with(&wt, "a1", &opts);
    match &out {
        WorktreeOutcome::VerifyFailed { branch, detail, .. } => {
            assert_eq!(branch, &wt.branch);
            assert!(detail.contains("bad.txt present"), "{detail}");
        }
        other => panic!("expected VerifyFailed, got {other:?}"),
    }
    assert_eq!(out.key(), "verify_failed");
    assert!(!repo.path().join("bad.txt").exists());
    assert!(wt.path.exists() && branch_exists(repo.path(), &wt.branch));

    // Fix it in the worktree; retry verifies again and merges.
    fs::remove_file(wt.path.join("bad.txt")).unwrap();
    fs::write(wt.path.join("good.txt"), "ok\n").unwrap();
    let out = retry(&wt, "a1", &opts);
    assert_eq!(
        out,
        WorktreeOutcome::Merged {
            branch: wt.branch.clone()
        }
    );
    assert!(repo.path().join("good.txt").exists() && !repo.path().join("bad.txt").exists());
}

#[test]
fn verify_times_out_and_strips_agent_env() {
    let dir = tempfile::tempdir().unwrap();
    let slow = run_verify("sleep 5", dir.path(), Duration::from_millis(200));
    assert!(!slow.ok && slow.detail.contains("timed out"), "{slow:?}");
    // Nested `cargo test` must not think it is a worker.
    let env = run_verify(
        "test -z \"$NANOPI_AGENT_ID$NANOPI_PARENT_PID$OPENAI_API_KEY\"",
        dir.path(),
        Duration::from_secs(5),
    );
    assert!(env.ok, "{env:?}");
}

#[test]
fn front_matter_round_trip_only_accepts_nanopi_worktrees() {
    let wt = from_front_matter("/repo/.nanopi/worktrees/run-a3", "nanopi/run/a3").unwrap();
    assert_eq!(wt.repo_root, PathBuf::from("/repo"));
    assert!(from_front_matter("/repo/elsewhere/run-a3", "nanopi/run/a3").is_err());
    assert!(from_front_matter("/repo/.nanopi/worktrees/run-a3", "main").is_err());
    assert!(from_front_matter("/repo/.nanopi/worktrees/run-a3", "nanopi/../x").is_err());
}
