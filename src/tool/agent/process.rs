use super::*;

/// Max bytes of child stdout retained (T-01-11). A larger envelope is
/// treated as unparseable rather than buffered without bound.
pub(super) const STDOUT_CAP: usize = 8 * 1024 * 1024;
/// Max bytes of child stderr retained — the *tail* is kept.
pub(super) const STDERR_TAIL: usize = 64 * 1024;
/// How long to keep draining pipes after the child exits (WR-04).
pub(super) const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// The executable (plus leading args) used to launch a child. Defaults
/// to the running binary; tests substitute `sh -c ...`.
#[derive(Debug, Clone)]
pub struct ChildProgram {
    pub program: PathBuf,
    pub leading_args: Vec<String>,
}

impl Default for ChildProgram {
    fn default() -> Self {
        Self {
            program: nanopi_invocation(),
            leading_args: Vec::new(),
        }
    }
}

impl ChildProgram {
    pub fn command(&self) -> Command {
        let mut c = Command::new(&self.program);
        c.args(&self.leading_args);
        c
    }
}

/// Human name for a common signal number.
///
/// Unix-only: its sole caller sits inside a `cfg(unix)` block (a
/// process cannot be "killed by a signal" on Windows), so without this
/// gate it is dead code there and trips `-D warnings` in CI.
#[cfg(unix)]
pub(super) fn signal_name(sig: i32) -> &'static str {
    match sig {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        6 => "SIGABRT",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        15 => "SIGTERM",
        _ => "signal",
    }
}

/// In-band failure result: never an `Err`, so one child's fault cannot
/// abort the parent turn or its siblings.
pub(super) fn failed_output(reason: &str, stderr_tail: &str) -> ToolOutput {
    let tail = stderr_tail.trim();
    let content = if tail.is_empty() {
        format!("Agent failed: {reason}")
    } else {
        format!("Agent failed: {reason}\n--- stderr (tail) ---\n{tail}")
    };
    ToolOutput {
        content,
        is_error: true,
        metadata: Some(json!({
            "status": "failed",
            "error": reason,
            "stderr_tail": tail,
        })),
        images: Vec::new(),
    }
}

/// Read `r` to EOF keeping at most `cap` bytes (head). Returns whether
/// anything was dropped.
pub(super) async fn drain_head<R: tokio::io::AsyncRead + Unpin>(
    r: R,
    buf: &mut Vec<u8>,
    cap: usize,
) -> bool {
    let mut r = BufReader::new(r);
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => return truncated,
            Ok(n) => {
                let room = cap.saturating_sub(buf.len());
                if n > room {
                    truncated = true;
                }
                buf.extend_from_slice(&chunk[..n.min(room)]);
            }
        }
    }
}

/// Read `r` to EOF keeping only the last `cap` bytes.
pub(super) async fn drain_tail<R: tokio::io::AsyncRead + Unpin>(
    r: R,
    buf: &mut Vec<u8>,
    cap: usize,
) {
    let mut r = BufReader::new(r);
    let mut chunk = [0u8; 8192];
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > cap {
                    let excess = buf.len() - cap;
                    buf.drain(..excess);
                }
            }
        }
    }
}

/// Spawn a child and collect its `-p --output json` envelope. Every
/// fault (spawn error, non-zero exit, signal, timeout, garbage stdout)
/// maps to an in-band `failed_output`; this never returns `Err`.
/// `on_pid` is invoked with the child pid right after spawn (used to
/// record it in the registry). When `interrupt` resolves while the child
/// runs, its process group gets one SIGINT.
pub(super) async fn spawn_and_collect_with(
    mut command: Command,
    timeout: Duration,
    interrupt: impl std::future::Future<Output = ()>,
    on_pid: impl FnOnce(u32),
) -> ToolOutput {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Unix: no `kill_on_drop` — the `ChildGuard` below kills the whole
    // group on drop (cancel, timeout) anyway, and unlike `kill_on_drop` it
    // can be told to spare a child handed off by `detach_all` (Q2a).
    // Elsewhere the guard is a no-op, so keep tokio's kill.
    #[cfg(not(unix))]
    command.kill_on_drop(true);
    // RT-03: own process group, so a terminal SIGINT aimed at the parent's
    // foreground group does not reach the child, and the guard can kill
    // the child together with anything it backgrounded.
    #[cfg(unix)]
    command.process_group(0);

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => return failed_output(&format!("failed to spawn agent: {e}"), ""),
    };
    let pid = child.id();
    // Kills the whole group if this future is dropped (cancel) or times out.
    let guard = ChildGuard::new(pid);
    if let Some(pid) = pid {
        on_pid(pid);
    }

    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return failed_output("agent stdio not captured", "");
    };

    let mut out_buf = Vec::new();
    let mut err_buf = Vec::new();
    // `Ok(status)` = reaped normally; `Err(reason)` = failure already mapped.
    let (outcome, out_truncated) = {
        let drains = async {
            let (t, _) = tokio::join!(
                drain_head(stdout, &mut out_buf, STDOUT_CAP),
                drain_tail(stderr, &mut err_buf, STDERR_TAIL)
            );
            t
        };
        tokio::pin!(drains);
        let mut drained: Option<bool> = None;
        // Wait for the leader to exit WITHOUT reaping it (WR-03): the
        // zombie keeps the pgid reserved, so the group sweep below cannot
        // hit an unrelated group that reused the id.
        let waited = tokio::time::timeout(timeout, async {
            // The child is not reaped before this block ends, so `pid`
            // cannot name another process when the signal is sent.
            let exit = async {
                let exited = wait_exited(&mut child, pid);
                tokio::pin!(exited);
                tokio::select! {
                    biased;
                    r = &mut exited => return r,
                    _ = interrupt => {}
                }
                if let Some(pid) = pid {
                    crate::agent_registry::interrupt_group(pid);
                }
                exited.await
            };
            tokio::pin!(exit);
            tokio::select! {
                t = &mut drains => {
                    drained = Some(t);
                    (&mut exit).await
                }
                r = &mut exit => r,
            }
        })
        .await;
        match waited {
            Err(_) => {
                // A detached child (Q2a) is no longer ours to time out.
                let detached = pid.is_some_and(crate::agent_registry::is_detached_pgid);
                drop(guard); // SIGKILL the group (unless detached)
                if !detached {
                    let _ = child.start_kill();
                    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                }
                (
                    Err(format!("timed out after {}s", timeout.as_secs_f64())),
                    false,
                )
            }
            Ok(Err(e)) => (Err(format!("waiting for agent: {e}")), false),
            Ok(Ok(())) => {
                // WR-04: the leader is gone. Something it spawned may
                // still hold the pipes open; give the drains a short
                // grace period instead of waiting out the full timeout.
                if drained.is_none() {
                    drained = tokio::time::timeout(DRAIN_GRACE, &mut drains).await.ok();
                }
                // Sweep stray grandchildren while the zombie still owns
                // the pgid, then let the drains see EOF and reap.
                drop(guard);
                if drained.is_none() {
                    drained = tokio::time::timeout(DRAIN_GRACE, &mut drains).await.ok();
                }
                match child.wait().await {
                    Ok(s) => (Ok(s), drained.unwrap_or(false)),
                    Err(e) => (Err(format!("waiting for agent: {e}")), false),
                }
            }
        }
    };

    let stderr_tail = String::from_utf8_lossy(&err_buf).to_string();
    let status = match outcome {
        Ok(s) => s,
        Err(reason) => return failed_output(&reason, &stderr_tail),
    };

    if !status.success() {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(sig) = status.signal() {
                return failed_output(
                    &format!("killed by signal {sig} ({})", signal_name(sig)),
                    &stderr_tail,
                );
            }
        }
        // CR-02: a JSON-mode child that fails prints a `status: failed`
        // envelope and exits 1. Prefer that envelope (it carries the real
        // error, agent_id and report_path) over the bare exit code.
        if !out_truncated {
            if let Ok(env) =
                serde_json::from_str::<JsonEnvelope>(String::from_utf8_lossy(&out_buf).trim())
            {
                if env.status.as_deref() == Some("failed") {
                    return envelope_output(env, &stderr_tail);
                }
                // Interrupted (a model transfer does this): still a failed
                // run, but the tokens it spent must be accounted for.
                if env.status.as_deref() == Some("interrupted") {
                    let code = status.code().unwrap_or(1);
                    let mut out = failed_output(&format!("exit code {code}"), &stderr_tail);
                    if let Some(meta) = &mut out.metadata {
                        meta["usage"] = env.usage;
                    }
                    return out;
                }
            }
        }
        let code = status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "unknown".into());
        return failed_output(&format!("exit code {code}"), &stderr_tail);
    }
    if out_truncated {
        return failed_output("unparseable output (stdout exceeded 8 MiB)", &stderr_tail);
    }

    let stdout_str = String::from_utf8_lossy(&out_buf);
    let env: JsonEnvelope = match serde_json::from_str(stdout_str.trim()) {
        Ok(e) => e,
        Err(e) => return failed_output(&format!("unparseable output: {e}"), &stderr_tail),
    };
    envelope_output(env, &stderr_tail)
}

/// Resolve once the child has exited. On unix this uses
/// `waitid(WNOWAIT)` so the child is left as a zombie (not reaped) and
/// its pid/pgid cannot be reused until `child.wait()` is called.
pub(super) async fn wait_exited(
    child: &mut tokio::process::Child,
    pid: Option<u32>,
) -> std::io::Result<()> {
    #[cfg(unix)]
    if let Some(pid) = pid {
        return tokio::task::spawn_blocking(move || loop {
            // SAFETY: zeroed siginfo_t is a valid out-parameter for waitid.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let r = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if r == 0 {
                return Ok(());
            }
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e);
            }
        })
        .await
        .map_err(std::io::Error::other)?;
    }
    let _ = pid;
    child.wait().await.map(|_| ())
}

/// Map a parsed child envelope to the tool result.
pub(super) fn envelope_output(env: JsonEnvelope, stderr_tail: &str) -> ToolOutput {
    let status = match env.status.as_deref() {
        Some(s) => s.to_string(),
        None if env.finish_reason == "error" => "failed".into(),
        None => "completed".into(),
    };
    if status == "failed" {
        let reason = env
            .error
            .clone()
            .unwrap_or_else(|| "child reported failure".into());
        let mut out = failed_output(&reason, stderr_tail);
        if let Some(m) = out.metadata.as_mut() {
            m["agent_id"] = json!(env.agent_id);
            m["report_path"] = json!(env.report_path);
            m["model"] = json!(env.model);
            m["account"] = json!(env.account);
            m["error_kind"] = json!(env.error_kind);
            m["usage"] = env.usage;
        }
        return out;
    }
    let text = final_assistant_text(&env);
    let mut content = if text.trim().is_empty() {
        "(agent produced no output)".to_string()
    } else {
        text
    };
    if status == "limit_reached" {
        let limit = env.limit.clone().unwrap_or_else(|| "limit".into());
        content = format!("[agent stopped: {limit} reached]\n\n{content}");
    }
    ToolOutput {
        content,
        is_error: false,
        metadata: Some(json!({
            "status": status,
            "limit": env.limit,
            "agent_id": env.agent_id,
            "report_path": env.report_path,
            "session_id": env.session_id,
            "model": env.model,
            "account": env.account,
            "error_kind": env.error_kind,
            "finish_reason": env.finish_reason,
            "duration_ms": env.duration_ms,
            "usage": env.usage,
        })),
        images: Vec::new(),
    }
}
