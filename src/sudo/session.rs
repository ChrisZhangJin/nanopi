//! Process-local overrides for the interactive user's sudo policy.

use super::{static_refusal, Availability, Policy, Role, SudoMode, USAGE};
use std::time::{Duration, Instant};

const MAX_GRANT: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Command {
    Status,
    Mode(SudoMode),
    Allow(Duration),
    Revoke,
    Reset,
}

pub(super) fn parse_args(args: &str) -> Result<Command, String> {
    let words: Vec<_> = args.split_whitespace().collect();
    Ok(match words.as_slice() {
        [] | ["status"] => Command::Status,
        ["ask"] => Command::Mode(SudoMode::Ask),
        ["auto"] => Command::Mode(SudoMode::Auto),
        ["never"] => Command::Mode(SudoMode::Never),
        ["revoke"] => Command::Revoke,
        ["reset"] => Command::Reset,
        ["allow", text] => {
            let duration = crate::loops::parse_duration(text)?.ok_or_else(|| USAGE.to_string())?;
            validate_duration(duration)?;
            Command::Allow(duration)
        }
        _ => return Err(USAGE.into()),
    })
}

fn validate_duration(duration: Duration) -> Result<(), String> {
    if duration.is_zero() || duration > MAX_GRANT {
        return Err("sudo grant duration must be greater than zero and at most 24h".into());
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Decision {
    Run,
    Ask,
    Refuse(String),
}

#[derive(Clone)]
pub(super) struct SessionPolicy {
    pub configured: Policy,
    mode: SudoMode,
    until: Option<Instant>,
    /// Changes invalidate every still-waiting approval.
    pub revision: u64,
}

impl SessionPolicy {
    pub fn new(configured: Policy) -> Self {
        Self {
            mode: configured.mode,
            configured,
            until: None,
            revision: 0,
        }
    }

    pub fn effective(&self) -> Policy {
        Policy {
            mode: self.mode,
            ..self.configured
        }
    }

    pub fn reset(&mut self) {
        self.mode = self.configured.mode;
        self.until = None;
        self.revision += 1;
    }

    pub fn configure(&mut self, configured: Policy) {
        self.configured = configured;
        self.reset();
    }

    pub fn decision(&self, now: Instant) -> Decision {
        if let Some(reason) = static_refusal(&self.effective()) {
            return Decision::Refuse(reason);
        }
        if self.configured.role == Role::Tui
            && self.mode == SudoMode::Ask
            && self.configured.availability != Availability::Root
            && !self.until.is_some_and(|until| now < until)
        {
            Decision::Ask
        } else {
            Decision::Run
        }
    }

    fn can_allow(&self) -> Result<(), String> {
        if self.configured.role != Role::Tui {
            return Err("session sudo grants are only available in the interactive TUI".into());
        }
        if self.configured.mode == SudoMode::Never {
            return Err(
                "sudo is disabled by configuration (mode = never); edit your config and restart"
                    .into(),
            );
        }
        if self.configured.availability == Availability::Root {
            return Err("nanopi is already running as root; sudo grants are unnecessary".into());
        }
        // Check the OS boundary independently of a session-local `never`.
        let p = Policy {
            mode: SudoMode::Ask,
            ..self.configured
        };
        if let Some(reason) = static_refusal(&p) {
            return Err(reason);
        }
        Ok(())
    }

    pub fn grant(&mut self, duration: Duration, now: Instant) -> Result<(), String> {
        validate_duration(duration)?;
        self.can_allow()?;
        let until = now
            .checked_add(duration)
            .ok_or("sudo grant duration is too large")?;
        self.mode = SudoMode::Ask;
        self.until = Some(until);
        self.revision += 1;
        Ok(())
    }

    pub fn command(&mut self, cmd: Command, now: Instant) -> Result<String, String> {
        if self.configured.role != Role::Tui && cmd != Command::Status {
            return Err("session sudo commands are only available in the interactive TUI".into());
        }
        match cmd {
            Command::Status => {}
            Command::Allow(duration) => self.grant(duration, now)?,
            Command::Mode(mode) => {
                if mode != SudoMode::Never {
                    self.can_allow()?;
                }
                self.mode = mode;
                self.until = None;
                self.revision += 1;
            }
            Command::Revoke => {
                self.mode = self.configured.mode.min(SudoMode::Ask);
                self.until = None;
                self.revision += 1;
            }
            Command::Reset => self.reset(),
        }
        Ok(self.status(now))
    }

    fn status(&self, now: Instant) -> String {
        let approval = match self.until.filter(|until| now < *until) {
            Some(until) => format!(
                "temporary approval: {}s remaining; then ask",
                (until - now).as_secs().max(1)
            ),
            None if self.mode == SudoMode::Auto => {
                "no confirmation until /sudo revoke or exit".into()
            }
            None => "no temporary approval".into(),
        };
        let availability = match self.configured.availability {
            Availability::Root => "already root",
            Availability::Passwordless => "passwordless sudo available",
            Availability::NeedsPassword => "sudo needs a password",
            Availability::Unavailable => "sudo unavailable",
        };
        format!("sudo: {} (configured: {}) · {approval}\n{availability} · current conversation only; not saved or shared with agents\n{USAGE}",
            self.mode.as_str(), self.configured.mode.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(mode: SudoMode) -> SessionPolicy {
        SessionPolicy::new(Policy {
            mode,
            agents: false,
            availability: Availability::Passwordless,
            role: Role::Tui,
        })
    }

    #[test]
    fn grant_expires_at_the_boundary_and_use_does_not_renew_it() {
        let mut s = state(SudoMode::Ask);
        let now = Instant::now();
        s.grant(Duration::from_secs(60), now).unwrap();
        assert_eq!(s.decision(now), Decision::Run);
        assert_eq!(s.decision(now + Duration::from_secs(59)), Decision::Run);
        assert_eq!(s.decision(now + Duration::from_secs(60)), Decision::Ask);
        assert!(s
            .status(now + Duration::from_secs(60))
            .contains("no temporary approval"));
        assert_eq!(s.decision(now + Duration::from_secs(61)), Decision::Ask);
    }

    #[test]
    fn replacing_a_grant_revoke_mode_changes_and_reset_have_distinct_semantics() {
        let mut s = state(SudoMode::Auto);
        let now = Instant::now();
        s.grant(Duration::from_secs(60), now).unwrap();
        s.grant(Duration::from_secs(2), now + Duration::from_secs(1))
            .unwrap();
        assert_eq!(s.decision(now + Duration::from_secs(3)), Decision::Ask);
        s.command(Command::Reset, now).unwrap();
        assert_eq!(s.decision(now), Decision::Run);
        s.command(Command::Revoke, now).unwrap();
        assert_eq!(s.decision(now), Decision::Ask);
        s.command(Command::Mode(SudoMode::Never), now).unwrap();
        assert!(matches!(s.decision(now), Decision::Refuse(_)));
        s.command(Command::Mode(SudoMode::Ask), now).unwrap();
        assert_eq!(s.decision(now), Decision::Ask);
        s.grant(Duration::from_secs(60), now).unwrap();
        s.command(Command::Mode(SudoMode::Ask), now).unwrap();
        assert_eq!(s.decision(now), Decision::Ask);
    }

    #[test]
    fn session_mode_auto_never_and_reset_follow_the_configured_ceiling() {
        let now = Instant::now();
        let mut s = state(SudoMode::Ask);
        s.command(Command::Mode(SudoMode::Auto), now).unwrap();
        assert_eq!(s.decision(now), Decision::Run);
        s.command(Command::Mode(SudoMode::Never), now).unwrap();
        assert!(matches!(s.decision(now), Decision::Refuse(_)));
        s.command(Command::Reset, now).unwrap();
        assert_eq!(s.decision(now), Decision::Ask);

        let mut locked = state(SudoMode::Never);
        assert!(locked.command(Command::Mode(SudoMode::Auto), now).is_err());
        assert!(locked.command(Command::Mode(SudoMode::Ask), now).is_err());
        assert!(matches!(locked.decision(now), Decision::Refuse(_)));
    }

    #[test]
    fn static_restrictions_cannot_be_relaxed_and_errors_do_not_change_state() {
        let now = Instant::now();
        let mut policies = vec![state(SudoMode::Never)];
        for availability in [
            Availability::NeedsPassword,
            Availability::Unavailable,
            Availability::Root,
        ] {
            let mut s = state(SudoMode::Ask);
            s.configured.availability = availability;
            policies.push(s);
        }
        for role in [Role::Print, Role::Agent] {
            let mut s = state(SudoMode::Ask);
            s.configured.role = role;
            s.configured.agents = true;
            policies.push(s);
        }
        for mut s in policies {
            for cmd in [
                Command::Allow(Duration::from_secs(60)),
                Command::Mode(SudoMode::Auto),
            ] {
                assert!(s.command(cmd, now).is_err(), "{:?}", s.configured);
                assert_eq!(s.revision, 0);
                assert!(s.until.is_none());
            }
        }
    }

    #[test]
    fn conversation_and_profile_changes_discard_the_grant_and_override() {
        let mut s = state(SudoMode::Ask);
        let now = Instant::now();
        s.grant(Duration::from_secs(60), now).unwrap();
        let revision = s.revision;
        s.reset();
        assert_eq!(s.decision(now), Decision::Ask);
        assert!(s.revision > revision);
        s.command(Command::Mode(SudoMode::Auto), now).unwrap();
        s.configure(state(SudoMode::Never).configured);
        assert!(matches!(s.decision(now), Decision::Refuse(_)));
        assert_eq!(s.mode, SudoMode::Never);
    }

    #[test]
    fn command_duration_parser_reuses_loop_units_but_enforces_a_grant_limit() {
        assert_eq!(parse_args(""), Ok(Command::Status));
        assert_eq!(parse_args(" status "), Ok(Command::Status));
        for (text, secs) in [("30s", 30), ("10m", 600), ("2hours", 7200), ("24h", 86400)] {
            assert_eq!(
                parse_args(&format!("allow {text}")),
                Ok(Command::Allow(Duration::from_secs(secs)))
            );
        }
        for bad in [
            "allow",
            "allow 0s",
            "allow -1m",
            "allow 1.5m",
            "allow 10",
            "allow 25h",
            "allow 18446744073709551616s",
            "allow 10m extra",
            "auto 1m",
            "agents true",
        ] {
            assert!(parse_args(bad).is_err(), "{bad}");
        }
        let mut s = state(SudoMode::Ask);
        assert!(s.grant(Duration::ZERO, Instant::now()).is_err());
        assert!(s.grant(Duration::MAX, Instant::now()).is_err());
        assert_eq!(s.revision, 0);
    }
}
