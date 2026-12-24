use super::*;

fn tmp() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("nanopi-session-{}", uuid::v7()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn _unused_tmp() -> PathBuf {
    tmp()
}

#[test]
fn roundtrip_all_entry_types() {
    // `new_session` resolves its directory from $NANOPI_HOME, so this
    // needs the process-wide lock and a home of its own like every
    // other session test. Without them it landed in whatever home
    // the settings tests had just pointed the env var at — and when
    // those tests then deleted that directory, `append_entry`
    // (append + create) rebuilt the file without its header line, so
    // the read below failed with NotASession maybe one run in twenty.
    // It was also writing into the developer's real
    // ~/.nanopi/sessions whenever it won that race.
    let _h = crate::TempNanopiHome::new();
    let home = _h.path().to_path_buf();

    let cwd = tmp();
    let (path, header) = new_session(&cwd, "test-model", "https://api.example/v1").unwrap();
    assert!(path.exists());

    append_entry(
        &path,
        &SessionEntry::Message {
            id: uuid::v7().to_string(),
            timestamp: time::now_iso8601(),
            role: "user".into(),
            content: "hi".into(),
            model: None,
            origin: None,
        },
    )
    .unwrap();
    append_entry(
        &path,
        &SessionEntry::ToolCall {
            id: "call_1".into(),
            timestamp: time::now_iso8601(),
            tool_name: "bash".into(),
            arguments: serde_json::json!({"command": "ls"}),
        },
    )
    .unwrap();
    append_entry(
        &path,
        &SessionEntry::ToolResult {
            tool_call_id: "call_1".into(),
            timestamp: time::now_iso8601(),
            content: "file1\nfile2".into(),
            is_error: false,
            images: Vec::new(),
        },
    )
    .unwrap();
    append_entry(
        &path,
        &SessionEntry::Message {
            id: uuid::v7().to_string(),
            timestamp: time::now_iso8601(),
            role: "assistant".into(),
            content: "ran ls".into(),
            model: None,
            origin: None,
        },
    )
    .unwrap();
    append_entry(
        &path,
        &SessionEntry::ModelChange {
            timestamp: time::now_iso8601(),
            from: "test-model".into(),
            to: "test-model-v2".into(),
        },
    )
    .unwrap();
    append_entry(
        &path,
        &SessionEntry::ThinkingChange {
            timestamp: time::now_iso8601(),
            // `None` on one side is the case worth carrying: it is
            // "thinking off", a real setting, and it must survive
            // as `null` rather than vanish.
            from: None,
            to: Some("max".into()),
        },
    )
    .unwrap();

    let (read_header, entries) = read_session(&path).unwrap();
    assert_eq!(read_header.id, header.id);
    assert_eq!(read_header.cwd, cwd);
    assert_eq!(entries.len(), 6);

    // Each entry type roundtripped correctly.
    //
    // These were bare `matches!(...)` STATEMENTS: the macro returns
    // a bool, the `;` discarded it, and the five lines asserted
    // nothing whatsoever. Any entry could have deserialized as any
    // other variant and this test stayed green.
    assert!(matches!(entries[0], SessionEntry::Message { .. }));
    assert!(matches!(entries[1], SessionEntry::ToolCall { .. }));
    assert!(matches!(entries[2], SessionEntry::ToolResult { .. }));
    assert!(matches!(entries[3], SessionEntry::Message { .. }));
    assert!(matches!(entries[4], SessionEntry::ModelChange { .. }));
    assert!(matches!(entries[5], SessionEntry::ThinkingChange { .. }));

    // Cleanup
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn read_session_requires_header() {
    let cwd = tmp();
    let path = cwd.join("bad.jsonl");
    // Valid JSON, but not a header on line 1 — must yield NotASession.
    std::fs::write(
        &path,
        "{\"type\":\"message\",\"id\":\"x\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"role\":\"user\",\"content\":\"hi\"}\n",
    )
    .unwrap();
    let r = read_session(&path);
    assert!(matches!(r, Err(SessionError::NotASession)), "got {r:?}");
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn active_session_roundtrip() {
    let _h = crate::TempNanopiHome::new();
    // Use NANOPI_HOME to isolate from real ~/.nanopi.

    let cwd = tmp();
    let (path, _) = new_session(&cwd, "m", "https://api.example/v1").unwrap();
    set_active_session(&cwd, &path).unwrap();

    let got = active_session(&cwd);
    assert_eq!(got, Some(path));

    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn active_session_replaces_existing() {
    let _h = crate::TempNanopiHome::new();
    let tmp_home = _h.path().to_path_buf();

    let cwd = tmp();
    let (p1, _) = new_session(&cwd, "m", "https://api.example/v1").unwrap();
    let (p2, _) = new_session(&cwd, "m", "https://api.example/v1").unwrap();
    set_active_session(&cwd, &p1).unwrap();
    set_active_session(&cwd, &p2).unwrap();

    let got = active_session(&cwd);
    assert_eq!(got, Some(p2));

    // Verify only one entry in active file.
    let active_text = std::fs::read_to_string(tmp_home.join("sessions/active")).unwrap();
    let count = active_text
        .lines()
        .filter(|l| l.contains(&cwd.to_string_lossy().to_string()))
        .count();
    assert_eq!(count, 1);

    let _ = std::fs::remove_dir_all(&cwd);
}

// ─────── v0.6+: resolve_session / session_by_id ───────

// ─────── v0.6+: resolve_session / session_by_id ───────

fn home_tmp() -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("nanopi-sess-resolve-{}", crate::util::uuid::v7()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// No --continue / --session → New.
#[test]
fn resolve_session_default_is_new() {
    let _h = crate::TempNanopiHome::new();
    let cwd = home_tmp();

    let choice = resolve_session(&cwd, false, None, None, None).expect("resolve");
    let _ = std::fs::remove_dir_all(&cwd);
    matches!(choice, SessionChoice::New);
}

/// --continue with no prior session falls back to New (not error).
#[test]
fn resolve_session_continue_without_history_falls_back_to_new() {
    let _h = crate::TempNanopiHome::new();
    let cwd = home_tmp();

    let choice = resolve_session(&cwd, true, None, None, None).expect("resolve");
    let _ = std::fs::remove_dir_all(&cwd);
    matches!(choice, SessionChoice::New);
}

/// --continue with a recorded active session returns Resume that path.
#[test]
fn resolve_session_continue_returns_active_path() {
    let _h = crate::TempNanopiHome::new();
    let cwd = home_tmp();

    let (path, _h) = new_session(&cwd, "m", "http://x").unwrap();
    set_active_session(&cwd, &path).unwrap();

    let choice = resolve_session(&cwd, true, None, None, None).expect("resolve");
    let _ = std::fs::remove_dir_all(&cwd);
    match choice {
        SessionChoice::Resume(p) => assert_eq!(p, path),
        other => panic!("expected Resume, got {other:?}"),
    }
}

/// --session <id> resolves to that session file.
#[test]
fn resolve_session_by_id_returns_path() {
    let _h = crate::TempNanopiHome::new();
    let cwd = home_tmp();

    let (path, header) = new_session(&cwd, "m", "http://x").unwrap();

    let choice = resolve_session(&cwd, false, Some(&header.id), None, None).expect("resolve");
    let _ = std::fs::remove_dir_all(&cwd);
    match choice {
        SessionChoice::Resume(p) => assert_eq!(p, path),
        other => panic!("expected Resume, got {other:?}"),
    }
}

/// fork_session_with_id copies body entries and sets parent_id on the new header.
#[test]
fn fork_session_copies_history() {
    let _h = crate::TempNanopiHome::new();
    let home = _h.path().to_path_buf();
    let cwd = home_tmp();

    // Build a source session with two messages.
    let (src_path, src_hdr) = new_session(&cwd, "m", "http://x").unwrap();
    append_entry(
        &src_path,
        &SessionEntry::Message {
            id: uuid::v7().to_string(),
            timestamp: time::now_iso8601(),
            role: "user".into(),
            content: "hi".into(),
            model: None,
            origin: None,
        },
    )
    .unwrap();
    append_entry(
        &src_path,
        &SessionEntry::Message {
            id: uuid::v7().to_string(),
            timestamp: time::now_iso8601(),
            role: "assistant".into(),
            content: "hello".into(),
            model: None,
            origin: None,
        },
    )
    .unwrap();

    // Fork it.
    let (fork_path, fork_hdr) = fork_session_with_id(&cwd, &src_path, None).unwrap();
    assert_ne!(fork_hdr.id, src_hdr.id);
    assert_eq!(fork_hdr.parent_id, Some(src_hdr.id));
    // Body should be identical.
    let (_h, entries) = read_session(&fork_path).unwrap();
    assert_eq!(entries.len(), 2);
    matches!(&entries[0], SessionEntry::Message { .. });
    matches!(&entries[1], SessionEntry::Message { .. });

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

/// fork_session_at truncates the prefix at the Nth user message
/// (0-based). Selected message text is returned alongside so the
/// TUI can pre-fill the editor. parent_id links back to source.
#[test]
fn fork_session_at_truncates_prefix_and_returns_selected_text() {
    let _h = crate::TempNanopiHome::new();
    let home = _h.path().to_path_buf();
    let cwd = home_tmp();

    let (src_path, src_hdr) = new_session(&cwd, "m", "http://x").unwrap();
    // Build 3 user messages interleaved with assistant replies.
    for (role, text) in [
        ("user", "u1"),
        ("assistant", "a1"),
        ("user", "u2"),
        ("assistant", "a2"),
        ("user", "u3"),
    ] {
        append_entry(
            &src_path,
            &SessionEntry::Message {
                id: uuid::v7().to_string(),
                timestamp: time::now_iso8601(),
                role: role.into(),
                content: text.into(),
                model: None,
                origin: None,
            },
        )
        .unwrap();
    }

    // Fork at ENTRY index 2 (which is "u2" — indices 0/1/2/3/4 =
    // u1/a1/u2/a2/u3). Prefix should include entries[0..2] = u1+a1
    // (2 entries). Selected text = u2 (a user Message → prefill).
    let (fork_path, fork_hdr, prefill) = fork_session_at(&cwd, &src_path, 2).unwrap();
    assert_eq!(prefill.as_deref(), Some("u2"));
    assert_eq!(fork_hdr.parent_id, Some(src_hdr.id));
    let (_h, entries) = read_session(&fork_path).unwrap();
    assert_eq!(entries.len(), 2, "expected u1 + a1 to be copied");

    // Fork at ENTRY index 1 (an assistant message "a1"). Prefix
    // is entries[0..1] = [u1]. Prefill = None (not a user Message).
    let (asst_path, _, prefill) = fork_session_at(&cwd, &src_path, 1).unwrap();
    assert_eq!(prefill, None, "assistant fork target ⇒ no prefill");
    let (_h, entries) = read_session(&asst_path).unwrap();
    assert_eq!(entries.len(), 1);

    // Fork at index 0 → no messages, prefill is u1 (target is user).
    let (empty_path, _, prefill) = fork_session_at(&cwd, &src_path, 0).unwrap();
    let (_h, entries) = read_session(&empty_path).unwrap();
    assert_eq!(entries.len(), 0);
    assert_eq!(prefill.as_deref(), Some("u1"));

    // Fork past the end → everything copies (degenerate but safe),
    // no prefill (index out of range).
    let (all_path, _, prefill) = fork_session_at(&cwd, &src_path, 99).unwrap();
    let (_h, entries) = read_session(&all_path).unwrap();
    assert_eq!(entries.len(), 5);
    assert_eq!(prefill, None);

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn tree_items_shows_all_display_types_with_role_labels() {
    let entries = vec![
        SessionEntry::Message {
            id: "1".into(),
            timestamp: "".into(),
            role: "user".into(),
            content: "hi   there  \n friend".into(),
            model: None,
            origin: None,
        },
        SessionEntry::Message {
            id: "2".into(),
            timestamp: "".into(),
            role: "assistant".into(),
            content: "hello".into(),
            model: None,
            origin: None,
        },
        SessionEntry::ToolCall {
            id: "3".into(),
            timestamp: "".into(),
            tool_name: "bash".into(),
            arguments: serde_json::json!({"command": "ls -la"}),
        },
        SessionEntry::ToolResult {
            tool_call_id: "3".into(),
            timestamp: "".into(),
            content: "output".into(),
            is_error: false,
            images: Vec::new(),
        },
        SessionEntry::ModelChange {
            timestamp: "".into(),
            from: "a".into(),
            to: "b".into(),
        },
        SessionEntry::Compaction {
            timestamp: "".into(),
            summary: "we discussed X".into(),
            replaced_count: 12,
        },
    ];
    let rows = tree_items(&entries);
    // user, assistant, bash tool call, compaction — 4 rows.
    // ToolResult folded, ModelChange skipped.
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].role, "user");
    assert_eq!(rows[0].preview, "hi there friend"); // whitespace collapsed
    assert_eq!(
        rows[0].prefill_text.as_deref(),
        Some("hi   there  \n friend")
    );
    assert_eq!(rows[0].entry_index, 0);
    assert_eq!(rows[1].role, "assistant");
    assert!(rows[1].prefill_text.is_none());
    assert_eq!(rows[2].role, "[bash]");
    assert_eq!(rows[2].preview, "ls -la");
    assert_eq!(rows[2].entry_index, 2);
    assert_eq!(rows[3].role, "[compaction]");
    assert!(rows[3].preview.contains("12 msgs"));
    assert_eq!(rows[3].entry_index, 5);
}

/// resolve_session with --fork returns Resume(new_path) and the new file
/// has parent_id pointing at the source.
#[test]
fn resolve_session_fork_creates_child() {
    let _h = crate::TempNanopiHome::new();
    let home = _h.path().to_path_buf();
    let cwd = home_tmp();

    let (_src_path, src_hdr) = new_session(&cwd, "m", "http://x").unwrap();
    let choice = resolve_session(&cwd, false, None, Some(&src_hdr.id), None).expect("resolve fork");
    let new_path = match choice {
        SessionChoice::Resume(p) => p,
        other => {
            panic!("expected Resume, got {other:?}");
        }
    };
    let (new_hdr, _) = read_session(&new_path).unwrap();
    assert_eq!(new_hdr.parent_id, Some(src_hdr.id.clone()));
    assert_ne!(new_hdr.id, src_hdr.id);

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

/// --fork with a missing source id returns error.
#[test]
fn resolve_session_fork_missing_source_errors() {
    let _h = crate::TempNanopiHome::new();
    let home = _h.path().to_path_buf();
    let cwd = home_tmp();

    let r = resolve_session(&cwd, false, None, Some("does-not-exist"), None);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
    assert!(r.is_err());
}

/// SessionEntry::Compaction serializes as `type = "compaction"` and
/// round-trips its summary + replaced_count.
/// `None` must serialize as `null`, not be omitted.
///
/// Thinking off is a SETTING, so a reader has to be able to tell
/// "the user turned it off" from "this entry predates the field".
/// Omitting it collapses the two, and `#[serde(default)]` on the
/// reading side would then silently report every old entry as
/// "off".
#[test]
fn a_thinking_change_to_or_from_off_keeps_its_nulls() {
    let e = SessionEntry::ThinkingChange {
        timestamp: "2026-09-07T00:00:00Z".into(),
        from: Some("high".into()),
        to: None,
    };
    let json = serde_json::to_string(&e).unwrap();
    assert!(
        json.contains(r#""to":null"#),
        "`to: None` must be an explicit null, got {json}"
    );
    assert_eq!(
        json.matches("null").count(),
        1,
        "only the one absent side is null: {json}"
    );

    // And it survives the trip.
    match serde_json::from_str::<SessionEntry>(&json).unwrap() {
        SessionEntry::ThinkingChange { from, to, .. } => {
            assert_eq!(from.as_deref(), Some("high"));
            assert_eq!(to, None);
        }
        other => panic!("wrong variant: {other:?}"),
    }
}

#[test]
fn compaction_entry_serde_roundtrips() {
    let entry = SessionEntry::Compaction {
        timestamp: "2026-08-06T00:00:00Z".into(),
        summary: "hello world".into(),
        replaced_count: 12,
    };
    let s = serde_json::to_string(&entry).unwrap();
    assert!(s.contains("\"type\":\"compaction\""), "got {s}");
    assert!(s.contains("\"replaced_count\":12"), "got {s}");
    let back: SessionEntry = serde_json::from_str(&s).unwrap();
    matches!(back, SessionEntry::Compaction { .. });
}

#[test]
fn set_session_name_roundtrips() {
    let _h = crate::TempNanopiHome::new();
    let home = _h.path().to_path_buf();
    let cwd = home_tmp();
    let (path, _hdr) = new_session(&cwd, "m", "http://x").unwrap();
    append_entry(
        &path,
        &SessionEntry::Message {
            id: "u1".into(),
            timestamp: "".into(),
            role: "user".into(),
            content: "hello".into(),
            model: None,
            origin: None,
        },
    )
    .unwrap();

    // Initially no name.
    let (h, _e) = read_session(&path).unwrap();
    assert_eq!(h.name, None);

    // Set.
    set_session_name(&path, Some("my project".into())).unwrap();
    let (h, entries) = read_session(&path).unwrap();
    assert_eq!(h.name.as_deref(), Some("my project"));
    // Body preserved.
    assert_eq!(entries.len(), 1);

    // Clear.
    set_session_name(&path, None).unwrap();
    let (h, _e) = read_session(&path).unwrap();
    assert_eq!(h.name, None);

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

/// BranchSummary is the fork-time counterpart of Compaction —
/// serializes with type "branch_summary" and roundtrips its text.
#[test]
fn branch_summary_entry_serde_roundtrips() {
    let entry = SessionEntry::BranchSummary {
        timestamp: "2026-08-07T18:00:00Z".into(),
        summary: "abandoned line: user tried fix X, got Y".into(),
    };
    let s = serde_json::to_string(&entry).unwrap();
    assert!(s.contains("\"type\":\"branch_summary\""), "got {s}");
    assert!(s.contains("abandoned line"), "got {s}");
    let back: SessionEntry = serde_json::from_str(&s).unwrap();
    matches!(back, SessionEntry::BranchSummary { .. });
}

/// tree_items renders BranchSummary as a "[branch summary]" row so
/// users can see it in the fork picker.
#[test]
fn tree_items_renders_branch_summary() {
    let entries = vec![SessionEntry::BranchSummary {
        timestamp: "".into(),
        summary: "we deleted three files and reverted an edit".into(),
    }];
    let rows = tree_items(&entries);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].role, "[branch summary]");
    assert!(rows[0].preview.contains("deleted three files"));
    assert!(rows[0].prefill_text.is_none());
}

/// --session <id> with a missing id returns error (not New).
#[test]
fn resolve_session_by_id_missing_returns_error() {
    let _h = crate::TempNanopiHome::new();
    let cwd = home_tmp();

    let r = resolve_session(&cwd, false, Some("does-not-exist"), None, None);
    let _ = std::fs::remove_dir_all(&cwd);
    assert!(r.is_err(), "expected error for missing id, got {r:?}");
}

// ─── --session-id (PI parity) ───────────────────────────────────

/// Mirrors PI's `assertValidSessionId` regex. The traversal cases
/// are the ones that matter: the id becomes a filename.
#[test]
fn validate_session_id_matches_pi_rules() {
    for good in [
        "a",
        "A1",
        "ci-pr-1234",
        "release_2026.08",
        "0195f2c1-7a3b-7000-8000-000000000000",
    ] {
        assert!(
            validate_session_id(good).is_ok(),
            "{good:?} should be accepted"
        );
    }
    for bad in [
        "",             // empty
        "-lead",        // must start alphanumeric
        "trail-",       // must end alphanumeric
        ".hidden",      // dotfile
        "..",           // parent dir
        "../../etc/pw", // traversal
        "a/b",          // path separator
        "a\\b",         // windows separator
        "has space",
        "emoji\u{1f600}",
    ] {
        assert!(
            matches!(
                validate_session_id(bad),
                Err(SessionError::InvalidId { .. })
            ),
            "{bad:?} should be rejected"
        );
    }
}

/// An id nothing has claimed yet resolves to NewWithId, and creating
/// it lands at `<id>.jsonl` so a later run finds it by exact name.
#[test]
fn session_id_creates_then_resumes_same_session() {
    let _h = crate::TempNanopiHome::new();
    let home = _h.path().to_path_buf();
    let cwd = home_tmp();

    let first = resolve_session(&cwd, false, None, None, Some("ci-pr-1234"));
    let created = match &first {
        Ok(SessionChoice::NewWithId(id)) => id.clone(),
        other => panic!("expected NewWithId, got {other:?}"),
    };
    assert_eq!(created, "ci-pr-1234");

    let (path, hdr) = new_session_with_id(&cwd, "m", "http://x", Some(&created)).expect("create");
    assert_eq!(path.file_name().unwrap(), "ci-pr-1234.jsonl");
    assert_eq!(hdr.id, "ci-pr-1234");

    // Second run with the same id resumes rather than recreating.
    let second = resolve_session(&cwd, false, None, None, Some("ci-pr-1234"));
    match &second {
        Ok(SessionChoice::Resume(p)) => assert_eq!(p, &path),
        other => panic!("expected Resume, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&home);
}

/// Our session store is one flat directory keyed by id, so unlike PI
/// (which scopes per project) an id already held by another cwd is a
/// conflict. Refuse it rather than hand project B project A's history.
#[test]
fn session_id_held_by_another_cwd_is_refused() {
    let _h = crate::TempNanopiHome::new();
    let home = _h.path().to_path_buf();
    let cwd_a = home_tmp();
    let cwd_b = home_tmp();

    new_session_with_id(&cwd_a, "m", "http://x", Some("shared")).expect("create");
    let r = resolve_session(&cwd_b, false, None, None, Some("shared"));
    assert!(
        matches!(r, Err(SessionError::IdInUseElsewhere { .. })),
        "expected IdInUseElsewhere, got {r:?}"
    );

    let _ = std::fs::remove_dir_all(&cwd_a);
    let _ = std::fs::remove_dir_all(&cwd_b);
    let _ = std::fs::remove_dir_all(&home);
}

/// With --fork the flag names the DESTINATION: it must be created,
/// and an existing id is fatal rather than resumed (PI main.ts:322).
#[test]
fn fork_with_session_id_names_the_destination() {
    let _h = crate::TempNanopiHome::new();
    let home = _h.path().to_path_buf();
    let cwd = home_tmp();

    let (_src_path, src_hdr) = new_session(&cwd, "m", "http://x").unwrap();
    let choice = resolve_session(&cwd, false, None, Some(&src_hdr.id), Some("fork-dest"))
        .expect("fork with id");
    let new_path = match choice {
        SessionChoice::Resume(p) => p,
        other => panic!("expected Resume of the fork, got {other:?}"),
    };
    assert_eq!(new_path.file_name().unwrap(), "fork-dest.jsonl");
    let (new_hdr, _) = read_session(&new_path).unwrap();
    assert_eq!(new_hdr.id, "fork-dest");
    assert_eq!(new_hdr.parent_id, Some(src_hdr.id.clone()));

    // Re-forking onto the same destination id must fail, not clobber.
    let again = resolve_session(&cwd, false, None, Some(&src_hdr.id), Some("fork-dest"));
    assert!(
        matches!(again, Err(SessionError::IdAlreadyExists { .. })),
        "expected IdAlreadyExists, got {again:?}"
    );

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&home);
}

/// A malformed id is rejected before it can reach the filesystem.
#[test]
fn resolve_session_rejects_invalid_session_id() {
    let _h = crate::TempNanopiHome::new();
    let home = _h.path().to_path_buf();
    let cwd = home_tmp();

    let r = resolve_session(&cwd, false, None, None, Some("../escape"));
    assert!(
        matches!(r, Err(SessionError::InvalidId { .. })),
        "expected InvalidId, got {r:?}"
    );

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&home);
}

// ─────── durability / side-effect regression tests ───────

#[cfg(unix)]
#[test]
fn set_session_name_is_atomic_and_keeps_mode() {
    use std::os::unix::fs::PermissionsExt;
    let _h = crate::TempNanopiHome::new();
    let cwd = home_tmp();
    let (path, _) = new_session(&cwd, "m", "http://x").unwrap();
    for i in 0..3 {
        append_entry(
            &path,
            &SessionEntry::Message {
                id: format!("u{i}"),
                timestamp: "".into(),
                role: "user".into(),
                content: format!("msg {i}"),
                model: None,
                origin: None,
            },
        )
        .unwrap();
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    let before = std::fs::read_to_string(&path).unwrap();
    set_session_name(&path, Some("named".into())).unwrap();
    let after = std::fs::read_to_string(&path).unwrap();
    // Body lines are byte-identical; only the header changed.
    let b: Vec<&str> = before.split('\n').collect();
    let a: Vec<&str> = after.split('\n').collect();
    assert_eq!(a.len(), b.len());
    assert_eq!(a[1..], b[1..]);
    let (h, entries) = read_session(&path).unwrap();
    assert_eq!(h.name.as_deref(), Some("named"));
    assert_eq!(entries.len(), 3);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o640);
    // No temp file left next to the session.
    let dir = path.parent().unwrap();
    let leftovers: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn concurrent_set_active_session_keeps_every_entry() {
    let h = crate::TempNanopiHome::new();
    let home = h.path().to_path_buf();
    let base = home_tmp();
    let n = 16;
    let handles: Vec<_> = (0..n)
        .map(|i| {
            let cwd = base.join(format!("cwd{i}"));
            let sess = home.join("sessions").join(format!("s{i}.jsonl"));
            std::thread::spawn(move || {
                for _ in 0..5 {
                    set_active_session(&cwd, &sess).unwrap();
                }
            })
        })
        .collect();
    for t in handles {
        t.join().unwrap();
    }
    let text = std::fs::read_to_string(home.join("sessions/active")).unwrap();
    assert_eq!(text.lines().count(), n, "{text}");
    for i in 0..n {
        let cwd = base.join(format!("cwd{i}"));
        assert_eq!(
            active_session(&cwd),
            Some(home.join("sessions").join(format!("s{i}.jsonl")))
        );
    }
    let leftovers: Vec<_> = std::fs::read_dir(home.join("sessions"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn read_session_does_not_create_directories() {
    let base = home_tmp();
    let missing = base.join("no/such/dir");
    let r = read_session(&missing.join("x.jsonl"));
    assert!(matches!(r, Err(SessionError::Io { .. })), "{r:?}");
    assert!(
        !base.join("no").exists(),
        "read_session must not create dirs"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// The preview reader must produce exactly what the old full-parse
/// path produced: same header, same one-line preview.
#[test]
fn preview_reader_matches_full_parse() {
    let _h = crate::TempNanopiHome::new();
    let cwd = home_tmp();
    let old_preview = |path: &Path| -> (SessionHeader, String) {
        let (header, body) = read_session(path).unwrap();
        let preview = body
            .iter()
            .find_map(|entry| match entry {
                SessionEntry::Message { role, content, .. } if role == "user" => {
                    let one_line: String = content.split_whitespace().collect::<Vec<_>>().join(" ");
                    Some(one_line.chars().take(72).collect::<String>())
                }
                _ => None,
            })
            .unwrap_or_default();
        (header, preview)
    };
    let msg = |role: &str, content: &str| SessionEntry::Message {
        id: uuid::v7().to_string(),
        timestamp: "".into(),
        role: role.into(),
        content: content.into(),
        model: None,
        origin: None,
    };
    // 1: empty session.
    let (empty, _) = new_session(&cwd, "m", "http://x").unwrap();
    // 2: assistant first, then a long multi-line user message.
    let (long, _) = new_session(&cwd, "m2", "http://y").unwrap();
    append_entry(&long, &msg("assistant", "hi")).unwrap();
    let long_text = format!("  first\n\tline   {}  end ", "é".repeat(100));
    append_entry(&long, &msg("user", &long_text)).unwrap();
    append_entry(&long, &msg("user", "second")).unwrap();
    set_session_name(&long, Some("named".into())).unwrap();
    // 3: only assistant messages.
    let (asst, _) = new_session(&cwd, "m3", "http://z").unwrap();
    append_entry(&asst, &msg("assistant", "only me")).unwrap();

    for p in [&empty, &long, &asst] {
        let (oh, op) = old_preview(p);
        let (nh, np) = read_session_preview(p).unwrap();
        assert_eq!(oh.id, nh.id);
        assert_eq!(oh.cwd, nh.cwd);
        assert_eq!(oh.model, nh.model);
        assert_eq!(oh.base_url, nh.base_url);
        assert_eq!(oh.name, nh.name);
        assert_eq!(oh.parent_id, nh.parent_id);
        assert_eq!(op, np);
    }

    // And the public listing still returns the same rows.
    let items = list_sessions_for_cwd(&cwd, Some(&asst));
    assert_eq!(items.len(), 2);
    let by_path = |p: &Path| items.iter().find(|i| i.path == p).unwrap();
    assert_eq!(by_path(&long).preview, old_preview(&long).1);
    assert_eq!(by_path(&long).header.name.as_deref(), Some("named"));
    assert_eq!(by_path(&empty).preview, "");

    // Unsupported version / non-header first line are still rejected.
    let bad = cwd.join("bad.jsonl");
    std::fs::write(&bad, "{\"type\":\"message\",\"id\":\"a\",\"timestamp\":\"\",\"role\":\"user\",\"content\":\"x\"}\n").unwrap();
    assert!(read_session_preview(&bad).is_err());
    let _ = std::fs::remove_dir_all(&cwd);
}

// ── todo-0.19.1 #7: the personality knob (append + replay) ──────────

/// A switch serializes with explicit nulls on the absent side (same
/// contract as ThinkingChange: "off" must stay distinguishable from an
/// old entry that predates the field) and survives the JSON round-trip.
#[test]
fn a_personality_change_to_unset_keeps_its_nulls() {
    let e = SessionEntry::PersonalityChange {
        timestamp: "2026-12-01T00:00:00Z".into(),
        from: Some("efficient".into()),
        to: None,
    };
    let json = serde_json::to_string(&e).unwrap();
    assert!(
        json.contains(r#""to":null"#),
        "`to: None` must be an explicit null, got {json}"
    );
    match serde_json::from_str::<SessionEntry>(&json).unwrap() {
        SessionEntry::PersonalityChange { from, to, .. } => {
            assert_eq!(from.as_deref(), Some("efficient"));
            assert_eq!(to, None);
        }
        other => panic!("wrong variant: {other:?}"),
    }
}

/// The acceptance the knob stands on: a switch appended to a live
/// session is replayed IN ORDER by `read_session`, so the header the
/// resume path loads carries the value in force at the end of the
/// transcript — including a later switch back to unset.
#[test]
fn personality_switches_replay_in_order_into_the_header() {
    let _h = crate::TempNanopiHome::new();
    let cwd = tmp();
    let (path, _) = new_session(&cwd, "m", "https://api.example/v1").unwrap();

    let parse = crate::personality::Personality::parse;
    append_personality_change(&path, None, parse("efficient")).unwrap();
    let (h, entries) = read_session(&path).unwrap();
    assert_eq!(h.personality, parse("efficient"), "first switch in force");
    // The switch IS in the entry list, like ThinkingChange: transcript
    // renderers (HTML export, /resume replay) show it as a meta row,
    // while the replay treats it as a knob, not content.
    assert_eq!(
        entries
            .iter()
            .filter(|e| matches!(e, SessionEntry::PersonalityChange { .. }))
            .count(),
        1,
        "the switch round-trips as an entry too"
    );

    append_personality_change(&path, parse("efficient"), parse("cautious")).unwrap();
    append_personality_change(&path, parse("cautious"), None).unwrap();
    let (h, _) = read_session(&path).unwrap();
    assert_eq!(h.personality, None, "the LAST switch wins");

    // And it is not `parse` that swallowed it: the entry is on disk.
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.matches("personality_change").count(), 3);
    let _ = std::fs::remove_dir_all(&cwd);
}

/// A session with no switches (or written by an older version) resumes
/// unset — the compatible default.
#[test]
fn a_session_without_switches_resumes_unset() {
    let _h = crate::TempNanopiHome::new();
    let cwd = tmp();
    let (path, _) = new_session(&cwd, "m", "https://api.example/v1").unwrap();
    let (h, _) = read_session(&path).unwrap();
    assert_eq!(h.personality, None);
    let _ = std::fs::remove_dir_all(&cwd);
}

// ── ISSUE #5: idle-compaction attempt markers (local metadata) ───────

#[test]
fn idle_compact_attempts_replay_the_last_version_and_activity() {
    let _h = crate::TempNanopiHome::new();
    let cwd = tmp();
    let (path, _) = new_session(&cwd, "m", "https://api.example/v1").unwrap();
    // An old session without markers loads as before.
    let (_, entries) = read_session(&path).unwrap();
    assert_eq!(last_idle_compact_version(entries.iter()), None);

    append_entry(
        &path,
        &SessionEntry::Message {
            id: "u".into(),
            timestamp: "2026-12-01T00:00:00Z".into(),
            role: "user".into(),
            content: "hi".into(),
            model: None,
            origin: None,
        },
    )
    .unwrap();
    assert_eq!(
        last_local_activity(read_session(&path).unwrap().1.iter()).as_deref(),
        Some("2026-12-01T00:00:00Z")
    );
    append_idle_compact_attempt(&path, 7).unwrap();
    append_idle_compact_attempt(&path, u64::MAX).unwrap();
    let (_, entries) = read_session(&path).unwrap();
    assert_eq!(last_idle_compact_version(entries.iter()), Some(u64::MAX));
    let activity = last_local_activity(entries.iter()).unwrap();
    assert!(activity.as_str() > "2026-12-01T00:00:00Z", "{activity}");
    // Not a tree row, not a transcript turn.
    assert!(tree_items(&entries)
        .iter()
        .all(|r| !r.role.contains("idle")));
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn empty_session_path_is_refused_without_creating_a_lock() {
    let dir = tmp();
    for bad in [PathBuf::new(), dir.join("missing").join("..")] {
        let err = lock_session(&bad).expect_err("file-name-less path must be refused");
        assert!(err.to_string().contains("no file name"), "{bad:?}: {err}");
    }
    let entry = SessionEntry::ToolCall {
        id: "call_1".into(),
        timestamp: time::now_iso8601(),
        tool_name: "bash".into(),
        arguments: serde_json::json!({}),
    };
    let err = append_entry(Path::new(""), &entry).expect_err("empty path must be refused");
    assert!(err.to_string().contains("no file name"), "{err}");
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        0,
        "lock created in {dir:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
