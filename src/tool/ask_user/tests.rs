use super::*;

pub(crate) fn q(id: &str, multi: bool) -> Value {
    json!({
        "id": id, "title": "Pick", "question": "Which one?", "multi_select": multi,
        "options": [{"id": "a", "label": "Alpha"}, {"id": "b", "label": "Beta"}]
    })
}

fn err(args: Value) -> String {
    parse_questions(&args).unwrap_err()
}

#[test]
fn parses_a_full_question() {
    let qs = parse_questions(&json!({"questions": [{
        "id": "db", "title": "Database", "question": "Which DB?", "multi_select": false,
        "options": [
            {"id": "pg", "label": "Postgres", "description": "Relational", "preview": "fn main() {\n\tok\n}"},
            {"id": "sq", "label": "SQLite"}
        ],
        "recommended": "pg", "allow_other": true
    }]}))
    .unwrap();
    assert_eq!(qs.len(), 1);
    assert_eq!(qs[0].recommended, vec!["pg"]);
    assert!(qs[0].allow_other);
    assert_eq!(
        qs[0].options[0].preview.as_deref(),
        Some("fn main() {\n    ok\n}")
    );
    assert_eq!(qs[0].options[1].description, None);
}

#[test]
fn rejects_bad_counts_ids_and_recommendations() {
    assert!(err(json!({})).contains("questions"));
    assert!(err(json!({"questions": []})).contains("1 to 4"));
    assert!(err(json!({"questions": [q("a", false), q("b", false), q("c", false), q("d", false), q("e", false)]})).contains("1 to 4"));
    assert!(
        err(json!({"questions": [q("a", false), q("a", false)]})).contains("duplicate question id")
    );
    assert!(err(json!({"questions": [q("bad id", false)]})).contains(".id"));
    let mut one = q("x", false);
    one["options"] = json!([{"id": "a", "label": "A"}]);
    assert!(err(json!({"questions": [one]})).contains("2 to 8"));
    let mut nine = q("x", false);
    nine["options"] = Value::Array(
        (0..9)
            .map(|i| json!({"id": format!("o{i}"), "label": "L"}))
            .collect(),
    );
    assert!(err(json!({"questions": [nine]})).contains("2 to 8"));
    let mut dup = q("x", false);
    dup["options"] = json!([{"id": "a", "label": "A"}, {"id": "a", "label": "B"}]);
    assert!(err(json!({"questions": [dup]})).contains("duplicate option id"));
    let mut rec = q("x", false);
    rec["recommended"] = json!("zz");
    assert!(err(json!({"questions": [rec]})).contains("not one of its option ids"));
    let mut two = q("x", false);
    two["recommended"] = json!(["a", "b"]);
    assert!(err(json!({"questions": [two]})).contains("at most one"));
    let mut multi = q("x", true);
    multi["recommended"] = json!(["a", "b"]);
    assert_eq!(
        parse_questions(&json!({"questions": [multi]})).unwrap()[0].recommended,
        vec!["a", "b"]
    );
    let mut missing = q("x", false);
    missing.as_object_mut().unwrap().remove("multi_select");
    assert!(err(json!({"questions": [missing]})).contains("multi_select is required"));
}

#[test]
fn rejects_overlong_fields_and_payloads() {
    let mut t = q("x", false);
    t["title"] = json!("t".repeat(MAX_TITLE + 1));
    assert!(err(json!({"questions": [t]})).contains("title is longer"));
    let mut l = q("x", false);
    l["options"][0]["label"] = json!("l".repeat(MAX_LABEL + 1));
    assert!(err(json!({"questions": [l]})).contains("label is longer"));
    let mut p = q("x", false);
    p["options"][0]["preview"] = json!("line\n".repeat(MAX_PREVIEW_LINES + 1));
    assert!(err(json!({"questions": [p]})).contains("more than"));
    let mut big = q("x", false);
    big["options"][0]["preview"] = json!("p".repeat(MAX_PAYLOAD_BYTES));
    assert!(err(json!({"questions": [big]})).contains("bytes"));
    let mut empty = q("x", false);
    empty["question"] = json!("\u{1b}\u{7}  ");
    assert!(err(json!({"questions": [empty]})).contains("must not be empty"));
}

#[test]
fn sanitizes_control_sequences_and_bidi() {
    let mut x = q("x", false);
    x["question"] = json!("Red\u{1b}[31m?\u{9b}2J\u{202E}gnp.exe");
    x["options"][0]["label"] = json!("A\nB\u{7}");
    x["options"][0]["preview"] = json!("\u{1b}]52;c;AAAA\u{7}code\r\nnext");
    let qs = parse_questions(&json!({"questions": [x]})).unwrap();
    assert_eq!(qs[0].question, "Red[31m?2Jgnp.exe");
    assert_eq!(qs[0].options[0].label, "AB");
    assert_eq!(
        qs[0].options[0].preview.as_deref(),
        Some("]52;c;AAAAcode\nnext")
    );
}

#[test]
fn reply_json_shapes() {
    let mut m = BTreeMap::new();
    m.insert(
        "db".to_string(),
        Answer {
            selected: vec!["pg".into()],
            other: None,
        },
    );
    m.insert(
        "x".to_string(),
        Answer {
            selected: vec![],
            other: Some("mine".into()),
        },
    );
    assert_eq!(
        AskUserReply::Answered(m).to_json(),
        json!({"status": "answered", "answers": {"db": {"selected": ["pg"], "other": null}, "x": {"selected": [], "other": "mine"}}})
    );
    assert_eq!(
        AskUserReply::Cancelled.to_json(),
        json!({"status": "cancelled"})
    );
}

fn ctx() -> ToolContext {
    ToolContext {
        cwd: std::path::PathBuf::from("/tmp"),
    }
}

#[tokio::test]
async fn request_response_answered() {
    let (tool, mut rx) = channel();
    let ui = tokio::spawn(async move {
        let req = rx.recv().await.unwrap();
        assert_eq!(req.questions[0].id, "x");
        let mut m = BTreeMap::new();
        m.insert(
            "x".to_string(),
            Answer {
                selected: vec!["b".into()],
                other: None,
            },
        );
        req.answer(AskUserReply::Answered(m));
    });
    let out = tool
        .execute(json!({"questions": [q("x", false)]}), &ctx())
        .await
        .unwrap();
    ui.await.unwrap();
    assert!(!out.is_error);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(
        v,
        json!({"status": "answered", "answers": {"x": {"selected": ["b"], "other": null}}})
    );
}

#[tokio::test]
async fn request_response_cancelled_and_ui_gone() {
    let (tool, mut rx) = channel();
    let ui = tokio::spawn(async move {
        rx.recv().await.unwrap().answer(AskUserReply::Cancelled);
        // Next request: the UI drops it without answering (shutdown).
        drop(rx.recv().await.unwrap());
    });
    let out = tool
        .execute(json!({"questions": [q("x", false)]}), &ctx())
        .await
        .unwrap();
    assert_eq!(out.content, r#"{"status":"cancelled"}"#);
    let out = tool
        .execute(json!({"questions": [q("x", false)]}), &ctx())
        .await
        .unwrap();
    assert_eq!(out.content, r#"{"status":"cancelled"}"#);
    ui.await.unwrap();
    // Receiver gone entirely: in-band error, not a hang.
    let out = tool
        .execute(json!({"questions": [q("x", false)]}), &ctx())
        .await
        .unwrap();
    assert!(
        out.is_error && out.content.contains("no interactive UI"),
        "{}",
        out.content
    );
}

#[tokio::test]
async fn invalid_args_never_reach_the_ui() {
    let (tool, mut rx) = channel();
    let out = tool
        .execute(json!({"questions": []}), &ctx())
        .await
        .unwrap();
    assert!(out.is_error);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn second_prompt_refused_while_one_is_open_and_cancel_releases_it() {
    let (tool, mut rx) = channel();
    let t1 = tool.clone();
    let first = tokio::spawn(async move {
        t1.execute(json!({"questions": [q("x", false)]}), &ctx())
            .await
            .unwrap()
    });
    let req = rx.recv().await.unwrap();
    let out = tool
        .execute(json!({"questions": [q("y", false)]}), &ctx())
        .await
        .unwrap();
    assert!(
        out.is_error && out.content.contains("already open"),
        "{}",
        out.content
    );
    // Turn cancellation drops the waiting future: the request is
    // abandoned and the guard is released.
    first.abort();
    let _ = first.await;
    assert!(req.is_abandoned());
    let t2 = tool.clone();
    let again = tokio::spawn(async move {
        t2.execute(json!({"questions": [q("z", false)]}), &ctx())
            .await
            .unwrap()
    });
    rx.recv().await.unwrap().answer(AskUserReply::Cancelled);
    assert!(!again.await.unwrap().is_error);
}

#[test]
fn the_unattended_marker_is_the_message_opening() {
    assert!(UNATTENDED_MESSAGE.starts_with(UNATTENDED_MARKER));
}

#[tokio::test]
async fn unattended_call_returns_actionable_error_without_reaching_the_ui() {
    let (tool, mut rx) = channel();
    let registered = tool.clone();
    tool.set_unattended(true);
    // Even invalid args get the unattended message, not a schema lecture.
    let out = registered
        .execute(json!({"questions": [q("x", false)]}), &ctx())
        .await
        .unwrap();
    assert!(out.is_error);
    assert!(
        out.content.contains("unattended /goal or /loop") && out.content.contains("Do not retry"),
        "{}",
        out.content
    );
    assert!(rx.try_recv().is_err(), "nothing must reach the UI");
    // The open flag was never taken: a later interactive call works.
    tool.set_unattended(false);
    let t = registered.clone();
    let again = tokio::spawn(async move {
        t.execute(json!({"questions": [q("y", false)]}), &ctx())
            .await
            .unwrap()
    });
    rx.recv().await.unwrap().answer(AskUserReply::Cancelled);
    let out = again.await.unwrap();
    assert!(!out.is_error, "{}", out.content);
}

#[tokio::test]
async fn mixed_batch_refuses_every_call() {
    let (tool, _rx) = channel();
    let mut r = ToolRegistry::orchestrator();
    r.add_ask_user(tool);
    let call = |id: &str, name: &str| ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: json!({}),
    };
    assert!(exclusive_batch_registry(&r, &[call("1", "ask_user")]).is_none());
    assert!(exclusive_batch_registry(&r, &[call("1", "read"), call("2", "ls")]).is_none());
    let batch = [call("1", "Ask_User_tool"), call("2", "bash")];
    let guarded = exclusive_batch_registry(&r, &batch).unwrap();
    let a = guarded
        .get("ask_user")
        .unwrap()
        .execute(json!({}), &ctx())
        .await
        .unwrap();
    assert!(a.is_error && a.content.contains("only tool call"));
    let b = guarded
        .get("bash")
        .unwrap()
        .execute(json!({"command": "echo hi"}), &ctx())
        .await
        .unwrap();
    assert!(b.is_error && b.content.starts_with("not run"));
    // Without ask_user registered, nothing special happens.
    assert!(exclusive_batch_registry(&ToolRegistry::orchestrator(), &batch).is_none());
}

// ── T5-4: allow_other defaults to true when omitted ─────────────────

#[test]
fn t5_4_allow_other_defaults_on_and_explicit_false_still_wins() {
    // Omitted: Other is offered — the caller opts out, not in.
    let qs = parse_questions(&json!({"questions": [q("x", false)]})).unwrap();
    assert!(qs[0].allow_other);
    // Explicit false keeps its meaning.
    let mut no = q("x", false);
    no["allow_other"] = json!(false);
    let qs = parse_questions(&json!({"questions": [no]})).unwrap();
    assert!(!qs[0].allow_other);
    // Explicit true, as before.
    let mut yes = q("x", false);
    yes["allow_other"] = json!(true);
    let qs = parse_questions(&json!({"questions": [yes]})).unwrap();
    assert!(qs[0].allow_other);
}

#[tokio::test]
async fn t5_4_free_text_returns_verbatim_and_preset_path_unchanged() {
    let (tool, mut rx) = channel();
    let ui = tokio::spawn(async move {
        let req = rx.recv().await.unwrap();
        assert!(req.questions[0].allow_other, "Other offered by default");
        req.answer(AskUserReply::Answered(BTreeMap::from([(
            "x".to_string(),
            Answer {
                selected: vec![],
                other: Some("自定义 custom 123 !@#".into()),
            },
        )])));
    });
    let out = tool
        .execute(json!({"questions": [q("x", false)]}), &ctx())
        .await
        .unwrap();
    ui.await.unwrap();
    let v: Value = serde_json::from_str(&out.content).unwrap();
    // The user's text goes back to the orchestrator exactly as typed.
    assert_eq!(v["answers"]["x"]["other"], json!("自定义 custom 123 !@#"));
    // The preset path: an option choice arrives as before.
    let (tool, mut rx) = channel();
    let ui = tokio::spawn(async move {
        let req = rx.recv().await.unwrap();
        req.answer(AskUserReply::Answered(BTreeMap::from([(
            "x".to_string(),
            Answer {
                selected: vec!["b".into()],
                other: None,
            },
        )])));
    });
    let out = tool
        .execute(json!({"questions": [q("x", false)]}), &ctx())
        .await
        .unwrap();
    ui.await.unwrap();
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["answers"]["x"]["selected"], json!(["b"]));
    assert_eq!(v["answers"]["x"]["other"], json!(null));
}
