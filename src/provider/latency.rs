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

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Stats {
    complete_count: u64,
    complete_total_us: u128,
    visible_count: u64,
    visible_total_us: u128,
}

impl Stats {
    pub(crate) fn mean_complete_us(&self) -> Option<f64> {
        (self.complete_count > 0)
            .then(|| self.complete_total_us as f64 / self.complete_count as f64)
    }

    pub(crate) fn complete_count(&self) -> u64 {
        self.complete_count
    }

    pub(crate) fn mean_visible_us(&self) -> Option<f64> {
        (self.visible_count > 0).then(|| self.visible_total_us as f64 / self.visible_count as f64)
    }
}

pub(crate) fn snapshot(home: &Path) -> BTreeMap<String, Stats> {
    read(home).unwrap_or_default()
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
    model.complete_total_us = model.complete_total_us.saturating_add(complete.as_micros());
    if let Some(visible) = visible {
        model.visible_count = model.visible_count.saturating_add(1);
        model.visible_total_us = model
            .visible_total_us
            .saturating_add(visible.min(complete).as_micros());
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
        assert!(stats["beta/org/model"].mean_visible_us().is_none());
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
                        Some(Duration::from_micros(i)),
                        Duration::from_micros(2 * i),
                    )
                    .unwrap()
                });
            }
        });
        let stats = snapshot(home.path());
        let alpha = &stats["alpha/model"];
        assert_eq!(alpha.complete_count, 12);
        assert_eq!(alpha.mean_complete_us(), Some(13.));
        assert_eq!(alpha.mean_visible_us(), Some(6.5));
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
}
