//! Whole-root relocation for `/base migrate`, separate from legacy profile migration.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{bail, ensure, Context, Result};

const LOCATOR: &str = ".nanopi-base";
const LOCATOR_LIMIT: u64 = 64 * 1024;

/// The locator lives beside the original default, never inside a data root.
pub(crate) fn default_root(home: &Path) -> Result<PathBuf> {
    let locator = home.join(LOCATOR);
    match read_locator(&locator) {
        Ok(path) => Ok(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(home.join(".nanopi")),
        Err(err) => Err(err).with_context(|| format!("read {}", locator.display())),
    }
}

fn read_locator(path: &Path) -> io::Result<PathBuf> {
    use io::Read;

    if !path.symlink_metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "base locator must be a regular file",
        ));
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > LOCATOR_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid base locator file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments or preconditions.
        if meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "base locator must be private and owned by this user",
            ));
        }
    }
    let mut bytes = Vec::new();
    file.take(LOCATOR_LIMIT + 1).read_to_end(&mut bytes)?;
    let root: PathBuf = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if !root.is_absolute() || root.parent().is_none() || bytes.len() as u64 > LOCATOR_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected an absolute data directory in the base locator",
        ));
    }
    Ok(root)
}

/// Surface locator errors at startup rather than falling back to a fresh root.
#[doc(hidden)]
pub fn check_locator() -> Result<()> {
    if crate::paths::base_override().is_none() {
        if let Some(home) = dirs::home_dir() {
            default_root(&home)?;
        }
    }
    Ok(())
}

#[derive(Debug)]
#[doc(hidden)]
pub struct Move {
    home: PathBuf,
    cwd: PathBuf,
    source: PathBuf,
    destination: PathBuf,
    source_meta: fs::Metadata,
}

impl Move {
    pub(crate) fn prepare(input: &str, cwd: &Path) -> Result<Self> {
        check_override()?;
        let home = dirs::home_dir().context("cannot resolve the OS home directory")?;
        ensure!(!input.is_empty(), "a destination directory is required");
        let dest = crate::paths::expand_base_destination(input);
        Self::prepare_in(&home, cwd, &dest)
    }

    fn prepare_in(home: &Path, cwd: &Path, destination: &Path) -> Result<Self> {
        ensure!(cfg!(any(target_os = "linux", target_os = "android", target_os = "macos")),
            "base migration is not supported on this platform (atomic no-overwrite rename required)");
        let home = home.canonicalize().context("resolve OS home directory")?;
        let cwd = cwd
            .canonicalize()
            .context("resolve current project directory")?;
        let source = default_root(&home)?;
        let source_meta = source
            .symlink_metadata()
            .with_context(|| format!("inspect active base {}", source.display()))?;
        ensure!(
            source_meta.is_dir(),
            "active base must be a real directory, not a symlink"
        );
        let source = source.canonicalize().context("resolve active base")?;

        let requested = cwd.join(destination);
        let name = requested
            .file_name()
            .context("destination must name a new directory, not a root or '..'")?;
        let parent = requested
            .parent()
            .context("destination has no parent")?
            .canonicalize()
            .with_context(|| {
                format!(
                    "destination parent must already exist: {}",
                    requested.display()
                )
            })?;
        ensure!(parent.is_dir(), "destination parent is not a directory");
        let destination = parent.join(name);
        ensure!(
            destination
                .to_str()
                .is_some_and(|s| !s.chars().any(char::is_control)),
            "destination must be valid UTF-8 without control characters"
        );

        ensure!(
            source.parent().is_some() && !home.starts_with(&source) && !cwd.starts_with(&source),
            "active base cannot contain the OS home or current project directory"
        );
        ensure!(
            !destination.starts_with(&source) && !source.starts_with(&destination),
            "destination must not equal, contain, or be inside the active base"
        );
        ensure!(
            !home.starts_with(&destination)
                && !cwd.starts_with(&destination)
                && !destination.starts_with(home.join(LOCATOR)),
            "unsafe destination"
        );
        // Never repurpose a project .nanopi as the global base. The one
        // exception is the original default directly under OS home.
        let default = home.join(".nanopi");
        for root in [&source, &destination] {
            ensure!(
                root == &default || !root.components().any(|c| c.as_os_str() == ".nanopi"),
                "cannot migrate from or into a project-local .nanopi directory"
            );
        }
        for project in cwd.ancestors().filter(|p| *p != home) {
            let local = project.join(".nanopi");
            ensure!(
                !source.starts_with(&local) && !destination.starts_with(&local),
                "cannot migrate from or into a project-local .nanopi directory"
            );
            if let Ok(local) = local.canonicalize() {
                // An explicit project symlink to the global directory is not
                // traversed or deleted by the migration.
                ensure!(
                    !destination.starts_with(&local),
                    "destination aliases project-local .nanopi"
                );
            }
        }
        match destination.symlink_metadata() {
            Ok(_) => bail!("destination already exists: {}", destination.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("inspect destination"),
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                source_meta.dev() == parent.metadata()?.dev(),
                "base migration requires the source and destination to be on the same filesystem"
            );
        }
        Ok(Self {
            home,
            cwd,
            source,
            destination,
            source_meta,
        })
    }

    pub(crate) fn source(&self) -> &Path {
        &self.source
    }
    pub(crate) fn destination(&self) -> &Path {
        &self.destination
    }

    /// Only run after shutdown. The payload is one atomic directory
    /// rename: no copying, merging, or following links inside the tree.
    #[doc(hidden)]
    pub fn execute(self) -> Result<PathBuf> {
        check_override()?;
        ensure!(
            !crate::background::list_in(&self.source)
                .iter()
                .any(crate::background::is_running),
            "a background worker is still running; stop it before migrating"
        );
        let _dream = lock_existing_dream(&self.source)?;
        self.execute_in(prepare_locator)
    }

    fn execute_in(self, stage: impl FnOnce(&Path, &Path) -> Result<PathBuf>) -> Result<PathBuf> {
        // Repeat validation after confirmation and shutdown. Never reinterpret
        // a changed source/parent as a new target the user didn't confirm.
        let checked = Self::prepare_in(&self.home, &self.cwd, &self.destination)?;
        ensure!(
            self.source == checked.source
                && self.destination == checked.destination
                && same_directory(&self.source_meta, &checked.source_meta),
            "source or destination changed after confirmation"
        );

        let locator = self.home.join(LOCATOR);
        let staged = stage(&self.home, &self.destination)?;
        if let Err(err) = rename_exclusive(&self.source, &self.destination) {
            let _ = fs::remove_file(&staged);
            return Err(err)
                .context("move base (requires same-filesystem atomic no-overwrite rename)");
        }
        if let Err(err) = fs::rename(&staged, &locator) {
            if let Err(rollback) = rename_exclusive(&self.destination, &self.source) {
                bail!("could not publish the locator ({err}) or restore the old directory ({rollback}); data is at {}. Set NANOPI_BASE to that directory; the staged locator is {}",
                    self.destination.display(), staged.display());
            }
            let _ = fs::remove_file(&staged);
            return Err(err).context("could not publish the locator; restored the original base");
        }
        Ok(self.destination)
    }
}

fn lock_existing_dream(source: &Path) -> Result<Option<fs::File>> {
    let path = source.join("memory/.dream.lock");
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    match opts.open(&path) {
        Ok(file) => {
            ensure!(
                file.metadata()?.is_file(),
                "Dream lock is not a regular file"
            );
            file.try_lock()
                .context("cannot lock Dream; stop any running Dream job before migrating")?;
            Ok(Some(file))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("open Dream lock {}", path.display())),
    }
}

fn check_override() -> Result<()> {
    if let Some((name, _)) = crate::paths::base_override() {
        bail!("cannot migrate an environment-selected base ({name}); unset both NANOPI_BASE and NANOPI_HOME and relaunch to migrate the default or saved base");
    }
    Ok(())
}

fn same_directory(_before: &fs::Metadata, _after: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        _before.dev() == _after.dev() && _before.ino() == _after.ino()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn prepare_locator(home: &Path, dest: &Path) -> Result<PathBuf> {
    use io::Write;
    let bytes = serde_json::to_vec(dest)?;
    ensure!(
        bytes.len() as u64 <= LOCATOR_LIMIT,
        "destination path too long"
    );
    let stage = home.join(format!("{LOCATOR}-{}.pending", crate::util::uuid::v7()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(&stage)
        .with_context(|| format!("create {}", stage.display()))?;
    if let Err(err) = f.write_all(&bytes).and_then(|()| f.sync_all()) {
        let _ = fs::remove_file(&stage);
        return Err(err).context("stage the base locator");
    }
    Ok(stage)
}

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
fn rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both paths are stable NUL-terminated C strings for the call.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let rc = unsafe {
        libc::renameatx_np(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn rename_exclusive(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(all(
    test,
    any(target_os = "linux", target_os = "android", target_os = "macos")
))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    struct Fixture {
        _temp: tempfile::TempDir,
        home: PathBuf,
        project: PathBuf,
        source: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let home = temp.path().canonicalize().unwrap().join("home");
            let project = home.join("project");
            let source = home.join(".nanopi");
            fs::create_dir_all(project.join(".nanopi")).unwrap();
            fs::create_dir_all(source.join("sessions")).unwrap();
            fs::write(project.join(".nanopi/config.toml"), "project").unwrap();
            Self {
                _temp: temp,
                home,
                project,
                source,
            }
        }

        fn plan(&self, dest: impl AsRef<Path>) -> Result<Move> {
            Move::prepare_in(&self.home, &self.project, dest.as_ref())
        }
    }

    #[test]
    fn base_round_trip_preserves_payload_and_session_index() {
        let t = Fixture::new();
        let dest = t.project.join("data with spaces");
        assert_eq!(default_root(&t.home).unwrap(), t.source);
        fs::set_permissions(&t.source, fs::Permissions::from_mode(0o750)).unwrap();
        for file in [
            "config.toml",
            "settings.toml",
            "mcp.json",
            "models.json",
            "sessions/example.jsonl",
        ] {
            fs::write(t.source.join(file), file).unwrap();
        }
        fs::set_permissions(
            t.source.join("config.toml"),
            fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        fs::write(
            t.source.join("sessions/active"),
            format!(
                "{}\t{}\n",
                t.project.display(),
                t.source.join("sessions/example.jsonl").display()
            ),
        )
        .unwrap();
        symlink("config.toml", t.source.join("link")).unwrap();
        assert_eq!(
            t.plan("data with spaces")
                .unwrap()
                .execute_in(prepare_locator)
                .unwrap(),
            dest
        );
        assert_eq!(default_root(&t.home).unwrap(), dest);
        assert!(!t.source.exists());
        assert_eq!(
            fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o750
        );
        assert_eq!(
            fs::metadata(dest.join("config.toml"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
        assert_eq!(
            fs::metadata(t.home.join(LOCATOR))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::read_link(dest.join("link")).unwrap(),
            Path::new("config.toml")
        );
        assert!(crate::session_gc::list(&dest.join("sessions"), None)
            .unwrap()
            .iter()
            .any(|s| s.id == "example"
                && s.protection == Some(crate::session_gc::Protection::Active)));
        for file in [
            "config.toml",
            "settings.toml",
            "mcp.json",
            "models.json",
            "sessions/example.jsonl",
        ] {
            assert_eq!(fs::read_to_string(dest.join(file)).unwrap(), file);
        }
        assert_eq!(
            fs::read_to_string(t.project.join(".nanopi/config.toml")).unwrap(),
            "project"
        );
        assert_eq!(
            t.plan(&t.source)
                .unwrap()
                .execute_in(prepare_locator)
                .unwrap(),
            t.source
        );
        assert_eq!(default_root(&t.home).unwrap(), t.source);
        assert!(!dest.exists());
    }

    #[test]
    fn base_rejects_unsafe_or_occupied_targets() {
        let t = Fixture::new();
        let existing = t.home.join("existing");
        let alias = t.home.join("alias");
        fs::create_dir(&existing).unwrap();
        symlink(&t.source, &alias).unwrap();
        symlink(t.home.join("missing"), t.home.join("dangling")).unwrap();
        for dest in [
            t.source.clone(),
            t.source.join("nested"),
            t.home.clone(),
            PathBuf::from("/"),
            existing,
            alias.clone(),
            alias.join("nested"),
            t.home.join("dangling"),
            t.home.join("missing/nested"),
            t.home.join(LOCATOR),
            t.project.join(".nanopi/extra"),
            t.project.join("other/.nanopi"),
        ] {
            assert!(t.plan(&dest).is_err(), "accepted {dest:?}");
        }
        assert!(t.source.exists());
        assert!(!t.home.join(LOCATOR).exists());
        fs::remove_dir_all(&t.source).unwrap();
        symlink(t.project.join(".nanopi"), &t.source).unwrap();
        assert!(t.plan(t.home.join("other")).is_err());
    }

    #[test]
    fn base_destination_race_does_not_overwrite() {
        let t = Fixture::new();
        let dest = t.home.join("racing");
        let err = t
            .plan(&dest)
            .unwrap()
            .execute_in(|home, dest| {
                fs::create_dir(dest)?;
                prepare_locator(home, dest)
            })
            .unwrap_err();
        assert!(err.to_string().contains("no-overwrite"));
        assert!(t.source.is_dir() && dest.is_dir());
        assert!(!t.home.join(LOCATOR).exists());
    }

    #[test]
    fn base_publication_failure_rolls_back() {
        let t = Fixture::new();
        let dest = t.home.join("new");
        let err = t
            .plan(&dest)
            .unwrap()
            .execute_in(|home, dest| {
                let staged = prepare_locator(home, dest)?;
                fs::create_dir(home.join(LOCATOR))?;
                Ok(staged)
            })
            .unwrap_err();
        assert!(err.to_string().contains("restored the original base"));
        assert!(t.source.is_dir());
        assert!(!dest.exists());
    }

    #[test]
    fn base_locator_rejects_invalid_data_instead_of_falling_back() {
        let t = Fixture::new();
        let staged = prepare_locator(&t.home, Path::new("relative")).unwrap();
        let locator = t.home.join(LOCATOR);
        fs::rename(staged, &locator).unwrap();
        assert!(default_root(&t.home).is_err());
        fs::remove_file(&locator).unwrap();
        symlink(t.home.join("missing"), &locator).unwrap();
        assert!(default_root(&t.home).is_err());
    }
}
