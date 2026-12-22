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
        .any(|s| s.id == "example" && s.protection == Some(crate::session_gc::Protection::Active)));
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
