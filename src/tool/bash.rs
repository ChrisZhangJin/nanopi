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
//! Timeout: 30 seconds (configurable). On timeout, returns partial output
//! with `is_error: true`.
//!
//! v0.5: bash output goes through stdout+stderr (merged). The full cmd
//! is `<shell> -c "<command>"` with no shell expansion safeguards.

use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::agent::context::ToolSpec;
use crate::tool::{Tool, ToolContext, ToolError, ToolOutput};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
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
        let mut child = Command::new(sh)
            .arg("-c")
            .arg(&cmd)
            .current_dir(&ctx.cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| ToolError::Execution(format!("failed to spawn {sh}: {e}")))?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ToolError::Execution("bash stdout not captured".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ToolError::Execution("bash stderr not captured".into()))?;

        let timeout = self.timeout;
        let max_bytes = self.max_bytes;
        let max_lines = self.max_lines;

        // Keep child ownership on this future: Esc drops it and
        // kill_on_drop terminates the shell. Capture bounded previews and
        // spool overflow as it arrives, before a noisy command can fill RAM.
        let mut output = CapturedOutput::new(max_bytes, max_lines);
        let mut stdout = stdout;
        let mut stderr = stderr;
        let read_and_wait = async {
            let mut out_done = false;
            let mut err_done = false;
            let mut status = None;
            let mut out_chunk = [0u8; 8192];
            let mut err_chunk = [0u8; 8192];
            while !out_done || !err_done || status.is_none() {
                tokio::select! {
                    read = stdout.read(&mut out_chunk), if !out_done => {
                        match read {
                            Ok(0) => out_done = true,
                            Ok(n) => output.push(false, &out_chunk[..n]).await,
                            Err(e) => { out_done = true; output.read_error = Some(e.to_string()); }
                        }
                    }
                    read = stderr.read(&mut err_chunk), if !err_done => {
                        match read {
                            Ok(0) => err_done = true,
                            Ok(n) => output.push(true, &err_chunk[..n]).await,
                            Err(e) => { err_done = true; output.read_error = Some(e.to_string()); }
                        }
                    }
                    waited = child.wait(), if status.is_none() => { status = Some(waited); }
                }
            }
            status.expect("waited for child")
        };
        let (exit_code, failed, timed_out) = match tokio::time::timeout(timeout, read_and_wait)
            .await
        {
            Ok(status) => {
                let status = status.map_err(|e| ToolError::Execution(format!("waitpid: {e}")))?;
                (status.code().unwrap_or(-1), !status.success(), false)
            }
            Err(_) => {
                let _ = child.start_kill();
                (-1, true, true)
            }
        };
        let mut content = output.preview();
        let truncated = output.is_truncated(&content);
        if truncated {
            output.ensure_spill().await;
            content = cap_preview(&content, max_bytes, max_lines);
        }
        let (overflow_path, overflow_truncated) = output.finish_spill(truncated).await;
        let overflow_truncated = overflow_path.is_some()
            && (overflow_truncated || timed_out || output.read_error.is_some());
        if let Some(path) = &overflow_path {
            if overflow_truncated {
                content.push_str(&format!(
                    "\n[output truncated; partial output log (up to {} MiB) at {path}]",
                    MAX_OVERFLOW_BYTES / 1024 / 1024
                ));
            } else {
                content.push_str(&format!(
                    "\n[output truncated; full captured output at {path}]"
                ));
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
        if timed_out {
            content.push_str(&format!("\n[command timed out after {timeout:?}]"));
        }
        crate::diagnostics::emit(crate::diagnostics::Metric::BashOutput, crate::diagnostics::Label::Bash,
            crate::diagnostics::Numbers { bytes: Some(output.stdout.total.saturating_add(output.stderr.total)),
                truncated: Some(truncated), ..Default::default() });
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

// Disk is bounded as well as RAM. After this limit we keep draining the
// pipes (so the child cannot block) and explicitly label the log partial.
const MAX_OVERFLOW_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default)]
struct CapturedStream {
    head: Vec<u8>,
    total: u64,
    newlines: usize,
}

struct OutputSpill {
    path: std::path::PathBuf,
    file: Option<tokio::fs::File>,
    written: usize,
    capped: bool,
    keep: bool,
}

impl Drop for OutputSpill {
    fn drop(&mut self) {
        // A cancelled tool must not leave an unreferenced partial log.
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

    async fn ensure_spill(&mut self) {
        if self.spill.is_some() || self.spill_error.is_some() {
            return;
        }
        let path =
            std::env::temp_dir().join(format!("nanopi-bash-{}.log", crate::util::uuid::v7()));
        // Create and attach the guard before yielding: cancelling an async
        // open could otherwise leave a file created later by its worker.
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(file) => {
                self.spill = Some(OutputSpill {
                    path,
                    file: Some(tokio::fs::File::from_std(file)),
                    written: 0,
                    capped: false,
                    keep: false,
                })
            }
            Err(e) => {
                self.spill_error = Some(e.to_string());
                return;
            }
        }
        // Until the first overflow, the heads contain all captured bytes.
        let out = self.stdout.head.clone();
        let err = self.stderr.head.clone();
        self.spill_bytes(&out).await;
        if !out.is_empty() && !err.is_empty() {
            self.spill_bytes(b"\n").await;
        }
        self.spill_bytes(&err).await;
    }

    async fn spill_bytes(&mut self, bytes: &[u8]) {
        if self.spill_error.is_some() {
            return;
        }
        let Some(spill) = self.spill.as_mut() else {
            return;
        };
        let keep = bytes.len().min(MAX_OVERFLOW_BYTES - spill.written);
        spill.capped |= keep < bytes.len();
        if keep > 0 {
            match spill.file.as_mut().unwrap().write_all(&bytes[..keep]).await {
                Ok(()) => spill.written += keep,
                Err(e) => self.spill_error = Some(e.to_string()),
            }
        }
    }

    async fn push(&mut self, is_stderr: bool, bytes: &[u8]) {
        let total = self
            .stdout
            .total
            .saturating_add(self.stderr.total)
            .saturating_add(bytes.len() as u64);
        let newlines = self.stdout.newlines
            + self.stderr.newlines
            + bytes.iter().filter(|&&b| b == b'\n').count();
        // Conservative line detection; finish discards an unnecessary spill
        // when exactly the permitted number of newline-terminated lines fit.
        if self.spill.is_none() && (total > self.max_bytes as u64 || newlines >= self.max_lines) {
            self.ensure_spill().await;
        }
        self.spill_bytes(bytes).await;
        let stream = if is_stderr {
            &mut self.stderr
        } else {
            &mut self.stdout
        };
        stream.total = stream.total.saturating_add(bytes.len() as u64);
        stream.newlines += bytes.iter().filter(|&&b| b == b'\n').count();
        let keep = bytes.len().min(
            self.max_bytes
                .saturating_add(1)
                .saturating_sub(stream.head.len()),
        );
        stream.head.extend_from_slice(&bytes[..keep]);
    }

    async fn finish_spill(&mut self, needed: bool) -> (Option<String>, bool) {
        let Some(mut spill) = self.spill.take() else {
            return (None, false);
        };
        if !needed {
            return (None, false);
        }
        if let Err(e) = spill.file.as_mut().unwrap().flush().await {
            self.spill_error = Some(e.to_string());
        }
        spill.file.take();
        spill.keep = true;
        (
            Some(spill.path.display().to_string()),
            spill.capped || self.spill_error.is_some(),
        )
    }
}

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
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
    }
    out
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

    #[tokio::test]
    async fn capture_bounds_memory_and_spools_both_streams() {
        let mut output = CapturedOutput::new(30_000, 2000);
        let bytes = vec![b'x'; 8192];
        for _ in 0..256 {
            output.push(false, &bytes).await;
        }
        output.push(true, b"STDERR_END\n").await;
        assert!(output.stdout.head.len() <= 30_001);
        assert!(output.stderr.head.len() <= 30_001);
        assert_eq!(output.stdout.total, 256 * 8192);
        let (path, capped) = output.finish_spill(true).await;
        assert!(!capped);
        let path = path.unwrap();
        let saved = std::fs::read(&path).unwrap();
        assert_eq!(saved.len(), 256 * 8192 + b"STDERR_END\n".len());
        assert!(saved.ends_with(b"STDERR_END\n"));
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn timeout_output_uses_the_same_byte_and_line_caps() {
        let dir = tempfile::tempdir().unwrap();
        let tool = BashTool {
            timeout: Duration::from_millis(400),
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
        assert!(out.content.contains("timed out"));
        assert!(out.content.contains("output truncated"));
        assert!(out.content.len() < 1500);
        assert!(
            out.metadata.as_ref().unwrap()["stdout_bytes"]
                .as_u64()
                .unwrap()
                >= 50_000
        );
        remove_overflow(&out);
    }

    #[tokio::test]
    async fn disk_budget_marks_partial_logs_and_dropped_capture_cleans_up() {
        let mut output = CapturedOutput::new(8, 2);
        output.push(false, b"first line\n").await;
        let path = output.spill.as_ref().unwrap().path.clone();
        // Exercise the boundary without writing a large fixture.
        output.spill.as_mut().unwrap().written = MAX_OVERFLOW_BYTES - 2;
        output.push(false, b"more output").await;
        assert!(output.spill.as_ref().unwrap().capped);
        assert_eq!(output.spill.as_ref().unwrap().written, MAX_OVERFLOW_BYTES);
        drop(output);
        assert!(!path.exists(), "a cancelled capture must not leak its log");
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

    #[tokio::test]
    async fn missing_command_arg_is_error() {
        let dir = tmp();
        let ctx = ToolContext { cwd: dir.clone() };
        let r = BashTool::new().execute(json!({}), &ctx).await;
        assert!(matches!(r, Err(ToolError::InvalidArgs(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
