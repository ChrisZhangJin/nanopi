use super::*;
use std::fs::File;

const NAMED: &str = "named";

fn now() -> SystemTime {
    SystemTime::now()
}

fn days_ago(d: u64) -> SystemTime {
    now() - DAY * d as u32
}

/// Write `<id>.jsonl` with a v2 header (optionally named), padded to
/// at least `size` bytes, with the given mtime.
fn session(dir: &Path, id: &str, size: usize, mtime: SystemTime, name: Option<&str>) -> PathBuf {
    let header = SessionEntry::Header {
        version: 2,
        id: id.to_string(),
        parent_id: None,
        timestamp: "2026-01-01T00:00:00Z".into(),
        cwd: "/home/u/proj".into(),
        model: "m".into(),
        base_url: "http://x".into(),
        name: name.map(str::to_string),
    };
    let mut body = serde_json::to_string(&header).unwrap();
    body.push('\n');
    while body.len() < size {
        body.push_str(
            "{\"type\":\"model_change\",\"timestamp\":\"t\",\"from\":\"a\",\"to\":\"b\"}\n",
        );
    }
    let path = dir.join(format!("{id}.jsonl"));
    std::fs::write(&path, body).unwrap();
    set_mtime(&path, mtime);
    path
}

fn set_mtime(path: &Path, t: SystemTime) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

fn write_active(dir: &Path, lines: &[(&str, &Path)]) {
    let body: String = lines
        .iter()
        .map(|(cwd, p)| format!("{cwd}\t{}\n", p.display()))
        .collect();
    std::fs::write(dir.join("active"), body).unwrap();
}

fn policy(keep_days: u64, max_total_mb: u64) -> CleanMode {
    CleanMode::Policy(SessionConfig {
        keep_days,
        max_total_mb,
    })
}

fn removed_ids(r: &Report) -> Vec<String> {
    let mut v: Vec<String> = r.removed.iter().map(|x| x.id.clone()).collect();
    v.sort();
    v
}

#[test]
fn age_rule_deletes_only_old_files() {
    let d = tempfile::tempdir().unwrap();
    let old = session(d.path(), "old", 100, days_ago(31), None);
    let mid = session(d.path(), "mid", 100, days_ago(29), None);
    let r = prune(d.path(), policy(30, 0), None).unwrap();
    assert_eq!(removed_ids(&r), ["old"]);
    assert!(!old.exists() && mid.exists());
    assert_eq!(r.removed_bytes, r.removed[0].size);
    assert!(r.removed_bytes >= 100);
    assert_eq!(r.kept, 1);
}

#[test]
fn size_cap_deletes_oldest_first_until_under() {
    let d = tempfile::tempdir().unwrap();
    // Just under 1 MiB each, so padding never tips two over the cap.
    let mb = MIB as usize - 1024;
    session(d.path(), "a", mb, days_ago(5), None);
    session(d.path(), "b", mb, days_ago(4), None);
    session(d.path(), "c", mb, days_ago(3), None);
    session(d.path(), "d", mb, days_ago(2), None);
    // ~4 MiB on disk, cap 2 MiB, age rule off -> the two oldest go.
    let r = prune(d.path(), policy(0, 2), None).unwrap();
    assert_eq!(removed_ids(&r), ["a", "b"]);
    assert!(r.kept_bytes <= 2 * MIB, "{}", r.kept_bytes);
    assert_eq!(r.kept, 2);
}

#[test]
fn size_cap_applies_after_the_age_rule() {
    let d = tempfile::tempdir().unwrap();
    let mb = MIB as usize - 1024;
    session(d.path(), "ancient", mb, days_ago(90), None);
    session(d.path(), "b", mb, days_ago(10), None);
    session(d.path(), "c", mb, days_ago(9), None);
    // Age rule removes `ancient`; 2 MiB left > 1 MiB cap -> `b` goes.
    let r = prune(d.path(), policy(30, 1), None).unwrap();
    assert_eq!(removed_ids(&r), ["ancient", "b"]);
}

#[test]
fn disabled_settings_delete_nothing() {
    let d = tempfile::tempdir().unwrap();
    session(d.path(), "old", MIB as usize, days_ago(400), None);
    let r = prune(d.path(), policy(0, 0), None).unwrap();
    assert!(r.removed.is_empty());
    assert!(d.path().join("old.jsonl").exists());
    // And startup_prune short-circuits without touching anything.
    assert!(startup_prune(
        SessionConfig {
            keep_days: 0,
            max_total_mb: 0
        },
        None
    )
    .is_none());
}

#[test]
fn current_session_is_protected() {
    let d = tempfile::tempdir().unwrap();
    let cur = session(d.path(), "cur", 100, days_ago(100), None);
    let r = prune(d.path(), CleanMode::AllButActive, Some(&cur)).unwrap();
    assert!(r.removed.is_empty());
    assert!(cur.exists());
    let l = list(d.path(), Some(&cur)).unwrap();
    assert_eq!(l[0].protection, Some(Protection::Current));
}

#[test]
fn active_sessions_are_protected() {
    let d = tempfile::tempdir().unwrap();
    let a = session(d.path(), "proj-a", 100, days_ago(100), None);
    let b = session(d.path(), "proj-b", 100, days_ago(100), None);
    let c = session(d.path(), "other", 100, days_ago(100), None);
    write_active(d.path(), &[("/p/a", &a), ("/p/b", &b)]);
    let r = prune(d.path(), policy(30, 0), None).unwrap();
    assert_eq!(removed_ids(&r), ["other"]);
    assert!(a.exists() && b.exists() && !c.exists());
}

#[test]
fn named_sessions_are_protected() {
    let d = tempfile::tempdir().unwrap();
    let n = session(d.path(), "n", 100, days_ago(100), Some(NAMED));
    // An empty name is no name.
    let e = session(d.path(), "e", 100, days_ago(100), Some("  "));
    let r = prune(d.path(), CleanMode::AllButActive, None).unwrap();
    assert_eq!(removed_ids(&r), ["e"]);
    assert!(n.exists() && !e.exists());
}

#[test]
fn recently_modified_files_are_protected_even_over_the_cap() {
    let d = tempfile::tempdir().unwrap();
    let fresh = session(
        d.path(),
        "fresh",
        2 * MIB as usize,
        now() - Duration::from_secs(30 * 60),
        None,
    );
    let r = prune(d.path(), policy(30, 1), None).unwrap();
    assert!(r.removed.is_empty());
    assert!(fresh.exists());
    let r = prune(d.path(), CleanMode::OlderThanDays(0), None).unwrap();
    assert!(
        r.removed.is_empty(),
        "the grace period beats --older-than 0d"
    );
    // Just past the grace period it is fair game.
    set_mtime(&fresh, now() - RECENT_GRACE - Duration::from_secs(60));
    let r = prune(d.path(), policy(30, 1), None).unwrap();
    assert_eq!(removed_ids(&r), ["fresh"]);
}

#[test]
fn older_than_mode_ignores_the_cap() {
    let d = tempfile::tempdir().unwrap();
    session(d.path(), "a", 100, days_ago(8), None);
    session(d.path(), "b", 100, days_ago(6), None);
    let r = prune(d.path(), CleanMode::OlderThanDays(7), None).unwrap();
    assert_eq!(removed_ids(&r), ["a"]);
}

#[cfg(unix)]
#[test]
fn symlinks_and_foreign_files_are_never_touched() {
    let d = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = session(outside.path(), "victim", 100, days_ago(100), None);
    // A symlink with a valid session name, pointing outside.
    let link = d.path().join("link.jsonl");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    // Foreign files, all old.
    let foreign = [
        "notes.txt",
        ".hidden.jsonl",
        "-dash.jsonl",
        "x.jsonl.bak",
        "history.txt",
    ];
    for f in foreign {
        let p = d.path().join(f);
        std::fs::write(&p, "x").unwrap();
        set_mtime(&p, days_ago(100));
    }
    // A directory with a session-shaped name.
    std::fs::create_dir(d.path().join("dir.jsonl")).unwrap();
    // The active index itself, old.
    write_active(d.path(), &[]);
    set_mtime(&d.path().join("active"), days_ago(100));

    let r = prune(d.path(), CleanMode::AllButActive, None).unwrap();
    assert!(r.removed.is_empty(), "{r:?}");
    assert!(link.symlink_metadata().is_ok() && target.exists());
    for f in foreign {
        assert!(d.path().join(f).exists(), "{f}");
    }
    assert!(d.path().join("dir.jsonl").is_dir());
    assert!(d.path().join("active").exists());
    assert!(list(d.path(), None).unwrap().is_empty());
}

#[test]
fn dangling_active_lines_are_dropped() {
    let d = tempfile::tempdir().unwrap();
    let keep = session(d.path(), "keep", 100, days_ago(1), None);
    let gone = d.path().join("gone.jsonl");
    std::fs::write(
        d.path().join("active"),
        format!(
            "/p/keep\t{}\n/p/gone\t{}\nmalformed-line\n",
            keep.display(),
            gone.display()
        ),
    )
    .unwrap();
    let r = prune(d.path(), policy(30, 0), None).unwrap();
    assert_eq!(r.active_lines_dropped, 1);
    let text = std::fs::read_to_string(d.path().join("active")).unwrap();
    assert_eq!(
        text,
        format!("/p/keep\t{}\nmalformed-line\n", keep.display())
    );
    // No stray temp files from the atomic write.
    let names: Vec<_> = std::fs::read_dir(d.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
}

#[test]
fn active_line_for_a_deleted_session_goes_too() {
    // A session removed by hand leaves its `active` line behind;
    // the next prune tidies it even when it deletes nothing itself.
    let d = tempfile::tempdir().unwrap();
    let s = session(d.path(), "s", 100, days_ago(1), None);
    write_active(d.path(), &[("/p", &s)]);
    std::fs::remove_file(&s).unwrap();
    let r = prune(d.path(), policy(30, 500), None).unwrap();
    assert_eq!(r.active_lines_dropped, 1);
    assert_eq!(
        std::fs::read_to_string(d.path().join("active")).unwrap(),
        ""
    );
}

#[test]
fn missing_dir_is_an_empty_report() {
    let d = tempfile::tempdir().unwrap();
    let missing = d.path().join("nope");
    let r = prune(&missing, policy(30, 500), None).unwrap();
    assert_eq!(r, Report::default());
    assert!(list(&missing, None).unwrap().is_empty());
    assert!(!missing.exists(), "prune must not create the dir");
}

#[test]
fn unreadable_header_is_listed_and_still_subject_to_age() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("junk.jsonl");
    std::fs::write(&p, "not json\n").unwrap();
    set_mtime(&p, days_ago(40));
    let l = list(d.path(), None).unwrap();
    assert_eq!(l.len(), 1);
    assert!(l[0].cwd.is_none() && l[0].protection.is_none());
    let r = prune(d.path(), policy(30, 0), None).unwrap();
    assert_eq!(removed_ids(&r), ["junk"]);
}

#[test]
fn list_is_newest_first_with_header_fields() {
    let d = tempfile::tempdir().unwrap();
    session(d.path(), "older", 100, days_ago(3), None);
    session(d.path(), "newer", 100, days_ago(2), Some("refactor"));
    let l = list(d.path(), None).unwrap();
    let ids: Vec<_> = l.iter().map(|f| f.id.as_str()).collect();
    assert_eq!(ids, ["newer", "older"]);
    assert_eq!(l[0].name.as_deref(), Some("refactor"));
    assert_eq!(l[0].protection, Some(Protection::Named));
    assert_eq!(l[0].cwd.as_deref(), Some(Path::new("/home/u/proj")));
}

#[test]
fn formatting_helpers() {
    let t = now();
    assert_eq!(format_age(t, t), "just now");
    assert_eq!(format_age(t - Duration::from_secs(120), t), "2m");
    assert_eq!(format_age(t - Duration::from_secs(7200), t), "2h");
    assert_eq!(format_age(t - DAY * 3, t), "3d");
    let home = Path::new("/home/u");
    assert_eq!(
        shorten_cwd(Path::new("/home/u/proj"), Some(home), 40),
        "~/proj"
    );
    assert_eq!(shorten_cwd(Path::new("/home/u"), Some(home), 40), "~");
    assert_eq!(shorten_cwd(Path::new("/srv/x"), Some(home), 40), "/srv/x");
    assert_eq!(
        shorten_cwd(Path::new("/a/very/long/path/name"), None, 10),
        "…path/name"
    );

    let d = tempfile::tempdir().unwrap();
    session(
        d.path(),
        "0190aaaa-bbbb",
        100,
        days_ago(2),
        Some("refactor"),
    );
    let l = list(d.path(), None).unwrap();
    let out = format_list(&l, now(), Some(home), SessionConfig::default());
    assert!(out[0].starts_with("0190aaaa"), "{out:?}");
    assert!(
        out[0].contains("named") && out[0].contains("~/proj") && out[0].contains("\"refactor\"")
    );
    assert!(
        out[1].contains("1 session(s)") && out[1].contains("keep 30d, cap 500 MiB"),
        "{out:?}"
    );
    let off = format_list(
        &[],
        now(),
        None,
        SessionConfig {
            keep_days: 0,
            max_total_mb: 0,
        },
    );
    assert!(off[1].contains("keep off, cap off"), "{off:?}");
}

#[test]
fn legacy_feedback_hint_none_without_reviews_dir() {
    let d = tempfile::tempdir().unwrap();
    assert!(legacy_feedback_hint(d.path()).is_none());
    // feedback/ exists but reviews/ does not — still no hint.
    std::fs::create_dir_all(d.path().join("feedback")).unwrap();
    assert!(legacy_feedback_hint(d.path()).is_none());
    // reviews/ is a regular file, not a directory — still no hint.
    std::fs::write(d.path().join("feedback").join("reviews"), "x").unwrap();
    assert!(legacy_feedback_hint(d.path()).is_none());
}

#[test]
fn legacy_feedback_hint_some_with_reviews_dir_and_never_deletes() {
    let d = tempfile::tempdir().unwrap();
    let reviews = d.path().join("feedback").join("reviews");
    std::fs::create_dir_all(&reviews).unwrap();
    let file = reviews.join("review-1.jsonl");
    std::fs::write(&file, vec![b'x'; 4096]).unwrap();

    let hint = legacy_feedback_hint(d.path()).expect("hint for existing dir");
    assert!(hint.contains(&reviews.display().to_string()), "{hint}");
    // Reporting prints the same line and deletes nothing.
    report_legacy_feedback(d.path());
    assert!(file.exists(), "hint must never delete");
    assert!(legacy_feedback_hint(d.path()).is_some(), "still hinted");
}
