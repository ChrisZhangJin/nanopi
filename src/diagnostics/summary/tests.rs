use super::super::Numbers;
use super::*;
fn record(ms: f64, outcome: Outcome) -> Record {
    Record {
        schema_version: 1,
        timestamp: "2026-12-06T00:00:00Z".into(),
        run_id: "test".into(),
        build: "build-a".into(),
        pid: 1,
        seq: 0,
        uptime_ms: 10,
        operation: Metric::ToolExecute,
        label: Label::Read,
        outcome,
        span_id: 1,
        parent_span_id: 0,
        duration_ms: Some(ms),
        numbers: Numbers::default(),
        dropped_total: 0,
        writer_errors: 0,
        ui_phase: None,
        detail: None,
    }
}
#[test]
fn percentiles_exclude_incomplete_work_and_report_error_counts() {
    let mut stats = Stats::default();
    for ms in [10.0, 20.0, 30.0, 40.0] {
        stats.add(&record(ms, Outcome::Ok));
    }
    stats.add(&record(50.0, Outcome::Error));
    stats.add(&record(10000.0, Outcome::Incomplete));
    let v = stats.value();
    assert_eq!(v["duration_samples"], 5);
    assert_eq!(v["mean_ms"], 30.0);
    assert_eq!(v["p50_ms"], 30.0);
    assert_eq!(v["p95_ms"], 50.0);
    assert_eq!(v["incomplete"], 1);
}
#[test]
fn builds_group_separately_and_malformed_tails_are_explicit() {
    let home = tempfile::tempdir().unwrap();
    let mut text = String::new();
    for build in ["build-a", "build-a-dirty"] {
        let mut r = record(10.0, Outcome::Ok);
        r.build = build.into();
        text.push_str(&serde_json::to_string(&r).unwrap());
        text.push('\n');
    }
    text.push_str("{partial");
    fs::write(home.path().join("events.jsonl"), text).unwrap();
    let v = summarize(home.path()).unwrap();
    assert_eq!(v["groups"].as_array().unwrap().len(), 2);
    assert_ne!(v["groups"][0]["build"], v["groups"][1]["build"]);
    assert_eq!(v["parse_errors"], 1);
    assert_eq!(v["incomplete"], true);
}
#[test]
fn details_are_counted_per_value_and_bounded() {
    let home = tempfile::tempdir().unwrap();
    let mut text = String::new();
    for i in 0..(DETAIL_VALUES + 5) {
        let mut r = record(1.0, Outcome::Ok);
        r.detail = Some(Detail::default().tool("bash").session(&format!("s{i}")));
        text.push_str(&serde_json::to_string(&r).unwrap());
        text.push('\n');
    }
    text.push_str(&serde_json::to_string(&record(1.0, Outcome::Ok)).unwrap());
    text.push('\n');
    fs::write(home.path().join("events.jsonl"), text).unwrap();
    let v = summarize(home.path()).unwrap();
    assert_eq!(v["details"]["tool"]["values"][0]["value"], "bash");
    assert_eq!(
        v["details"]["tool"]["values"][0]["count"],
        (DETAIL_VALUES + 5) as u64
    );
    assert_eq!(
        v["details"]["session"]["values"].as_array().unwrap().len(),
        DETAIL_VALUES
    );
    assert_eq!(v["details"]["session"]["other"], 5);
}
#[test]
fn basic_records_produce_no_details_section() {
    let home = tempfile::tempdir().unwrap();
    let line = serde_json::to_string(&record(1.0, Outcome::Ok)).unwrap();
    assert!(!line.contains("detail"));
    fs::write(home.path().join("events.jsonl"), format!("{line}\n")).unwrap();
    assert!(summarize(home.path()).unwrap().get("details").is_none());
}
#[test]
fn reservoir_has_a_fixed_memory_budget() {
    let mut stats = Stats::default();
    for i in 0..100_000 {
        stats.add(&record(i as f64, Outcome::Ok));
    }
    assert_eq!(stats.samples.len(), SAMPLE_CAP);
    assert_eq!(stats.value()["percentiles_approximate"], true);
}
