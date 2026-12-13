use super::{files_changed_from, report_state, write_report_durable, write_report_with};
use crate::agent::context::{AssistantBlock, ContentBlock, ContextMessage, ToolCallBlock};

fn tmp_dir() -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "nanopi-report-durable-{}-{}",
        std::process::id(),
        crate::util::uuid::v7()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn report_state_maps_completed_to_done_and_passes_through_others() {
    assert_eq!(report_state("completed"), "done");
    assert_eq!(report_state("limit_reached"), "limit_reached");
    assert_eq!(report_state("failed"), "failed");
}

#[test]
fn files_changed_from_collects_sorted_unique_write_and_edit_paths() {
    let call = |name: &str, path: &str| ContextMessage::Assistant {
        content: vec![AssistantBlock::ToolCall {
            call: ToolCallBlock {
                id: "c".into(),
                name: name.into(),
                arguments: serde_json::json!({"path": path}),
            },
        }],
    };
    let messages = vec![
        call("write", "b.txt"),
        call("edit", "a.txt"),
        call("write", "a.txt"),
        call("read", "c.txt"),
        ContextMessage::User {
            content: vec![ContentBlock::Text { text: "hi".into() }],
        },
    ];
    assert_eq!(
        files_changed_from(&messages),
        vec!["a.txt".to_string(), "b.txt".to_string()]
    );
}

#[test]
fn write_report_durable_creates_file_at_0o600_with_no_temp_files_left() {
    let dir = tmp_dir();
    let p = dir.join("report.md");
    write_report_durable(&p, "body").unwrap();
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "body");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "temp files left behind: {leftovers:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn write_report_with_falls_back_to_plain_write_when_primary_fails_and_returns_only_fallback_error()
{
    let dir = tmp_dir();
    let p = dir.join("report.md");
    let result = write_report_with(&p, "fallback body", |_, _| {
        Err(std::io::Error::other("primary writer injected failure"))
    });
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "fallback body");
    let _ = std::fs::remove_dir_all(&dir);
}
