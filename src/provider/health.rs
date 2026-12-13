//! Cooldowns from actual inference attempts, separate from discovery caches.
use std::{
    collections::BTreeMap,
    fs, io,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use super::ErrorKind;

const FILE: &str = "model-health.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    Billing,
    Auth,
    Connect,
    Network,
    ModelUnavailable,
    RateLimit,
    Server,
}

impl Reason {
    fn from_error(kind: ErrorKind) -> Option<(Self, bool, u64)> {
        // Account wide only for strong evidence; a slow/truncated response,
        // 429 or 5xx can be specific to the one model used for the request.
        Some(match kind {
            ErrorKind::Billing => (Self::Billing, true, 600),
            ErrorKind::Auth => (Self::Auth, true, 600),
            ErrorKind::Connect => (Self::Connect, true, 30),
            ErrorKind::Network => (Self::Network, false, 30),
            ErrorKind::ModelUnavailable => (Self::ModelUnavailable, false, 300),
            ErrorKind::RateLimit => (Self::RateLimit, false, 60),
            ErrorKind::Server => (Self::Server, false, 60),
            ErrorKind::Other => return None,
        })
    }

    fn label(self) -> &'static str {
        match self {
            Self::Billing => "payment required",
            Self::Auth => "authentication failed",
            Self::Connect => "connection failed",
            Self::Network => "response interrupted or timed out",
            Self::ModelUnavailable => "model unavailable",
            Self::RateLimit => "rate limited",
            Self::Server => "provider service error",
        }
    }
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
struct Hold {
    reason: Reason,
    since: u64,
    until: u64,
    /// What the failing attempt reported, reduced to an HTTP status and/or a
    /// fixed network cause. Never provider text. Absent in older caches.
    #[serde(default, skip_serializing_if = "super::Diagnostic::is_empty")]
    diag: super::Diagnostic,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Snapshot {
    accounts: BTreeMap<String, Hold>,
    models: BTreeMap<String, BTreeMap<String, Hold>>,
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// `text` without any `(recorded failure: …)` parenthetical. Retry
/// classifiers match status digits such as `403` or `http 400` in error
/// text; the recorded status describes an EARLIER request, so it must not
/// change how the current cooldown is classified.
pub(crate) fn without_recorded_failure(text: &str) -> String {
    const OPEN: &str = " (recorded failure: ";
    match text.find(OPEN) {
        Some(i) => match text[i..].find(" (retry in ") {
            Some(j) => format!("{}{}", &text[..i], &text[i + j..]),
            None => text[..i].to_string(),
        },
        None => text.to_string(),
    }
}

fn describe(hold: Hold, scope: &str, at: u64) -> Option<String> {
    (hold.until > at).then(|| {
        // `(retry in Ns)` stays the last token: the worker parses it
        // (`retry_in_secs`), so the diagnostic goes before it, never inside it.
        // It is labelled as a *recorded* failure: this string comes from the
        // cooldown cache, not from the request that is being refused.
        let last = if hold.diag.is_empty() {
            String::new()
        } else {
            format!(" (recorded failure: {})", hold.diag.text())
        };
        format!(
            "{scope} temporarily unavailable: {}{last} (retry in {}s)",
            hold.reason.label(),
            (hold.until - at).div_ceil(1000)
        )
    })
}

impl Snapshot {
    pub(crate) fn block(&self, account: &str, model: &str) -> Option<String> {
        self.block_at(account, model, now())
    }

    fn block_at(&self, account: &str, model: &str, at: u64) -> Option<String> {
        self.accounts
            .get(account)
            .and_then(|h| describe(*h, "account", at))
            .or_else(|| describe(*self.models.get(account)?.get(model)?, "model", at))
    }

    pub(crate) fn account_lines(&self, account: &str) -> Vec<String> {
        let at = now();
        self.accounts
            .get(account)
            .and_then(|h| describe(*h, "account", at))
            .into_iter()
            .chain(
                self.models
                    .get(account)
                    .into_iter()
                    .flatten()
                    .filter_map(|(model, h)| {
                        let text = describe(*h, "model", at)?;
                        Some(format!(
                            "{}: {text}",
                            crate::mode::agents_strip::sanitize(model)
                        ))
                    }),
            )
            .collect()
    }
}

fn read(home: &Path) -> io::Result<Snapshot> {
    match fs::read(home.join(FILE)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Snapshot::default()),
        Err(e) => Err(e),
    }
}

pub(crate) fn snapshot(home: &Path) -> Snapshot {
    read(home).unwrap_or_default()
}

#[cfg(test)]
pub(crate) fn observe(
    home: &Path,
    account: &str,
    model: &str,
    started: u64,
    kind: Option<ErrorKind>,
) -> io::Result<()> {
    observe_detail(home, account, model, started, kind, Default::default())
}

pub(crate) fn observe_detail(
    home: &Path,
    account: &str,
    model: &str,
    started: u64,
    kind: Option<ErrorKind>,
    diag: super::Diagnostic,
) -> io::Result<()> {
    if kind == Some(ErrorKind::Billing) {
        // Best effort: held exhausted until the next successful fetch.
        super::balance::mark_exhausted(home, account);
    }
    let failure = match kind {
        None => None,
        Some(kind) => match Reason::from_error(kind) {
            Some(failure) => Some(failure),
            None => return Ok(()),
        },
    };
    if crate::discovery::model_ref(account, model).is_none()
        || (failure.is_none() && !home.join(FILE).exists())
    {
        return Ok(());
    }
    fs::create_dir_all(home)?;
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let lock = opts.open(home.join(".model-health.lock"))?;
    lock.lock()?;
    let mut state = read(home)?;
    let at = now();
    state.accounts.retain(|_, h| h.until > at);
    state.models.retain(|_, models| {
        models.retain(|_, h| h.until > at);
        !models.is_empty()
    });
    if let Some((reason, account_wide, seconds)) = failure {
        let entries = if account_wide {
            &mut state.accounts
        } else {
            state.models.entry(account.into()).or_default()
        };
        let key = if account_wide { account } else { model };
        // A concurrent, weaker failure should not shorten an existing hold.
        let hold = Hold {
            reason,
            since: at,
            until: at.saturating_add(seconds * 1000),
            diag,
        };
        if entries
            .get(key)
            .is_none_or(|previous| previous.until <= hold.until)
        {
            entries.insert(key.into(), hold);
        }
    } else {
        // A response already in flight when another request failed is not
        // proof of recovery. A success also says nothing about other models.
        if state
            .accounts
            .get(account)
            .is_some_and(|h| started > h.since)
        {
            state.accounts.remove(account);
        }
        if let Some(models) = state.models.get_mut(account) {
            if models.get(model).is_some_and(|h| started > h.since) {
                models.remove(model);
            }
        }
    }
    crate::migration::publish(&home.join(FILE), &serde_json::to_string(&state)?, true)
}

#[cfg(test)]
mod tests;
