use super::*;

/// What the provider-failure events of the current attempt say. Derived
/// from the worker's `events.jsonl`; never contains provider text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderState {
    /// Provider failures in this attempt that have not yet recovered.
    pub failures: u32,
    /// Auto-continuations (same-transcript retries) so far.
    pub continuations: u32,
    /// Fixed category of the last failure.
    pub category: String,
    /// HTTP status / network cause of the last failure, when the adapter
    /// reported one. Shown as recorded evidence, never as provider text.
    pub diag: crate::provider::Diagnostic,
    /// Unix ms when the current cooldown ends, if one is running.
    pub cooldown_until: Option<u64>,
    /// Unix ms of the most recent failure event.
    pub last_failure_at: Option<u64>,
}

/// A failure streak with no later event for this long is treated as over:
/// the worker is probably running again, and a stuck display would mislead.
pub const STALE_STREAK_MS: u64 = 10 * 60 * 1000;

impl ProviderState {
    /// Derive the provider state from an attempt's events at Unix time `now_ms`.
    ///
    /// The streak (failures, continuations) survives `Resume` restarts on the
    /// same route. It ends at `Recovered`, at a fresh-route `AttemptStart`, or
    /// when the last failure is older than `STALE_STREAK_MS` with no later
    /// event (decay, so one absorbed failure cannot read as an outage for an
    /// hour).
    pub fn from_events(events: &[crate::agent::worker_events::Event], now_ms: u64) -> Option<Self> {
        use crate::agent::worker_events::Kind;
        let mut state: Option<Self> = None;
        let fresh = || Self {
            failures: 0,
            continuations: 0,
            category: "other".into(),
            diag: Default::default(),
            cooldown_until: None,
            last_failure_at: None,
        };
        for e in events {
            match e.kind {
                Kind::ProviderFailure => {
                    let s = state.get_or_insert_with(fresh);
                    s.failures += 1;
                    s.category = e.category.clone().unwrap_or_else(|| "other".into());
                    if !e.diag.is_empty() {
                        s.diag = e.diag;
                    }
                    s.last_failure_at = Some(e.at);
                }
                Kind::RetryWait => {
                    // A provider-internal retry is a failure the worker absorbed.
                    let s = state.get_or_insert_with(fresh);
                    s.failures += 1;
                    s.category = e.category.clone().unwrap_or_else(|| "other".into());
                    if !e.diag.is_empty() {
                        s.diag = e.diag;
                    }
                    s.last_failure_at = Some(e.at);
                    s.cooldown_until = e
                        .wait_secs
                        .map(|w| e.at.saturating_add(w.saturating_mul(1000)));
                }
                Kind::AutoContinue => {
                    let s = state.get_or_insert_with(fresh);
                    s.continuations = e.count.unwrap_or(s.continuations + 1);
                    s.cooldown_until = e
                        .wait_secs
                        .map(|w| e.at.saturating_add(w.saturating_mul(1000)));
                }
                // Same-route restart: the streak carries over.
                Kind::Resume => {}
                Kind::Recovered | Kind::AttemptStart | Kind::Transfer => state = None,
            }
        }
        let s = state?;
        // Decay: no event since the last failure for too long.
        let last = s.last_failure_at.unwrap_or(0);
        if now_ms.saturating_sub(last) > STALE_STREAK_MS
            && s.cooldown_until.is_none_or(|t| t <= now_ms)
        {
            return None;
        }
        let mut s = s;
        // A cooldown that has already passed is no longer a wait.
        if s.cooldown_until.is_some_and(|t| t <= now_ms) {
            s.cooldown_until = None;
        }
        Some(s)
    }

    /// Single status line for the worker row. `last:` is the recorded HTTP
    /// status / network cause (never provider text); this line is built from
    /// the worker's event file, not from the cooldown cache, so the
    /// parsable `(retry in Ns)` token of `provider::health` does not apply.
    pub fn describe(&self, _now: Instant) -> String {
        let mut text = format!("provider unavailable · {}", self.category);
        if !self.diag.is_empty() {
            text.push_str(&format!(" · last: {}", self.diag.text()));
        }
        if self.continuations > 0 {
            text.push_str(&format!(" · continuation {}", self.continuations));
        }
        if self.failures > 1 {
            text.push_str(&format!(" · {} failures", self.failures));
        }
        if let Some(until) = self.cooldown_until {
            let left = until.saturating_sub(crate::provider::health::now()) / 1000;
            text.push_str(&format!(" · retry in {left}s"));
        } else {
            text.push_str(" · retrying");
        }
        text
    }
}
