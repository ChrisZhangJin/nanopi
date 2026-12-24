use std::io::Write;

use serde_json::{json, Value};

use super::*;

fn bash(command: &str) -> bool {
    changes_project(
        "bash",
        &json!({ "command": command }),
        Some(Path::new("/repo")),
    )
}

#[test]
fn shell_writes_into_the_project_are_edits() {
    for c in [
        "echo x > src/a.rs",
        "cat >> /repo/README.md <<'EOF'\ntext\nEOF",
        "sed -i 's/a/b/' src/a.rs",
        "git apply /tmp/x.patch",
        "cd /repo && git -C /repo checkout -- src/a.rs",
        "cargo fmt",
        "python3 - <<'EOF'\np='src/a.rs'\nopen(p,'w').write('x')\nEOF",
        "cd /tmp/x && cp lib.rs /repo/src/lib.rs",
        "echo x > \"$OUT\"",
        "cat x | tee src/b.rs",
        "python3 /tmp/patch.py",
        "bash scripts/gen.sh",
        "./gen.sh",
        "(cd /tmp/x && ls); echo y > notes.md",
        "sed -i s/a/b/ src/a.rs /tmp/b",
        "git checkout HEAD src/a.rs",
        "git stash",
    ] {
        assert!(bash(c), "{c}");
    }
}

#[test]
fn reads_and_scratch_work_are_not_edits() {
    for c in [
        "grep -rn 'a > b' src/ 2>/dev/null | head",
        "cargo test --lib x 2>&1 | tail -5",
        "cargo test > /tmp/out.log 2>&1",
        "mkdir -p /tmp/exp/src && cd /tmp/exp && cat > src/main.rs <<'EOF'\nfn main() -> u8 { a > b }\nEOF\ncargo run",
        "cd /tmp/exp; sed -i s/a/b/ src/main.rs; echo y > out; cargo add regex; git checkout -- .",
        "D=/tmp/exp; mkdir -p $D && echo x > $D/a",
        "T=$(mktemp -d); echo x > $T/a; rm -rf \"$T\"",
        "cp src/a.rs /tmp/a.rs",
        "T=\"$(mktemp -d)\"; echo x > \"$T/a\"",
        "sed -n '1,5p' src/a.rs; git status; git log --oneline",
        "python3 -c 'print(1)'",
        "python3 - <<'EOF'\nopen('/tmp/a','w').write('x')\nEOF",
        "find . -name '*.rs' -exec grep -l x {} \\;",
        "cd /tmp/exp && python3 t.py && ./run.sh",
        "bash -n scripts/gen.sh; node --check a.js; python3 -m json.tool a.json",
        "git stash list",
    ] {
        assert!(!bash(c), "{c}");
    }
}

fn worker(intent: &str, tag: &str, tools: Value, assessment: Value) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut plan = json!({"v": 2, "goals": [{"goal": "g", "acceptance": "a", "tag": tag}],
        "steps": [{"do": "d"}]});
    if !intent.is_empty() {
        plan["intent"] = json!(intent);
    }
    if !assessment.is_null() {
        plan["assessment"] = assessment;
    }
    std::fs::write(dir.path().join("plan.json"), plan.to_string()).unwrap();
    std::fs::write(
        dir.path().join("tools.json"),
        json!({ "tools": tools }).to_string(),
    )
    .unwrap();
    append(&dir, json!({"type": "session", "cwd": "/repo"}));
    dir
}

fn append(dir: &tempfile::TempDir, line: Value) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.path().join("transcript.jsonl"))
        .unwrap();
    writeln!(f, "{line}").unwrap();
}

fn call(dir: &tempfile::TempDir, id: &str, tool: &str, args: Value) {
    append(
        dir,
        json!({"type": "tool_call", "id": id, "tool_name": tool, "arguments": args}),
    );
}

#[test]
fn counts_new_calls_until_the_first_edit_and_restarts_on_a_model_change() {
    let dir = worker("implement", "docs", json!([]), Value::Null);
    let mut w = EditWatch::default();
    call(&dir, "1", "read", json!({"path": "a"}));
    call(&dir, "2", "job_start", json!({"command": "cargo test"}));
    call(&dir, "3", "job_wait", json!({"job": "j"}));
    call(&dir, "1", "read", json!({"path": "a"}));
    assert_eq!(w.poll(dir.path()), Some(2));
    let offset = w.offset;
    append(&dir, json!({"type": "model_change"}));
    call(&dir, "4", "write", json!({"path": "/tmp/x"}));
    assert_eq!(w.poll(dir.path()), Some(1));
    assert!(w.offset > offset);
    call(&dir, "5", "edit_tool", json!({"path": "src/a.rs"}));
    assert_eq!(w.poll(dir.path()), None);
    append(&dir, json!({"type": "model_change"}));
    call(&dir, "6", "read", json!({}));
    assert_eq!(w.poll(dir.path()), None, "off for the rest of the dispatch");
}

#[test]
fn only_tasks_to_change_files_are_watched() {
    let counted = |dir: tempfile::TempDir| {
        call(&dir, "1", "read", json!({}));
        EditWatch::default().poll(dir.path())
    };
    let all = || json!([]);
    let assessed = |files: u64, open: bool| json!({"rubric": 1, "answers": {"open_cause": open}, "files_changed": files});
    assert_eq!(counted(worker("", "coding", all(), Value::Null)), Some(1));
    assert_eq!(counted(worker("", "docs", all(), Value::Null)), None);
    assert_eq!(
        counted(worker("investigate", "coding", all(), Value::Null)),
        None
    );
    assert_eq!(
        counted(worker(
            "implement",
            "coding",
            json!(["read", "grep"]),
            Value::Null
        )),
        None
    );
    for (files, open, expected) in [(2, false, Some(1)), (0, false, None), (2, true, None)] {
        let mut a = assessed(files, open);
        for key in ["score", "files_points", "step_points"] {
            a[key] = json!(0);
        }
        a["points"] = json!({});
        a["reason"] = json!("r");
        for key in ["answers_difficulty", "steps_difficulty", "difficulty"] {
            a[key] = json!("easy");
        }
        assert_eq!(counted(worker("implement", "coding", all(), a)), expected);
    }
    // A submitted step ends it, and unknown facts stay silent.
    let dir = worker("implement", "coding", all(), Value::Null);
    call(&dir, "1", "step_done", json!({}));
    assert_eq!(EditWatch::default().poll(dir.path()), None);
    let dir = worker("implement", "coding", all(), Value::Null);
    std::fs::remove_file(dir.path().join("tools.json")).unwrap();
    assert_eq!(counted(dir), None);
}
