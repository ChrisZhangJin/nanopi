//! Per-process stale-write guard (ISO-03, D-13).
//!
//! Every nanopi process (main agent or `nanopi -p` child) remembers the
//! on-disk state of each file it read. Before `edit` / `write` mutate a
//! file, the stamp is re-checked; if another process changed the file
//! since, the mutation is refused and the model is told to re-read.
//! Files never read by this process are not tracked and may be written
//! freely, so the main agent behaves as before.
//!
//! The content hash is always recomputed: mtime has 1s granularity on
//! some filesystems, so a same-length rewrite within the same second
//! would slip past an mtime/len-only check.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::Hasher;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    mtime: Option<SystemTime>,
    len: u64,
    hash: u64,
}

/// Incremental form of the same fingerprint used by writes. A paged read
/// must stamp the whole file without retaining its bytes in memory.
#[derive(Default)]
pub(crate) struct FileFingerprint {
    hash: DefaultHasher,
    len: u64,
}

impl FileFingerprint {
    pub(crate) fn update(&mut self, bytes: &[u8]) {
        self.hash.write(bytes);
        self.len += bytes.len() as u64;
    }

    /// The whole-file version token this fingerprint names. Same
    /// formatter as [`version_token`], so a `read` output and the
    /// `edit expectedVersion` input agree by construction.
    pub(crate) fn version(&self) -> String {
        version_token(self.len, self.hash.finish())
    }
}

fn key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn stamp_of(path: &Path) -> std::io::Result<FileStamp> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let mut file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut fingerprint = FileFingerprint::default();
    let mut buf = [0; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        fingerprint.update(&buf[..n]);
    }
    Ok(FileStamp {
        mtime: meta.modified().ok(),
        len: fingerprint.len,
        hash: fingerprint.hash.finish(),
    })
}

pub struct FileStateTracker {
    map: Mutex<HashMap<PathBuf, FileStamp>>,
}

impl Default for FileStateTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl FileStateTracker {
    pub fn new() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
        }
    }

    /// Remember the current on-disk state of `path` (full file bytes).
    pub fn record(&self, path: &Path) -> std::io::Result<()> {
        let stamp = stamp_of(path)?;
        self.map.lock().unwrap().insert(key(path), stamp);
        Ok(())
    }

    pub(crate) fn record_fingerprint(
        &self,
        path: &Path,
        metadata: &std::fs::Metadata,
        fingerprint: FileFingerprint,
    ) {
        self.map.lock().unwrap().insert(
            key(path),
            FileStamp {
                mtime: metadata.modified().ok(),
                len: fingerprint.len,
                hash: fingerprint.hash.finish(),
            },
        );
    }

    /// Ok if untracked or unchanged since the last record/update.
    pub fn check(&self, path: &Path) -> Result<(), String> {
        let k = key(path);
        let expected = match self.map.lock().unwrap().get(&k) {
            Some(s) => s.clone(),
            None => return Ok(()),
        };
        let changed = || {
            format!(
                "file changed since you read it — re-read first: {}",
                path.display()
            )
        };
        match stamp_of(path) {
            // mtime is informative only; len + content hash decide.
            Ok(now) if now.len == expected.len && now.hash == expected.hash => Ok(()),
            _ => Err(changed()),
        }
    }

    /// Refresh the stamp after this process's own write.
    pub fn update(&self, path: &Path) {
        let _ = self.record(path);
    }
}

/// The process-global tracker. A child agent is its own process, so this
/// is exactly the D-13 scope.
pub fn global() -> &'static FileStateTracker {
    static G: OnceLock<FileStateTracker> = OnceLock::new();
    G.get_or_init(FileStateTracker::new)
}

/// Human/LLM-facing form of the fingerprint [`FileStamp`] is built
/// from: `"<hash>:<len>"`.
///
/// `read` puts this in its metadata (`version`) and `edit` accepts it
/// back as `expectedVersion` (docs/design/safe-code-editing.md §3).
/// Both go through this one formatter so the tool output and the tool
/// input can never disagree about the shape. Not a lock and not a
/// secret: a stable name for one exact byte sequence, cheap to compare.
pub(crate) fn version_token(len: u64, hash: u64) -> String {
    format!("{hash}:{len}")
}

/// Parse and check a model-supplied `expectedVersion` against the
/// current stamp of `path`.
///
/// `Ok(())` = the file matches exactly. Errors name the mismatch and
/// tell the model to re-read; nothing about the file is modified here.
pub(crate) fn check_version(path: &Path, expected: &str) -> Result<(), String> {
    let stamp = stamp_of(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let now = version_token(stamp.len, stamp.hash);
    if now == expected {
        return Ok(());
    }
    Err(format!(
        "expectedVersion does not match: file is at version {now:?}, not {expected:?} — \
         re-read {p} and retry",
        p = path.display()
    ))
}

pub use crate::util::fsx::atomic_write;

/// Shared safe-write path for `edit` and `write`: stale check, refuse a
/// symlink (rename would replace it rather than follow it, but a symlink
/// here means something swapped it in) and a multiply-linked target, then
/// write atomically and refresh the stamp.
pub fn guarded_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    global().check(path)?;
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to write {}: target is a symlink",
                path.display()
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() > 1 {
                return Err(format!(
                    "cannot write {}: refusing to write a file with multiple hard links: \
                     the same inode is reachable from outside the working directory",
                    path.display()
                ));
            }
        }
    }
    atomic_write(path, bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    global().update(path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("nanopi-fstate-{}", crate::util::uuid::v7()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn unchanged_file_passes() {
        let d = tmp();
        let f = d.join("a.txt");
        std::fs::write(&f, "hello").unwrap();
        let t = FileStateTracker::new();
        t.record(&f).unwrap();
        assert!(t.check(&f).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn same_length_rewrite_is_detected() {
        let d = tmp();
        let f = d.join("a.txt");
        std::fs::write(&f, "hello").unwrap();
        let t = FileStateTracker::new();
        t.record(&f).unwrap();
        std::fs::write(&f, "jello").unwrap();
        let e = t.check(&f).unwrap_err();
        assert!(e.contains("file changed since you read it — re-read first"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn untracked_path_passes() {
        let d = tmp();
        let t = FileStateTracker::new();
        assert!(t.check(&d.join("never.txt")).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn deleted_file_is_changed() {
        let d = tmp();
        let f = d.join("a.txt");
        std::fs::write(&f, "x").unwrap();
        let t = FileStateTracker::new();
        t.record(&f).unwrap();
        std::fs::remove_file(&f).unwrap();
        assert!(t.check(&f).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn update_after_own_write_passes() {
        let d = tmp();
        let f = d.join("a.txt");
        std::fs::write(&f, "one").unwrap();
        let t = FileStateTracker::new();
        t.record(&f).unwrap();
        std::fs::write(&f, "two two").unwrap();
        t.update(&f);
        assert!(t.check(&f).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }
}
