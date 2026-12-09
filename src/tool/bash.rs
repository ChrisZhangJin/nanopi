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
//! Memory and disk are both bounded: each stream keeps only a preview
//! of about `max_bytes` in RAM, and the overflow log (mode 0600) is
//! streamed as output arrives and capped at 64 MiB, after which the
//! pipes are still drained and the log is labelled partial. A call that
//! is cancelled (future dropped) deletes its log.
//!
//! Timeout: 120 seconds by default; the model may pass an integer
//! `timeout_secs` in 1..=3600 per call (anything else is an
//! `InvalidArgs` error, never silently clamped). On timeout, returns
//! partial output with `is_error: true`, under the same caps and with
//! the same metadata (plus `timed_out: true`) as a normal result.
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
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::agent::context::ToolSpec;
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
const MIN_TIMEOUT_SECS: u64 = 1;
const MAX_TIMEOUT_SECS: u64 = 3600;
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
        //
        // Output is captured incrementally into `CapturedOutput`: a
        // bounded preview per stream stays in memory and everything is
        // spooled to a size-capped temp file once a cap fires, so a
        // chatty command under a 1-hour timeout can fill neither RAM
        // nor the disk. Being incremental, a cancelled drain leaves
        // everything read so far in `output` — which is what lets the
        // timeout branch return partial output at all.
        let mut output = CapturedOutput::new(max_bytes, max_lines);
        let mut stdout = stdout;
        let mut stderr = stderr;
        let (status, timed_out, killed_group) = {
            // The leader is reaped only AFTER both pipes hit EOF, never
            // concurrently with the drains: if a descendant holds a pipe
            // open past the leader's exit, the leader stays a zombie
            // until the deadline, so its pid (= the group id) cannot be
            // recycled before we signal the group.
            let read_and_wait = async {
                drain(&mut stdout, &mut stderr, &mut output).await;
                child.wait().await
            };
            match tokio::time::timeout(timeout, read_and_wait).await {
                Ok(status) => {
                    // Leader reaped: its pid may be recycled from now on.
                    #[cfg(unix)]
                    if let Some(g) = group.as_mut() {
                        g.disarm();
                    }
                    (Some(status), false, false)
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
                    let _ = tokio::time::timeout(
                        POST_KILL_DRAIN,
                        drain(&mut stdout, &mut stderr, &mut output),
                    )
                    .await;
                    (None, true, killed_group)
                }
            }
        };

        // Whatever was read before a deadline is returned with the
        // notice — a build that hangs after printing the error explaining
        // why is the common shape of a timeout. It goes through the SAME
        // byte/line caps and spill as a normal result: returning it raw
        // handed the model up to two full capture buffers.
        let (exit_code, failed) = match status {
            Some(status) => {
                let status = status.map_err(|e| ToolError::Execution(format!("waitpid: {e}")))?;
                (status.code().unwrap_or(-1), !status.success())
            }
            None => (-1, true),
        };

        // Truncation is decided from the capture counters, never by
        // rebuilding the string and comparing lengths: `lines()` drops
        // the trailing newline, so `echo hi` once reported itself as
        // truncated and spilled a 3-byte log.
        let preview = output.preview();
        let truncated = output.is_truncated(&preview);
        let mut content = if truncated {
            output.ensure_spill();
            cap_preview(&preview, max_bytes, max_lines)
        } else {
            // Nothing dropped — verbatim, so the trailing newline and
            // any \r\n survive intact.
            preview
        };
        let (overflow_path, overflow_truncated) = output.finish_spill(truncated);
        if let Some(path) = &overflow_path {
            if overflow_truncated {
                content.push_str(&format!(
                    "\n[output truncated; partial output log (first {} MiB) at {path}]",
                    MAX_OVERFLOW_BYTES / 1024 / 1024
                ));
            } else {
                content.push_str(&format!("\n[output truncated; full output at {path}]"));
            }
        } else if truncated {
            content.push_str("\n[output truncated; overflow log unavailable]");
        }
        if let Some(error) = &output.spill_error {
            content.push_str(&format!(
                "\n[overflow log incomplete: {}]",
                crate::provider::retry::flatten_error_body(error, 160)
            ));
        }
        if let Some(error) = &output.read_error {
            content.push_str(&format!(
                "\n[output read failed: {}]",
                crate::provider::retry::flatten_error_body(error, 160)
            ));
        }
        crate::diagnostics::emit(
            crate::diagnostics::Metric::BashOutput,
            crate::diagnostics::Label::Bash,
            crate::diagnostics::Numbers {
                bytes: Some(output.stdout.total.saturating_add(output.stderr.total)),
                items: overflow_path.as_ref().map(|_| 1),
                truncated: Some(truncated || overflow_truncated || timed_out),
                ..Default::default()
            },
        );
        if timed_out {
            if !content.is_empty() && !content.ends_with('\n') {
                content.push('\n');
            }
            content.push_str(&format!("[command timed out after {timeout:?}"));
            if killed_group {
                content.push_str("; its process group was killed");
            }
            content.push(']');
        }

        Ok(ToolOutput {
            content,
            is_error: failed || output.read_error.is_some(),
            images: Vec::new(),
            metadata: Some(json!({
                "exit_code": exit_code,
                "stdout_bytes": output.stdout.total,
                "stderr_bytes": output.stderr.total,
                "overflow_path": overflow_path,
                "overflow_truncated": overflow_truncated,
                "timed_out": timed_out,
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

/// Read both pipes to EOF into `output`. Only the two reads are raced —
/// never `child.wait()`, which the caller runs strictly afterwards.
/// `read` on a child pipe is cancel-safe and `CapturedOutput::push` is
/// synchronous, so cancelling this future (timeout, Esc) at any await
/// point loses no byte that was already read: it is in `output`.
/// A read error ends that stream and is reported, not swallowed.
async fn drain<O, E>(stdout: &mut O, stderr: &mut E, output: &mut CapturedOutput)
where
    O: AsyncRead + Unpin,
    E: AsyncRead + Unpin,
{
    let mut out_chunk = [0u8; 8192];
    let mut err_chunk = [0u8; 8192];
    while !output.stdout.eof || !output.stderr.eof {
        tokio::select! {
            read = stdout.read(&mut out_chunk), if !output.stdout.eof => match read {
                Ok(0) => output.stdout.eof = true,
                Ok(n) => output.push(false, &out_chunk[..n]),
                Err(e) => {
                    output.stdout.eof = true;
                    output.read_error = Some(e.to_string());
                }
            },
            read = stderr.read(&mut err_chunk), if !output.stderr.eof => match read {
                Ok(0) => output.stderr.eof = true,
                Ok(n) => output.push(true, &err_chunk[..n]),
                Err(e) => {
                    output.stderr.eof = true;
                    output.read_error = Some(e.to_string());
                }
            },
        }
    }
}

/// Disk is bounded as well as RAM. Past this the pipes are still drained
/// (so the writer never blocks) and the log is labelled partial.
pub(crate) const MAX_OVERFLOW_BYTES: usize = 64 * 1024 * 1024;

/// One stream's capture: a preview of at most `max_bytes + 1` bytes (one
/// past the cap, so "exactly at the cap" and "over it" stay
/// distinguishable) plus counters for everything read.
#[derive(Default)]
struct CapturedStream {
    head: Vec<u8>,
    total: u64,
    newlines: usize,
    eof: bool,
}

/// The overflow log: a private (0600) file holding every captured byte,
/// capped at [`MAX_OVERFLOW_BYTES`], deleted on drop unless someone
/// claimed it with [`OutputSpill::close`].
///
/// `bash` names it `nanopi-bash-<id>.log` in the tmpdir and keeps the
/// path so the model can read the full output; a cancelled call (future
/// dropped) leaves nothing behind. The job manager (`tool::job`) reuses
/// the same primitive for a job's output file, so the 0600 mode, the
/// disk cap and the "partial log" flag are the same rules in both
/// places instead of two copies.
pub(crate) struct OutputSpill {
    path: std::path::PathBuf,
    file: Option<std::fs::File>,
    written: usize,
    capped: bool,
    keep: bool,
    cap: usize,
}

impl OutputSpill {
    /// Create the log at `path` (mode 0600, never reusing an existing
    /// file) with the default [`MAX_OVERFLOW_BYTES`] disk cap.
    pub(crate) fn create(path: std::path::PathBuf) -> std::io::Result<Self> {
        Self::create_with_cap(path, MAX_OVERFLOW_BYTES)
    }

    /// Same, with an explicit cap (tests, and the job manager passing
    /// its own budget through).
    pub(crate) fn create_with_cap(
        path: std::path::PathBuf,
        cap: usize,
    ) -> std::io::Result<Self> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&path)?;
        Ok(Self {
            path,
            file: Some(file),
            written: 0,
            capped: false,
            keep: false,
            cap,
        })
    }

    /// Append as much of `bytes` as the disk budget allows; the rest is
    /// counted as lost (`capped`), never silently. Past the cap the
    /// caller keeps draining the pipe but stops writing.
    pub(crate) fn append(&mut self, bytes: &[u8]) -> Result<(), String> {
        use std::io::Write;
        let keep = bytes.len().min(self.cap.saturating_sub(self.written));
        self.capped |= keep < bytes.len();
        if keep == 0 {
            return Ok(());
        }
        let Some(file) = self.file.as_mut() else {
            return Ok(());
        };
        file.write_all(&bytes[..keep])
            .map_err(|e| e.to_string())?;
        self.written += keep;
        Ok(())
    }

    /// Bytes actually on disk.
    pub(crate) fn written(&self) -> usize {
        self.written
    }

    /// Whether some byte read from the pipe never made it to disk.
    pub(crate) fn capped(&self) -> bool {
        self.capped
    }

    /// Path of the log (the caller is about to name it in a result).
    pub(crate) fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Flush and stop writing, keeping the file after the guard drops
    /// (the caller is about to hand its path out).
    pub(crate) fn close(&mut self) -> Result<(), String> {
        use std::io::Write;
        let Some(mut file) = self.file.take() else {
            return Ok(());
        };
        let flushed = file.flush().map_err(|e| e.to_string());
        self.keep = true;
        flushed
    }
}

impl Drop for OutputSpill {
    fn drop(&mut self) {
        self.file.take();
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

struct CapturedOutput {
    stdout: CapturedStream,
    stderr: CapturedStream,
    max_bytes: usize,
    max_lines: usize,
    spill: Option<OutputSpill>,
    spill_error: Option<String>,
    read_error: Option<String>,
}

impl CapturedOutput {
    fn new(max_bytes: usize, max_lines: usize) -> Self {
        Self {
            stdout: CapturedStream::default(),
            stderr: CapturedStream::default(),
            max_bytes,
            max_lines,
            spill: None,
            spill_error: None,
            read_error: None,
        }
    }

    /// stdout then stderr, separated by a newline when both are present.
    /// Lossy: a command killed mid-character would otherwise fail the
    /// whole tool call over one byte.
    fn preview(&self) -> String {
        let mut text = String::from_utf8_lossy(&self.stdout.head).into_owned();
        if !self.stderr.head.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&String::from_utf8_lossy(&self.stderr.head));
        }
        text
    }

    fn is_truncated(&self, preview: &str) -> bool {
        self.stdout.total > self.stdout.head.len() as u64
            || self.stderr.total > self.stderr.head.len() as u64
            || preview.len() > self.max_bytes
            || preview.lines().count() > self.max_lines
    }

    /// Create the overflow log (once) and seed it with what the previews
    /// hold — until the first spill they hold every byte read.
    ///
    /// Synchronous on purpose: with no await point, a timeout or Esc can
    /// never cut a capture step in half (a byte counted but not logged,
    /// or a created file without its guard). Writes are page-cache sized
    /// and the total is capped at `MAX_OVERFLOW_BYTES`.
    fn ensure_spill(&mut self) {
        if self.spill.is_some() || self.spill_error.is_some() {
            return;
        }
        let path =
            std::env::temp_dir().join(format!("nanopi-bash-{}.log", crate::util::uuid::v7()));
        match OutputSpill::create(path) {
            Ok(spill) => self.spill = Some(spill),
            Err(e) => {
                self.spill_error = Some(e.to_string());
                return;
            }
        }
        let out = std::mem::take(&mut self.stdout.head);
        let err = std::mem::take(&mut self.stderr.head);
        self.spill_bytes(&out);
        if !out.is_empty() && !err.is_empty() {
            self.spill_bytes(b"\n");
        }
        self.spill_bytes(&err);
        self.stdout.head = out;
        self.stderr.head = err;
    }

    fn spill_bytes(&mut self, bytes: &[u8]) {
        if self.spill_error.is_some() {
            return;
        }
        let Some(spill) = self.spill.as_mut() else {
            return;
        };
        if let Err(e) = spill.append(bytes) {
            self.spill_error = Some(e);
        }
    }

    /// Account for one chunk: bounded preview in memory, everything to
    /// the log once a cap could fire.
    fn push(&mut self, is_stderr: bool, bytes: &[u8]) {
        let chunk_newlines = bytes.iter().filter(|&&b| b == b'\n').count();
        let total = self
            .stdout
            .total
            .saturating_add(self.stderr.total)
            .saturating_add(bytes.len() as u64);
        // Timeline: output growth is progress for the running `tool` span
        // (design §1.2 `out_bytes`). The rate limit lives in the writer, so
        // this is one relaxed load per read outside a worker.
        crate::agent::worker_timeline::command_output(total);
        let newlines = self.stdout.newlines + self.stderr.newlines + chunk_newlines;
        // Conservative: `finish_spill(false)` deletes an unneeded log
        // when exactly `max_lines` newline-terminated lines fit.
        if self.spill.is_none() && (total > self.max_bytes as u64 || newlines >= self.max_lines) {
            self.ensure_spill();
        }
        self.spill_bytes(bytes);
        let max_bytes = self.max_bytes;
        let stream = if is_stderr {
            &mut self.stderr
        } else {
            &mut self.stdout
        };
        stream.total = stream.total.saturating_add(bytes.len() as u64);
        stream.newlines += chunk_newlines;
        let keep = bytes
            .len()
            .min(max_bytes.saturating_add(1).saturating_sub(stream.head.len()));
        stream.head.extend_from_slice(&bytes[..keep]);
    }

    /// Keep the log (and return its path) only when the result was
    /// actually truncated; otherwise it is deleted. The flag says the log
    /// is partial (disk budget hit or a write failed).
    fn finish_spill(&mut self, needed: bool) -> (Option<String>, bool) {
        let Some(mut spill) = self.spill.take() else {
            return (None, false);
        };
        if !needed {
            return (None, false);
        }
        if let Err(e) = spill.close() {
            self.spill_error = Some(e);
        }
        (
            Some(spill.path().display().to_string()),
            spill.capped() || self.spill_error.is_some(),
        )
    }
}

/// Lines first, then bytes, never splitting a UTF-8 character
/// (`String::truncate` panics off a char boundary, so >30 KB of CJK
/// output would take the agent down).
fn cap_preview(text: &str, max_bytes: usize, max_lines: usize) -> String {
    let mut lines = text.lines();
    let head: Vec<&str> = lines.by_ref().take(max_lines).collect();
    let mut out = if lines.next().is_some() {
        head.join("\n")
    } else {
        text.to_owned()
    };
    if out.len() > max_bytes {
        let mut end = max_bytes;
        while end > 0 && !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
    }
    out
}

#[cfg(unix)]
pub(crate) mod pgroup {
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
            self.signal(libc::SIGKILL);
        }

        /// Send one signal to the group. Same rule as [`GroupKill::kill`]:
        /// only while the leader is unreaped, so the pgid cannot have been
        /// recycled. The job manager uses this for its SIGTERM-then-
        /// SIGKILL grace period; `bash` only ever sends SIGKILL.
        pub fn signal(&self, sig: i32) {
            if self.armed {
                // SAFETY: plain syscall with a validated pgid > 1; a
                // negative pid targets only that process group.
                unsafe {
                    libc::kill(-self.pgid, sig);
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
        assert!(out.content.contains("output truncated"), "{:?}", out.content);
        assert!(out.content.len() < 1500, "len {}", out.content.len());
        let meta = out.metadata.as_ref().expect("timeout carries metadata");
        assert_eq!(meta["timed_out"], true);
        assert_eq!(meta["exit_code"], -1);
        assert!(meta["stdout_bytes"].as_u64().unwrap() >= 50_000);
        let path = meta["overflow_path"].as_str().expect("spill path");
        assert!(out.content.contains(path), "path must be shown to the model");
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
        assert!(out.content.contains(&format!("full output at {path}")), "{}", &out.content[out.content.len().saturating_sub(200)..]);
        let saved = std::fs::read_to_string(&path).unwrap();
        // stdout/stderr are separate pipes drained concurrently, so ERR_TAIL's position vs stdout is not asserted.
        let stdout: String = (1..=5000).map(|n| format!("{n}\n")).collect();
        let stdout_only = saved.replacen("ERR_TAIL\n", "", 1);
        assert!(saved.starts_with("1\n2\n"));
        assert!(saved.contains("\n5000\n"));
        assert_eq!(saved.matches("ERR_TAIL\n").count(), 1);
        assert_eq!(stdout_only, stdout, "every stdout line, in order");
        assert_eq!(meta["stdout_bytes"].as_u64().unwrap(), stdout.len() as u64);
        assert_eq!(meta["stderr_bytes"].as_u64().unwrap(), "ERR_TAIL\n".len() as u64);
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
