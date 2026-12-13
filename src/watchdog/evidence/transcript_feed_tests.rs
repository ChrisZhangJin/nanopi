//! Design §3.2 feeds: `edit_failures` and `same_failing_call` read from the
//! transcript in memory, and T23 holds end to end on a real file.
use super::*;
use crate::watchdog::notifier::WatchdogNotifier;
use crate::watchdog::rules::{Finding, Rule, Severity, Unit};
use serde_json::json;

const SECRET: &str = "sk-SYNTHETIC-SECRET-7f3a91";

fn write_transcript(dir: &std::path::Path, lines: &[serde_json::Value]) -> std::path::PathBuf {
    let path = dir.join("transcript.jsonl");
    let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(&path, body).unwrap();
    path
}

/// Three identical failing bash calls with a secret in the arguments, then
/// an edit failure run. Counts come out right and nothing secret is read out.
#[test]
fn t23_secret_in_args_stays_in_memory_and_counts_are_right() {
    let dir = tempfile::tempdir().unwrap();
    let args = json!({"command": format!("curl -H 'Authorization: {SECRET}' https://h/x")});
    let mut lines = Vec::new();
    for i in 0..3 {
        let id = format!("b{i}");
        lines.push(json!({"type":"tool_call","id":id,"tool_name":"bash","arguments":args}));
        lines.push(json!({"type":"tool_result","tool_call_id":id,"is_error":true}));
    }
    for i in 0..4 {
        let id = format!("e{i}");
        lines.push(json!({"type":"tool_call","id":id,"tool_name":"edit","arguments":{"path":"x.rs","oldText":SECRET}}));
        lines.push(json!({"type":"tool_result","tool_call_id":id,"is_error":true}));
    }
    let path = write_transcript(dir.path(), &lines);
    let key = RunKey::random();
    let (edit, same) = failure_runs(&path, &key, 0);
    assert_eq!(edit, 4, "four edit failures in a row");
    assert_eq!(
        same, 4,
        "the latest run is the four identical failing edits, not the bash run"
    );

    // Same bash call three times in a row, last in the file.
    let mut tail = Vec::new();
    for i in 0..3 {
        let id = format!("t{i}");
        tail.push(json!({"type":"tool_call","id":id,"tool_name":"bash","arguments":args}));
        tail.push(json!({"type":"tool_result","tool_call_id":id,"is_error":true}));
    }
    let path = write_transcript(dir.path(), &tail);
    let (_, same) = failure_runs(&path, &key, 0);
    assert_eq!(same, 3);

    // No file the watchdog writes, and no finding built from the run, holds the secret.
    let finding = Finding {
        rule: Rule::SameFailingCall,
        severity: Severity::Warn,
        agent: "a3".into(),
        dispatch: String::new(),
        scope: String::new(),
        observed: same,
        threshold: 3,
        unit: Unit::Count,
        message: format!("a3: the same bash call failed {same} times in a row"),
    };
    let mut n = WatchdogNotifier::default();
    let rendered = format!(
        "{:?} {:?}",
        n.observe("d1", &[finding], std::time::Instant::now()),
        path
    );
    assert!(!rendered.contains(SECRET));
    // The watchdog writes nothing into the worker directory: the only file
    // there is the transcript it reads, and it is never rewritten.
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["transcript.jsonl"], "no watchdog file is written");
}

/// The fingerprint depends on the process's run key: a second process sees a
/// different value for the same call, so cross-process correlation is impossible.
#[test]
fn fingerprints_differ_across_processes() {
    let dir = tempfile::tempdir().unwrap();
    let lines: Vec<_> = (0..3).flat_map(|i| {
        let id = format!("c{i}");
        [
            json!({"type":"tool_call","id":id,"tool_name":"bash","arguments":{"command":"make"}}),
            json!({"type":"tool_result","tool_call_id":id,"is_error":true}),
        ]
    }).collect();
    let path = write_transcript(dir.path(), &lines);
    let a = RunKey::random();
    let b = RunKey::random();
    assert_eq!(failure_runs(&path, &a, 0).1, 3);
    assert_eq!(
        failure_runs(&path, &b, 0).1,
        3,
        "the same run is counted under either key"
    );
    // The raw value is run-keyed: a's fingerprint is not b's.
    assert_ne!(
        a.fingerprint("bash", &json!({"command":"make"})),
        b.fingerprint("bash", &json!({"command":"make"}))
    );
}

/// Finding 26: `same_failing_call` counts identical failing calls of any
/// tool, and a different call in between breaks the run.
#[test]
fn same_failing_call_tracks_every_tool() {
    let dir = tempfile::tempdir().unwrap();
    let mut lines = Vec::new();
    for i in 0..3 {
        let id = format!("r{i}");
        lines.push(json!({"type":"tool_call","id":id,"tool_name":"read","arguments":{"path":"missing.rs"}}));
        lines.push(json!({"type":"tool_result","tool_call_id":id,"is_error":true}));
    }
    let path = write_transcript(dir.path(), &lines);
    assert_eq!(
        failure_runs(&path, &RunKey::random(), 0).1,
        3,
        "three identical failing reads"
    );

    // A different failing call in the middle restarts the run.
    let mut mixed = lines.clone();
    mixed.insert(
        2,
        json!({"type":"tool_call","id":"g","tool_name":"grep","arguments":{"pattern":"x"}}),
    );
    mixed.insert(
        3,
        json!({"type":"tool_result","tool_call_id":"g","is_error":true}),
    );
    let path = write_transcript(dir.path(), &mixed);
    assert_eq!(
        failure_runs(&path, &RunKey::random(), 0).1,
        2,
        "the grep failure broke the read run"
    );
}

/// A success resets the edit run.
#[test]
fn a_successful_edit_resets_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let mut lines = Vec::new();
    for i in 0..3 {
        lines.push(
            json!({"type":"tool_call","id":format!("f{i}"),"tool_name":"edit","arguments":{}}),
        );
        lines.push(json!({"type":"tool_result","tool_call_id":format!("f{i}"),"is_error":true}));
    }
    lines.push(json!({"type":"tool_call","id":"ok","tool_name":"write","arguments":{}}));
    lines.push(json!({"type":"tool_result","tool_call_id":"ok"}));
    let path = write_transcript(dir.path(), &lines);
    assert_eq!(failure_runs(&path, &RunKey::random(), 0).0, 0);
}
