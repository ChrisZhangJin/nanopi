use super::*;

/// A single-line context matches with or without its trailing newline,
/// but a multi-line oldText is exact bytes only.
#[test]
fn locate_hunks_match_exact_context() {
    let original = "fn a() {\n    body();\n}\n";
    let hunks = locate_hunks(
        "f.rs",
        original,
        &[("body".to_string(), "other".to_string())],
    )
    .unwrap();
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].at, original.find("body").unwrap());
    assert_eq!(hunks[0].old, "body");
}

/// 0 matches → error naming file and hunk.
#[test]
fn zero_matches_are_an_error_naming_file_and_hunk() {
    let err = locate_hunks(
        "src/app.rs",
        "hello\n",
        &[("gone".to_string(), "x".to_string())],
    )
    .unwrap_err();
    assert!(err.contains("src/app.rs"), "{err}");
    assert!(err.contains("hunk 0"), "{err}");
    assert!(err.contains("not found"), "{err}");
}

/// >1 match → error with the match count.
#[test]
fn multiple_matches_are_an_error_with_the_count() {
    let err = locate_hunks(
        "f.txt",
        "same\nsame\n",
        &[("same".to_string(), "x".to_string())],
    )
    .unwrap_err();
    assert!(err.contains("ambiguous"), "{err}");
    assert!(err.contains("2 locations"), "{err}");
}

/// Overlapping hunks are refused.
#[test]
fn overlapping_hunks_are_refused() {
    let err = locate_hunks(
        "f.txt",
        "abcdefgh",
        &[
            ("abcd".to_string(), "X".to_string()),
            ("cdef".to_string(), "Y".to_string()),
        ],
    )
    .unwrap_err();
    assert!(err.contains("overlaps"), "{err}");
}

/// Adjacent (non-overlapping) hunks are fine and apply in order.
#[test]
fn adjacent_hunks_apply_in_order() {
    let planned = plan_files(
        &[(
            "f.txt".to_string(),
            PatchOp::Update {
                hunks: vec![
                    ("aaa".to_string(), "XXX".to_string()),
                    ("bbb".to_string(), "YYY".to_string()),
                ],
            },
        )],
        &BTreeMap::from([("f.txt".to_string(), "aaa bbb".to_string())]),
    )
    .unwrap();
    assert_eq!(planned.len(), 1);
    match &planned[0].op {
        PlannedOp::Update { content, hunks, .. } => {
            assert_eq!(content, "XXX YYY");
            assert_eq!(hunks.len(), 2);
        }
        other => panic!("expected update, got {other:?}"),
    }
}

/// Hunks whose replacement changes later offsets apply correctly.
#[test]
fn hunk_offsets_shift_when_earlier_hunks_change_length() {
    let planned = plan_files(
        &[(
            "f.txt".to_string(),
            PatchOp::Update {
                hunks: vec![
                    ("a".to_string(), "AAAA".to_string()),
                    ("c".to_string(), "Z".to_string()),
                ],
            },
        )],
        &BTreeMap::from([("f.txt".to_string(), "abcd".to_string())]),
    )
    .unwrap();
    match &planned[0].op {
        PlannedOp::Update { content, .. } => assert_eq!(content, "AAAAbZd"),
        other => panic!("expected update, got {other:?}"),
    }
}

fn plan_content(original: &str, hunks: &[(&str, &str)]) -> String {
    let planned = plan_files(
        &[(
            "f.txt".to_string(),
            PatchOp::Update {
                hunks: hunks
                    .iter()
                    .map(|(o, n)| (o.to_string(), n.to_string()))
                    .collect(),
            },
        )],
        &BTreeMap::from([("f.txt".to_string(), original.to_string())]),
    )
    .unwrap();
    match &planned[0].op {
        PlannedOp::Update {
            content,
            hunks: located,
            ..
        } => {
            assert_eq!(located.len(), hunks.len());
            // `hunks` stays in original-file coordinates (preview counts).
            for h in located {
                assert_eq!(&original[h.at..h.at + h.old.len()], h.old);
            }
            content.clone()
        }
        other => panic!("expected update, got {other:?}"),
    }
}

fn sequential_replacen(original: &str, hunks: &[(&str, &str)]) -> String {
    let mut s = original.to_string();
    for (o, n) in hunks {
        assert_eq!(s.matches(o).count(), 1, "test hunk {o:?} must be unique");
        s = s.replacen(o, n, 1);
    }
    s
}

/// Regression: three or more hunks where earlier ones grow. The old
/// `shift()` compared already-shifted offsets with original ones, missed
/// a delta, and spliced the third hunk at the wrong byte.
#[test]
fn many_hunks_growing_and_shrinking_match_sequential_edits() {
    let original = "fn a() {}\nfn b() {}\nfn c() {}\nfn d() {}\nfn e() {}\n";
    let cases: &[&[(&str, &str)]] = &[
        // growth, growth, growth (insertions, like the config.rs patch)
        &[
            (
                "fn a() {}\n",
                "fn a() {}\n// inserted line one\n// inserted line two\n",
            ),
            ("fn b() {}\n", "fn b() {}\n// more\n"),
            ("fn c() {}\n", "fn c() {}\n// and more\n"),
            ("fn e() {}\n", "fn e() { assert_eq!(x, 3); }\n"),
        ],
        // mixed growth and shrink, given out of file order
        &[
            ("fn d() {}", "D"),
            ("fn a() {}", "fn alpha_long_name() { body(); }"),
            ("fn c() {}\n", ""),
            ("fn b() {}", "fn beta_even_longer_name() { a(); b(); c(); }"),
            ("fn e", "fn epsilon"),
        ],
        // shrink first, grow later
        &[
            ("fn a() {}\nfn b() {}\n", ""),
            ("fn c", "fn cccccccccccccccccc"),
            ("fn d", "fn dddddddddddddddddd"),
            ("fn e", "fn eeeeeeeeeeeeeeeeee"),
        ],
    ];
    for hunks in cases {
        assert_eq!(
            plan_content(original, hunks),
            sequential_replacen(original, hunks),
            "hunks: {hunks:?}"
        );
    }
}

/// Table/random-driven: unique tokens, random subsets, random-length
/// replacements (including empty); always equal to sequential replacen.
#[test]
fn random_multi_hunk_patches_match_sequential_edits() {
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for _round in 0..500 {
        let tokens = 2 + next(12) as usize;
        let mut original = String::new();
        for t in 0..tokens {
            original.push_str(&format!("<tok{t}>"));
            original.push_str(&"-".repeat(next(5) as usize));
            if next(3) == 0 {
                original.push('\n');
            }
        }
        let mut olds: Vec<String> = Vec::new();
        let mut news: Vec<String> = Vec::new();
        for t in 0..tokens {
            if next(3) != 0 {
                olds.push(format!("<tok{t}>"));
                let len = next(20) as usize;
                news.push((0..len).map(|i| (b'a' + (i % 26) as u8) as char).collect());
            }
        }
        if olds.is_empty() {
            continue;
        }
        // shuffle hunk order (plan must not depend on it)
        for i in (1..olds.len()).rev() {
            let j = next(i as u64 + 1) as usize;
            olds.swap(i, j);
            news.swap(i, j);
        }
        let hunks: Vec<(&str, &str)> = olds
            .iter()
            .zip(&news)
            .map(|(o, n)| (o.as_str(), n.as_str()))
            .collect();
        assert_eq!(
            plan_content(&original, &hunks),
            sequential_replacen(&original, &hunks),
            "original {original:?} hunks {hunks:?}"
        );
    }
}

/// add on an existing path, delete on a missing path, update on a
/// missing path: all refused at plan time.
#[test]
fn add_update_delete_preconditions() {
    let contents = BTreeMap::from([("exists.txt".to_string(), "x".to_string())]);
    let err = plan_files(
        &[(
            "exists.txt".to_string(),
            PatchOp::Add {
                content: "y".into(),
            },
        )],
        &contents,
    )
    .unwrap_err();
    assert!(err.contains("already exists"), "{err}");

    let err = plan_files(&[("missing.txt".to_string(), PatchOp::Delete)], &contents).unwrap_err();
    assert!(err.contains("does not exist"), "{err}");

    let err = plan_files(
        &[(
            "missing.txt".to_string(),
            PatchOp::Update {
                hunks: vec![("a".into(), "b".into())],
            },
        )],
        &contents,
    )
    .unwrap_err();
    assert!(err.contains("does not exist"), "{err}");
}

/// Parsing: exactly one op per entry, `delete: true` only.
#[test]
fn parse_files_requires_exactly_one_op() {
    use serde_json::json;
    let err = parse_files(&[json!({"path": "a"})]).unwrap_err();
    assert!(
        err.contains("exactly one of add / update / delete"),
        "{err}"
    );

    let err = parse_files(&[json!({"path": "a", "add": "x", "delete": true})]).unwrap_err();
    assert!(err.contains("mutually exclusive"), "{err}");

    let err = parse_files(&[json!({"path": "a", "delete": false})]).unwrap_err();
    assert!(err.contains("exactly one"), "{err}");

    let err = parse_files(&[json!({"path": "", "add": "x"})]).unwrap_err();
    assert!(err.contains("non-empty"), "{err}");

    let err = parse_files(&[json!({"path": "a", "update": []})]).unwrap_err();
    assert!(err.contains("at least one hunk"), "{err}");

    let err = parse_files(&[json!({"path": "a", "add": 3})]).unwrap_err();
    assert!(err.contains("must be a string"), "{err}");

    let ok = parse_files(&[
        json!({"path": "a", "add": "content"}),
        json!({"path": "b", "delete": true}),
        json!({"path": "c", "update": [{"oldText": "x", "newText": "y"}]}),
    ])
    .unwrap();
    assert_eq!(ok.len(), 3);
    assert_eq!(ok[0].0, "a");
    assert!(matches!(ok[0].1, PatchOp::Add { .. }));
    assert!(matches!(ok[1].1, PatchOp::Delete));
    assert_eq!(
        ok[2].1,
        PatchOp::Update {
            hunks: vec![("x".to_string(), "y".to_string())]
        }
    );
}

/// Empty oldText cannot be located — it must be an error, not a
/// silent no-op or a write of the whole file.
#[test]
fn empty_oldtext_is_refused() {
    let err = locate_hunks("f.txt", "abc", &[("".to_string(), "x".to_string())]).unwrap_err();
    assert!(err.contains("empty oldText"), "{err}");
}

// ───────────────────── tool-level tests (execute) ─────────────────────

use crate::tool::{Tool, ToolContext};

fn patch_ctx() -> (tempfile::TempDir, ToolContext) {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext {
        cwd: dir.path().to_path_buf(),
    };
    (dir, ctx)
}

fn patch_call(
    args: serde_json::Value,
    ctx: &ToolContext,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<crate::tool::ToolOutput, crate::tool::ToolError>>
            + '_,
    >,
> {
    let tool = super::ApplyPatchTool;
    Box::pin(async move { tool.execute(args, ctx).await })
}

/// The happy path: two files in one patch, both written.
#[tokio::test]
async fn multi_file_patch_applies_all() {
    let (dir, ctx) = patch_ctx();
    std::fs::write(dir.path().join("a.txt"), "alpha\nbeta\n").unwrap();
    let out = patch_call(
        serde_json::json!({"files": [
            {"path": "a.txt", "update": [{"oldText": "alpha", "newText": "ALPHA"}]},
            {"path": "b.txt", "add": "new file\n"}
        ]}),
        &ctx,
    )
    .await
    .unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "ALPHA\nbeta\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
        "new file\n"
    );
    // No temp files left behind (§8).
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".nanopi-patch-"))
        .collect();
    assert!(leftovers.is_empty(), "temps left behind: {leftovers:?}");
}

/// dryRun writes nothing and returns the preview.
#[tokio::test]
async fn dry_run_writes_nothing() {
    let (dir, ctx) = patch_ctx();
    std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
    let out = patch_call(
        serde_json::json!({"dryRun": true, "files": [
            {"path": "a.txt", "update": [{"oldText": "alpha", "newText": "OMEGA"}]},
            {"path": "b.txt", "add": "x"}
        ]}),
        &ctx,
    )
    .await
    .unwrap();
    assert!(!out.is_error);
    assert!(out.content.contains("dry run"), "{}", out.content);
    assert!(out.content.contains("a.txt"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "alpha\n",
        "dry run must not write"
    );
    assert!(
        !dir.path().join("b.txt").exists(),
        "dry run must not create"
    );
    assert_eq!(out.metadata.unwrap()["dry_run"], serde_json::json!(true));
}

/// Multi-file patch where only the LAST file fails validation →
/// no file modified at all (§8: fail closed before any write).
#[tokio::test]
async fn bad_hunk_in_last_file_writes_nothing() {
    let (dir, ctx) = patch_ctx();
    std::fs::write(dir.path().join("a.txt"), "keep a\n").unwrap();
    std::fs::write(dir.path().join("b.txt"), "keep b\nbroken\n").unwrap();
    let out = patch_call(
        serde_json::json!({"files": [
            {"path": "a.txt", "update": [{"oldText": "keep a", "newText": "MUTATED"}]},
            {"path": "b.txt", "update": [{"oldText": "does not exist", "newText": "x"}]}
        ]}),
        &ctx,
    )
    .await;
    match out {
        Err(crate::tool::ToolError::Execution(m)) => {
            assert!(m.contains("b.txt"), "{m}");
            assert!(m.contains("hunk 0"), "{m}");
        }
        other => panic!("expected a patch error, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "keep a\n",
        "earlier files must stay untouched when a later file fails validation"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
        "keep b\nbroken\n"
    );
}

/// Ambiguous context in ANY file rejects the whole patch.
#[tokio::test]
async fn ambiguous_hunk_rejects_the_whole_patch() {
    let (dir, ctx) = patch_ctx();
    std::fs::write(dir.path().join("a.txt"), "same\nsame\n").unwrap();
    std::fs::write(dir.path().join("b.txt"), "victim\n").unwrap();
    let out = patch_call(
        serde_json::json!({"files": [
            {"path": "a.txt", "update": [{"oldText": "same", "newText": "x"}]},
            {"path": "b.txt", "add": "x"}
        ]}),
        &ctx,
    )
    .await;
    let msg = match out {
        Err(crate::tool::ToolError::Execution(m)) => m,
        other => panic!("expected ambiguity error, got {other:?}"),
    };
    assert!(msg.contains("ambiguous"), "{msg}");
    assert!(msg.contains("2 locations"), "{msg}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
        "victim\n",
        "no write happened despite the other file being valid"
    );
}

/// delete removes a file; delete of a missing file refuses everything.
#[tokio::test]
async fn delete_entry_removes_a_file() {
    let (dir, ctx) = patch_ctx();
    std::fs::write(dir.path().join("gone.txt"), "bye\n").unwrap();
    std::fs::write(dir.path().join("stay.txt"), "here\n").unwrap();
    let out = patch_call(
        serde_json::json!({"files": [
            {"path": "gone.txt", "delete": true},
            {"path": "stay.txt", "update": [{"oldText": "here", "newText": "updated"}]}
        ]}),
        &ctx,
    )
    .await
    .unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert!(!dir.path().join("gone.txt").exists());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("stay.txt")).unwrap(),
        "updated\n"
    );
}

/// expectedVersion: stale version refuses the patch, nothing written.
#[tokio::test]
async fn stale_expected_version_refuses_the_patch() {
    let (dir, ctx) = patch_ctx();
    std::fs::write(dir.path().join("v.txt"), "first\n").unwrap();
    let read = crate::tool::read::ReadTool
        .execute(serde_json::json!({"path": "v.txt"}), &ctx)
        .await
        .unwrap();
    let v = read.metadata.unwrap()["version"]
        .as_str()
        .unwrap()
        .to_string();

    // External change after the read.
    std::fs::write(dir.path().join("v.txt"), "second\n").unwrap();

    let out = patch_call(
        serde_json::json!({"files": [
            {"path": "v.txt", "expectedVersion": v, "update": [{"oldText": "second", "newText": "third"}]}
        ]}),
        &ctx,
    )
    .await;
    assert!(out.is_err(), "stale version must refuse the patch");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("v.txt")).unwrap(),
        "second\n",
        "bytes untouched"
    );
}

/// §8: cwd boundary — absolute-outside, `..` traversal, symlinked dir,
/// dangling symlink and hard link all refuse the patch, for add,
/// update and delete alike. Nothing is written.
#[cfg(unix)]
#[tokio::test]
async fn cwd_boundary_refusals_for_every_op() {
    use std::os::unix::fs::symlink;
    let base = tempfile::tempdir().unwrap();
    let cwd = base.path().join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    let outside_dir = tempfile::tempdir().unwrap();
    let outside = outside_dir.path().join("victim.txt");
    std::fs::write(&outside, "original\n").unwrap();

    symlink(outside_dir.path(), cwd.join("dirlink")).unwrap();
    symlink(outside_dir.path().join("dangling"), cwd.join("danglink")).unwrap();
    std::fs::hard_link(&outside, cwd.join("hardlink.txt")).unwrap();

    let ctx = ToolContext { cwd: cwd.clone() };
    let inside_cwd = cwd.join("in.txt");
    std::fs::write(&inside_cwd, "in\n").unwrap();

    let cases: Vec<(&str, serde_json::Value)> = vec![
        // update outside via `..`
        (
            "update ..",
            serde_json::json!({"files": [{"path": "../victim.txt", "update": [{"oldText": "original", "newText": "pwned"}]}]}),
        ),
        // delete outside via absolute path
        (
            "delete abs",
            serde_json::json!({"files": [{"path": outside.display().to_string(), "delete": true}]}),
        ),
        // add through a symlinked dir
        (
            "add symlink dir",
            serde_json::json!({"files": [{"path": "dirlink/pwned.txt", "add": "x"}]}),
        ),
        // update through a dangling symlink
        (
            "update dangling",
            serde_json::json!({"files": [{"path": "danglink", "update": [{"oldText": "original", "newText": "pwned"}]}]}),
        ),
        // delete a hard link (multiply-linked target)
        (
            "delete hardlink",
            serde_json::json!({"files": [{"path": "hardlink.txt", "delete": true}]}),
        ),
    ];
    for (what, args) in &cases {
        let out = patch_call(args.clone(), &ctx).await;
        assert!(out.is_err(), "{what}: must be refused");
    }

    assert_eq!(
        std::fs::read_to_string(&outside).unwrap(),
        "original\n",
        "the outside file must be untouched"
    );
    assert!(
        !outside_dir.path().join("pwned.txt").exists(),
        "nothing may be created through the symlinked dir"
    );
    assert!(inside_cwd.exists(), "unrelated in-cwd file untouched");

    // Sanity: the same patch content against a normal in-cwd path works.
    let ok = patch_call(
        serde_json::json!({"files": [{"path": "in.txt", "update": [{"oldText": "in", "newText": "out"}]}]}),
        &ctx,
    )
    .await
    .unwrap();
    assert!(!ok.is_error);
    assert_eq!(std::fs::read_to_string(&inside_cwd).unwrap(), "out\n");
}

/// Duplicate / aliased paths within one patch are refused (§4.2 phase 1).
#[cfg(unix)]
#[tokio::test]
async fn aliased_paths_within_one_patch_are_refused() {
    let (dir, ctx) = patch_ctx();
    std::fs::write(dir.path().join("real.txt"), "x\n").unwrap();
    std::os::unix::fs::symlink(dir.path().join("real.txt"), dir.path().join("alias.txt")).unwrap();
    let out = patch_call(
        serde_json::json!({"files": [
            {"path": "real.txt", "update": [{"oldText": "x", "newText": "y"}]},
            {"path": "alias.txt", "update": [{"oldText": "y", "newText": "z"}]}
        ]}),
        &ctx,
    )
    .await;
    let msg = match out {
        Err(crate::tool::ToolError::Execution(m)) => m,
        other => panic!("expected alias refusal, got {other:?}"),
    };
    assert!(msg.contains("same file"), "{msg}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("real.txt")).unwrap(),
        "x\n"
    );
}

/// Non-UTF-8 target: clear error, bytes unchanged.
#[tokio::test]
async fn non_utf8_target_is_refused_with_bytes_untouched() {
    let (dir, ctx) = patch_ctx();
    std::fs::write(dir.path().join("bin.dat"), [0xFF, 0xFE, 0x00, 0x01]).unwrap();
    let out = patch_call(
        serde_json::json!({"files": [{"path": "bin.dat", "update": [{"oldText": "x", "newText": "y"}]}]}),
        &ctx,
    )
    .await;
    let msg = match out {
        Err(crate::tool::ToolError::Execution(m)) => m,
        other => panic!("expected UTF-8 refusal, got {other:?}"),
    };
    assert!(msg.contains("not valid UTF-8"), "{msg}");
    assert_eq!(
        std::fs::read(dir.path().join("bin.dat")).unwrap(),
        vec![0xFF, 0xFE, 0x00, 0x01],
        "file bytes must be untouched"
    );
}

/// Missing file for update: refused before any write.
#[tokio::test]
async fn update_of_missing_file_is_refused() {
    let (dir, ctx) = patch_ctx();
    let out = patch_call(
        serde_json::json!({"files": [{"path": "nope.txt", "update": [{"oldText": "a", "newText": "b"}]}]}),
        &ctx,
    )
    .await;
    assert!(out.is_err());
    assert!(!dir.path().join("nope.txt").exists());
}

/// §4.4: an apply_patch call serializes the whole batch — it touches a
/// set of paths, so it must not run concurrently with anything.
#[test]
fn apply_patch_declares_sequential_execution() {
    assert_eq!(
        super::ApplyPatchTool.execution_mode(),
        crate::tool::ExecutionMode::Sequential
    );
}

/// Hooks must be able to match and block `apply_patch` by name (§5):
/// the name flows to hooks unchanged (no `job_start`-style aliasing).
#[test]
fn apply_patch_hook_name_is_unchanged() {
    assert_eq!(crate::tool::hook_tool_name("apply_patch"), "apply_patch");
}

/// §8: a mid-commit failure rolls back earlier files, and a partial
/// apply is reported as an error with per-file outcomes. Injected at
/// the `commit_staged` boundary (the EACCES-on-rename injection does
/// not fire when tests run as root, where no mode bits block a rename):
/// staging two files normally, then removing the second target's
/// directory, makes the second rename fail with ENOENT while the first
/// has already committed.
#[cfg(unix)]
#[tokio::test]
async fn mid_commit_failure_rolls_back_earlier_files() {
    use super::{commit_staged, stage_one, Staged};
    let (dir, _ctx) = patch_ctx();
    let one = dir.path().join("one.txt");
    let sub = dir.path().join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let two = sub.join("two.txt");
    std::fs::write(&one, "original one\n").unwrap();
    std::fs::write(&two, "original two\n").unwrap();

    // Stage the two-file patch normally (validation passed; this is
    // the state right before phase 4).
    let planned = super::plan_files(
        &[
            (
                one.display().to_string(),
                PatchOp::Update {
                    hunks: vec![("original one".into(), "patched one".into())],
                },
            ),
            (
                two.display().to_string(),
                PatchOp::Update {
                    hunks: vec![("original two".into(), "patched two".into())],
                },
            ),
        ],
        &std::collections::BTreeMap::from([
            (one.display().to_string(), "original one\n".to_string()),
            (two.display().to_string(), "original two\n".to_string()),
        ]),
    )
    .unwrap();
    // `plan_files` leaves `resolved` empty for the caller to fill (the
    // tool does it from phase 1); mirror that here.
    let mut planned = planned;
    planned[0].resolved = one.clone();
    planned[1].resolved = two.clone();
    let staged: Vec<Staged> = planned.iter().map(|p| stage_one(p).unwrap()).collect();
    assert_eq!(staged.len(), 2);

    // Inject the failure: the second rename can no longer land.
    std::fs::remove_dir_all(&sub).unwrap();

    let report = commit_staged(staged, &Default::default());
    assert!(!report.fully_applied(), "{report:?}");
    assert!(report.applied.contains(&one.display().to_string()));
    assert_eq!(
        std::fs::read_to_string(&one).unwrap(),
        "original one\n",
        "the committed file must have been rolled back to its original bytes"
    );
    assert!(
        report.error.contains("two.txt"),
        "the report must name the failure: {report:?}"
    );
    // No leftover temps anywhere in the tree (§8).
    let leftovers: Vec<_> = walk_temps(dir.path());
    assert!(leftovers.is_empty(), "temps left behind: {leftovers:?}");

    // And the formatted report says failure explicitly (§4.3).
    let text = super::format_commit_report(&report);
    assert!(text.contains("patch failed"), "{text}");
    assert!(text.contains("rolled back"), "{text}");
}

#[cfg(unix)]
fn walk_temps(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(root).unwrap().filter_map(|e| e.ok()) {
        let p = entry.path();
        if p.is_dir() {
            out.extend(walk_temps(&p));
        } else if p
            .file_name()
            .map(|n| n.to_string_lossy().contains(".nanopi-patch-"))
            .unwrap_or(false)
        {
            out.push(p);
        }
    }
    out
}
