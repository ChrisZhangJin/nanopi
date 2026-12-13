//! Design §3.2 / T24: successful calls (foreground and jobs) feed the
//! `tool_durations` table once each, keyed by repo name and class.
use super::*;
use crate::agent::worker_timeline::{
    live_view, Fields, Id, Ids, Kind, Outcome, Phase, TimelineLine, ToolKind,
};
use serde_json::json;

fn id(n: u8) -> Id {
    Id::from_hex(&format!("{n:02x}").repeat(16)).unwrap()
}

fn write(path: &std::path::Path, lines: &[serde_json::Value]) {
    std::fs::write(
        path,
        lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
    )
    .unwrap();
}

fn call(
    id: &str,
    tool: &str,
    cmd: &str,
    start: &str,
    end: &str,
    err: bool,
) -> [serde_json::Value; 2] {
    [
        json!({"type":"tool_call","id":id,"timestamp":start,"tool_name":tool,"arguments":{"command":cmd}}),
        json!({"type":"tool_result","tool_call_id":id,"timestamp":end,"is_error":err}),
    ]
}

fn row(
    repo: &str,
    tool: &str,
    class: &str,
) -> Option<crate::stats::tool_durations::ToolDurationRow> {
    crate::stats::tool_durations::Store::open_default()
        .unwrap()
        .tool_duration(repo, tool, class)
        .unwrap()
}

#[test]
fn repo_name_is_the_repo_root_dir_name_not_a_path() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("myrepo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join("src/deep")).unwrap();
    assert_eq!(repo_name(&repo.join("src/deep")), "myrepo");
    // A linked worktree names its main repo.
    let wt = dir.path().join("wt-a8");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::create_dir_all(repo.join(".git/worktrees/wt-a8")).unwrap();
    std::fs::write(
        wt.join(".git"),
        format!("gitdir: {}\n", repo.join(".git/worktrees/wt-a8").display()),
    )
    .unwrap();
    assert_eq!(repo_name(&wt), "myrepo");
    // Outside a repo: the directory's own name.
    let plain = dir.path().join("loose");
    std::fs::create_dir_all(&plain).unwrap();
    assert_eq!(repo_name(&plain), "loose");
}

/// Failed calls are not recorded; bash calls use a fixed command class,
/// other tools their name; nothing else of the command is kept.
#[test]
fn failed_calls_are_skipped_and_classes_are_plain() {
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("transcript.jsonl");
    let mut lines = vec![json!({"type":"session","cwd":"/work/nanopi"})];
    lines.extend(call(
        "ok1",
        "bash",
        "cargo build --release --token sk-x",
        "2026-01-01T00:00:00Z",
        "2026-01-01T00:00:10Z",
        false,
    ));
    lines.extend(call(
        "bad",
        "bash",
        "cargo build",
        "2026-01-01T00:01:00Z",
        "2026-01-01T00:01:50Z",
        true,
    ));
    lines.extend(call(
        "r1",
        "read",
        "",
        "2026-01-01T00:02:00Z",
        "2026-01-01T00:02:01Z",
        false,
    ));
    write(&t, &lines);
    let got: Vec<_> = TranscriptDurations::default()
        .poll(&t, &[], "nanopi")
        .into_iter()
        .map(|(s, _)| (s.tool, s.class, s.ms))
        .collect();
    assert_eq!(
        got,
        vec![
            ("bash".into(), "cargo build".into(), 10_000),
            ("read".into(), "read".into(), 1_000)
        ]
    );
}

#[test]
fn grep_arguments_are_neither_stored_nor_used_for_active_lookup() {
    let _home = crate::TempNanopiHome::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("transcript.jsonl");
    let [start, end] = call(
        "g",
        "bash",
        "grep secretword privatefile",
        "2026-01-01T00:00:00Z",
        "2026-01-01T00:00:03Z",
        false,
    );
    write(&path, &[start]);
    let mut transcript = TranscriptDurations::default();
    assert!(transcript.poll(&path, &[], "nanopi").is_empty());
    let p = id(1);
    let journal = vec![
        TimelineLine::new(Kind::Boot, p, 1, 0),
        TimelineLine::new(Kind::Begin, p, 2, 0)
            .span(8, Phase::Tool)
            .tool(ToolKind::Bash)
            .ids(Ids::new().with_tool_call(1, 1)),
    ];
    let (tool, class) =
        active_baseline_key(&live_view(&journal, 1_000), &journal, &transcript).unwrap();
    assert_eq!((tool.as_str(), class.as_str()), ("bash", "grep"));

    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(file, "{end}").unwrap();
    submit_samples(RecordedCalls::default().fresh(transcript.poll(&path, &[], "nanopi")));

    let expected = lookup_expect("nanopi", &tool, &class).unwrap();
    assert_eq!((expected.calls, expected.avg_ms), (1, 3_000));
    let store = crate::stats::tool_durations::Store::open_default().unwrap();
    let rows = store.tool_durations(Some("nanopi"), None, 10).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].tool.as_str(), rows[0].class.as_str()),
        ("bash", "grep")
    );
    for arg in ["secretword", "privatefile"] {
        assert!(store
            .tool_durations(Some("nanopi"), Some(arg), 10)
            .unwrap()
            .is_empty());
    }
}

/// Foreground calls are timed by their timeline `Phase::Tool` span in
/// milliseconds, not by the whole-second transcript timestamps; a call
/// whose span has not ended waits, and is still recorded once.
#[test]
fn foreground_calls_use_timeline_milliseconds() {
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("transcript.jsonl");
    let mut lines = Vec::new();
    // Same second: the transcript alone would say 0 ms / 1 000 ms.
    lines.extend(call(
        "a",
        "read",
        "",
        "2026-01-01T00:00:00Z",
        "2026-01-01T00:00:00Z",
        false,
    ));
    lines.extend(call(
        "b",
        "bash",
        "cd x && cargo test",
        "2026-01-01T00:00:01Z",
        "2026-01-01T00:00:02Z",
        false,
    ));
    lines.extend(call(
        "c",
        "bash",
        "ls",
        "2026-01-01T00:00:03Z",
        "2026-01-01T00:00:04Z",
        false,
    ));
    write(&t, &lines);
    let p = id(1);
    let tool = |seq, span, call, kind, t0: u64, t1: u64| {
        [
            TimelineLine::new(Kind::Begin, p, seq, t0)
                .span(span, Phase::Tool)
                .tool(kind)
                .ids(Ids::new().with_tool_call(call, 1)),
            TimelineLine::new(Kind::End, p, seq + 1, t1)
                .span(span, Phase::Tool)
                .tool(kind)
                .ids(Ids::new().with_tool_call(call, 1))
                .outcome(Outcome::Ok)
                .from_mono(t0)
                .fields(Fields::default()),
        ]
    };
    let mut journal = vec![TimelineLine::new(Kind::Boot, p, 1, 0)];
    journal.extend(tool(2, 4, 1, ToolKind::Read, 100, 137));
    journal.extend(tool(4, 5, 2, ToolKind::Bash, 1_000, 1_850));
    // Call 3's span is still open on this poll.
    journal.push(
        TimelineLine::new(Kind::Begin, p, 6, 3_000)
            .span(6, Phase::Tool)
            .tool(ToolKind::Bash)
            .ids(Ids::new().with_tool_call(3, 1)),
    );
    let mut transcript = TranscriptDurations::default();
    let mut seen = RecordedCalls::default();
    let got: Vec<_> = seen
        .fresh(transcript.poll(&t, &journal, "nanopi"))
        .into_iter()
        .map(|s| (s.tool, s.class, s.ms))
        .collect();
    assert_eq!(
        got,
        vec![
            ("read".into(), "read".into(), 37),
            ("bash".into(), "cargo test".into(), 850)
        ]
    );
    journal.extend(
        tool(6, 6, 3, ToolKind::Bash, 3_000, 3_004)[1..]
            .iter()
            .cloned(),
    );
    let got: Vec<_> = seen
        .fresh(transcript.poll(&t, &journal, "nanopi"))
        .into_iter()
        .map(|s| (s.class, s.ms))
        .collect();
    assert_eq!(got, vec![("ls".into(), 4)]);
    assert!(
        seen.fresh(transcript.poll(&t, &journal, "nanopi"))
            .is_empty(),
        "each call once"
    );
    // A fresh reader over the same files yields the same keys: not re-recorded.
    assert!(seen
        .fresh(TranscriptDurations::default().poll(&t, &journal, "nanopi"))
        .is_empty());
}

/// The same call seen on two polls is written once.
#[test]
fn a_call_is_recorded_once_across_polls() {
    let _home = crate::TempNanopiHome::new();
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("transcript.jsonl");
    let mut lines = Vec::new();
    lines.extend(call(
        "c1",
        "bash",
        "cargo test",
        "2026-01-01T00:00:00Z",
        "2026-01-01T00:01:00Z",
        false,
    ));
    write(&t, &lines);
    let mut seen = RecordedCalls::default();
    let first = seen.fresh(TranscriptDurations::default().poll(&t, &[], "nanopi"));
    assert_eq!(first.len(), 1);
    submit_samples(first);
    let again = seen.fresh(TranscriptDurations::default().poll(&t, &[], "nanopi"));
    assert!(again.is_empty(), "already recorded");
    submit_samples(again);
    lines.extend(call(
        "c2",
        "bash",
        "cargo test",
        "2026-01-01T00:02:00Z",
        "2026-01-01T00:02:30Z",
        false,
    ));
    write(&t, &lines);
    submit_samples(seen.fresh(TranscriptDurations::default().poll(&t, &[], "nanopi")));
    let r = row("nanopi", "bash", "cargo test").unwrap();
    assert_eq!(
        (r.calls, r.total_ms, r.max_ms, r.last_ms),
        (2, 90_000, 60_000, 30_000)
    );
}

#[test]
fn incremental_reader_keeps_unfinished_calls_and_partial_lines() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("transcript.jsonl");
    let [start, end] = call(
        "c",
        "bash",
        "cargo test",
        "2026-01-01T00:00:00Z",
        "2026-01-01T00:00:03Z",
        false,
    );
    write(&path, &[start]);
    let mut transcript = TranscriptDurations::default();
    assert!(transcript.poll(&path, &[], "nanopi").is_empty());
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    write!(file, "{end}").unwrap();
    assert!(transcript.poll(&path, &[], "nanopi").is_empty());
    writeln!(file).unwrap();
    let samples = transcript.poll(&path, &[], "nanopi");
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].0.ms, 3_000);
    assert!(transcript.poll(&path, &[], "nanopi").is_empty());
}

/// A foreground `cargo test` and a background `cargo test` job land in
/// the same `tool = bash` row; a job is recorded once.
#[test]
fn foreground_and_job_runs_share_one_row() {
    let _home = crate::TempNanopiHome::new();
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("transcript.jsonl");
    let job = id(3);
    let mut lines = Vec::new();
    lines.extend(call(
        "f1",
        "bash",
        "cargo test --lib",
        "2026-01-01T00:00:00Z",
        "2026-01-01T00:00:40Z",
        false,
    ));
    lines.push(json!({"type":"tool_call","id":"j","tool_name":"job_start","arguments":{"command":"cargo test --all"}}));
    lines.push(json!({"type":"tool_result","tool_call_id":"j","is_error":false,"content":json!({"job": job.to_hex(), "state":"running"}).to_string()}));
    write(&t, &lines);
    let p = id(1);
    let ids = Ids::new().with_job(job, id(4));
    let journal = vec![
        TimelineLine::new(Kind::Boot, p, 1, 0),
        TimelineLine::new(Kind::Begin, p, 2, 1_000)
            .span(5, Phase::Job)
            .tool(ToolKind::Bash)
            .ids(ids),
        TimelineLine::new(Kind::End, p, 3, 61_000)
            .span(5, Phase::Job)
            .tool(ToolKind::Bash)
            .ids(ids)
            .outcome(Outcome::Ok)
            .from_mono(1_000)
            .fields(Fields::default()),
    ];
    let mut seen = RecordedCalls::default();
    for _ in 0..2 {
        let mut transcript = TranscriptDurations::default();
        let mut samples = transcript.poll(&t, &[], "nanopi");
        samples.extend(transcript.completed_jobs(&journal, "nanopi"));
        submit_samples(seen.fresh(samples));
    }
    let r = row("nanopi", "bash", "cargo test").unwrap();
    assert_eq!(
        (r.calls, r.total_ms, r.max_ms),
        (2, 100_000, 60_000),
        "{r:?}"
    );
    assert!(row("nanopi", "job_start", "cargo test").is_none());
}

/// A failed job is not recorded.
#[test]
fn failed_jobs_are_not_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("transcript.jsonl");
    let job = id(3);
    write(
        &t,
        &[
            json!({"type":"tool_call","id":"j","tool_name":"job_start","arguments":{"command":"cargo test"}}),
            json!({"type":"tool_result","tool_call_id":"j","is_error":false,"content":json!({"job": job.to_hex()}).to_string()}),
        ],
    );
    let p = id(1);
    let ids = Ids::new().with_job(job, id(4));
    let journal = vec![
        TimelineLine::new(Kind::Begin, p, 2, 0)
            .span(5, Phase::Job)
            .tool(ToolKind::Bash)
            .ids(ids),
        TimelineLine::new(Kind::End, p, 3, 9_000)
            .span(5, Phase::Job)
            .tool(ToolKind::Bash)
            .ids(ids)
            .outcome(Outcome::Error)
            .from_mono(0)
            .fields(Fields::default()),
    ];
    let mut transcript = TranscriptDurations::default();
    transcript.poll(&t, &[], "nanopi");
    assert!(transcript.completed_jobs(&journal, "nanopi").is_empty());
}

/// The active span's key: a running read is its own class; a running
/// bash is its command class; a job is `bash` with its job's class.
#[test]
fn active_key_uses_the_span_tool_and_class() {
    let _home = crate::TempNanopiHome::new();
    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("transcript.jsonl");
    write(
        &t,
        &[
            json!({"type":"tool_call","id":"b","tool_name":"bash","arguments":{"command":"cargo build -q"}}),
        ],
    );
    let p = id(1);
    let read = vec![
        TimelineLine::new(Kind::Boot, p, 1, 0),
        TimelineLine::new(Kind::Begin, p, 2, 0)
            .span(7, Phase::Tool)
            .tool(ToolKind::Read),
    ];
    let mut transcript = TranscriptDurations::default();
    transcript.poll(&t, &[], "nanopi");
    let key = active_baseline_key(&live_view(&read, 1_000), &read, &transcript).unwrap();
    assert_eq!((key.0.as_str(), key.1.as_str()), ("read", "read"));
    let bash = vec![
        TimelineLine::new(Kind::Boot, p, 1, 0),
        TimelineLine::new(Kind::Begin, p, 2, 0)
            .span(8, Phase::Tool)
            .tool(ToolKind::Bash)
            .ids(Ids::new().with_tool_call(1, 1)),
    ];
    let key = active_baseline_key(&live_view(&bash, 1_000), &bash, &transcript).unwrap();
    assert_eq!((key.0.as_str(), key.1.as_str()), ("bash", "cargo build"));
    // Lookups: no row yet is `calls: 0`; after a record it is known.
    assert_eq!(
        lookup_expect("nanopi", "bash", "cargo build")
            .unwrap()
            .calls,
        0
    );
    submit_samples(vec![crate::stats::tool_durations::ToolSample {
        repo: "nanopi".into(),
        tool: "bash".into(),
        class: "cargo build".into(),
        ms: 45_000,
    }]);
    let x = lookup_expect("nanopi", "bash", "cargo build").unwrap();
    assert!(x.known());
    assert_eq!((x.calls, x.avg_ms), (1, 45_000));
    assert_eq!(
        lookup_expect("nanopi", "read", "read").unwrap().calls,
        0,
        "a read is not judged by bash"
    );
}
