//! Local response timing keyed by exact named account/model. The sidecar
//! lock survives atomic replacement of the data file and serializes writers
//! across threads and worker processes. Readers see a complete snapshot.
use std::{
    collections::BTreeMap,
    fs, io,
    path::Path,
    time::{Duration, Instant},
};

use tokio::sync::mpsc;

use crate::{
    agent::context::Context,
    agent::loop_::Provider,
    event::{AgentEvent, Usage},
};

const FILE: &str = "model-latency.json";

/// Totals are milliseconds: sub-millisecond resolution is meaningless for
/// "how long does this endpoint take", and the mean is reported in `ms`
/// everywhere it surfaces (picker metrics, Fast-mode ranking, `/model`).
///
/// Older builds stored microseconds as `complete_total_us` /
/// `visible_total_us`; [`Stats`]' `Deserialize` still accepts those keys
/// and converts (÷1000) on load, so an existing `model-latency.json`
/// keeps its history. The next `record` rewrites the file in the new
/// format.
#[derive(Default, Clone, serde::Serialize)]
pub(crate) struct Stats {
    complete_count: u64,
    complete_total_ms: u128,
    visible_count: u64,
    visible_total_ms: u128,
}

/// Wire shape for reading: new `_ms` keys win, legacy `_us` keys are
/// converted, and anything unparsable falls back to zero (a corrupt or
/// future-format file must not stop the provider from serving requests).
#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct RawStats {
    complete_count: u64,
    complete_total_ms: Option<u128>,
    complete_total_us: Option<u128>,
    visible_count: u64,
    visible_total_ms: Option<u128>,
    visible_total_us: Option<u128>,
}

/// Legacy microsecond totals round to the nearest millisecond, so a
/// 1.5 ms sample doesn't become 1 ms and slowly drift the mean down.
fn us_to_ms(us: u128) -> u128 {
    (us + 500) / 1_000
}

impl<'de> serde::Deserialize<'de> for Stats {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = <RawStats as serde::Deserialize>::deserialize(d)?;
        Ok(Self {
            complete_count: raw.complete_count,
            complete_total_ms: raw
                .complete_total_ms
                .or_else(|| raw.complete_total_us.map(us_to_ms))
                .unwrap_or(0),
            visible_count: raw.visible_count,
            visible_total_ms: raw
                .visible_total_ms
                .or_else(|| raw.visible_total_us.map(us_to_ms))
                .unwrap_or(0),
        })
    }
}

impl Stats {
    pub(crate) fn mean_complete_ms(&self) -> Option<f64> {
        (self.complete_count > 0)
            .then(|| self.complete_total_ms as f64 / self.complete_count as f64)
    }

    pub(crate) fn complete_count(&self) -> u64 {
        self.complete_count
    }

    pub(crate) fn mean_visible_ms(&self) -> Option<f64> {
        (self.visible_count > 0).then(|| self.visible_total_ms as f64 / self.visible_count as f64)
    }

    /// Legacy accessor: the old microseconds API, re-derived from the
    /// millisecond totals. Kept (rather than renaming every caller) so
    /// display-only call sites that divide by 1000 themselves —
    /// `mode::tui`'s `/orchestrator` mean line, `decision::latency_ms`,
    /// `tool::agent`'s `route_completion_us` — keep compiling and keep
    /// their existing units. Precision is only to the millisecond, which
    /// is the point of the change.
    pub(crate) fn mean_complete_us(&self) -> Option<f64> {
        self.mean_complete_ms().map(|ms| ms * 1_000.0)
    }

    /// Legacy microseconds view of [`Self::mean_visible_ms`].
    pub(crate) fn mean_visible_us(&self) -> Option<f64> {
        self.mean_visible_ms().map(|ms| ms * 1_000.0)
    }
}

/// A read view with case-variant keys merged: one model recorded as
/// `Xing/Xing4.1-preview` (580 samples) and `Xing/xing4.1-preview` (1
/// sample) is a single model. Every original key is kept — callers look
/// labels up with whatever case the server returned (`mode::tui`'s
/// `/model` picker) — but each key's value is the summed totals of its
/// whole case-insensitive group, so either spelling resolves to the same
/// merged stats. The file on disk keeps its original keys: only this
/// snapshot merges, and [`record`] still writes the id it is given.
pub(crate) fn snapshot(home: &Path) -> BTreeMap<String, Stats> {
    merge_case_insensitive(read(home).unwrap_or_default())
}

fn merge_case_insensitive(stats: BTreeMap<String, Stats>) -> BTreeMap<String, Stats> {
    let mut groups: BTreeMap<String, Stats> = BTreeMap::new();
    for (key, value) in &stats {
        add_into(groups.entry(key.to_lowercase()).or_default(), value);
    }
    stats
        .into_iter()
        .map(|(key, _)| {
            let merged = groups[&key.to_lowercase()].clone();
            (key, merged)
        })
        .collect()
}

fn add_into(dst: &mut Stats, src: &Stats) {
    dst.complete_count = dst.complete_count.saturating_add(src.complete_count);
    dst.complete_total_ms = dst.complete_total_ms.saturating_add(src.complete_total_ms);
    dst.visible_count = dst.visible_count.saturating_add(src.visible_count);
    dst.visible_total_ms = dst.visible_total_ms.saturating_add(src.visible_total_ms);
}

fn read(home: &Path) -> io::Result<BTreeMap<String, Stats>> {
    match fs::read(home.join(FILE)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e),
    }
}

pub(crate) fn record(
    home: &Path,
    id: &str,
    visible: Option<Duration>,
    complete: Duration,
) -> io::Result<()> {
    fs::create_dir_all(home)?;
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let lock = opts.open(home.join(".model-latency.lock"))?;
    lock.lock()?;
    let mut stats = read(home)?;
    let model = stats.entry(id.into()).or_default();
    model.complete_count = model.complete_count.saturating_add(1);
    model.complete_total_ms = model.complete_total_ms.saturating_add(complete.as_millis());
    if let Some(visible) = visible {
        model.visible_count = model.visible_count.saturating_add(1);
        model.visible_total_ms = model
            .visible_total_ms
            .saturating_add(visible.min(complete).as_millis());
    }
    crate::migration::publish(&home.join(FILE), &serde_json::to_string(&stats)?, true)
}

struct Timed {
    inner: Box<dyn Provider>,
    home: std::path::PathBuf,
    id: String,
    account: String,
    model: String,
}

/// Instrument named endpoints only. Implicit and CLI endpoints need not
/// represent the same connection on the next run, so never pool their data.
pub(crate) fn wrap(
    inner: Box<dyn Provider>,
    home: Option<std::path::PathBuf>,
    account: &str,
    model: &str,
) -> Box<dyn Provider> {
    let Some((home, id)) = home.zip(crate::discovery::model_ref(account, model)) else {
        return inner;
    };
    Box::new(Timed {
        inner,
        home,
        id: id.to_string(),
        account: account.into(),
        model: model.into(),
    })
}

#[async_trait::async_trait]
impl Provider for Timed {
    fn id(&self) -> &'static str {
        self.inner.id()
    }

    async fn stream_turn(
        &self,
        ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        let home = self.home.clone();
        let (account, model) = (self.account.clone(), self.model.clone());
        let context = |err: String| format!("{err} (account `{}`, model `{}`)", self.account, self.model);
        let blocked = tokio::task::spawn_blocking(move || {
            if let Some(path) = crate::profile::current_config_path().filter(|_| crate::paths::nanopi_home().as_deref() == Some(home.as_path())) {
                let cfg = crate::config::load_profile_config(&path)
                    .map_err(|_| "cannot read active profile's model restrictions".to_string())?;
                if let Some(reason) = crate::config::disabled_model(&cfg.disabled_models, &account, &model) {
                    return Err(reason);
                }
            }
            if let Some(reason) = super::health::snapshot(&home).block(&account, &model) {
                return Err(reason);
            }
            Ok(())
        }).await.map_err(|_| "could not check provider availability".to_string())?;
        blocked.map_err(context)?;
        let started = super::health::now();
        let start = Instant::now();
        let (relay, mut events) = mpsc::channel(1);
        let stream = async {
            let result = self.inner.stream_turn(ctx, relay).await;
            (result, start.elapsed())
        };
        let forward = async {
            let mut visible = None;
            while let Some(event) = events.recv().await {
                if visible.is_none()
                    && matches!(&event, AgentEvent::TextDelta { text, .. } if !text.trim().is_empty())
                {
                    visible = Some(start.elapsed());
                }
                if tx.send(event).await.is_err() {
                    break;
                }
            }
            (visible, !tx.is_closed())
        };
        let ((result, complete), (visible, delivered)) = tokio::join!(stream, forward);
        if delivered {
            let (home, id) = (self.home.clone(), self.id.clone());
            let (account, model) = (self.account.clone(), self.model.clone());
            let kind = result.as_ref().err().map(|err| super::ErrorKind::classify(err));
            let diag = result.as_ref().err().map(|err| super::Diagnostic::from_error(err)).unwrap_or_default();
            // Await best effort writes so workers don't exit before publishing.
            let _ = tokio::task::spawn_blocking(move || {
                let _ = super::health::observe_detail(&home, &account, &model, started, kind, diag);
                if kind.is_none() { let _ = record(&home, &id, visible, complete); }
            }).await;
        }
        result.map_err(context)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        text: bool,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl Provider for Fake {
        fn id(&self) -> &'static str {
            "fake"
        }
        async fn stream_turn(
            &self,
            _: &Context,
            tx: mpsc::Sender<AgentEvent>,
        ) -> Result<Usage, String> {
            tx.send(AgentEvent::ThinkingDelta {
                content_index: 0,
                text: "private reasoning".into(),
            })
            .await
            .unwrap();
            if self.text {
                tx.send(AgentEvent::TextDelta {
                    content_index: 0,
                    text: "private response".into(),
                })
                .await
                .unwrap();
            }
            if self.fail {
                Err("private error".into())
            } else {
                Ok(Usage::default())
            }
        }
    }

    #[tokio::test]
    async fn counts_success_only_and_excludes_thinking_from_visible() {
        let home = tempfile::tempdir().unwrap();
        for (account, text, fail) in [
            ("alpha", true, false),
            ("alpha", false, false),
            ("alpha", true, true),
            ("beta", false, false),
            ("@cli", true, false),
        ] {
            let p = wrap(
                Box::new(Fake { text, fail }),
                Some(home.path().into()),
                account,
                "org/model",
            );
            let (tx, mut rx) = mpsc::channel(8);
            assert_eq!(p.stream_turn(&Context::default(), tx).await.is_err(), fail);
            assert!(matches!(
                rx.recv().await,
                Some(AgentEvent::ThinkingDelta { .. })
            ));
        }
        let stats = snapshot(home.path());
        assert_eq!(stats.len(), 2);
        let alpha = &stats["alpha/org/model"];
        assert_eq!((alpha.complete_count, alpha.visible_count), (2, 1));
        assert!(stats["beta/org/model"].mean_visible_ms().is_none());
        assert!(
            !fs::read_to_string(home.path().join(FILE))
                .unwrap()
                .contains("private")
        );
    }

    #[test]
    fn concurrent_writers_keep_all_samples_and_independent_means() {
        let home = tempfile::tempdir().unwrap();
        std::thread::scope(|s| {
            for i in 1..=12 {
                let path = home.path();
                s.spawn(move || {
                    record(
                        path,
                        "alpha/model",
                        Some(Duration::from_millis(i)),
                        Duration::from_millis(2 * i),
                    )
                    .unwrap()
                });
            }
        });
        let stats = snapshot(home.path());
        let alpha = &stats["alpha/model"];
        assert_eq!(alpha.complete_count, 12);
        assert_eq!(alpha.mean_complete_ms(), Some(13.));
        assert_eq!(alpha.mean_visible_ms(), Some(6.5));
    }

    /// Keys that differ only in case are one model. The snapshot keeps
    /// every original key (the `/model` picker looks up whatever case the
    /// server returned) and gives each of them the merged totals of the
    /// whole case-insensitive group; an unrelated key is untouched.
    #[test]
    fn snapshot_merges_case_variant_keys_but_keeps_each_original_key() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join(FILE),
            concat!(
                r#"{"Xing/Xing4.1-preview":{"complete_count":580,"complete_total_ms":58000,"visible_count":500,"visible_total_ms":40000},"#,
                r#""Xing/xing4.1-preview":{"complete_count":1,"complete_total_ms":100,"visible_count":1,"visible_total_ms":60},"#,
                r#""alpha/model":{"complete_count":3,"complete_total_ms":300,"visible_count":2,"visible_total_ms":100}}"#,
            ),
        )
        .unwrap();
        let stats = snapshot(home.path());
        // No key is dropped and none is added under a new spelling.
        assert_eq!(stats.len(), 3, "{:?}", stats.keys().collect::<Vec<_>>());
        for key in ["Xing/Xing4.1-preview", "Xing/xing4.1-preview"] {
            let merged = &stats[key];
            // (580 + 1) samples, (58000 + 100) ms.
            assert_eq!(merged.complete_count(), 581, "{key}");
            assert_eq!(merged.mean_complete_ms(), Some(100.), "{key}");
            // (500 + 1) visible, (40000 + 60) ms.
            assert_eq!(merged.visible_count, 501, "{key}");
            assert_eq!(merged.mean_visible_ms(), Some(40_060.0 / 501.0), "{key}");
        }
        // No case-insensitive conflict: the value stays as stored.
        let alpha = &stats["alpha/model"];
        assert_eq!(alpha.complete_count(), 3);
        assert_eq!(alpha.mean_complete_ms(), Some(100.));
        assert_eq!(alpha.mean_visible_ms(), Some(50.));
        // The file on disk keeps its original keys and totals; only the
        // snapshot merges.
        let text = fs::read_to_string(home.path().join(FILE)).unwrap();
        assert!(text.contains("Xing/Xing4.1-preview") && text.contains("Xing/xing4.1-preview"), "{text}");
        assert!(text.contains(r#""complete_count":580"#), "{text}");
    }

    /// An error names the account and model it came from, after the
    /// adapter prefix so `ErrorKind::classify` still works.
    #[tokio::test]
    async fn error_names_account_and_model() {
        let home = tempfile::tempdir().unwrap();
        let p = wrap(Box::new(Fake { text: false, fail: true }), Some(home.path().into()), "alpha", "org/model");
        let (tx, _rx) = mpsc::channel(8);
        let err = p.stream_turn(&Context::default(), tx).await.unwrap_err();
        assert!(err.starts_with("private error"), "{err}");
        assert!(err.contains("account `alpha`") && err.contains("model `org/model`"), "{err}");
    }

    /// A file written by a microsecond build keeps its history: `_us`
    /// totals are read and converted to milliseconds, then the next
    /// `record` rewrites the file with `_ms` keys only.
    #[test]
    fn legacy_microsecond_file_loads_as_milliseconds_and_is_rewritten() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join(FILE),
            r#"{"alpha/model":{"complete_count":2,"complete_total_us":6000,"visible_count":1,"visible_total_us":1500}}"#,
        )
        .unwrap();
        let stats = snapshot(home.path());
        let alpha = &stats["alpha/model"];
        assert_eq!(alpha.complete_count, 2);
        assert_eq!(alpha.mean_complete_ms(), Some(3.));
        // 1500 µs rounds to 2 ms (nearest, see `us_to_ms`).
        assert_eq!(alpha.mean_visible_ms(), Some(2.));
        record(home.path(), "alpha/model", None, Duration::from_millis(9)).unwrap();
        let text = fs::read_to_string(home.path().join(FILE)).unwrap();
        assert!(!text.contains("_us"), "{text}");
        let stats = snapshot(home.path());
        // (6ms + 9ms) / 3 samples.
        assert_eq!(stats["alpha/model"].mean_complete_ms(), Some(5.));
    }

    /// Milliseconds round-trip through the file unchanged.
    #[test]
    fn millisecond_format_round_trips() {
        let home = tempfile::tempdir().unwrap();
        record(home.path(), "alpha/model", Some(Duration::from_millis(4)), Duration::from_millis(10)).unwrap();
        let text = fs::read_to_string(home.path().join(FILE)).unwrap();
        assert!(text.contains("complete_total_ms"), "{text}");
        let stats = snapshot(home.path());
        assert_eq!(stats["alpha/model"].mean_complete_ms(), Some(10.));
        assert_eq!(stats["alpha/model"].mean_visible_ms(), Some(4.));
    }

    /// Sub-millisecond samples saturate to 0 rather than inventing
    /// precision the storage no longer has.
    #[test]
    fn sub_millisecond_samples_store_as_zero() {
        let home = tempfile::tempdir().unwrap();
        record(home.path(), "alpha/model", None, Duration::from_micros(400)).unwrap();
        let stats = snapshot(home.path());
        assert_eq!(stats["alpha/model"].complete_count(), 1);
        assert_eq!(stats["alpha/model"].mean_complete_ms(), Some(0.));
    }

    /// The legacy microsecond accessors keep the old call sites correct:
    /// they report the millisecond totals scaled by 1000, never more
    /// precision than was stored.
    #[test]
    fn legacy_microsecond_accessors_match_millisecond_totals() {
        let home = tempfile::tempdir().unwrap();
        record(home.path(), "alpha/model", Some(Duration::from_millis(2)), Duration::from_millis(5)).unwrap();
        let stats = snapshot(home.path());
        let alpha = &stats["alpha/model"];
        assert_eq!(alpha.mean_complete_ms(), Some(5.));
        assert_eq!(alpha.mean_complete_us(), Some(5_000.));
        assert_eq!(alpha.mean_visible_us(), Some(2_000.));
        // Unmeasured stays `None`, so callers can still tell "no samples"
        // from "instant".
        assert_eq!(snapshot(home.path()).get("beta/model").and_then(Stats::mean_complete_us), None);
    }

    /// A corrupt or unknown-format file yields no stats instead of an
    /// error, so the provider still serves requests.
    #[test]
    fn corrupt_file_reads_as_empty() {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join(FILE), "not json at all").unwrap();
        assert!(snapshot(home.path()).is_empty());
        fs::write(home.path().join(FILE), r#"{"future": {"seconds_total": 3}}"#).unwrap();
        assert!(snapshot(home.path()).is_empty() || snapshot(home.path())["future"].mean_complete_ms().is_none());
    }
}
