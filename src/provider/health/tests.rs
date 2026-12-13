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
    assert!(s
        .block("a", "org/m1")
        .unwrap()
        .contains("model temporarily unavailable"));
    assert!(s.block("a", "org/m2").is_none() && s.block("b", "org/m1").is_none());
    observe(h, "a", "org/m2", now(), Some(ErrorKind::Billing)).unwrap();
    assert!(snapshot(h)
        .block("a", "other")
        .unwrap()
        .contains("account temporarily unavailable: payment required"));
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
    assert!(
        snapshot(h).block("a", "org/m1").is_some(),
        "success on one model is not proof for another"
    );
    let text = fs::read_to_string(h.join(FILE)).unwrap();
    assert!(!text.contains("secret") && !text.contains("HTTP"));

    let mut expired = Snapshot::default();
    expired.accounts.insert(
        "a".into(),
        Hold {
            reason: Reason::Auth,
            since: 1,
            until: 10,
            diag: Default::default(),
        },
    );
    assert!(expired.block_at("a", "m", 9).is_some());
    assert!(
        expired.block_at("a", "m", 10).is_none(),
        "expired cooldown can be retried"
    );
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
    assert!(
        block.contains("(recorded failure: connection refused (raw error text omitted))"),
        "{block}"
    );
    assert!(
        block.ends_with("s)") && block.contains("(retry in "),
        "{block}"
    );
    let text = fs::read_to_string(h.join(FILE)).unwrap();
    assert!(text.contains("\"cause\":\"connection_refused\""), "{text}");
    for leak in ["secret", "SECRET", "http", "api.", "u:p", "key="] {
        assert!(!text.contains(leak), "{leak} persisted: {text}");
    }
    // An HTTP status is kept, its body is not, and the hold still parses.
    observe_detail(
        h,
        "a",
        "org/m2",
        now(),
        Some(ErrorKind::RateLimit),
        Diagnostic::from_error("HTTP 429: sk-SECRET123 slow down"),
    )
    .unwrap();
    let block = snapshot(h).block("a", "org/m2").unwrap();
    assert!(
        block.contains("HTTP 429 (response body omitted)") && !block.contains("slow down"),
        "{block}"
    );
    assert!(!fs::read_to_string(h.join(FILE))
        .unwrap()
        .contains("slow down"));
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
    assert!(
        block.contains("response interrupted or timed out") && !block.contains("recorded failure"),
        "{block}"
    );
    // Writing a new hold keeps the file readable by the old shape too.
    observe(h, "a", "org/m2", now(), Some(ErrorKind::Network)).unwrap();
    assert!(snapshot(h).block("a", "org/m2").is_some());
}

#[tokio::test]
async fn real_provider_failures_are_shared_and_block_the_next_call() {
    use crate::{
        agent::{context::Context, loop_::Provider},
        event::{AgentEvent, Usage},
    };
    struct Fail(&'static str);
    #[async_trait::async_trait]
    impl Provider for Fail {
        fn id(&self) -> &'static str {
            "fail"
        }
        async fn stream_turn(
            &self,
            _: &Context,
            _: tokio::sync::mpsc::Sender<AgentEvent>,
        ) -> Result<Usage, String> {
            Err(self.0.into())
        }
    }
    let home = tempfile::tempdir().unwrap();
    let call = |body| {
        crate::provider::latency::wrap(
            Box::new(Fail(body)),
            Some(home.path().into()),
            "acct",
            "org/model",
        )
    };
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    assert!(call("HTTP 402: secret")
        .stream_turn(&Context::default(), tx)
        .await
        .is_err());
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let err = call("must not run")
        .stream_turn(&Context::default(), tx)
        .await
        .unwrap_err();
    assert!(
        err.contains("payment required") && !err.contains("secret"),
        "{err}"
    );
}
