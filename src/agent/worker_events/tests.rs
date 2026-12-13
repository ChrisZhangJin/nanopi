use super::*;

fn ev(at: u64, kind: Kind, attempt: u32) -> Event {
    Event {
        diag: Default::default(),
        at,
        kind,
        category: Some("transport error".into()),
        count: Some(1),
        wait_secs: Some(30),
        attempt: Some(attempt),
    }
}

#[test]
fn appends_and_filters_by_attempt() {
    let d = tempfile::tempdir().unwrap();
    append(d.path(), &ev(1, Kind::ProviderFailure, 1)).unwrap();
    append(d.path(), &ev(2, Kind::RetryWait, 1)).unwrap();
    append(d.path(), &ev(3, Kind::ProviderFailure, 2)).unwrap();
    assert_eq!(for_attempt(d.path(), 2).len(), 1);
    assert_eq!(for_attempt(d.path(), 1).len(), 2);
    assert_eq!(tail(d.path(), 2).last().unwrap().at, 3);
}

#[test]
fn attempt_start_marks_a_new_attempt() {
    let d = tempfile::tempdir().unwrap();
    append(
        d.path(),
        &Event {
            diag: Default::default(),
            at: 1,
            kind: Kind::AttemptStart,
            category: None,
            count: None,
            wait_secs: None,
            attempt: Some(1),
        },
    )
    .unwrap();
    append(d.path(), &ev(2, Kind::ProviderFailure, 1)).unwrap();
    append(
        d.path(),
        &Event {
            diag: Default::default(),
            at: 3,
            kind: Kind::AttemptStart,
            category: None,
            count: None,
            wait_secs: None,
            attempt: Some(2),
        },
    )
    .unwrap();
    assert_eq!(
        tail(d.path(), 10)
            .iter()
            .rposition(|e| e.kind == Kind::AttemptStart),
        Some(2)
    );
}

#[test]
fn bounded_and_survives_garbage_lines() {
    let d = tempfile::tempdir().unwrap();
    fs::write(d.path().join(FILE), "not json\n").unwrap();
    for i in 0..(MAX_LINES as u64 + 5) {
        append(d.path(), &ev(i, Kind::ProviderFailure, 1)).unwrap();
    }
    let lines = read_lines(&d.path().join(FILE)).unwrap();
    assert!(lines.len() <= MAX_LINES, "{}", lines.len());
    assert_eq!(tail(d.path(), 1)[0].at, MAX_LINES as u64 + 4);
}

#[cfg(unix)]
#[test]
fn trimmed_event_file_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    // A stale, world-readable temp must not leak its mode into the log.
    fs::write(d.path().join(format!("{FILE}.tmp")), "").unwrap();
    fs::set_permissions(
        d.path().join(format!("{FILE}.tmp")),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    for i in 0..(MAX_LINES as u64 + 1) {
        append(d.path(), &ev(i, Kind::ProviderFailure, 1)).unwrap();
    }
    let mode = fs::metadata(d.path().join(FILE))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert!(!d.path().join(format!("{FILE}.tmp")).exists());
}

#[test]
fn concurrent_writers_do_not_interleave_lines() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().to_path_buf();
    let handles: Vec<_> = (0..4)
        .map(|t| {
            let p = path.clone();
            std::thread::spawn(move || {
                for i in 0..20u64 {
                    append(&p, &ev(t * 100 + i, Kind::RetryWait, 1)).unwrap();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let lines = read_lines(&path.join(FILE)).unwrap();
    assert!(
        lines
            .iter()
            .all(|l| serde_json::from_str::<Event>(l).is_ok()),
        "every line is whole JSON"
    );
}

#[test]
fn categories_are_sanitized_and_no_secret_text_is_stored() {
    assert_eq!(sanitize_category("transport error"), "transport error");
    assert_eq!(
        sanitize_category("HTTP 500: sk-SECRET https://u:p@h/x\nBearer abc"),
        "other"
    );
    assert_eq!(sanitize_category(&"a".repeat(500)), "other");
    // Header timeouts keep their (digits-only) per-try timeout.
    assert_eq!(
        sanitize_category("no response headers after 120s"),
        "no response headers after 120s"
    );
    assert_eq!(
        sanitize_category("no response headers after 250ms"),
        "no response headers after 250ms"
    );
    for bad in [
        "no response headers after sk-SECRETs",
        "no response headers after 12 s",
        "no response headers after s",
        "no response headers after 1234567890s",
        "no response headers after 60s https://h/x",
    ] {
        assert_eq!(sanitize_category(bad), "other", "{bad}");
    }
}

#[test]
fn unwritable_directory_is_an_error_not_a_panic() {
    let d = tempfile::tempdir().unwrap();
    let blocker = d.path().join("file");
    fs::write(&blocker, "x").unwrap();
    assert!(append(&blocker.join("sub"), &ev(1, Kind::RetryWait, 1)).is_err());
}

/// The diagnostic is persisted as a status/cause only; text that looks
/// like a secret cannot reach the file because the type has no text field,
/// and old lines without the field still parse.
#[test]
fn diag_round_trips_without_text_and_old_lines_parse() {
    let d = tempfile::tempdir().unwrap();
    let diag = crate::provider::Diagnostic::from_error(
        "provider connection failed: sk-SECRET https://u:p@h/ connection refused",
    );
    let mut e = ev(1, Kind::ProviderFailure, 1);
    e.diag = diag;
    append(d.path(), &e).unwrap();
    let raw = fs::read_to_string(d.path().join(FILE)).unwrap();
    assert!(
        raw.contains("connection_refused") && !raw.contains("SECRET") && !raw.contains("u:p"),
        "{raw}"
    );
    assert_eq!(tail(d.path(), 5)[0].diag, diag);
    fs::write(
        d.path().join(FILE),
        "{\"at\":1,\"kind\":\"provider_failure\",\"category\":\"rate limited\"}\n",
    )
    .unwrap();
    assert!(tail(d.path(), 5)[0].diag.is_empty());
}
