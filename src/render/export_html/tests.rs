use super::*;
use crate::session::SessionHeader;

fn hdr() -> SessionHeader {
    SessionHeader {
        id: crate::util::uuid::v7().to_string(),
        parent_id: None,
        cwd: std::path::PathBuf::from("/tmp/proj"),
        model: "claude-opus-4-7".into(),
        base_url: "https://x".into(),
        name: Some("test-session".into()),
        personality: None,
    }
}

#[test]
fn build_returns_well_formed_html() {
    let entries = vec![
        SessionEntry::Message {
            id: "1".into(),
            timestamp: "2026-08-08T10:00:00Z".into(),
            role: "user".into(),
            content: "hi".into(),
            model: None,
            origin: None,
        },
        SessionEntry::Message {
            id: "2".into(),
            timestamp: "2026-08-08T10:00:05Z".into(),
            role: "assistant".into(),
            content: "hello there".into(),
            model: None,
            origin: None,
        },
    ];
    let html = build(&hdr(), &entries);
    assert!(html.starts_with("<!DOCTYPE html>"));
    assert!(html.contains("<title>test-session"));
    assert!(html.contains("claude-opus-4-7"));
    assert!(html.contains(">hi<"));
    assert!(html.contains(">hello there<"));
    assert!(html.ends_with("</html>\n"));
}

#[test]
fn build_escapes_html_content() {
    let entries = vec![SessionEntry::Message {
        id: "1".into(),
        timestamp: "".into(),
        role: "user".into(),
        content: "<script>alert('x')</script>".into(),
        model: None,
        origin: None,
    }];
    let html = build(&hdr(), &entries);
    assert!(!html.contains("<script>alert"));
    assert!(html.contains("&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;"));
}

#[test]
fn build_renders_all_entry_kinds() {
    let entries = vec![
        SessionEntry::Message {
            id: "1".into(),
            timestamp: "".into(),
            role: "user".into(),
            content: "u".into(),
            model: None,
            origin: None,
        },
        SessionEntry::ToolCall {
            id: "2".into(),
            timestamp: "".into(),
            tool_name: "bash".into(),
            arguments: serde_json::json!({"command": "ls"}),
        },
        SessionEntry::ToolResult {
            tool_call_id: "2".into(),
            timestamp: "".into(),
            content: "file.txt".into(),
            is_error: false,
            images: vec![],
        },
        SessionEntry::Compaction {
            timestamp: "".into(),
            summary: "we did stuff".into(),
            replaced_count: 3,
        },
        SessionEntry::BranchSummary {
            timestamp: "".into(),
            summary: "abandoned branch: tried X".into(),
        },
    ];
    let html = build(&hdr(), &entries);
    assert!(html.contains("[bash]"));
    assert!(html.contains("ls"));
    assert!(html.contains("tool →"));
    assert!(html.contains("file.txt"));
    assert!(html.contains("compaction"));
    assert!(html.contains("branch summary"));
}
