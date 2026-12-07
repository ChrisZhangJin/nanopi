//! `bash` tool — runs a shell command via `<shell> -c "<command>"`.
//!
//! The shell is resolved once per process by `util::shell` — bash where it
//! exists, `sh` where it does not (bare Android shells, busybox/distroless
//! containers). The tool keeps the name `bash` regardless: it is baked
//! into model priors and into every session transcript on disk, and
//! renaming it per host would make the tool call non-portable across
//! machines for no gain.
//!
//! Output truncation:
//!   - cap at `max_bytes` (default 30 KB)
//!   - cap at `max_lines` (default 2000 lines)
//!   - overflow is stored at `os::tmpdir()/nanopi-bash-<id>.log` and the
//!     tool output references the path so the model can read it.
//!
//! An overflow file is written ONLY when one of those caps actually
//! fires. Output that fits is returned verbatim and leaves nothing
//! behind in the tmpdir.
//!
//! Timeout: 120 seconds by default; the model may pass an integer
//! `timeout_secs` in 1..=3600 per call (anything else is an
//! `InvalidArgs` error, never silently clamped). On timeout, returns
//! partial output with `is_error: true`.
//!
//! Process-group handling (Unix): the shell is started as the leader of
//! its OWN process group, so the caller's group is never signalled. On
//! timeout, and when the call's future is dropped (Esc cancel), SIGKILL
//! goes to that group, which takes descendants that inherited the pipes
//! with it. The signal is sent while the leader is still UNREAPED (its
//! pid cannot be recycled while it is a zombie), and the guard is
//! disarmed the moment the leader is reaped, so a recycled pid/pgid is
//! never signalled. Limits: a descendant that deliberately leaves the
//! group (`setsid`, `setpgid`, double-fork daemons) is not reached, and
//! a background job that closed the pipes and outlived a *normally
//! completed* command is left alone. On Windows there is no group:
//! only the shell itself is killed.
//!
//! v0.5: bash output goes through stdout+stderr (merged). The full cmd
//! is `<shell> -c "<command>"` with no shell expansion safeguards.

use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Command;

use crate::agent::context::ToolSpec;
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
const MIN_TIMEOUT_SECS: u64 = 1;
const MAX_TIMEOUT_SECS: u64 = 3600;
/// Per-stream in-memory capture cap. A 1-hour timeout makes unbounded
/// buffering of a chatty command a real memory risk; past this the rest
/// is read (so the writer never blocks) and counted, not kept.
const MAX_CAPTURE_BYTES: usize = 32 * 1024 * 1024;
/// How long to wait for a SIGKILLed leader to be reaped.
const REAP_GRACE: Duration = Duration::from_secs(2);
/// How long to keep draining already-buffered pipe bytes after a kill.
const POST_KILL_DRAIN: Duration = Duration::from_millis(300);
const DEFAULT_MAX_BYTES: usize = 30_000;
const DEFAULT_MAX_LINES: usize = 2000;

pub struct BashTool {
    timeout: Duration,
    max_bytes: usize,
    max_lines: usize,
}

impl BashTool {
    pub fn new() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            max_bytes: DEFAULT_MAX_BYTES,
            max_lines: DEFAULT_MAX_LINES,
        }
    }
}

impl Default for BashTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for BashTool {
    /// The one built-in that cannot be batched with anything.
    ///
    /// `command` is an opaque shell string, so neither `mutation_key`
    /// nor anything else can say which files it will open — two
    /// concurrent `bash` calls on one file raced and both reported
    /// success, which is the bug
    /// `loop_::parallel_bash_calls_on_one_file_lose_an_update` was
    /// written to document and now pins as fixed.
    fn execution_mode(&self) -> crate::tool::ExecutionMode {
        crate::tool::ExecutionMode::Sequential
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            // The description is built per process rather than being a
            // constant so the POSIX case is stated to the model. Telling
            // it up front that bashisms will not parse is cheaper than
            // letting it emit `[[ ]]` and read back a syntax error.
            description: {
                let sh = crate::util::shell::shell_display();
                let mut d = format!(
                    "Run a shell command via `{sh} -c`. Returns combined stdout+stderr. Output is truncated at 30 KB / 2000 lines; overflow is saved to a temp file."
                );
                if crate::util::shell::is_posix_fallback() {
                    d.push_str(
                        " No bash available on this host: use POSIX sh syntax only — no `[[ ]]`, arrays, `local`, or process substitution.",
                    );
                }
                d
            },
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Shell command to execute."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": MIN_TIMEOUT_SECS,
                        "maximum": MAX_TIMEOUT_SECS,
                        "description": "Optional timeout in seconds, integer 1-3600. Default 120. On timeout the command and, on Unix, its process group are killed and partial output is returned with an error."
                    }
                },
                "required": ["command"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let cmd = args["command"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("command must be a string".into()))?
            .to_string();

        let timeout = match parse_timeout(&args)? {
            Some(secs) => Duration::from_secs(secs),
            None => self.timeout,
        };

        // Per-command sudo policy (`crate::sudo`). A refusal is an
        // in-band error for the model, never a hard failure.
        if let Err(refusal) = crate::sudo::check(&cmd).await {
            return Ok(ToolOutput {
                content: format!("sudo refused: {refusal}"),
                is_error: true,
                metadata: None,
                images: Vec::new(),
            });
        }

        let sh = crate::util::shell::shell();
        let mut command = Command::new(sh);
        command
            .arg("-c")
            .arg(&cmd)
            .current_dir(&ctx.cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .kill_on_drop(true);
        // Own process group (pgid == child pid), set between fork and
        // exec by std — no `unsafe` here. The caller's group is never a
        // kill target.
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|e| ToolError::Execution(format!("failed to spawn {sh}: {e}")))?;

        // Declared AFTER `child` so it drops BEFORE it: on cancel the
        // group is signalled while the leader is still unreaped.
        #[cfg(unix)]
        let mut group = child.id().and_then(pgroup::GroupKill::new);

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ToolError::Execution("bash stdout not captured".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ToolError::Execution("bash stderr not captured".into()))?;

        let max_bytes = self.max_bytes;
        let max_lines = self.max_lines;

        // Race the child against a timeout. Read stdout + stderr + wait
        // INLINE (no `tokio::spawn` for the reader) — a spawned inner
        // task would survive after our future is dropped mid-cancel,
        // leaving `child` alive until the process naturally exited. By
        // keeping `child` on THIS future's stack, a drop propagates:
        // `child` is dropped → `kill_on_drop = true` → SIGKILL. That's
        // what makes Esc cancel a long-running bash command
        // immediately (see `agent/loop_.rs::execute_tool_calls`).
        let (out, err, status) = {
            // Accumulated incrementally rather than via
            // `read_to_string`. That helper buffers internally and only
            // hands the bytes over once the read completes, so
            // cancelling it at the deadline yields an EMPTY string —
            // which is why the timeout branch had nothing to return and
            // the module header's promise of partial output was false.
            let mut out_buf: Vec<u8> = Vec::new();
            let mut err_buf: Vec<u8> = Vec::new();
            let mut out_dropped = 0usize;
            let mut err_dropped = 0usize;
            let mut stdout_reader = BufReader::new(stdout);
            let mut stderr_reader = BufReader::new(stderr);
            // The leader is reaped only AFTER both pipes hit EOF, never
            // concurrently with the drains: if a descendant holds a pipe
            // open past the leader's exit, the leader stays a zombie
            // until the deadline, so its pid (= the group id) cannot be
            // recycled before we signal the group.
            let read_and_wait = async {
                let _ = tokio::join!(
                    drain(&mut stdout_reader, &mut out_buf, &mut out_dropped),
                    drain(&mut stderr_reader, &mut err_buf, &mut err_dropped),
                );
                child.wait().await
            };
            match tokio::time::timeout(timeout, read_and_wait).await {
                Ok(status) => {
                    // Leader reaped: its pid may be recycled from now on.
                    #[cfg(unix)]
                    if let Some(g) = group.as_mut() {
                        g.disarm();
                    }
                    (
                        // Lossy: a command killed mid-character would
                        // otherwise fail the whole tool call over one byte.
                        with_dropped(&out_buf, out_dropped),
                        with_dropped(&err_buf, err_dropped),
                        status,
                    )
                }
                Err(_) => {
                    // Timed out. Kill while the leader is unreaped.
                    #[cfg(unix)]
                    let killed_group = match group.as_ref() {
                        Some(g) => {
                            g.kill();
                            true
                        }
                        None => false,
                    };
                    #[cfg(not(unix))]
                    let killed_group = false;
                    let _ = child.start_kill();
                    // Reap it (bounded), then stop guarding the pid.
                    let reaped = matches!(
                        tokio::time::timeout(REAP_GRACE, child.wait()).await,
                        Ok(Ok(_))
                    );
                    #[cfg(unix)]
                    if reaped {
                        if let Some(g) = group.as_mut() {
                            g.disarm();
                        }
                    }
                    #[cfg(not(unix))]
                    let _ = reaped;
                    // Everything the killed processes wrote before dying
                    // is still in the pipes; take it, bounded in case a
                    // process that escaped the group still holds them.
                    let _ = tokio::time::timeout(POST_KILL_DRAIN, async {
                        tokio::join!(
                            drain(&mut stdout_reader, &mut out_buf, &mut out_dropped),
                            drain(&mut stderr_reader, &mut err_buf, &mut err_dropped),
                        )
                    })
                    .await;

                    // Whatever was read before the deadline is returned
                    // with the notice, which is what the module header
                    // has always promised. Discarding it threw away the
                    // most useful thing about a timeout: a build that
                    // hangs after printing the error explaining why is
                    // the common case, and the model was shown only
                    // "timed out".
                    let out = with_dropped(&out_buf, out_dropped);
                    let err = with_dropped(&err_buf, err_dropped);
                    let mut content = String::new();
                    if !out.is_empty() {
                        content.push_str(&out);
                    }
                    if !err.is_empty() {
                        if !content.is_empty() && !content.ends_with('\n') {
                            content.push('\n');
                        }
                        content.push_str(&err);
                    }
                    if !content.is_empty() && !content.ends_with('\n') {
                        content.push('\n');
                    }
                    content.push_str(&format!("[command timed out after {timeout:?}"));
                    if killed_group {
                        content.push_str("; its process group was killed");
                    }
                    content.push(']');
                    return Ok(ToolOutput {
                        content,
                        is_error: true,
                        images: Vec::new(),
                        metadata: None,
                    });
                }
            }
        };

        let status = status.map_err(|e| ToolError::Execution(format!("waitpid: {e}")))?;
        let mut combined = String::new();
        if !out.is_empty() {
            combined.push_str(&out);
        }
        if !err.is_empty() {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(&err);
        }

        // Truncate by lines first, then by bytes, tracking whether
        // either cap actually fired.
        //
        // Do NOT infer truncation by rebuilding the string and comparing
        // lengths against `combined`. `lines()` drops the trailing
        // newline that virtually every command emits, so `join("\n")`
        // comes back at least one byte short even when nothing was
        // dropped — which made `echo hi` report itself as truncated,
        // spill a 3-byte `nanopi-bash-*.log` into the tmpdir, and tell
        // the model to go read a file holding the output it already had.
        let mut lines_iter = combined.lines();
        let head: Vec<&str> = lines_iter.by_ref().take(max_lines).collect();
        let line_capped = lines_iter.next().is_some();

        let mut truncated = if line_capped {
            head.join("\n")
        } else {
            // Nothing dropped — hand back the output verbatim so the
            // trailing newline and any \r\n survive intact.
            combined.clone()
        };

        let byte_capped = truncated.len() > max_bytes;
        if byte_capped {
            // Walk back to a char boundary first: `String::truncate`
            // panics when the index splits a multi-byte character, so
            // >30 KB of CJK or emoji output would take down the agent.
            let mut cut = max_bytes;
            while cut > 0 && !truncated.is_char_boundary(cut) {
                cut -= 1;
            }
            truncated.truncate(cut);
        }

        let overflow_path = if line_capped || byte_capped {
            Some(write_overflow(&combined).await)
        } else {
            None
        };

        let exit_code = status.code().unwrap_or(-1);
        let is_error = !status.success();

        let content = if let Some(path) = &overflow_path {
            format!("{truncated}\n[output truncated; full output at {path}]")
        } else {
            truncated
        };

        Ok(ToolOutput {
            content,
            is_error,
            images: Vec::new(),
            metadata: Some(json!({
                "exit_code": exit_code,
                "stdout_bytes": out.len(),
                "stderr_bytes": err.len(),
                "overflow_path": overflow_path,
            })),
        })
    }
}

/// `timeout_secs`: absent -> `None`; present -> must be a JSON integer in
/// 1..=3600. Floats (even `5.0`), strings, booleans, `null`, negatives,
/// zero and out-of-range values are rejected, never coerced or clamped.
fn parse_timeout(args: &Value) -> Result<Option<u64>, ToolError> {
    let Some(v) = args.get("timeout_secs") else {
        return Ok(None);
    };
    let bad = || {
        ToolError::InvalidArgs(format!(
            "timeout_secs must be an integer between {MIN_TIMEOUT_SECS} and {MAX_TIMEOUT_SECS} (seconds), got {}",
            describe(v)
        ))
    };
    // `as_u64` is `Some` only for a non-negative JSON integer: floats
    // (even `5.0`), strings, bools, null and negatives all fall through.
    match v.as_u64() {
        Some(n) if (MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&n) => Ok(Some(n)),
        _ => Err(bad()),
    }
}

fn describe(v: &Value) -> String {
    // Numbers and bools are safe to echo; do not echo arbitrary strings.
    match v {
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".into(),
        Value::String(_) => "a string".into(),
        Value::Array(_) => "an array".into(),
        Value::Object(_) => "an object".into(),
    }
}

/// Read `r` to EOF into `buf`, keeping at most `MAX_CAPTURE_BYTES`; the
/// remainder is still read (so the writer never blocks) but only
/// counted in `dropped`. Appends incrementally so a cancelled drain
/// leaves everything read so far in `buf`.
async fn drain<R: AsyncRead + Unpin>(r: &mut R, buf: &mut Vec<u8>, dropped: &mut usize) {
    let mut chunk = [0u8; 8192];
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = MAX_CAPTURE_BYTES.saturating_sub(buf.len());
                let keep = n.min(room);
                buf.extend_from_slice(&chunk[..keep]);
                *dropped += n - keep;
            }
        }
    }
}

fn with_dropped(buf: &[u8], dropped: usize) -> String {
    let mut s = String::from_utf8_lossy(buf).into_owned();
    if dropped > 0 {
        if !s.ends_with('\n') {
            s.push('\n');
        }
        s.push_str(&format!("[{dropped} further bytes of this stream were read but not kept]\n"));
    }
    s
}

#[cfg(unix)]
mod pgroup {
    /// SIGKILLs a process group on drop unless disarmed. The group id is
    /// the leader's pid; it is only valid to signal while the leader is
    /// unreaped, so callers disarm the moment it is reaped.
    pub struct GroupKill {
        pgid: i32,
        armed: bool,
    }

    impl GroupKill {
        /// `None` for pids that would address something other than one
        /// child's group (`kill(-1)` is every process, `kill(0)` is ours).
        pub fn new(pid: u32) -> Option<Self> {
            let pgid = i32::try_from(pid).ok().filter(|p| *p > 1)?;
            Some(Self { pgid, armed: true })
        }

        pub fn kill(&self) {
            if self.armed {
                // SAFETY: plain syscall with a validated pgid > 1; a
                // negative pid targets only that process group.
                unsafe {
                    libc::kill(-self.pgid, libc::SIGKILL);
                }
            }
        }

        pub fn disarm(&mut self) {
            self.armed = false;
        }
    }

    impl Drop for GroupKill {
        fn drop(&mut self) {
            self.kill();
        }
    }
}

async fn write_overflow(content: &str) -> String {
    let mut path = std::env::temp_dir();
    path.push(format!("nanopi-bash-{}.log", crate::util::uuid::v7()));
    let path_str = path.display().to_string();
    let _ = tokio::fs::write(&path, content).await;
    path_str
}

// Ensure Path import doesn't go stale.

#[cfg(test)]
mod tests {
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
        assert_eq!(parse_timeout(&json!({"timeout_secs": 3600})).unwrap(), Some(3600));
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
            assert!(matches!(r, Err(ToolError::InvalidArgs(_))), "{bad} accepted: {r:?}");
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
            .execute(json!({"command": "echo PARTIAL; sleep 20", "timeout_secs": 1}), &ctx)
            .await
            .unwrap();
        assert!(t0.elapsed() < Duration::from_secs(10), "took {:?}", t0.elapsed());
        assert!(out.is_error);
        assert!(out.content.contains("PARTIAL"), "{:?}", out.content);
        assert!(out.content.contains("timed out after 1s"), "{:?}", out.content);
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
        assert!(t0.elapsed() < Duration::from_secs(10), "hung {:?}", t0.elapsed());
        assert!(out.is_error);
        assert!(out.content.contains("OUT_BEFORE") && out.content.contains("ERR_BEFORE"), "{:?}", out.content);
        assert!(out.content.contains("timed out"));
        let pid = read_pid(&pidf).await;
        assert!(wait_dead(pid).await, "descendant {pid} survived the timeout");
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
        assert!(wait_dead(pid).await, "descendant {pid} survived cancellation");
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
            .execute(json!({"command": "echo $$ $(ps -o pgid= -p $$ | tr -d ' ')"}), &ctx)
            .await
            .unwrap();
        let mut it = out.content.split_whitespace();
        let pid: i32 = it.next().unwrap().parse().unwrap();
        let pgid: i32 = it.next().unwrap().parse().unwrap();
        assert_eq!(pid, pgid, "shell is not its own group leader: {}", out.content);
        assert_ne!(pgid, unsafe { libc::getpgrp() }, "shares the caller's group");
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
}
