use super::*;

/// Resolve a plugin-supplied path, refusing anything outside `cwd`.
///
/// Unlike the built-in `read` tool — which deliberately has no cwd
/// guard, on the reasoning that the model can shell out anyway (see
/// the comment on `tool/read.rs::resolve_path`) — a plugin has no
/// shell. Here the boundary is a real constraint rather than security
/// theater, so it is enforced.
///
/// Both sides are canonicalized before comparison. Comparing raw paths
/// would accept `<cwd>/../../etc/passwd`, which *is* literally
/// prefixed by cwd; canonicalizing also collapses symlinks pointing
/// outward.
pub(super) fn resolve_readable(cwd: &Path, requested: &str) -> Result<PathBuf, String> {
    let joined = if Path::new(requested).is_absolute() {
        PathBuf::from(requested)
    } else {
        cwd.join(requested)
    };

    // Canonicalization needs the file to exist. A missing file is
    // reported as such rather than as a containment failure, so the
    // plugin author can tell the two apart.
    let real = std::fs::canonicalize(&joined)
        .map_err(|e| format!("cannot resolve {}: {e}", joined.display()))?;
    let real_cwd = std::fs::canonicalize(cwd)
        .map_err(|e| format!("cannot resolve working directory: {e}"))?;

    if !real.starts_with(&real_cwd) {
        return Err(format!(
            "path escapes the working directory: {}",
            real.display()
        ));
    }

    // Containment is not the only thing that matters: the read itself
    // has to be able to finish. `read_to_string` on a FIFO with no
    // writer blocks forever, and nothing can interrupt it — the epoch
    // deadline instruments guest code, so it cannot reach a host
    // function that is parked in a syscall. One `mkfifo` inside the
    // working directory would hang the turn, leak the blocking thread,
    // and hold this plugin's bridge lock for the life of the process.
    // Character devices (`/dev/zero`) are the unbounded-length version
    // of the same problem.
    let meta = std::fs::metadata(&real)
        .map_err(|e| format!("cannot stat {}: {e}", real.display()))?;
    if !meta.is_file() {
        return Err(format!("not a regular file: {}", real.display()));
    }
    // Read size is capped for the same reason the HTTP body is: the
    // guest allocates from a 1 MiB arena, so a larger payload is a
    // guest trap, and buffering it host-side first is wasted memory on
    // a machine that may not have much.
    if meta.len() > MAX_HOST_READ_BYTES {
        return Err(format!(
            "file too large ({} bytes, limit {MAX_HOST_READ_BYTES})",
            meta.len()
        ));
    }
    Ok(real)
}

/// Ceiling on what `host-fs-read` and `host-http-get` hand back.
/// Matches the example guest's arena, which is the real constraint.
pub(super) const MAX_HOST_READ_BYTES: u64 = 1 << 20;
