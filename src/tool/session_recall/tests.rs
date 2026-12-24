use super::*;
use crate::session::{append_entry, SessionEntry};

fn ctx() -> ToolContext {
    ToolContext {
        cwd: std::env::temp_dir(),
    }
}

async fn run(path: &Path, args: Value) -> Result<ToolOutput, ToolError> {
    SESSION_PATH
        .scope(path.to_path_buf(), SessionRecallTool.execute(args, &ctx()))
        .await
}

fn message(role: &str, content: &str) -> SessionEntry {
    SessionEntry::Message {
        id: "m".into(),
        timestamp: "now".into(),
        role: role.into(),
        content: content.into(),
        model: None,
        origin: None,
    }
}

#[tokio::test]
async fn searches_the_bound_session_and_returns_entry_refs() {
    let _home = crate::TempNanopiHome::new();
    let cwd = tempfile::tempdir().unwrap();
    let (path, header) =
        crate::session::new_session(cwd.path(), "model", "https://example.test").unwrap();
    append_entry(
        &path,
        &message("user", "Please preserve the satellite launch checklist"),
    )
    .unwrap();
    append_entry(
        &path,
        &SessionEntry::ToolCall {
            id: "t1".into(),
            timestamp: "now".into(),
            tool_name: "bash".into(),
            arguments: json!({"command":"cargo test launch_checklist"}),
        },
    )
    .unwrap();

    let out = run(&path, json!({"query":"satellite checklist", "limit":5}))
        .await
        .unwrap();
    let c = &out.content;
    assert!(c.contains("#2 [message:user]"), "{c}");
    assert!(c.contains("satellite launch checklist"), "{c}");
    assert!(c.contains("#3 [tool_call:bash]"), "{c}");
    assert!(c.contains("cargo test launch_checklist"), "{c}");
    // Ranked: two terms beat one.
    assert!(c.find("#2 ").unwrap() < c.find("#3 ").unwrap(), "{c}");
    // The session is named by id, never by its path.
    assert!(c.ends_with(&format!("\nSession: {}", header.id)), "{c}");
    let file = path.file_name().unwrap().to_string_lossy();
    assert!(
        !c.contains(&*path.to_string_lossy()) && !c.contains(&*file),
        "{c}"
    );

    let detail = run(&path, json!({"entry":2,"offset":0})).await.unwrap();
    assert!(
        detail.content.contains("#2 [message:user]"),
        "{}",
        detail.content
    );
    assert!(
        detail
            .content
            .contains("Please preserve the satellite launch checklist"),
        "{}",
        detail.content
    );
    assert!(!detail.content.contains(&*path.to_string_lossy()));

    let none = run(&path, json!({"query":"zebra"})).await.unwrap();
    assert!(
        none.content.starts_with("No session entries matched"),
        "{}",
        none.content
    );
    let missing = run(&path, json!({"entry":99})).await.unwrap();
    assert!(
        missing
            .content
            .starts_with("Session entry 99 was not found."),
        "{}",
        missing.content
    );
}

#[tokio::test]
async fn pages_long_entries_and_bounds_search_output() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    std::fs::write(&path, "").unwrap();
    let long: String = (0..2500)
        .map(|i| char::from(b'a' + (i % 26) as u8))
        .collect();
    append_entry(&path, &message("assistant", &format!("needle {long}"))).unwrap();
    for i in 0..15 {
        append_entry(&path, &message("user", &format!("needle {i}"))).unwrap();
    }

    let page = run(&path, json!({"entry":1,"offset":0}))
        .await
        .unwrap()
        .content;
    assert!(
        page.contains("(offset 0, next offset 900, total "),
        "{page}"
    );
    let page = run(&path, json!({"entry":1,"offset":900}))
        .await
        .unwrap()
        .content;
    assert!(page.contains("(offset 900, next offset 1800, "), "{page}");
    // An offset past the end is clamped, not an error.
    let page = run(&path, json!({"entry":1,"offset":1_000_000}))
        .await
        .unwrap()
        .content;
    assert!(page.contains("next offset"), "{page}");

    let out = run(&path, json!({"query":"needle","limit":50}))
        .await
        .unwrap()
        .content;
    assert_eq!(out.matches("\n#").count(), MAX_RESULTS, "{out}");
    // Every excerpt stays bounded (900 chars plus the clip marker).
    assert!(
        out.lines()
            .all(|l| l.chars().count() <= MAX_SNIPPET_CHARS + 40),
        "{out}"
    );
    // Equal scores: newest first.
    assert!(out.contains("\n#16 "), "{out}");
}

#[tokio::test]
async fn strips_control_characters_from_history_text() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    std::fs::write(&path, "").unwrap();
    append_entry(
        &path,
        &message("assistant", "red \u{1b}[31malert\u{7} done"),
    )
    .unwrap();
    let out = run(&path, json!({"query":"alert"})).await.unwrap().content;
    assert!(!out.chars().any(|c| c.is_control() && c != '\n'), "{out:?}");
    assert!(out.contains("[31malert done"), "{out:?}");
}

#[tokio::test]
async fn rejects_empty_search() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    std::fs::write(&path, "").unwrap();
    let err = run(&path, json!({"query":"  "})).await.unwrap_err();
    assert!(matches!(err, ToolError::InvalidArgs(_)), "{err}");
}

#[tokio::test]
async fn no_bound_session_is_a_clean_error() {
    // Called outside run_one_tool: nothing bound, nothing guessed.
    let err = SessionRecallTool
        .execute(json!({"query":"anything"}), &ctx())
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "execution failed: no session history is available in this run"
    );
    // A bound path whose file is gone (an ephemeral run already cleaned
    // up) gets the same wording and never echoes the path.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gone.jsonl");
    let err = run(&path, json!({"query":"anything"})).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "execution failed: no session history is available in this run"
    );
}

#[tokio::test]
async fn refuses_history_over_the_size_cap() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.jsonl");
    let f = std::fs::File::create(&path).unwrap();
    f.set_len(MAX_SESSION_BYTES + 1).unwrap();
    let err = run(&path, json!({"query":"x"})).await.unwrap_err();
    assert!(err.to_string().contains("64 MiB"), "{err}");
}
