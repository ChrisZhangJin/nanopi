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
/// everywhere it surfaces (picker metrics, Economy-mode ranking, `/model`).
/// Unparsable or unknown-format files read as empty (see [`read`] callers):
/// a corrupt file must not stop the provider from serving requests.
#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Stats {
    complete_count: u64,
    complete_total_ms: u128,
    visible_count: u64,
    visible_total_ms: u128,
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

    async fn stream_prefix_append(
        &self,
        ctx: &Context,
        instruction: &str,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Option<Usage>, String> {
        let context =
            |err: String| format!("{err} (account `{}`, model `{}`)", self.account, self.model);
        // Refused by the same gate as `stream_turn`, before any request:
        // `Ok(None)` is the contract-honest "nothing was sent", and the
        // caller's fallback request meets the same gate again.
        if self.gate().await.is_err() {
            return Ok(None);
        }
        let started = super::health::now();
        let start = Instant::now();
        let (relay, mut events) = mpsc::channel(1);
        let stream = async {
            let (result, timing) = crate::stats::model_response::collect(
                self.inner.stream_prefix_append(ctx, instruction, relay),
            )
            .await;
            (result, start.elapsed(), timing)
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
        let ((result, complete, timing), (visible, delivered)) = tokio::join!(stream, forward);
        // A declined append (`Ok(None)`) sent nothing: no timing or health
        // settlement may describe a request that never happened.
        let sent = match &result {
            Ok(Some(_)) | Err(_) => true,
            Ok(None) => false,
        };
        self.settle(
            started,
            result.as_ref().err().map(String::as_str),
            sent,
            visible,
            complete,
            timing,
            delivered,
        )
        .await;
        result.map_err(context)
    }

    async fn stream_turn(
        &self,
        ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        let context =
            |err: String| format!("{err} (account `{}`, model `{}`)", self.account, self.model);
        self.gate().await.map_err(context)?;
        let started = super::health::now();
        let start = Instant::now();
        let (relay, mut events) = mpsc::channel(1);
        let stream = async {
            // The adapters report headers / body / retry timing into this
            // scope for the cross-session response statistics.
            let (result, timing) =
                crate::stats::model_response::collect(self.inner.stream_turn(ctx, relay)).await;
            (result, start.elapsed(), timing)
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
        let ((result, complete, timing), (visible, delivered)) = tokio::join!(stream, forward);
        self.settle(
            started,
            result.as_ref().err().map(String::as_str),
            true,
            visible,
            complete,
            timing,
            delivered,
        )
        .await;
        result.map_err(context)
    }
}

impl Timed {
    /// The global account/model switches (`accounts.toml`), the active
    /// profile's disabled-model restrictions and the health cooldown,
    /// checked as late as possible before any request goes out.
    async fn gate(&self) -> Result<(), String> {
        let home = self.home.clone();
        let (account, model) = (self.account.clone(), self.model.clone());
        tokio::task::spawn_blocking(move || {
            if let Some(path) = crate::profile::current_config_path()
                .filter(|_| crate::paths::nanopi_home().as_deref() == Some(home.as_path()))
            {
                let cfg = crate::config::load_profile_config(&path)
                    .map_err(|_| "cannot read active profile's model restrictions".to_string())?;
                if let Some(reason) =
                    crate::config::disabled_model(&cfg.disabled_models, &account, &model)
                {
                    return Err(reason);
                }
            }
            // The global account/model switches (`accounts.toml`) hold
            // the same send: a switch-off is a hold that waiting never
            // resolves, so it is checked before the health cooldown.
            if let Some(reason) = crate::account_gate::disabled_in(&home, &account, &model) {
                return Err(reason);
            }
            if let Some(reason) = super::health::snapshot(&home).block(&account, &model) {
                return Err(reason);
            }
            Ok(())
        })
        .await
        .map_err(|_| "could not check provider availability".to_string())?
    }

    /// Settle one finished wire request: the health cooldown or its clear,
    /// success-only latency totals and the cross-session response sample.
    /// `error` is the adapter's error text when the request went out and
    /// failed. `sent` is false only for a declined `stream_prefix_append`
    /// (`Ok(None)`), which no sample may describe. Nothing settles when
    /// the caller dropped the receiver — the outcome never reached it.
    async fn settle(
        &self,
        started: u64,
        error: Option<&str>,
        sent: bool,
        visible: Option<Duration>,
        complete: Duration,
        timing: crate::stats::model_response::Timing,
        delivered: bool,
    ) {
        if !delivered || !sent {
            return;
        }
        let (home, id) = (self.home.clone(), self.id.clone());
        let (account, model) = (self.account.clone(), self.model.clone());
        // Detach from the borrowed error text before crossing into the
        // blocking task; the classification is all the store ever sees.
        let (kind, ok) = (error.map(super::ErrorKind::classify), error.is_none());
        let diag = error.map(super::Diagnostic::from_error).unwrap_or_default();
        // Await best effort writes so workers don't exit before publishing.
        let _ = tokio::task::spawn_blocking(move || {
            let _ = super::health::observe_detail(&home, &account, &model, started, kind, diag);
            if kind.is_none() {
                let _ = record(&home, &id, visible, complete);
            }
            let _ = crate::stats::model_response::record(
                &home,
                crate::stats::model_response::Sample {
                    model: id,
                    ok,
                    total_ms: u64::try_from(complete.as_millis()).unwrap_or(u64::MAX),
                    timing,
                },
            );
        })
        .await;
    }
}

#[cfg(test)]
mod tests;
