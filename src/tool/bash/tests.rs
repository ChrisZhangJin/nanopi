/// The module header has always said a timeout "returns partial
/// output with is_error: true". It did not — it discarded whatever
/// had been read and returned only the notice. That threw away the
/// most useful part: a command that prints its error and then hangs
/// is the common shape of a timeout, and the model was shown none
/// of it.
#[tokio::test]
async fn timeout_returns_output_produced_before_the_deadline() {
    use super::*;
    let ctx = ToolContext {
        cwd: std::env::temp_dir(),
    };
    // Short deadline, constructed directly: the timeout is a field
    // on the tool, not a call argument.
    let tool = BashTool {
        timeout: Duration::from_millis(700),
        max_bytes: DEFAULT_MAX_BYTES,
        max_lines: DEFAULT_MAX_LINES,
    };
    let out = tool
        .execute(
            serde_json::json!({"command": "echo BEFORE_HANG; sleep 30"}),
            &ctx,
        )
        .await
        .expect("timeout is a tool result, not a tool error");

    assert!(out.is_error, "a timeout must be flagged as an error");
    assert!(
        out.content.contains("BEFORE_HANG"),
        "partial output was discarded: {:?}",
        out.content
    );
    assert!(
        out.content.contains("timed out"),
        "the timeout itself must still be reported: {:?}",
        out.content
    );
}

use super::*;
use std::path::PathBuf;

fn tmp() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("nanopi-bash-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// 2 MiB on stdout must stay a bounded preview in memory while the
/// log gets every byte of both streams.
#[test]
fn capture_bounds_memory_and_spools_both_streams() {
    let mut output = CapturedOutput::new(30_000, 2000);
    let bytes = vec![b'x'; 8192];
    for _ in 0..256 {
        output.push(false, &bytes);
    }
    output.push(true, b"STDERR_END\n");
    assert!(output.stdout.head.len() <= 30_001);
    assert!(output.stderr.head.len() <= 30_001);
    assert_eq!(output.stdout.total, 256 * 8192);
    let (path, capped) = output.finish_spill(true);
    assert!(!capped);
    let path = path.unwrap();
    let saved = std::fs::read(&path).unwrap();
    assert_eq!(saved.len(), 256 * 8192 + b"STDERR_END\n".len());
    assert!(saved.ends_with(b"STDERR_END\n"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "overflow log must be private");
    }
    std::fs::remove_file(path).unwrap();
}

/// The timeout path used to return ALL partial output uncapped with
/// no metadata. It must use the same caps, spill, and report
/// `timed_out` in metadata.
#[tokio::test]
async fn timeout_output_uses_the_same_byte_and_line_caps() {
    let dir = tempfile::tempdir().unwrap();
    let tool = BashTool {
        timeout: Duration::from_millis(700),
        max_bytes: 1000,
        max_lines: 5,
    };
    let out = tool
        .execute(
            json!({"command": "yes line | head -n 10000; sleep 30"}),
            &ToolContext {
                cwd: dir.path().to_path_buf(),
            },
        )
        .await
        .unwrap();
    assert!(out.is_error);
    assert!(out.content.contains("timed out"), "{:?}", out.content);
    assert!(
        out.content.contains("output truncated"),
        "{:?}",
        out.content
    );
    assert!(out.content.len() < 1500, "len {}", out.content.len());
    let meta = out.metadata.as_ref().expect("timeout carries metadata");
    assert_eq!(meta["timed_out"], true);
    assert_eq!(meta["exit_code"], -1);
    assert!(meta["stdout_bytes"].as_u64().unwrap() >= 50_000);
    let path = meta["overflow_path"].as_str().expect("spill path");
    assert!(
        out.content.contains(path),
        "path must be shown to the model"
    );
    let saved = std::fs::read(path).unwrap();
    assert_eq!(saved.len() as u64, meta["stdout_bytes"].as_u64().unwrap());
    remove_overflow(&out);
}

/// Normal completion: path is named in the content and the log holds
/// the full output, not just the preview.
#[tokio::test]
async fn spill_file_holds_full_output_and_is_named_in_content() {
    let dir = tempfile::tempdir().unwrap();
    let out = BashTool::new()
        .execute(
            json!({"command": "seq 1 5000; echo ERR_TAIL >&2"}),
            &ToolContext {
                cwd: dir.path().to_path_buf(),
            },
        )
        .await
        .unwrap();
    let meta = out.metadata.as_ref().unwrap();
    assert_eq!(meta["timed_out"], false);
    assert_eq!(meta["overflow_truncated"], false);
    let path = meta["overflow_path"].as_str().unwrap().to_string();
    assert!(
        out.content.contains(&format!("full output at {path}")),
        "{}",
        &out.content[out.content.len().saturating_sub(200)..]
    );
    let saved = std::fs::read_to_string(&path).unwrap();
    // stdout/stderr are separate pipes drained concurrently, so ERR_TAIL's position vs stdout is not asserted.
    let stdout: String = (1..=5000).map(|n| format!("{n}\n")).collect();
    let stdout_only = saved.replacen("ERR_TAIL\n", "", 1);
    assert!(saved.starts_with("1\n2\n"));
    assert!(saved.contains("\n5000\n"));
    assert_eq!(saved.matches("ERR_TAIL\n").count(), 1);
    assert_eq!(stdout_only, stdout, "every stdout line, in order");
    assert_eq!(meta["stdout_bytes"].as_u64().unwrap(), stdout.len() as u64);
    assert_eq!(
        meta["stderr_bytes"].as_u64().unwrap(),
        "ERR_TAIL\n".len() as u64
    );
    assert_eq!(
        saved.len() as u64,
        meta["stdout_bytes"].as_u64().unwrap() + meta["stderr_bytes"].as_u64().unwrap()
    );
    remove_overflow(&out);
}

/// Disk budget boundary: exactly `MAX_OVERFLOW_BYTES` written, the
/// log marked partial; and a capture dropped mid-run (cancel) must
/// delete its log.
#[test]
fn disk_budget_marks_partial_logs_and_dropped_capture_cleans_up() {
    let mut output = CapturedOutput::new(8, 2);
    output.push(false, b"first line\n");
    let path = output.spill.as_ref().unwrap().path.clone();
    assert!(path.exists());
    // Exercise the boundary without writing a large fixture.
    output.spill.as_mut().unwrap().written = MAX_OVERFLOW_BYTES - 2;
    output.push(false, b"more output");
    assert!(output.spill.as_ref().unwrap().capped);
    assert_eq!(output.spill.as_ref().unwrap().written, MAX_OVERFLOW_BYTES);
    // Still counted (and drained) past the budget.
    assert_eq!(output.stdout.total, 22);
    drop(output);
    assert!(!path.exists(), "a cancelled capture must not leak its log");
}

/// Both streams already hold bytes when the cap fires: the seeded log is
/// exactly those bytes, with nothing inserted between them (a separator
/// here made the log one byte longer than the streams, depending on
/// whether stderr was read before the cap).
#[test]
fn spill_seeded_from_both_streams_adds_no_bytes() {
    let mut output = CapturedOutput::new(1000, 3);
    output.push(false, b"1\n");
    output.push(true, b"E\n");
    output.push(false, b"2\n3\n");
    let (path, capped) = output.finish_spill(true);
    assert!(!capped);
    let path = path.unwrap();
    let saved = std::fs::read(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    assert_eq!(saved, b"1\nE\n2\n3\n");
}

/// A log that turns out not to be needed (spill started on the
/// conservative line check, output fits) is deleted, not leaked.
#[test]
fn unneeded_spill_is_deleted() {
    let mut output = CapturedOutput::new(1000, 2);
    output.push(false, b"a\nb\n");
    let path = output.spill.as_ref().unwrap().path.clone();
    let preview = output.preview();
    assert!(!output.is_truncated(&preview));
    assert_eq!(output.finish_spill(false), (None, false));
    assert!(!path.exists());
}

#[test]
fn cap_preview_respects_lines_bytes_and_utf8() {
    assert_eq!(cap_preview("a\nb\nc\n", 100, 2), "a\nb");
    assert_eq!(cap_preview("a\nb\n", 100, 2), "a\nb\n");
    let s = format!("x{}", "你".repeat(10));
    let c = cap_preview(&s, 5, 10);
    assert!(c.len() <= 5 && s.starts_with(&c));
}

/// A capped run spills the full output to `nanopi-bash-<id>.log` in
/// the tmpdir BY DESIGN (the model is pointed at it), so a test that
/// triggers the cap must delete the spill it caused.
fn remove_overflow(out: &ToolOutput) {
    if let Some(p) = out
        .metadata
        .as_ref()
        .and_then(|m| m.get("overflow_path"))
        .and_then(|v| v.as_str())
    {
        let _ = std::fs::remove_file(p);
    }
}

#[tokio::test]
async fn runs_simple_command() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = BashTool::new()
        .execute(json!({"command": "echo hello"}), &ctx)
        .await
        .unwrap();
    assert!(!out.is_error);
    assert!(out.content.contains("hello"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn non_zero_exit_is_error() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = BashTool::new()
        .execute(json!({"command": "exit 7"}), &ctx)
        .await
        .unwrap();
    assert!(out.is_error);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn captures_stderr() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = BashTool::new()
        .execute(json!({"command": "echo err 1>&2"}), &ctx)
        .await
        .unwrap();
    assert!(out.content.contains("err"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn truncates_large_output() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = BashTool::new()
        .execute(json!({"command": "yes line | head -n 10000"}), &ctx)
        .await
        .unwrap();
    assert!(
        out.content.len() <= 30_000 + 200,
        "got len {}",
        out.content.len()
    );
    remove_overflow(&out);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Small output must NOT spill an overflow file, and must not tell
/// the model its output was truncated. Regression for the tmpdir
/// filling up with 3-byte `nanopi-bash-*.log` files.
#[tokio::test]
async fn small_output_writes_no_overflow_file() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    for cmd in ["echo hi", "printf 'no trailing newline'", "echo 你好世界"] {
        let out = BashTool::new()
            .execute(json!({ "command": cmd }), &ctx)
            .await
            .unwrap();
        let overflow = out
            .metadata
            .as_ref()
            .and_then(|m| m.get("overflow_path").cloned())
            .unwrap_or(Value::Null);
        assert_eq!(
            overflow,
            Value::Null,
            "{cmd:?} spilled an overflow file: {overflow:?}"
        );
        assert!(
            !out.content.contains("[output truncated"),
            "{cmd:?} claimed truncation: {:?}",
            out.content
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Byte-capping must not split a multi-byte character. `String::
/// truncate` panics when the index is not on a char boundary, so
/// >30 KB of non-ASCII output could take the whole agent down.
#[tokio::test]
async fn byte_cap_does_not_split_utf8() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    // One ASCII byte then 20k x 3-byte chars = 60 KB on a single
    // line: blows the byte cap without hitting the line cap. The
    // leading byte shifts the 30_000 cut off a char boundary — with
    // no offset it lands exactly on one (30000 = 3 x 10000) and the
    // bug hides.
    let out = BashTool::new()
        .execute(
            json!({"command": "printf x; printf '\u{4f60}%.0s' $(seq 1 20000)"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(out.content.len() <= 30_000 + 200);
    assert!(!out.content.is_empty());
    remove_overflow(&out);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn runs_in_ctx_cwd() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = BashTool::new()
        .execute(json!({"command": "pwd"}), &ctx)
        .await
        .unwrap();
    assert!(
        out.content.contains(dir.to_str().unwrap()),
        "bash ran in {} but ctx.cwd was {}",
        out.content.trim(),
        dir.display(),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- timeout_secs ----------------------------------------------

#[test]
fn schema_documents_timeout_secs_default_and_max() {
    let spec = BashTool::new().spec();
    let t = &spec.parameters["properties"]["timeout_secs"];
    assert_eq!(t["type"], "integer");
    assert_eq!(t["minimum"], 1);
    assert_eq!(t["maximum"], 3600);
    let d = t["description"].as_str().unwrap();
    assert!(d.contains("120") && d.contains("3600"), "{d}");
    assert_eq!(spec.parameters["required"], json!(["command"]));
    assert_eq!(DEFAULT_TIMEOUT, Duration::from_secs(120));
}

#[test]
fn parse_timeout_is_strict() {
    assert_eq!(parse_timeout(&json!({"command": "x"})).unwrap(), None);
    assert_eq!(parse_timeout(&json!({"timeout_secs": 1})).unwrap(), Some(1));
    assert_eq!(
        parse_timeout(&json!({"timeout_secs": 3600})).unwrap(),
        Some(3600)
    );
    for bad in [
        json!(0),
        json!(-5),
        json!(3601),
        json!(1.5),
        json!(5.0),
        json!("30"),
        json!(true),
        json!(null),
        json!([1]),
        json!({"a": 1}),
        json!(u64::MAX),
    ] {
        let r = parse_timeout(&json!({"timeout_secs": bad.clone()}));
        assert!(
            matches!(r, Err(ToolError::InvalidArgs(_))),
            "{bad} accepted: {r:?}"
        );
    }
    // A string value must not be echoed back (it could be anything).
    let e = parse_timeout(&json!({"timeout_secs": "sk-secret"})).unwrap_err();
    assert!(!e.to_string().contains("sk-secret"));
}

#[tokio::test]
async fn invalid_timeout_never_runs_the_command() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    let marker = dir.join("ran");
    for bad in [json!(0), json!(3601), json!("5"), json!(2.5)] {
        let r = BashTool::new()
            .execute(
                json!({"command": format!("touch {}", marker.display()), "timeout_secs": bad}),
                &ctx,
            )
            .await;
        assert!(matches!(r, Err(ToolError::InvalidArgs(_))));
    }
    assert!(!marker.exists(), "command ran despite invalid timeout_secs");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn explicit_timeout_overrides_and_normal_completion_is_unaffected() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    // Within the override: completes normally, exit code honoured.
    let ok = BashTool::new()
        .execute(json!({"command": "echo fine", "timeout_secs": 30}), &ctx)
        .await
        .unwrap();
    assert!(!ok.is_error && ok.content.contains("fine"), "{ok:?}");
    let bad = BashTool::new()
        .execute(json!({"command": "exit 3", "timeout_secs": 30}), &ctx)
        .await
        .unwrap();
    assert!(bad.is_error);
    assert_eq!(bad.metadata.as_ref().unwrap()["exit_code"], 3);

    // Override shorter than the command: 1s fires well before sleep 20.
    let t0 = std::time::Instant::now();
    let out = BashTool::new()
        .execute(
            json!({"command": "echo PARTIAL; sleep 20", "timeout_secs": 1}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "took {:?}",
        t0.elapsed()
    );
    assert!(out.is_error);
    assert!(out.content.contains("PARTIAL"), "{:?}", out.content);
    assert!(
        out.content.contains("timed out after 1s"),
        "{:?}",
        out.content
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- process-group cleanup (Unix) -------------------------------

#[cfg(unix)]
fn pid_alive(pid: i32) -> bool {
    // Zombies count as dead for our purposes: /proc state Z.
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(s) => !s
            .rsplit(')')
            .next()
            .map(|t| t.trim_start().starts_with('Z'))
            .unwrap_or(false),
        Err(_) => false,
    }
}

#[cfg(unix)]
async fn wait_dead(pid: i32) -> bool {
    for _ in 0..60 {
        if !pid_alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[cfg(unix)]
async fn read_pid(path: &std::path::Path) -> i32 {
    for _ in 0..100 {
        if let Ok(s) = std::fs::read_to_string(path) {
            if let Ok(p) = s.trim().parse() {
                return p;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("pid file {} never appeared", path.display());
}

/// The descendant inherits stdout/stderr (so the pipe never reaches
/// EOF) and is in the shell's group. Timeout must kill it too, return
/// promptly, and keep the output printed before the deadline.
#[cfg(unix)]
#[tokio::test]
async fn timeout_kills_descendants_holding_the_pipes() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    let pidf = dir.join("child.pid");
    let cmd = format!(
        "echo OUT_BEFORE; echo ERR_BEFORE >&2; (sleep 300 & echo $! > {}; wait) & wait",
        pidf.display()
    );
    let t0 = std::time::Instant::now();
    let out = BashTool::new()
        .execute(json!({"command": cmd, "timeout_secs": 1}), &ctx)
        .await
        .unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "hung {:?}",
        t0.elapsed()
    );
    assert!(out.is_error);
    assert!(
        out.content.contains("OUT_BEFORE") && out.content.contains("ERR_BEFORE"),
        "{:?}",
        out.content
    );
    assert!(out.content.contains("timed out"));
    let pid = read_pid(&pidf).await;
    assert!(
        wait_dead(pid).await,
        "descendant {pid} survived the timeout"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Esc: dropping the future mid-run must kill the whole group, not
/// just the shell.
#[cfg(unix)]
#[tokio::test]
async fn cancellation_kills_descendants() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    let pidf = dir.join("child.pid");
    let cmd = format!("(sleep 300 & echo $! > {}; wait) & wait", pidf.display());
    let tool = BashTool::new();
    let args = json!({ "command": cmd });
    // Box::pin, not `tokio::pin!`: that macro yields a `Pin<&mut _>`
    // and dropping it would NOT drop the future.
    let mut fut = Box::pin(tool.execute(args, &ctx));
    // Poll the call until the grandchild exists, then drop it.
    let pid = tokio::select! {
        _ = &mut fut => panic!("command finished unexpectedly"),
        p = read_pid(&pidf) => p,
    };
    assert!(pid_alive(pid));
    drop(fut);
    assert!(
        wait_dead(pid).await,
        "descendant {pid} survived cancellation"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The shell must not share OUR process group (so a group kill can
/// never hit the caller) and its pgid must be its own pid.
#[cfg(unix)]
#[tokio::test]
async fn shell_runs_in_its_own_process_group() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = BashTool::new()
        .execute(
            json!({"command": "echo $$ $(ps -o pgid= -p $$ | tr -d ' ')"}),
            &ctx,
        )
        .await
        .unwrap();
    let mut it = out.content.split_whitespace();
    let pid: i32 = it.next().unwrap().parse().unwrap();
    let pgid: i32 = it.next().unwrap().parse().unwrap();
    assert_eq!(
        pid, pgid,
        "shell is not its own group leader: {}",
        out.content
    );
    assert_ne!(
        pgid,
        unsafe { libc::getpgrp() },
        "shares the caller's group"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn group_kill_refuses_dangerous_ids() {
    for pid in [0u32, 1, u32::MAX] {
        assert!(pgroup::GroupKill::new(pid).is_none(), "{pid}");
    }
    assert!(pgroup::GroupKill::new(4242).is_some());
}

/// A disarmed guard (leader already reaped) must not signal anything.
#[cfg(unix)]
#[tokio::test]
async fn disarmed_group_guard_does_not_signal() {
    let mut c = Command::new("sleep");
    c.arg("30").process_group(0).kill_on_drop(true);
    let mut child = c.spawn().unwrap();
    let pid = child.id().unwrap() as i32;
    let mut g = pgroup::GroupKill::new(pid as u32).unwrap();
    g.disarm();
    drop(g);
    assert!(pid_alive(pid), "disarmed guard killed the group");
    child.start_kill().unwrap();
    let _ = child.wait().await;
}

/// A command that completes normally must not leave the guard armed
/// (it would signal a recycled pid): output and exit code intact.
#[tokio::test]
async fn completed_command_leaves_nothing_behind() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = BashTool::new()
        .execute(json!({"command": "echo a; echo b >&2; exit 0"}), &ctx)
        .await
        .unwrap();
    assert!(!out.is_error);
    assert!(out.content.contains('a') && out.content.contains('b'));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn missing_command_arg_is_error() {
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    let r = BashTool::new().execute(json!({}), &ctx).await;
    assert!(matches!(r, Err(ToolError::InvalidArgs(_))));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A worker's archive variables must not reach the commands it runs: a
/// `cargo test` under a worker would write mocked retries into the real
/// archive. Identity variables stay.
#[tokio::test]
async fn child_does_not_inherit_worker_archive_env() {
    let _env = crate::ScopedVars::set(&[
        ("NANOPI_WORKER_DIR", "/nonexistent/archive"),
        ("NANOPI_TIMELINE_PROC", "p0"),
        ("NANOPI_TIMELINE_DISPATCH", "d0"),
        ("NANOPI_AGENT_ID", "a-keep"),
    ]);
    let dir = tmp();
    let ctx = ToolContext { cwd: dir.clone() };
    let out = BashTool::new()
        .execute(json!({"command": "env"}), &ctx)
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    for name in crate::util::shell::WORKER_ARCHIVE_ENV {
        assert!(
            !out.content
                .lines()
                .any(|l| l.starts_with(&format!("{name}="))),
            "{name} leaked into bash: {}",
            out.content
        );
    }
    assert!(out.content.lines().any(|l| l == "NANOPI_AGENT_ID=a-keep"));
    let _ = std::fs::remove_dir_all(&dir);
}
