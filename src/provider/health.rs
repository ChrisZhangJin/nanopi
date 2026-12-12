//! Cooldowns from actual inference attempts, separate from discovery caches.
use std::{collections::BTreeMap, fs, io, path::Path, time::{SystemTime, UNIX_EPOCH}};

use super::ErrorKind;

const FILE: &str = "model-health.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reason { Billing, Auth, Connect, Network, ModelUnavailable, RateLimit, Server }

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
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis().try_into().unwrap_or(u64::MAX)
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
        let last = if hold.diag.is_empty() { String::new() } else { format!(" (recorded failure: {})", hold.diag.text()) };
        format!("{scope} temporarily unavailable: {}{last} (retry in {}s)",
            hold.reason.label(), (hold.until - at).div_ceil(1000))
    })
}

impl Snapshot {
    pub(crate) fn block(&self, account: &str, model: &str) -> Option<String> {
        self.block_at(account, model, now())
    }

    fn block_at(&self, account: &str, model: &str, at: u64) -> Option<String> {
        self.accounts.get(account).and_then(|h| describe(*h, "account", at)).or_else(|| {
            describe(*self.models.get(account)?.get(model)?, "model", at)
        })
    }

    pub(crate) fn account_lines(&self, account: &str) -> Vec<String> {
        let at = now();
        self.accounts.get(account).and_then(|h| describe(*h, "account", at)).into_iter()
            .chain(self.models.get(account).into_iter().flatten().filter_map(|(model, h)| {
                let text = describe(*h, "model", at)?;
                Some(format!("{}: {text}", crate::mode::agents_strip::sanitize(model)))
            })).collect()
    }
}

fn read(home: &Path) -> io::Result<Snapshot> {
    match fs::read(home.join(FILE)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Snapshot::default()),
        Err(e) => Err(e),
    }
}

pub(crate) fn snapshot(home: &Path) -> Snapshot { read(home).unwrap_or_default() }

#[cfg(test)]
pub(crate) fn observe(home: &Path, account: &str, model: &str, started: u64, kind: Option<ErrorKind>) -> io::Result<()> {
    observe_detail(home, account, model, started, kind, Default::default())
}

pub(crate) fn observe_detail(home: &Path, account: &str, model: &str, started: u64, kind: Option<ErrorKind>, diag: super::Diagnostic) -> io::Result<()> {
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
    if crate::discovery::model_ref(account, model).is_none() || (failure.is_none() && !home.join(FILE).exists()) {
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
        let entries = if account_wide { &mut state.accounts } else { state.models.entry(account.into()).or_default() };
        let key = if account_wide { account } else { model };
        // A concurrent, weaker failure should not shorten an existing hold.
        let hold = Hold { reason, since: at, until: at.saturating_add(seconds * 1000), diag };
        if entries.get(key).is_none_or(|previous| previous.until <= hold.until) {
            entries.insert(key.into(), hold);
        }
    } else {
        // A response already in flight when another request failed is not
        // proof of recovery. A success also says nothing about other models.
        if state.accounts.get(account).is_some_and(|h| started > h.since) { state.accounts.remove(account); }
        if let Some(models) = state.models.get_mut(account) {
            if models.get(model).is_some_and(|h| started > h.since) { models.remove(model); }
        }
    }
    crate::migration::publish(&home.join(FILE), &serde_json::to_string(&state)?, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn billing_failure_marks_the_balance_exhausted() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        fs::write(h.join(crate::account::FILE_NAME), "[accounts.ds]\nbase_url = 'https://api.deepseek.com'\nkey_env = 'NANOPI_TEST_BALANCE_KEY_UNSET'\n").unwrap();
        observe(h, "ds", "deepseek-chat", now(), Some(ErrorKind::RateLimit)).unwrap();
        assert!(!crate::provider::balance::exhausted_for_routing(h, "ds"));
        observe(h, "ds", "deepseek-chat", now(), Some(ErrorKind::Billing)).unwrap();
        assert!(crate::provider::balance::exhausted_for_routing(h, "ds"));
    }

    #[test]
    fn scope_cooldown_recovery_and_redaction() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        observe(h, "a", "org/m1", now(), Some(ErrorKind::ModelUnavailable)).unwrap();
        let s = snapshot(h);
        assert!(s.block("a", "org/m1").unwrap().contains("model temporarily unavailable"));
        assert!(s.block("a", "org/m2").is_none() && s.block("b", "org/m1").is_none());
        observe(h, "a", "org/m2", now(), Some(ErrorKind::Billing)).unwrap();
        assert!(snapshot(h).block("a", "other").unwrap().contains("account temporarily unavailable: payment required"));
        // Ambiguous failures, cancellation-like Other, and generic errors never mark health.
        observe(h, "b", "x", now(), Some(ErrorKind::Other)).unwrap();
        observe(h, "b", "x", now(), Some(ErrorKind::Network)).unwrap();
        assert!(snapshot(h).block("b", "y").is_none());
        // A request that started before the failure cannot clear it.
        observe(h, "a", "org/m2", 0, None).unwrap();
        assert!(snapshot(h).block("a", "org/m2").is_some());
        std::thread::sleep(std::time::Duration::from_millis(2));
        observe(h, "a", "org/m2", now(), None).unwrap();
        assert!(snapshot(h).block("a", "org/m2").is_none());
        assert!(snapshot(h).block("a", "org/m1").is_some(), "success on one model is not proof for another");
        let text = fs::read_to_string(h.join(FILE)).unwrap();
        assert!(!text.contains("secret") && !text.contains("HTTP"));

        let mut expired = Snapshot::default();
        expired.accounts.insert("a".into(), Hold { reason: Reason::Auth, since: 1, until: 10, diag: Default::default() });
        assert!(expired.block_at("a", "m", 9).is_some());
        assert!(expired.block_at("a", "m", 10).is_none(), "expired cooldown can be retried");
    }

    #[test]
    fn detail_is_shown_with_cooldown_but_never_persisted_raw() {
        use super::super::{Cause, Diagnostic};
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let raw = "provider transport failed: error sending request for url (https://u:p@api.secret.example/v1?key=sk-SECRET123): connection refused";
        let diag = Diagnostic::from_error(raw);
        assert_eq!(diag.cause, Some(Cause::ConnectionRefused));
        observe_detail(h, "a", "org/m1", now(), Some(ErrorKind::Network), diag).unwrap();
        let block = snapshot(h).block("a", "org/m1").unwrap();
        assert!(block.contains("(recorded failure: connection refused (raw error text omitted))"), "{block}");
        assert!(block.ends_with("s)") && block.contains("(retry in "), "{block}");
        let text = fs::read_to_string(h.join(FILE)).unwrap();
        assert!(text.contains("\"cause\":\"connection_refused\""), "{text}");
        for leak in ["secret", "SECRET", "http", "api.", "u:p", "key="] {
            assert!(!text.contains(leak), "{leak} persisted: {text}");
        }
        // An HTTP status is kept, its body is not, and the hold still parses.
        observe_detail(h, "a", "org/m2", now(), Some(ErrorKind::RateLimit),
            Diagnostic::from_error("HTTP 429: sk-SECRET123 slow down")).unwrap();
        let block = snapshot(h).block("a", "org/m2").unwrap();
        assert!(block.contains("HTTP 429 (response body omitted)") && !block.contains("slow down"), "{block}");
        assert!(!fs::read_to_string(h.join(FILE)).unwrap().contains("slow down"));
    }

    #[test]
    fn old_cache_without_detail_still_loads_and_describes() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let until = now() + 60_000;
        fs::write(h.join(FILE), format!(
            r#"{{"accounts":{{}},"models":{{"a":{{"org/m1":{{"reason":"network","since":1,"until":{until}}}}}}}}}"#)).unwrap();
        let s = snapshot(h);
        let block = s.block("a", "org/m1").unwrap();
        assert!(block.contains("response interrupted or timed out") && !block.contains("recorded failure"), "{block}");
        // Writing a new hold keeps the file readable by the old shape too.
        observe(h, "a", "org/m2", now(), Some(ErrorKind::Network)).unwrap();
        assert!(snapshot(h).block("a", "org/m2").is_some());
    }

    #[tokio::test]
    async fn real_provider_failures_are_shared_and_block_the_next_call() {
        use crate::{agent::{context::Context, loop_::Provider}, event::{AgentEvent, Usage}};
        struct Fail(&'static str);
        #[async_trait::async_trait]
        impl Provider for Fail {
            fn id(&self) -> &'static str { "fail" }
            async fn stream_turn(&self, _: &Context, _: tokio::sync::mpsc::Sender<AgentEvent>) -> Result<Usage, String> {
                Err(self.0.into())
            }
        }
        let home = tempfile::tempdir().unwrap();
        let call = |body| crate::provider::latency::wrap(Box::new(Fail(body)), Some(home.path().into()), "acct", "org/model");
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        assert!(call("HTTP 402: secret").stream_turn(&Context::default(), tx).await.is_err());
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let err = call("must not run").stream_turn(&Context::default(), tx).await.unwrap_err();
        assert!(err.contains("payment required") && !err.contains("secret"), "{err}");
    }
}
