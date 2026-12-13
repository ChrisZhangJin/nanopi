//! Small filesystem primitives for backup export/import.
//!
//! Reads never follow a symlink at the final component and are bounded;
//! writes only ever create new entries (never truncate or replace), with
//! owner-only permissions, and refuse symlinked directories on the way.
//! [`write_unique`] publishes a whole file atomically under a free name.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

fn nofollow(o: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.custom_flags(libc::O_NOFOLLOW);
    }
    let _ = o;
}

/// Read a regular file of at most `limit` bytes. `Ok(None)` when absent.
/// Symlinks and special files are refused, as is anything over the limit.
pub(crate) fn read_regular(path: &Path, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !meta.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    if meta.len() > limit as u64 {
        return Err(io::Error::other("file is too large"));
    }
    let mut o = OpenOptions::new();
    o.read(true);
    nofollow(&mut o);
    let f = o.open(path)?;
    let mut buf = Vec::new();
    f.take(limit as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > limit {
        return Err(io::Error::other("file is too large"));
    }
    Ok(Some(buf))
}

/// Like [`read_regular`], but a symlink to a regular file is followed.
/// For the user's own top-level config files on export (dotfile managers
/// commonly symlink them); never used for destinations or tree walks.
pub(crate) fn read_following(path: &Path, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !meta.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let f = fs::File::open(path)?;
    let mut buf = Vec::new();
    f.take(limit as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > limit {
        return Err(io::Error::other("file is too large"));
    }
    Ok(Some(buf))
}

/// What sits at `path`, without following a symlink there.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Missing,
    Dir,
    File,
    Other,
}

pub(crate) fn kind(path: &Path) -> io::Result<Kind> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => Ok(Kind::Other),
        Ok(m) if m.is_dir() => Ok(Kind::Dir),
        Ok(m) if m.is_file() => Ok(Kind::File),
        Ok(_) => Ok(Kind::Other),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Kind::Missing),
        Err(e) => Err(e),
    }
}

/// A single path component that is safe to create under a destination
/// root: not empty, not `.`/`..`, no separators, NUL or control chars.
pub(crate) fn safe_component(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s != "."
        && s != ".."
        && !s.chars().any(|c| c == '/' || c == '\\' || c == ':' || c.is_control())
}

/// Split a bundle-relative `a/b/c` path into safe components.
pub(crate) fn safe_rel_path(s: &str) -> Result<Vec<&str>, String> {
    if s.is_empty() || s.len() > 1024 || s.starts_with('/') {
        return Err("invalid path in backup".into());
    }
    let parts: Vec<&str> = s.split('/').collect();
    if parts.len() > 16 || !parts.iter().all(|p| safe_component(p)) {
        return Err("invalid path in backup".into());
    }
    Ok(parts)
}

/// Make `dir` (one level) as an owner-only directory, or accept an
/// existing *real* directory. A symlink or file there is an error.
pub(crate) fn ensure_dir(dir: &Path) -> Result<(), String> {
    match kind(dir).map_err(|_| format!("cannot inspect {}", dir.display()))? {
        Kind::Dir => Ok(()),
        Kind::Missing => create_dir(dir),
        _ => Err(format!("{} is not a plain directory", dir.display())),
    }
}

/// Create a NEW owner-only directory; fails if anything exists there.
pub(crate) fn create_dir(dir: &Path) -> Result<(), String> {
    #[cfg_attr(not(unix), allow(unused_mut))] // mut only for unix `mode`
    let mut b = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))
}

/// Create a new file (never replacing anything) with owner-only access.
pub(crate) fn write_new(path: &Path, data: &[u8], executable: bool) -> Result<(), String> {
    let mut o = OpenOptions::new();
    o.write(true).create_new(true);
    nofollow(&mut o);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(if executable { 0o700 } else { 0o600 });
    }
    let _ = executable;
    let mut f = o.open(path).map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    f.write_all(data)
        .and_then(|_| f.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Join validated components under `root`, creating intermediate
/// directories (which must be real directories) as needed. Returns the
/// final path (which is not created).
pub(crate) fn prepare_parents(root: &Path, parts: &[&str]) -> Result<PathBuf, String> {
    let mut path = root.to_path_buf();
    for p in &parts[..parts.len().saturating_sub(1)] {
        path.push(p);
        ensure_dir(&path)?;
    }
    if let Some(last) = parts.last() {
        path.push(last);
    }
    Ok(path)
}

/// Atomically replace (or create) `path` with `data`, owner-only: a
/// synced sibling temporary file renamed over it. A symlink at `path` is
/// replaced, never written through. Used for files whose previous bytes
/// the caller has already saved for rollback.
pub(crate) fn replace_file(path: &Path, data: &[u8]) -> Result<(), String> {
    let dir = path.parent().ok_or("invalid path")?;
    let name = path.file_name().and_then(|n| n.to_str()).ok_or("invalid path")?;
    let tmp = dir.join(format!(".{name}.{}.tmp", crate::util::uuid::v7()));
    write_new(&tmp, data, false)?;
    let mut guard = TempFile(Some(&tmp));
    fs::rename(&tmp, path).map_err(|e| format!("cannot replace {}: {e}", path.display()))?;
    guard.0 = None;
    Ok(())
}

/// Removes a temporary file unless disarmed — on error, panic or unwind.
struct TempFile<'a>(Option<&'a Path>);

impl Drop for TempFile<'_> {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(p);
        }
    }
}

/// Write `data` to `dir/<stem>.<ext>`, or `<stem>-2.<ext>`, `-3`, … if
/// taken: never replacing anything, and atomically — the name appears
/// only once the whole, synced file is in place. The data goes to a
/// hidden temporary file first, which is removed on every failure path.
/// Returns the final path.
pub(crate) fn write_unique(dir: &Path, stem: &str, ext: &str, data: &[u8]) -> Result<PathBuf, String> {
    let tmp = (0..100u32)
        .map(|i| dir.join(format!(".{stem}.{}.{i}.tmp", std::process::id())))
        .find(|p| matches!(kind(p), Ok(Kind::Missing)))
        .ok_or_else(|| format!("cannot pick a temporary file name in {}", dir.display()))?;
    write_new(&tmp, data, false)?;
    let mut guard = TempFile(Some(&tmp));
    for n in 1..=1000u32 {
        let name = if n == 1 { format!("{stem}.{ext}") } else { format!("{stem}-{n}.{ext}") };
        let dest = dir.join(name);
        match publish(&tmp, &dest) {
            Ok(()) => {
                guard.0 = None;
                sync_dir(dir);
                return Ok(dest);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot create {}: {e}", dest.display())),
        }
    }
    Err(format!("too many backups named {stem}* in {}", dir.display()))
}

/// Give the complete temporary file its final name without replacing
/// anything: a hard link (fails if the name exists), or, where links are
/// unsupported, an exclusively created placeholder that is then renamed
/// over (it is ours, so nothing else is replaced). The temporary name is
/// gone afterwards on success.
fn publish(tmp: &Path, dest: &Path) -> io::Result<()> {
    match fs::hard_link(tmp, dest) {
        Ok(()) => {
            let _ = fs::remove_file(tmp);
            return Ok(());
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(e),
        Err(_) => {}
    }
    let mut o = OpenOptions::new();
    o.write(true).create_new(true);
    nofollow(&mut o);
    drop(o.open(dest)?);
    fs::rename(tmp, dest).inspect_err(|_| {
        let _ = fs::remove_file(dest);
    })
}

fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    let _ = dir;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        v.sort();
        v
    }

    #[test]
    fn write_unique_never_replaces_and_leaves_no_temporary_file() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("b.npbak"), "existing").unwrap();
        let first = write_unique(d.path(), "b", "npbak", b"one").unwrap();
        let second = write_unique(d.path(), "b", "npbak", b"two").unwrap();
        assert_eq!(first, d.path().join("b-2.npbak"));
        assert_eq!(second, d.path().join("b-3.npbak"));
        assert_eq!(fs::read(d.path().join("b.npbak")).unwrap(), b"existing");
        assert_eq!(fs::read(&first).unwrap(), b"one");
        assert_eq!(fs::read(&second).unwrap(), b"two");
        assert_eq!(names(d.path()), ["b-2.npbak", "b-3.npbak", "b.npbak"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&first).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_unique_does_not_follow_a_dangling_symlink_at_the_name() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("elsewhere");
        std::os::unix::fs::symlink(&target, d.path().join("b.npbak")).unwrap();
        assert_eq!(write_unique(d.path(), "b", "npbak", b"x").unwrap(), d.path().join("b-2.npbak"));
        assert!(!target.exists(), "never written through the link");
    }

    #[test]
    fn write_unique_failure_removes_the_temporary_file() {
        let d = tempfile::tempdir().unwrap();
        let missing = d.path().join("gone");
        assert!(write_unique(&missing, "b", "npbak", b"x").is_err());
        // A final name that cannot be created fails at publish time, after
        // the temporary file exists; it must be cleaned up.
        assert!(write_unique(d.path(), "b", "missing/npbak", b"x").is_err());
        assert!(names(d.path()).is_empty(), "{:?}", names(d.path()));
    }
}
