use super::*;

fn tmp() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("nanopi-grep-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&p).unwrap();
    std::fs::canonicalize(&p).unwrap()
}

#[tokio::test]
async fn finds_matches_in_files() {
    let dir = tmp();
    std::fs::write(dir.join("a.txt"), "hello world\nfoo bar\nHELLO again\n").unwrap();
    std::fs::write(dir.join("b.txt"), "nothing here\n").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = GrepTool
        .execute(json!({"pattern": "hello"}), &ctx)
        .await
        .unwrap();
    // Case-sensitive: only line 1 matches.
    assert!(out.content.contains("a.txt:1:hello world"));
    assert!(!out.content.contains("HELLO"));
    assert!(!out.content.contains("b.txt"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn case_insensitive_matches_both() {
    let dir = tmp();
    std::fs::write(dir.join("a.txt"), "hello\nHELLO\n").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = GrepTool
        .execute(json!({"pattern": "hello", "case_insensitive": true}), &ctx)
        .await
        .unwrap();
    assert!(out.content.contains("a.txt:1:hello"));
    assert!(out.content.contains("a.txt:2:HELLO"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn skips_binary_files() {
    let dir = tmp();
    // NUL byte in first 4KB → treated as binary.
    std::fs::write(dir.join("bin.dat"), b"hello\x00world").unwrap();
    std::fs::write(dir.join("txt.txt"), "hello world").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = GrepTool
        .execute(json!({"pattern": "hello"}), &ctx)
        .await
        .unwrap();
    assert!(out.content.contains("txt.txt"));
    assert!(!out.content.contains("bin.dat"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn invalid_regex_is_error() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    let r = GrepTool.execute(json!({"pattern": "["}), &ctx).await;
    assert!(matches!(r, Err(ToolError::InvalidArgs(_))));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Build a corpus that exercises every rule the two engines have to
/// agree on: nesting, dotfiles, ignore dirs, binaries, an oversized
/// file, and a leading-dash pattern hazard.
fn corpus() -> PathBuf {
    let dir = tmp();
    std::fs::write(dir.join("a.txt"), "hello world\nfoo bar\nHELLO again\n").unwrap();
    std::fs::write(dir.join("b.txt"), "nothing here\n").unwrap();
    std::fs::create_dir_all(dir.join("sub/deeper")).unwrap();
    std::fs::write(dir.join("sub/c.txt"), "hello nested\n").unwrap();
    std::fs::write(dir.join("sub/deeper/d.txt"), "hello deeper\n").unwrap();
    std::fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
    std::fs::write(dir.join("node_modules/pkg/e.txt"), "hello ignored\n").unwrap();
    std::fs::create_dir_all(dir.join("target")).unwrap();
    std::fs::write(dir.join("target/f.txt"), "hello ignored too\n").unwrap();
    std::fs::create_dir_all(dir.join(".hidden")).unwrap();
    std::fs::write(dir.join(".hidden/g.txt"), "hello dotdir\n").unwrap();
    std::fs::write(dir.join(".dotfile"), "hello dotfile\n").unwrap();
    std::fs::write(dir.join("bin.dat"), b"hello\x00binary").unwrap();
    // > MAX_FILE_BYTES, so both engines must skip it.
    let mut big = String::with_capacity(6 * 1024 * 1024);
    big.push_str("hello huge\n");
    while big.len() < 6 * 1024 * 1024 {
        big.push_str("padding padding padding\n");
    }
    std::fs::write(dir.join("big.txt"), big).unwrap();
    dir
}

async fn run(dir: &Path, args: Value, rg: bool) -> ToolOutput {
    // The engine choice is process-global and memoized, so it cannot
    // be flipped by an env var mid-test. Calling the two search
    // functions directly is what makes a differential test possible
    // at all.
    let ctx = ToolContext {
        cwd: dir.to_path_buf(),
    };
    let pattern = args["pattern"].as_str().unwrap();
    let ci = args["case_insensitive"].as_bool().unwrap_or(false);
    let all = args["all"].as_bool().unwrap_or(false);
    let base_str = args["path"].as_str().unwrap_or(".");
    let base = resolve_path_within(&ctx.cwd, base_str).unwrap();
    let root = if base.is_dir() {
        base.clone()
    } else {
        base.parent().unwrap().to_path_buf()
    };
    let re = crate::tool::build_regex(pattern, ci).unwrap();
    let mut matches = Vec::new();
    let mut truncated = false;
    let mut scanned = 0usize;
    let agents_root = crate::paths::project_agents_dir(&ctx.cwd);
    let agents_root = std::fs::canonicalize(&agents_root).unwrap_or(agents_root);
    if rg {
        let path = crate::util::which::which("rg").expect("rg needed for this test");
        search_ripgrep(
            &path,
            pattern,
            &base,
            &root,
            ci,
            all,
            &agents_root,
            &mut matches,
            &mut truncated,
        )
        .await
        .unwrap();
    } else {
        search_builtin(
            &base,
            &root,
            &re,
            all,
            &agents_root,
            &mut matches,
            &mut truncated,
            &mut scanned,
        );
    }
    ToolOutput {
        content: matches.join("\n"),
        is_error: false,
        images: Vec::new(),
        metadata: Some(json!({"truncated": truncated})),
    }
}

/// Sorted line sets, because only ripgrep is asked to sort and the
/// built-in emits in readdir order. Set equality is the contract;
/// ordering within one engine is not.
fn lines(o: &ToolOutput) -> Vec<String> {
    let mut v: Vec<String> = o
        .content
        .lines()
        .filter(|l| !l.is_empty())
        .map(|s| s.to_string())
        .collect();
    v.sort();
    v
}

/// The test that makes the whole rg path defensible: identical
/// results from both engines across the flag matrix. Without this,
/// "rg when available" means the tool answers differently depending
/// on the machine, which is worse than being slow.
#[tokio::test]
async fn ripgrep_and_builtin_agree() {
    if crate::util::which::which("rg").is_none() {
        eprintln!("skipping: rg not installed");
        return;
    }
    let dir = corpus();
    for args in [
        json!({"pattern": "hello"}),
        json!({"pattern": "hello", "case_insensitive": true}),
        json!({"pattern": "HELLO"}),
        json!({"pattern": "hello", "all": true}),
        json!({"pattern": "^hello"}),
        json!({"pattern": "hello (world|nested)"}),
        json!({"pattern": "nothing", "path": "b.txt"}),
        json!({"pattern": "hello", "path": "sub"}),
        json!({"pattern": "no-such-string-anywhere"}),
        // `.`, `[^…]` and `\w`/`\b` — "can match invalid UTF-8" /
        // "Unicode-aware Perl class not found" under the old str regex.
        json!({"pattern": "hello.world"}),
        json!({"pattern": "h[^x]llo"}),
        json!({"pattern": "\\bfoo\\b \\w+"}),
        json!({"pattern": "h.llo", "case_insensitive": true}),
    ] {
        let rg_out = run(&dir, args.clone(), true).await;
        let bi_out = run(&dir, args.clone(), false).await;
        assert_eq!(
            lines(&rg_out),
            lines(&bi_out),
            "engines disagreed for {args}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: this pattern (`.` + `\(`) was rejected as InvalidArgs
/// "pattern can match invalid UTF-8" because the preflight was a str
/// regex with `unicode(false)`. Must be accepted and match on both
/// engines, with identical results.
const REPORTED: &str = r"pub async fn generate_tasks|same.content|task_id\(";

fn reported_corpus() -> PathBuf {
    let dir = tmp();
    std::fs::write(
        dir.join("lib.rs"),
        "pub async fn generate_tasks() {}\nlet x = same_content;\nfoo(task_id(1));\nunrelated\n",
    )
    .unwrap();
    std::fs::write(dir.join("notes.txt"), "same content here\naxc a[^b]c\n").unwrap();
    dir
}

#[tokio::test]
async fn reported_pattern_is_accepted_by_tool() {
    let dir = reported_corpus();
    let ctx = ToolContext { cwd: dir.clone() };
    for pat in [
        REPORTED,
        "same.content",
        "a[^b]c",
        r"foo\(",
        r"\xFF|\w+_tasks",
    ] {
        let r = GrepTool.execute(json!({"pattern": pat}), &ctx).await;
        assert!(r.is_ok(), "{pat:?} rejected: {:?}", r.err());
    }
    let out = GrepTool
        .execute(json!({"pattern": REPORTED}), &ctx)
        .await
        .unwrap();
    let got = lines(&out);
    assert_eq!(
        got,
        vec![
            "lib.rs:1:pub async fn generate_tasks() {}",
            "lib.rs:2:let x = same_content;",
            "lib.rs:3:foo(task_id(1));",
            "notes.txt:1:same content here",
        ],
        "engine {:?}",
        out.metadata
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn reported_pattern_builtin_engine() {
    let dir = reported_corpus();
    let bi = lines(&run(&dir, json!({"pattern": REPORTED}), false).await);
    assert_eq!(bi.len(), 4, "got: {bi:?}");
    let neg = lines(&run(&dir, json!({"pattern": "a[^b]c"}), false).await);
    assert_eq!(neg, vec!["notes.txt:2:axc a[^b]c"]);
    let ci = lines(
        &run(
            &dir,
            json!({"pattern": "SAME.CONTENT", "case_insensitive": true}),
            false,
        )
        .await,
    );
    assert_eq!(ci.len(), 2, "got: {ci:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn reported_pattern_engines_agree() {
    if crate::util::which::which("rg").is_none() {
        eprintln!("skipping: rg not installed");
        return;
    }
    let dir = reported_corpus();
    for args in [
        json!({"pattern": REPORTED}),
        json!({"pattern": "same.content"}),
        json!({"pattern": "a[^b]c"}),
        json!({"pattern": r"foo\("}),
        json!({"pattern": "SAME.CONTENT", "case_insensitive": true}),
    ] {
        let rg_out = lines(&run(&dir, args.clone(), true).await);
        let bi_out = lines(&run(&dir, args.clone(), false).await);
        assert!(!rg_out.is_empty(), "no rg matches for {args}");
        assert_eq!(rg_out, bi_out, "engines disagreed for {args}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Unicode classes stay invalid — rg `--no-unicode` rejects them too,
/// so accepting them here would make the language engine-dependent.
#[tokio::test]
async fn unicode_classes_remain_invalid_args() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    for pat in [r"\p{L}", "[é]"] {
        let r = GrepTool.execute(json!({"pattern": pat}), &ctx).await;
        assert!(
            matches!(r, Err(ToolError::InvalidArgs(_))),
            "{pat:?}: {r:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Not a correctness test, and `#[ignore]`d so it never costs CI
/// time: run with `cargo test --release -- --ignored --nocapture
/// engine_speed` to re-measure. It exists because "rg is faster" was
/// asserted before it was measured, and `--sort path` gives up rg's
/// parallel walk — so the speedup is worth re-checking whenever
/// these flags change.
#[tokio::test]
#[ignore]
async fn engine_speed_on_this_repo() {
    let Some(_) = crate::util::which::which("rg") else {
        return;
    };
    let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let dir = PathBuf::from(&root);
    let args = json!({"pattern": "fn \\w+\\("});
    // Warm the page cache so the first engine measured is not
    // charged for cold IO.
    let _ = run(&dir, args.clone(), true).await;
    let _ = run(&dir, args.clone(), false).await;
    let t0 = std::time::Instant::now();
    let rg = run(&dir, args.clone(), true).await;
    let rg_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let t1 = std::time::Instant::now();
    let bi = run(&dir, args.clone(), false).await;
    let bi_ms = t1.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "ripgrep {:.1} ms / builtin {:.1} ms = {:.2}x  ({} vs {} lines)",
        rg_ms,
        bi_ms,
        bi_ms / rg_ms,
        lines(&rg).len(),
        lines(&bi).len()
    );
}

/// Pinned separately because it is the one case where they must NOT
/// agree, and an accidental "fix" that made them agree would mean
/// either rg lost its ignore globs or the built-in started reading
/// .gitignore. Documented in the module header.
#[tokio::test]
async fn non_utf8_is_the_one_known_divergence() {
    if crate::util::which::which("rg").is_none() {
        return;
    }
    let dir = tmp();
    // Latin-1 é — invalid UTF-8.
    std::fs::write(dir.join("latin1.txt"), b"caf\xe9 hello\n").unwrap();
    let args = json!({"pattern": "hello"});
    assert!(lines(&run(&dir, args.clone(), false).await).is_empty());
    assert_eq!(lines(&run(&dir, args, true).await).len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The ignore dirs must be skipped by rg via explicit globs, since
/// `--no-ignore` turns off the .gitignore that would normally do it.
/// A dropped glob would show up here and nowhere else.
#[tokio::test]
async fn ripgrep_skips_ignore_dirs_without_gitignore() {
    if crate::util::which::which("rg").is_none() {
        return;
    }
    let dir = corpus();
    let out = run(&dir, json!({"pattern": "hello"}), true).await;
    let joined = out.content;
    assert!(!joined.contains("node_modules"), "got: {joined}");
    assert!(!joined.contains("target/"), "got: {joined}");
    assert!(!joined.contains(".hidden"), "got: {joined}");
    assert!(!joined.contains(".dotfile"), "got: {joined}");
    assert!(!joined.contains("big.txt"), "got: {joined}");
    assert!(!joined.contains("bin.dat"), "got: {joined}");
    assert!(joined.contains("sub/deeper/d.txt"), "got: {joined}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--sort path` is not cosmetic: without it the 500-match cap keeps
/// an arbitrary subset. Asserted on the arg vector so it holds even
/// where rg is not installed.
#[test]
fn compat_flags_are_present() {
    let a = ripgrep_args("pat", ".", false, false, None);
    for required in [
        "--no-config",
        "--no-unicode",
        "--no-ignore",
        "--sort",
        "path",
        "--no-heading",
        "--line-number",
        "--with-filename",
    ] {
        assert!(
            a.iter().any(|x| x == required),
            "missing {required} in {a:?}"
        );
    }
    // Every non-dot ignore dir needs a glob; the dot ones are covered
    // by rg's default hidden-skipping.
    for d in IGNORE_DIRS {
        assert!(a.contains(&format!("--glob=!{d}")), "no glob for {d}");
    }
    // `-e` / `--` guard a leading-dash pattern or path.
    assert!(a.contains(&"-e".to_string()));
    assert!(a.contains(&"--".to_string()));
    // `all: true` swaps the globs for --hidden.
    let all = ripgrep_args("pat", ".", false, true, None);
    assert!(all.contains(&"--hidden".to_string()));
    assert!(!all.iter().any(|x| x.starts_with("--glob=")));
    // D-08: the agents-archive glob is pushed unconditionally, even
    // with all=true.
    let all_with_agents = ripgrep_args("pat", ".", false, true, Some(".nanopi/agents"));
    assert!(all_with_agents.contains(&"--glob=!/.nanopi/agents".to_string()));
}

/// D-08: covers both the fallback builtin walk and the rg-args glob,
/// and asserts an explicit path inside the archive returns nothing.
#[tokio::test]
async fn agents_archive_hidden_even_with_all_true() {
    let dir = tmp();
    let agents_dir = dir.join(".nanopi").join("agents").join("r").join("a1");
    std::fs::create_dir_all(&agents_dir).unwrap();
    std::fs::write(agents_dir.join("brief.md"), "secret-token hello").unwrap();
    let skills_dir = dir.join(".nanopi").join("skills");
    std::fs::create_dir_all(&skills_dir).unwrap();
    std::fs::write(skills_dir.join("x.md"), "hello").unwrap();

    // Fallback builtin walk, all=true.
    let ctx = ToolContext { cwd: dir.clone() };
    let out = GrepTool
        .execute(json!({"pattern": "hello", "all": true}), &ctx)
        .await
        .unwrap();
    assert!(!out.content.contains("brief.md"), "got: {}", out.content);
    assert!(out.content.contains("x.md"), "got: {}", out.content);

    // Explicit path inside the archive returns nothing.
    let archive_path = dir.join(".nanopi").join("agents");
    let out2 = GrepTool
        .execute(
            json!({"pattern": "secret", "all": true, "path": archive_path.to_string_lossy()}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(out2.content, "");

    // ripgrep_args glob covers the archive root unconditionally.
    let agents_root = crate::paths::project_agents_dir(&dir);
    let glob = agents_root
        .strip_prefix(&dir)
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/");
    let a = ripgrep_args("hello", ".", false, true, Some(&glob));
    assert!(a.contains(&format!("--glob=!/{glob}")));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn single_file_target() {
    let dir = tmp();
    std::fs::write(dir.join("single.txt"), "foo\nbar\n").unwrap();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = GrepTool
        .execute(json!({"pattern": "bar", "path": "single.txt"}), &ctx)
        .await
        .unwrap();
    assert!(out.content.contains("single.txt:2:bar"));
    let _ = std::fs::remove_dir_all(&dir);
}
