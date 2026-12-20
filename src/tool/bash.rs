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
        crate::util::shell::scrub_worker_archive_env(&mut command);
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
    pub(crate) fn create_with_cap(path: std::path::PathBuf, cap: usize) -> std::io::Result<Self> {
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
        file.write_all(&bytes[..keep]).map_err(|e| e.to_string())?;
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
        // No separator: the log holds exactly the captured bytes (its size
        // is `stdout_bytes + stderr_bytes`), like every later append. A
        // separator here appeared only when stderr happened to be read
        // before the cap fired — a timing-dependent extra byte.
        self.spill_bytes(&out);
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
        let keep = bytes.len().min(
            max_bytes
                .saturating_add(1)
                .saturating_sub(stream.head.len()),
        );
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
mod tests;
