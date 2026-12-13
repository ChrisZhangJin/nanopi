//! Model response times across sessions (`model_responses` in
//! `~/.nanopi/stats.db`, `/stats model-response`).
//!
//! One row per finished provider request of a named account/model, written
//! by `provider::latency`'s wrapper: whole-request time (every try and
//! retry wait included), the final try's wait for response headers and body
//! receive time, how many retries it took and how long they waited, and
//! whether it succeeded. No prompt, response text, URL or error text is
//! stored; the key is the `account/model` id.
//!
//! The adapters report the per-try parts through a task-local collector
//! ([`collect`] / [`begin_try`] / [`note_headers`] / [`note_body`] /
//! [`note_retry`]); outside a [`collect`] scope every call is a no-op.
//!
//! Samples are kept [`RETENTION_DAYS`] days and at most [`MAX_ROWS`] rows.
//! A part that was never measured (no headers arrived, the body was cut)
//! is stored as NULL and is shown empty (`—`), never as 0. Failed requests
//! are counted in their own column and are not part of any time statistic.

use rusqlite::params;
use std::sync::{Arc, Mutex};

use super::tool_durations::Store;

/// Days a sample is kept.
pub const RETENTION_DAYS: i64 = 30;
/// Most rows kept; the oldest go first.
pub const MAX_ROWS: i64 = 50_000;
/// Most models `/stats model-response` shows.
pub const MODEL_STATS_LIMIT: usize = 50;

/// Schema v2: one row per finished request.
pub(super) const MODEL_RESPONSES_V2: &str = "CREATE TABLE IF NOT EXISTS model_responses (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at INTEGER NOT NULL,
    model TEXT NOT NULL,
    ok INTEGER NOT NULL,
    total_ms INTEGER NOT NULL,
    headers_ms INTEGER,
    body_ms INTEGER,
    retries INTEGER NOT NULL,
    retry_wait_ms INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS model_responses_at ON model_responses(at);
CREATE INDEX IF NOT EXISTS model_responses_model ON model_responses(model, ok);";

/// Per-try parts of one request, as the adapters saw them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Timing {
    /// Wait for response headers of the final try; `None` if none arrived.
    pub headers_ms: Option<u64>,
    /// Body receive time of the final try; `None` if it never ended.
    pub body_ms: Option<u64>,
    /// Tries after the first.
    pub retries: u32,
    /// Sum of the backoff waits between tries.
    pub retry_wait_ms: u64,
}

/// One request to store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    /// `account/model`.
    pub model: String,
    pub ok: bool,
    /// Whole request, all tries and waits.
    pub total_ms: u64,
    pub timing: Timing,
}

tokio::task_local! {
    static SINK: Arc<Mutex<Timing>>;
}

/// Run `f` with a collector bound; returns its output and what the
/// adapters reported while it ran.
pub async fn collect<F: std::future::Future>(f: F) -> (F::Output, Timing) {
    let sink = Arc::new(Mutex::new(Timing::default()));
    let out = SINK.scope(sink.clone(), f).await;
    let timing = sink.lock().unwrap_or_else(|e| e.into_inner()).clone();
    (out, timing)
}

fn with_sink(f: impl FnOnce(&mut Timing)) {
    let _ = SINK.try_with(|sink| f(&mut sink.lock().unwrap_or_else(|e| e.into_inner())));
}

/// A new physical try starts: what the previous try measured no longer
/// describes the final one.
pub fn begin_try() {
    with_sink(|t| {
        t.headers_ms = None;
        t.body_ms = None;
    });
}

/// Response headers arrived after `ms`.
pub fn note_headers(ms: u64) {
    with_sink(|t| t.headers_ms = Some(ms));
}

/// The body ended (any outcome) after `ms`.
pub fn note_body(ms: u64) {
    with_sink(|t| t.body_ms = Some(ms));
}

/// A try failed and the adapter backs off for `wait_ms` before the next.
pub fn note_retry(wait_ms: u64) {
    with_sink(|t| {
        t.retries = t.retries.saturating_add(1);
        t.retry_wait_ms = t.retry_wait_ms.saturating_add(wait_ms);
    });
}

fn clamp_i64(v: u64) -> i64 {
    v.min(i64::MAX as u64) as i64
}

/// One stored row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub at: i64,
    pub model: String,
    pub ok: bool,
    pub total_ms: u64,
    pub headers_ms: Option<u64>,
    pub body_ms: Option<u64>,
    pub retries: u64,
    pub retry_wait_ms: u64,
}

impl Store {
    /// Store samples, then drop what is past retention or over the row cap,
    /// all in one transaction.
    pub fn record_model_responses(&mut self, samples: &[Sample], now_ms: i64) -> Result<usize, String> {
        if samples.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction().map_err(|e| format!("stats store: {e}"))?;
        let err = |e: rusqlite::Error| format!("stats store: {e}");
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO model_responses (at, model, ok, total_ms, headers_ms, body_ms, retries, retry_wait_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )
                .map_err(err)?;
            for s in samples {
                stmt.execute(params![
                    now_ms,
                    s.model,
                    s.ok as i64,
                    clamp_i64(s.total_ms),
                    s.timing.headers_ms.map(clamp_i64),
                    s.timing.body_ms.map(clamp_i64),
                    i64::from(s.timing.retries),
                    clamp_i64(s.timing.retry_wait_ms),
                ])
                .map_err(err)?;
            }
        }
        let cutoff = now_ms.saturating_sub(RETENTION_DAYS * 86_400_000);
        tx.execute("DELETE FROM model_responses WHERE at < ?1", params![cutoff]).map_err(err)?;
        tx.execute(
            "DELETE FROM model_responses WHERE id <= COALESCE(
                (SELECT id FROM model_responses ORDER BY id DESC LIMIT 1 OFFSET ?1), 0)",
            params![MAX_ROWS],
        )
        .map_err(err)?;
        tx.commit().map_err(err)?;
        Ok(samples.len())
    }

    /// Every retained row, oldest first. `filter` keeps model ids
    /// containing it (case-insensitive).
    pub fn model_responses(&self, filter: Option<&str>) -> Result<Vec<Row>, String> {
        let err = |e: rusqlite::Error| format!("stats store: {e}");
        let mut stmt = self
            .conn
            .prepare(
                "SELECT at, model, ok, total_ms, headers_ms, body_ms, retries, retry_wait_ms
                 FROM model_responses
                 WHERE ?1 IS NULL OR instr(lower(model), lower(?1)) > 0
                 ORDER BY id",
            )
            .map_err(err)?;
        let u = |r: &rusqlite::Row<'_>, i: usize| r.get::<_, i64>(i).map(|v| v.max(0) as u64);
        let rows = stmt
            .query_map(params![filter], |r| {
                Ok(Row {
                    at: r.get(0)?,
                    model: r.get(1)?,
                    ok: r.get::<_, i64>(2)? != 0,
                    total_ms: u(r, 3)?,
                    headers_ms: r.get::<_, Option<i64>>(4)?.map(|v| v.max(0) as u64),
                    body_ms: r.get::<_, Option<i64>>(5)?.map(|v| v.max(0) as u64),
                    retries: u(r, 6)?,
                    retry_wait_ms: u(r, 7)?,
                })
            })
            .map_err(err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(err)
    }
}

/// Record one finished request in the store under `home`. Best effort for
/// the caller: errors are returned, never raised.
pub fn record(home: &std::path::Path, sample: Sample) -> Result<(), String> {
    let mut store = Store::open_with_timeout(&super::db_path_in(home), std::time::Duration::from_secs(1))?;
    store.record_model_responses(&[sample], chrono::Utc::now().timestamp_millis()).map(|_| ())
}

/// Aggregated statistics of one model. Time figures cover successful
/// requests only; `None` means no sample, not zero.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelSummary {
    pub model: String,
    /// Successful requests.
    pub ok: u64,
    /// Failed requests (listed apart, never in a time figure).
    pub failed: u64,
    pub mean_ms: Option<f64>,
    pub p50_ms: Option<u64>,
    pub p95_ms: Option<u64>,
    pub mean_headers_ms: Option<f64>,
    pub mean_body_ms: Option<f64>,
    /// Retried tries across the successful requests.
    pub retries: u64,
    /// Mean backoff wait of the successful requests that retried.
    pub mean_retry_wait_ms: Option<f64>,
}

/// Nearest-rank percentile of an ascending slice (`q` in 0..=1).
pub(crate) fn percentile(sorted: &[u64], q: f64) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = (q * sorted.len() as f64).ceil() as usize;
    Some(sorted[rank.clamp(1, sorted.len()) - 1])
}

pub(crate) fn mean(values: impl Iterator<Item = u64>) -> Option<f64> {
    let (sum, n) = values.fold((0u128, 0u64), |(s, n), v| (s + u128::from(v), n + 1));
    (n > 0).then(|| sum as f64 / n as f64)
}

/// Group rows per model (case-insensitively, the first spelling seen
/// names the group) and summarise. Most requests first, then by name.
pub fn summarize(rows: &[Row]) -> Vec<ModelSummary> {
    let mut groups: Vec<(String, Vec<&Row>)> = Vec::new();
    for r in rows {
        let key = r.model.to_lowercase();
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, v)) => v.push(r),
            None => groups.push((key, vec![r])),
        }
    }
    let mut out: Vec<ModelSummary> = groups
        .into_iter()
        .map(|(_, rs)| {
            let oks: Vec<&Row> = rs.iter().copied().filter(|r| r.ok).collect();
            let mut totals: Vec<u64> = oks.iter().map(|r| r.total_ms).collect();
            totals.sort_unstable();
            let retried: Vec<u64> = oks.iter().filter(|r| r.retries > 0).map(|r| r.retry_wait_ms).collect();
            ModelSummary {
                model: rs[0].model.clone(),
                ok: oks.len() as u64,
                failed: (rs.len() - oks.len()) as u64,
                mean_ms: mean(totals.iter().copied()),
                p50_ms: percentile(&totals, 0.50),
                p95_ms: percentile(&totals, 0.95),
                mean_headers_ms: mean(oks.iter().filter_map(|r| r.headers_ms)),
                mean_body_ms: mean(oks.iter().filter_map(|r| r.body_ms)),
                retries: oks.iter().map(|r| r.retries).sum(),
                mean_retry_wait_ms: mean(retried.into_iter()),
            }
        })
        .collect();
    out.sort_by(|a, b| (b.ok + b.failed).cmp(&(a.ok + a.failed)).then_with(|| a.model.cmp(&b.model)));
    out
}

/// Millisecond figure; a missing one is `—`, never `0`.
fn cell_ms(v: Option<f64>) -> String {
    match v {
        None => "—".into(),
        Some(ms) if ms < 1000.0 => format!("{ms:.0}ms"),
        Some(ms) => format!("{:.1}s", ms / 1000.0),
    }
}

/// `/stats model-response` table.
pub fn format_model_stats(rows: &[Row], filter: Option<&str>) -> Vec<String> {
    use crate::mode::agents_strip::display_safe;
    let all = summarize(rows);
    if all.is_empty() {
        let what = match filter {
            Some(f) => format!("no model responses matching `{}` recorded yet", display_safe(f)),
            None => "no model responses recorded yet".into(),
        };
        return vec![format!(
            "{what}; every finished request of a named account/model is sampled (kept {RETENTION_DAYS} days)"
        )];
    }
    let shown = &all[..all.len().min(MODEL_STATS_LIMIT)];
    let name_w = shown.iter().map(|s| display_safe(&s.model).chars().count()).max().unwrap_or(5).clamp(5, 40);
    let line = |name: String, c: [String; 9]| {
        format!(
            "{name:<name_w$}  {:>5}  {:>6}  {:>7}  {:>7}  {:>7}  {:>7}  {:>7}  {:>7}  {:>10}",
            c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7], c[8]
        )
    };
    let mut out = vec![line(
        "model".into(),
        ["ok", "failed", "avg", "p50", "p95", "headers", "body", "retries", "retry wait"].map(String::from),
    )];
    for s in shown {
        let n = display_safe(&s.model);
        let name: String =
            if n.chars().count() > 40 { n.chars().take(39).chain(std::iter::once('…')).collect() } else { n };
        out.push(line(
            name,
            [
                s.ok.to_string(),
                s.failed.to_string(),
                cell_ms(s.mean_ms),
                cell_ms(s.p50_ms.map(|v| v as f64)),
                cell_ms(s.p95_ms.map(|v| v as f64)),
                cell_ms(s.mean_headers_ms),
                cell_ms(s.mean_body_ms),
                s.retries.to_string(),
                cell_ms(s.mean_retry_wait_ms),
            ],
        ));
    }
    out.push(format!(
        "all sessions, last {RETENTION_DAYS} days; avg/p50/p95 = whole request incl. retries, successful requests only \
         (failed are counted in their own column); headers/body = final try; retry wait = mean per retried request; \
         — = no sample; at most {MODEL_STATS_LIMIT} models"
    ));
    out
}

/// Run `/stats model-response`. Reads the store only if it exists; never
/// creates it.
pub fn stats_lines(filter: Option<&str>) -> Vec<String> {
    let rows = match super::db_path() {
        Some(p) if p.exists() => match Store::open(&p).and_then(|s| s.model_responses(filter)) {
            Ok(rows) => rows,
            Err(e) => return vec![format!("stats: {e}")],
        },
        Some(_) => Vec::new(),
        None => return vec!["stats: cannot resolve NANOPI_HOME".into()],
    };
    format_model_stats(&rows, filter)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(model: &str, ok: bool, total_ms: u64, headers: Option<u64>, body: Option<u64>) -> Sample {
        Sample {
            model: model.into(),
            ok,
            total_ms,
            timing: Timing { headers_ms: headers, body_ms: body, retries: 0, retry_wait_ms: 0 },
        }
    }

    fn row(model: &str, ok: bool, total_ms: u64) -> Row {
        Row { at: 0, model: model.into(), ok, total_ms, headers_ms: None, body_ms: None, retries: 0, retry_wait_ms: 0 }
    }

    /// Mean, p50 (nearest rank) and p95 over successes; failures are
    /// counted in their own column and never enter a time figure.
    #[test]
    fn summary_separates_failures_and_computes_percentiles() {
        let mut rows: Vec<Row> = (1..=20).map(|i| row("a/m", true, i * 100)).collect();
        rows.push(row("a/m", false, 90_000));
        rows.push(row("A/M", false, 95_000));
        let s = &summarize(&rows)[0];
        assert_eq!((s.ok, s.failed), (20, 2), "case variants are one model");
        assert_eq!(s.mean_ms, Some(1050.0));
        assert_eq!(s.p50_ms, Some(1000));
        assert_eq!(s.p95_ms, Some(1900));
        // Only failures: no time figure at all, not zero.
        let only_failed = &summarize(&[row("b/m", false, 5_000)])[0];
        assert_eq!((only_failed.ok, only_failed.failed), (0, 1));
        assert_eq!((only_failed.mean_ms, only_failed.p50_ms, only_failed.p95_ms), (None, None, None));
        let out = format_model_stats(&[row("b/m", false, 5_000)], None);
        let data = &out[1];
        assert!(data.contains('—') && !data.contains("5000") && !data.contains("0ms"), "{out:?}");
    }

    /// A part nobody measured is empty (`—`) and does not drag a mean to
    /// zero; the mean only covers requests that have it.
    #[test]
    fn missing_samples_are_empty_not_zero() {
        let rows = vec![
            Row { headers_ms: Some(200), body_ms: None, ..row("a/m", true, 1_000) },
            Row { headers_ms: Some(400), body_ms: None, ..row("a/m", true, 3_000) },
            row("a/m", true, 2_000),
        ];
        let s = &summarize(&rows)[0];
        assert_eq!(s.mean_headers_ms, Some(300.0), "the unmeasured request is not a zero");
        assert_eq!(s.mean_body_ms, None);
        assert_eq!(s.mean_retry_wait_ms, None, "nothing retried");
        let out = format_model_stats(&rows, None);
        let cols: Vec<&str> = out[1].split_whitespace().collect();
        // model ok failed avg p50 p95 headers body retries retry-wait
        assert_eq!(cols[0], "a/m");
        assert_eq!(cols[6], "300ms");
        assert_eq!(cols[7], "—", "{out:?}");
        assert_eq!(cols[9], "—", "{out:?}");
        assert!(out.last().unwrap().contains("— = no sample"));
    }

    /// The store round-trips samples, keeps NULL as NULL, orders by volume.
    #[test]
    fn store_records_and_aggregates_across_models() {
        let _home = crate::TempNanopiHome::new();
        assert!(stats_lines(None)[0].starts_with("no model responses recorded yet"));
        assert!(!crate::stats::db_path().unwrap().exists(), "/stats never creates the store");
        let mut s = Store::open_default().unwrap();
        let mut retried = sample("alpha/fast", true, 4_000, Some(300), Some(3_000));
        retried.timing.retries = 2;
        retried.timing.retry_wait_ms = 1_500;
        s.record_model_responses(
            &[
                sample("alpha/fast", true, 1_000, Some(100), Some(800)),
                retried,
                sample("alpha/fast", false, 60_000, None, None),
                sample("beta/slow", true, 20_000, Some(5_000), Some(15_000)),
            ],
            1_000,
        )
        .unwrap();
        let rows = s.model_responses(None).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[2].headers_ms, None, "unmeasured stays NULL");
        assert!(!rows[2].ok);
        let out = stats_lines(None);
        assert!(out[0].starts_with("model") && out[0].contains("p95") && out[0].contains("failed"), "{out:?}");
        assert!(out[1].starts_with("alpha/fast"), "most requests first: {out:?}");
        let cols: Vec<&str> = out[1].split_whitespace().collect();
        assert_eq!(&cols[1..9], ["2", "1", "2.5s", "1.0s", "4.0s", "200ms", "1.9s", "2"], "{out:?}");
        assert_eq!(cols[9], "1.5s");
        assert!(out[2].starts_with("beta/slow") && out[2].contains("20.0s"), "{out:?}");
        let out = stats_lines(Some("BETA"));
        assert_eq!(out.len(), 3, "{out:?}");
        assert!(stats_lines(Some("zzz"))[0].contains("no model responses matching `zzz`"));
    }

    /// Retention (30 days) and the row cap trim old samples on write.
    #[test]
    fn old_samples_expire_and_the_row_cap_holds() {
        let _home = crate::TempNanopiHome::new();
        let mut s = Store::open_default().unwrap();
        let day = 86_400_000i64;
        s.record_model_responses(&[sample("old/m", true, 1, None, None)], 0).unwrap();
        s.record_model_responses(&[sample("new/m", true, 2, None, None)], 31 * day).unwrap();
        let rows = s.model_responses(None).unwrap();
        assert_eq!(rows.iter().map(|r| r.model.as_str()).collect::<Vec<_>>(), ["new/m"], "31-day-old sample is gone");
        s.record_model_responses(&[sample("edge/m", true, 3, None, None)], 31 * day + 30 * day - 1).unwrap();
        assert_eq!(s.model_responses(None).unwrap().len(), 2, "29.99 days old is kept");

        let many: Vec<Sample> = (0..(MAX_ROWS as usize + 10)).map(|i| sample("cap/m", true, i as u64, None, None)).collect();
        s.record_model_responses(&many, 100 * day).unwrap();
        let rows = s.model_responses(Some("cap")).unwrap();
        assert_eq!(rows.len(), MAX_ROWS as usize);
        assert_eq!(rows.last().unwrap().total_ms, MAX_ROWS as u64 + 9, "the newest are kept");
        assert_eq!(rows[0].total_ms, 10, "the oldest went first");
    }

    /// A v1 store (tool durations only) upgrades in place: data stays, the
    /// new tables appear, and the version moves to the current one.
    #[test]
    fn v1_store_upgrades_to_current_keeping_tool_durations() {
        let _home = crate::TempNanopiHome::new();
        let path = crate::stats::db_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let c = rusqlite::Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE tool_durations (
                    repo TEXT NOT NULL, tool TEXT NOT NULL, class TEXT NOT NULL,
                    calls INTEGER NOT NULL, total_ms INTEGER NOT NULL, avg_ms REAL NOT NULL,
                    max_ms INTEGER NOT NULL, last_ms INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                    PRIMARY KEY (repo, tool, class));
                 INSERT INTO tool_durations VALUES ('r','bash','cargo test',1,10,10,10,10,1);
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let mut s = Store::open_default().unwrap();
        assert_eq!(s.tool_durations(None, None, 10).unwrap().len(), 1);
        s.record_model_responses(&[sample("a/m", true, 5, None, None)], 1).unwrap();
        let v: i64 = s.conn_for_test().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, crate::stats::tool_durations::SCHEMA_VERSION);
    }

    /// The collector sees only the final try's headers/body, sums retries
    /// and waits, and is a no-op outside a scope.
    #[tokio::test]
    async fn collector_keeps_the_final_try_and_sums_retries() {
        note_headers(1);
        note_retry(5);
        let (out, t) = collect(async {
            begin_try();
            note_headers(900);
            note_retry(2_000);
            begin_try();
            note_headers(120);
            note_body(3_400);
            note_retry(500);
            begin_try();
            note_headers(80);
            7
        })
        .await;
        assert_eq!(out, 7);
        assert_eq!(t, Timing { headers_ms: Some(80), body_ms: None, retries: 2, retry_wait_ms: 2_500 });
    }
}
