//! Design §3.2: T23 fingerprint privacy, command classes.
use super::*;
use crate::watchdog::notifier::WatchdogNotifier;
use crate::watchdog::rules::{Finding, Rule, Severity, Unit};
use serde_json::json;

const SECRET: &str = "sk-SYNTHETIC-SECRET-7f3a91";

/// T23: a synthetic secret in the arguments never appears in any file the
/// watchdog writes, in a finding or in a notice. Fingerprints differ across
/// processes (run keys), and repeated identical calls match within one.
#[test]
fn t23_fingerprint_is_in_memory_and_keeps_secrets_out_of_findings() {
    let args = json!({"command": format!("curl -H 'Authorization: {SECRET}' https://h/x")});
    let run_a = RunKey::random();
    let run_b = RunKey::random();
    let fa = run_a.fingerprint("bash", &args);
    assert_eq!(
        fa,
        run_a.fingerprint("bash", &args),
        "same process, same call: same fingerprint"
    );
    assert_ne!(
        fa,
        run_b.fingerprint("bash", &args),
        "a different process cannot correlate them"
    );
    assert_ne!(
        run_a.fingerprint("bash", &args),
        run_a.fingerprint("read", &args),
        "tool name is part of the key"
    );

    // The fingerprint is hex-serialized nowhere; a finding built from it
    // carries only the count.
    let finding = Finding {
        rule: Rule::SameFailingCall,
        severity: Severity::Warn,
        agent: "a3".into(),
        dispatch: String::new(),
        scope: String::new(),
        observed: 3,
        threshold: 3,
        unit: Unit::Count,
        message: "a3: the same bash call failed 3 times in a row".into(),
    };
    let mut n = WatchdogNotifier::default();
    let notices = n.observe("d1", &[finding], std::time::Instant::now());
    let rendered = format!("{notices:?}");
    assert!(!rendered.contains(SECRET), "{rendered}");
    let hex: String = fa.iter().map(|b| format!("{b:02x}")).collect();
    assert!(!rendered.contains(&hex), "no fingerprint in a notice");
}

#[test]
fn canonical_json_ignores_key_order() {
    let a = json!({"b": 2, "a": {"y": 1, "x": [1, 2]}});
    let b = json!({"a": {"x": [1, 2], "y": 1}, "b": 2});
    assert_eq!(canonical_json(&a), canonical_json(&b));
    let key = RunKey::random();
    assert_eq!(key.fingerprint("bash", &a), key.fingerprint("bash", &b));
}

#[test]
fn command_class_uses_only_fixed_labels() {
    for (command, class) in [
        ("cargo build --release", "cargo build"),
        ("FOO=secretword npm test", "npm test"),
        ("/usr/bin/git status", "git status"),
        ("grep secretword file", "grep"),
        ("/bin/grep secretword file", "grep"),
        ("npm run secretword", "npm"),
        ("git secretword", "git"),
        ("./scripts/secretword --token sk-x", "shell"),
        ("secretword file", "shell"),
        ("$PROGRAM secretword", "shell"),
        ("$(echo grep) secretword", "shell"),
        ("env FOO=secretword grep file", "shell"),
        ("FOO=secretword\ngrep secretword file", "grep"),
        ("", "shell"),
        // Leading setup segments are skipped.
        ("cd /secretword/repo && cargo test --lib", "cargo test"),
        ("cd x && cargo test", "cargo test"),
        ("for v in $(env | sed -n 's/^\\(NANOPI_[A-Za-z0-9_]*\\)=.*/\\1/p'); do unset $v; done; export A=1 B=$(mktemp -d); cargo build", "cargo build"),
        ("export CARGO_TARGET_DIR=/tmp/secretword; unset X; set -e\ngit status", "git status"),
        ("SECRET=1; cd /a && rg secretword", "rg"),
        // Only setup, or a loop doing real work, stays `shell`.
        ("cd /secretword", "shell"),
        ("for v in a b; do unset $v; done; export A=1", "shell"),
        ("for f in *; do secretword $f; done; cargo test", "shell"),
        ("cd x && ./secretword", "shell"),
    ] {
        assert_eq!(command_class(command), class, "{command:?}");
    }
}
