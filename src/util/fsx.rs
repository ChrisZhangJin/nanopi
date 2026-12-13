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
    dir.join(format!(".{name}.nanopi-{}-{nanos}.tmp", std::process::id()))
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
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("nanopi-fsx-{}", crate::util::uuid::v7()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn atomic_write_leaves_no_tmp() {
        let d = tmp();
        let f = d.join("a.txt");
        std::fs::write(&f, "old").unwrap();
        atomic_write(&f, b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "new");
        let left: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(left.is_empty());
        // Failure path: target dir does not exist -> error, nothing left.
        assert!(atomic_write(&d.join("nope/x.txt"), b"x").is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_preserves_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp();
        let f = d.join("s.sh");
        std::fs::write(&f, "a").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o750)).unwrap();
        atomic_write(&f, b"b").unwrap();
        let mode = std::fs::metadata(&f).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o750);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_private_is_owner_only_even_over_a_wider_file() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp();
        let f = d.join("p.json");
        std::fs::write(&f, "a").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        atomic_write_private(&f, b"b").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "b");
        assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(&d);
    }
}
