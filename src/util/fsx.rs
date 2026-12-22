//! Filesystem helpers shared by the stores that replace files in place.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Write `bytes` to `path` atomically: temp file in the same directory,
/// fsync, copy permissions of the existing target, rename over it. The
/// temp file is removed on any error.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    replace(path, bytes, None)
}

/// Like [`atomic_write`], but the file is always owner-only (`0600` on
/// unix) — for state that may hold prompts, tokens or other private text.
/// The mode of an existing target is not copied.
pub fn atomic_write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    replace(path, bytes, Some(0o600))
}

/// Create `dir` and any missing parents, owner-only (`0700` on unix).
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
}

fn temp_beside(path: &Path) -> PathBuf {
    temp_beside_tagged(path, "nanopi")
}

/// Unique hidden temp name next to `path`: `.<name>.<tag>-<pid>-<nanos>.tmp`.
/// Same directory, so a rename onto `path` stays on one filesystem.
pub(crate) fn temp_beside_tagged(path: &Path, tag: &str) -> PathBuf {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dir.join(format!(".{name}.{tag}-{}-{nanos}.tmp", std::process::id()))
}

fn replace(path: &Path, bytes: &[u8], private: Option<u32>) -> std::io::Result<()> {
    let tmp = temp_beside(path);
    let result = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(mode) = private {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        if private.is_none() {
            if let Ok(meta) = std::fs::metadata(path) {
                std::fs::set_permissions(&tmp, meta.permissions())?;
            }
        }
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests;
