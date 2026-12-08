//! Bounded, offline summaries of the versioned numeric event schema.
use super::{Detail, Label, Metric, Outcome, Record};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::Path;

const MAX_BYTES: usize = 128 * 1024 * 1024;
const MAX_LINE: usize = 4096;
const MAX_RUNS: usize = 256;
const MAX_GROUPS: usize = 1024;
const SAMPLE_CAP: usize = 2048;
/// Distinct values kept per detail field; later new values are counted
/// in `other` rather than listed.
const DETAIL_VALUES: usize = 64;

/// Counts of the `detailed` level's text fields, per field and value.
/// Empty (and omitted from the output) for basic-level runs.
#[derive(Default)]
pub(super) struct DetailCounts {
    fields: BTreeMap<&'static str, (BTreeMap<String, u64>, u64)>,
}
impl DetailCounts {
    fn add(&mut self, detail: &Detail) {
        let fields: [(&'static str, &Option<String>); 8] = [
            ("tool", &detail.tool),
            ("command", &detail.command),
            ("model", &detail.model),
            ("account", &detail.account),
            ("error", &detail.error),
            ("reason", &detail.reason),
            ("file", &detail.file),
            ("session", &detail.session),
        ];
        for (name, value) in fields {
            let Some(value) = value else { continue };
            // Summaries re-read files a user may have edited: cap again.
            let value: String = value.chars().take(super::DETAIL_CAP).collect();
            let (values, other) = self.fields.entry(name).or_default();
            if let Some(count) = values.get_mut(&value) {
                *count += 1;
            } else if values.len() < DETAIL_VALUES {
                values.insert(value, 1);
            } else {
                *other += 1;
            }
        }
    }
    fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }
    fn value(&self) -> Value {
        let mut out = serde_json::Map::new();
        for (name, (values, other)) in &self.fields {
            let mut list: Vec<(&String, &u64)> = values.iter().collect();
            list.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
            let list: Vec<Value> = list.into_iter().map(|(v, c)| json!({"value": v, "count": c})).collect();
            out.insert((*name).into(), json!({"values": list, "other": other}));
        }
        Value::Object(out)
    }
}

#[derive(Default)]
struct Stats {
    count: u64,
    ok: u64,
    error: u64,
    incomplete: u64,
    duration_count: u64,
    sum: f64,
    max: f64,
    samples: Vec<f64>,
    bytes: u64,
    items: u64,
    truncated: u64,
    max_event_depth: u64,
    max_steer_depth: u64,
    max_follow_up_depth: u64,
    runs: std::collections::BTreeSet<String>,
}
impl Stats {
    fn add(&mut self, r: &Record) {
        self.count += 1;
        self.runs.insert(r.run_id.clone());
        match r.outcome {
            Outcome::Ok => self.ok += 1,
            Outcome::Error => self.error += 1,
            Outcome::Incomplete => self.incomplete += 1,
        }
        if let Some(ms) = r
            .duration_ms
            .filter(|v| v.is_finite() && *v >= 0.0 && r.outcome != Outcome::Incomplete)
        {
            self.duration_count += 1;
            self.sum += ms;
            self.max = self.max.max(ms);
            if self.samples.len() < SAMPLE_CAP {
                self.samples.push(ms);
            } else {
                // Deterministic reservoir sampling, with no new RNG dependency.
                let n = self.duration_count;
                let mut z = n.wrapping_add(0x9e3779b97f4a7c15);
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
                let index = ((z ^ (z >> 31)) % n) as usize;
                if index < SAMPLE_CAP {
                    self.samples[index] = ms;
                }
            }
        }
        self.bytes = self.bytes.saturating_add(r.numbers.bytes.unwrap_or(0));
        self.items = self.items.saturating_add(r.numbers.items.unwrap_or(0));
        self.truncated += u64::from(r.numbers.truncated == Some(true));
        self.max_event_depth = self.max_event_depth.max(r.numbers.event_depth.unwrap_or(0));
        self.max_steer_depth = self.max_steer_depth.max(r.numbers.steer_depth.unwrap_or(0));
        self.max_follow_up_depth = self
            .max_follow_up_depth
            .max(r.numbers.follow_up_depth.unwrap_or(0));
    }
    fn value(mut self) -> Value {
        self.samples.sort_by(f64::total_cmp);
        let percentile = |p: f64| {
            self.samples
                .get(((self.samples.len() as f64 * p).ceil() as usize).saturating_sub(1))
                .copied()
        };
        json!({"count":self.count,"ok":self.ok,"errors":self.error,"incomplete":self.incomplete,
            "duration_samples":self.duration_count,"mean_ms":if self.duration_count>0 {Some(self.sum/self.duration_count as f64)} else {None},
            "p50_ms":percentile(0.5),"p95_ms":percentile(0.95),"max_ms":if self.duration_count>0 {Some(self.max)} else {None},
            "percentiles_approximate":self.duration_count>SAMPLE_CAP as u64,
            "runs":self.runs.len(),"bytes":self.bytes,"items":self.items,"truncated":self.truncated,
            "max_event_depth":self.max_event_depth,"max_steer_depth":self.max_steer_depth,"max_follow_up_depth":self.max_follow_up_depth})
    }
}

#[derive(Default)]
struct Run {
    start: bool,
    end: bool,
    dropped: u64,
    writer_errors: u64,
    peak: u64,
    first_uptime_ms: Option<u64>,
    last_uptime_ms: u64,
}

#[derive(Default)]
pub(super) struct Collector {
    records: u64,
    peak_rss_kib: u64,
    max_ui_stall_ms: u64,
    groups: BTreeMap<(String, Metric, Label), Stats>,
    details: DetailCounts,
}
impl Collector {
    pub(super) fn push(&mut self, record: &Record) {
        self.records += 1;
        if let Some(detail) = &record.detail {
            self.details.add(detail);
        }
        self.peak_rss_kib = self
            .peak_rss_kib
            .max(record.numbers.peak_rss_kib.unwrap_or(0))
            .max(record.numbers.rss_kib.unwrap_or(0));
        if matches!(
            record.operation,
            Metric::EventLoopStalled | Metric::EventLoopRecovered
        ) {
            self.max_ui_stall_ms = self
                .max_ui_stall_ms
                .max(record.duration_ms.unwrap_or(0.0).max(0.0) as u64);
        }
        self.groups
            .entry((record.build.clone(), record.operation, record.label))
            .or_default()
            .add(record);
    }
    pub(super) fn value(self, run_id: &str, dropped: u64, writer_errors: u64) -> Value {
        let groups: Vec<Value> = self.groups.into_iter().map(|((build,operation,label), stats)| {
            json!({"build":build,"operation":operation,"label":label,"stats":stats.value()})
        }).collect();
        let mut value = json!({"schema_version":1,"run_id":run_id,"complete":dropped==0 && writer_errors==0,
            "records":self.records,"dropped_records":dropped,"writer_errors":writer_errors,
            "peak_rss_kib":self.peak_rss_kib,"max_ui_stall_ms":self.max_ui_stall_ms,"groups":groups});
        if !self.details.is_empty() {
            value["details"] = self.details.value();
        }
        value
    }
}

fn plain_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

/// Returns JSON even for an empty directory. Limits and lost samples are
/// explicit; never interpret retained samples as a complete production trace.
pub fn summarize(directory: &Path) -> io::Result<Value> {
    if !plain_directory(directory) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a real diagnostics directory",
        ));
    }
    let mut dirs = Vec::new();
    let mut limited = false;
    if [
        "events.jsonl",
        "events.1.jsonl",
        "events.2.jsonl",
        "summary.json",
    ]
    .iter()
    .any(|name| directory.join(name).exists())
    {
        dirs.push(directory.to_path_buf());
    } else {
        let mut visited = 0usize;
        for entry in fs::read_dir(directory)?.take(MAX_RUNS + 1) {
            visited += 1;
            if visited > MAX_RUNS {
                limited = true;
                break;
            }
            let path = entry?.path();
            if plain_directory(&path)
                && path
                    .file_name()
                    .and_then(|v| v.to_str())
                    .is_some_and(|v| v.starts_with("run-"))
            {
                dirs.push(path);
            }
        }
    }
    dirs.sort();
    let mut groups: BTreeMap<(String, Metric, Label), Stats> = BTreeMap::new();
    let mut runs: BTreeMap<String, Run> = BTreeMap::new();
    let mut consumed = 0usize;
    let mut records = 0u64;
    let mut parse_errors = 0u64;
    let mut skipped_groups = 0u64;
    let mut run_summaries = Vec::new();
    let mut summaries_complete = BTreeSet::new();
    let mut summary_counts = BTreeMap::new();
    let mut summary_losses = BTreeMap::new();
    let mut detail_counts = BTreeMap::<String, u64>::new();
    let mut summary_records = 0u64;
    let mut details = DetailCounts::default();
    'runs: for dir in dirs {
        let summary_path = dir.join("summary.json");
        if fs::symlink_metadata(&summary_path)
            .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
        {
            match fs::metadata(&summary_path) {
                Ok(meta)
                    if meta.len() <= 4 * 1024 * 1024
                        && consumed.saturating_add(meta.len() as usize) <= MAX_BYTES =>
                {
                    consumed += meta.len() as usize;
                    match fs::read(&summary_path)
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    {
                        Some(value) if value["schema_version"] == 1 => {
                            summary_records = summary_records
                                .saturating_add(value["records"].as_u64().unwrap_or(0));
                            if let Some(id) = value["run_id"].as_str() {
                                let id = id.to_owned();
                                summary_counts
                                    .insert(id.clone(), value["records"].as_u64().unwrap_or(0));
                                summary_losses.insert(
                                    id.clone(),
                                    (
                                        value["dropped_records"].as_u64().unwrap_or(0),
                                        value["writer_errors"].as_u64().unwrap_or(0),
                                    ),
                                );
                                if value["complete"] == true {
                                    summaries_complete.insert(id);
                                }
                            }
                            run_summaries.push(value);
                        }
                        _ => parse_errors += 1,
                    }
                }
                Ok(_) => limited = true,
                Err(_) => parse_errors += 1,
            }
        }
        for path in ["events.2.jsonl", "events.1.jsonl", "events.jsonl"].map(|n| dir.join(n)) {
            if !fs::symlink_metadata(&path)
                .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
            {
                continue;
            }
            let file = File::open(&path)?;
            let mut reader = BufReader::new(file);
            let mut line = Vec::new();
            let mut oversized = false;
            loop {
                let buf = reader.fill_buf()?;
                if buf.is_empty() {
                    if !line.is_empty() || oversized {
                        parse_errors += 1;
                    }
                    break;
                }
                let end = buf
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(buf.len(), |n| n + 1);
                consumed += end;
                if consumed > MAX_BYTES {
                    limited = true;
                    break 'runs;
                }
                let newline = buf[end - 1] == b'\n';
                if line.len() + end <= MAX_LINE && !oversized {
                    line.extend_from_slice(&buf[..end]);
                } else {
                    oversized = true;
                }
                reader.consume(end);
                if !newline {
                    continue;
                }
                let record = if oversized {
                    None
                } else {
                    serde_json::from_slice::<Record>(&line).ok()
                };
                line.clear();
                oversized = false;
                let Some(r) = record.filter(|r| r.schema_version == 1) else {
                    parse_errors += 1;
                    continue;
                };
                if !runs.contains_key(&r.run_id) && runs.len() >= MAX_RUNS {
                    limited = true;
                    continue;
                }
                records += 1;
                *detail_counts.entry(r.run_id.clone()).or_default() += 1;
                if let Some(detail) = &r.detail {
                    details.add(detail);
                }
                let run = runs.entry(r.run_id.clone()).or_default();
                if r.operation == Metric::Run {
                    run.start |= r.duration_ms.is_none();
                    run.end |= r.duration_ms.is_some() && r.outcome == Outcome::Ok;
                }
                run.first_uptime_ms = Some(
                    run.first_uptime_ms
                        .map_or(r.uptime_ms, |v| v.min(r.uptime_ms)),
                );
                run.last_uptime_ms = run.last_uptime_ms.max(r.uptime_ms);
                run.dropped = run.dropped.max(r.dropped_total);
                run.writer_errors = run.writer_errors.max(r.writer_errors);
                run.peak = run
                    .peak
                    .max(r.numbers.peak_rss_kib.unwrap_or(0))
                    .max(r.numbers.rss_kib.unwrap_or(0));
                let key = (r.build.clone(), r.operation, r.label);
                if !groups.contains_key(&key) && groups.len() >= MAX_GROUPS {
                    skipped_groups += 1;
                    limited = true;
                    continue;
                }
                groups.entry(key).or_default().add(&r);
            }
        }
    }
    let mut dropped = 0u64;
    let mut errors = 0u64;
    for (id, run) in &runs {
        let (run_dropped, run_errors) = summary_losses
            .get(id)
            .copied()
            .unwrap_or((run.dropped, run.writer_errors));
        dropped = dropped.saturating_add(run_dropped);
        errors = errors.saturating_add(run_errors);
    }
    for (id, (run_dropped, run_errors)) in &summary_losses {
        if !runs.contains_key(id) {
            dropped = dropped.saturating_add(*run_dropped);
            errors = errors.saturating_add(*run_errors);
        }
    }
    let raw_partial = runs
        .iter()
        .any(|(id, r)| (!r.start || !r.end) && !summaries_complete.contains(id));
    let detail_lost = summary_counts
        .iter()
        .any(|(id, count)| detail_counts.get(id).copied().unwrap_or(0) < *count);
    let detail_history_incomplete = limited || parse_errors > 0 || raw_partial || detail_lost;
    let incomplete = limited
        || parse_errors > 0
        || dropped > 0
        || errors > 0
        || raw_partial
        || run_summaries.iter().any(|v| v["complete"] != true);
    let groups: Vec<Value> = groups.into_iter().map(|((build,operation,label), stats)| {
        json!({"build":build,"operation":operation,"label":label,"stats":stats.value()})
    }).collect();
    let runs: Vec<Value> = runs
        .into_iter()
        .map(|(id, r)| {
            let full = run_summaries.iter().find(|summary| summary["run_id"] == id);
            json!({"run_id":id,"start_retained":r.start,"ended":r.end,
            "dropped_records":summary_losses.get(&id).map_or(r.dropped, |v| v.0),
            "writer_errors":summary_losses.get(&id).map_or(r.writer_errors, |v| v.1),
            "peak_rss_kib":full.and_then(|v| v["peak_rss_kib"].as_u64()).unwrap_or(r.peak),
            "max_ui_stall_ms":full.and_then(|v| v["max_ui_stall_ms"].as_u64()).unwrap_or(0),
            "first_uptime_ms":r.first_uptime_ms,"last_uptime_ms":r.last_uptime_ms})
        })
        .collect();
    let peak_rss_kib = run_summaries
        .iter()
        .filter_map(|v| v["peak_rss_kib"].as_u64())
        .chain(runs.iter().filter_map(|v| v["peak_rss_kib"].as_u64()))
        .max()
        .unwrap_or(0);
    let max_ui_stall_ms = run_summaries
        .iter()
        .filter_map(|v| v["max_ui_stall_ms"].as_u64())
        .chain(runs.iter().filter_map(|v| v["max_ui_stall_ms"].as_u64()))
        .max()
        .unwrap_or(0);
    let mut value = json!({"schema_version":1,"records":records,"summary_records":summary_records,
        "incomplete":incomplete,"detail_history_incomplete":detail_history_incomplete,"input_limited":limited,
        "parse_errors":parse_errors,"skipped_groups":skipped_groups,"dropped_records":dropped,"writer_errors":errors,
        "peak_rss_kib":peak_rss_kib,"max_ui_stall_ms":max_ui_stall_ms,
        "percentile_reservoir_size":SAMPLE_CAP,"runs":runs,"run_summaries":run_summaries,"groups":groups});
    // Detail fields from the retained event logs (`detailed` level only).
    if !details.is_empty() {
        value["details"] = details.value();
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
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
        assert_eq!(v["details"]["tool"]["values"][0]["count"], (DETAIL_VALUES + 5) as u64);
        assert_eq!(v["details"]["session"]["values"].as_array().unwrap().len(), DETAIL_VALUES);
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
}
