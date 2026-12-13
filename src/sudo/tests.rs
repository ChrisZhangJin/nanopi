use super::*;

fn pol(mode: SudoMode, availability: Availability, role: Role, agents: bool) -> Policy {
    Policy {
        mode,
        agents,
        availability,
        role,
    }
}

#[test]
fn detects_sudo_in_command_position() {
    for cmd in [
        "sudo apt install x",
        "sudo -n systemctl restart nginx",
        "apt update && sudo apt install x",
        "cd /tmp; sudo rm -rf foo",
        "/usr/bin/sudo ls /root",
        "env DEBIAN_FRONTEND=noninteractive sudo apt-get install -y x",
        "FOO=1 sudo make install",
        "find . -name '*.o' | xargs sudo rm",
        "bash -c \"sudo whoami\"",
        "echo $(sudo cat /etc/shadow)",
        "timeout 30 sudo journalctl -n 5",
        "if true; then sudo true; fi",
    ] {
        assert!(invokes_sudo(cmd), "should detect: {cmd}");
    }
}

#[test]
fn ignores_sudo_as_an_argument() {
    for cmd in [
        "grep sudo /etc/group",
        "ls /etc/sudoers.d",
        "man sudoers",
        "git log --grep=pseudo",
        "cargo test sudo::tests",
        "id -nG | tr ' ' '\\n'",
    ] {
        assert!(!invokes_sudo(cmd), "should not detect: {cmd}");
    }
}

#[test]
fn project_config_can_only_tighten() {
    let g = |mode, agents| SudoConfig { mode, agents };
    // Project cannot raise the mode above the global one…
    let m = SudoConfig::merge(g(Some(SudoMode::Ask), None), g(Some(SudoMode::Auto), None));
    assert_eq!(m.mode(), SudoMode::Ask);
    // …nor above the default when the global file says nothing.
    let m = SudoConfig::merge(g(None, None), g(Some(SudoMode::Auto), Some(true)));
    assert_eq!(m.mode(), SudoMode::Ask);
    assert!(!m.agents());
    // It can lower it.
    let m = SudoConfig::merge(
        g(Some(SudoMode::Auto), Some(true)),
        g(Some(SudoMode::Never), Some(false)),
    );
    assert_eq!(m.mode(), SudoMode::Never);
    assert!(!m.agents());
    // Global alone is honoured.
    let m = SudoConfig::merge(g(Some(SudoMode::Auto), Some(true)), g(None, None));
    assert_eq!(m.mode(), SudoMode::Auto);
    assert!(m.agents());
    // Defaults.
    let m = SudoConfig::merge(g(None, None), g(None, None));
    assert_eq!(m.mode(), SudoMode::Ask);
    assert!(!m.agents());
}

#[test]
fn parses_from_toml() {
    let c: SudoConfig = toml::from_str("mode = \"auto\"\nagents = true").unwrap();
    assert_eq!(c.mode, Some(SudoMode::Auto));
    assert_eq!(c.agents, Some(true));
    assert!(toml::from_str::<SudoConfig>("mode = \"always\"").is_err());
}

#[test]
fn refusals_follow_the_policy_table() {
    use Availability::*;
    use Role::*;
    use SudoMode::*;
    // Allowed without a static refusal (TUI+ask still asks at runtime).
    for p in [
        pol(Ask, Passwordless, Tui, false),
        pol(Auto, Passwordless, Tui, false),
        pol(Auto, Passwordless, Print, false),
        pol(Ask, Passwordless, Agent, true),
        pol(Never, Root, Tui, false),
    ] {
        assert_eq!(static_refusal(&p), None, "{p:?}");
    }
    // Refused.
    for (p, needle) in [
        (pol(Never, Passwordless, Tui, false), "never"),
        (pol(Auto, Passwordless, Agent, false), "agents may not"),
        (pol(Auto, NeedsPassword, Tui, false), "password"),
        (pol(Auto, Unavailable, Tui, false), "not available"),
        (pol(Ask, Passwordless, Print, false), "confirmation"),
    ] {
        let r = static_refusal(&p).unwrap_or_else(|| panic!("expected refusal for {p:?}"));
        assert!(r.contains(needle), "{p:?}: {r}");
    }
}

#[test]
fn prompt_note_matches_policy() {
    use Availability::*;
    use Role::*;
    use SudoMode::*;
    assert_eq!(prompt_note_for(&pol(Ask, Root, Tui, false)), None);
    assert_eq!(prompt_note_for(&pol(Ask, Unavailable, Tui, false)), None);
    let ask = prompt_note_for(&pol(Ask, Passwordless, Tui, false)).unwrap();
    assert!(ask.contains("sudo -n") && ask.contains("approve"), "{ask}");
    assert!(ask.contains("sudo su"), "must forbid root shells: {ask}");
    let auto = prompt_note_for(&pol(Auto, Passwordless, Tui, false)).unwrap();
    assert!(
        auto.contains("sudo -n") && !auto.contains("approve"),
        "{auto}"
    );
    let never = prompt_note_for(&pol(Never, Passwordless, Tui, false)).unwrap();
    assert!(never.starts_with("Do not use sudo"), "{never}");
}

/// One test, not two: the queue is process-global, and two tests
/// draining it in parallel would steal each other's requests.
#[tokio::test]
async fn ask_round_trips_and_a_dropped_asker_is_abandoned() {
    async fn next() -> SudoRequest {
        loop {
            if let Some(r) = take_request() {
                return r;
            }
            tokio::task::yield_now().await;
        }
    }

    let asker = tokio::spawn(async { ask("sudo -n true").await });
    let req = next().await;
    assert_eq!(req.command, "sudo -n true");
    assert!(!req.is_abandoned());
    req.answer(true);
    assert!(asker.await.unwrap());

    let asker = tokio::spawn(async { ask("sudo -n false").await });
    let req = next().await;
    asker.abort();
    let _ = asker.await;
    assert!(req.is_abandoned());
}
