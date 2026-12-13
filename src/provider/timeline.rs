//! Timeline hooks shared by both provider adapters (design §1.1, §1.2).
//!
//! Every function here runs at the same source location as the existing
//! `diagnostics::` / `worker_events::` markers — those markers are the
//! contract, and neither their behaviour nor their output changes. The only
//! thing added is the `worker_timeline` span written from the same place.
//!
//! Nothing in this module can hold provider text: the adapters pass an
//! already-closed [`Diagnostic`] (HTTP status digits and/or a network
//! [`Cause`]) and numbers.

use std::time::Duration;

use crate::agent::worker_timeline::{self as tl, Fields, Ids, Outcome, Phase};
use crate::provider::Diagnostic;

/// Milliseconds, saturating (a planned wait can never exceed a `u64`).
fn ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// One `retry_wait` timeline span around the adapter's backoff sleep.
///
/// `diagnostics::backoff` stays the thing that actually sleeps, so timing and
/// diagnostics behaviour are byte-for-byte what they were; the span brackets
/// exactly that sleep. `ids` name the *failed* attempt (`try_` of the attempt
/// that just failed), which is what the reducer pairs with the failing
/// `headers`/`body` span.
pub(crate) async fn retry_wait(
    label: crate::diagnostics::Label,
    diag_parent: u64,
    ids: Ids,
    delay: Duration,
    diag: Diagnostic,
) {
    let guard = tl::span(Phase::RetryWait, ids);
    crate::stats::model_response::note_retry(ms(delay));
    crate::diagnostics::backoff(delay, label, diag_parent).await;
    guard.end(
        Outcome::Ok,
        Fields {
            wait_ms: Some(ms(delay)),
            status: diag.status,
            cause: diag.cause,
            ..Fields::default()
        },
    );
}

/// Fields for a failed try's span end: the closed [`Diagnostic`] plus, when
/// the adapter knows it, the HTTP status of the non-success response.
pub(crate) fn failure_fields(status: Option<u16>, diag: Diagnostic) -> Fields {
    Fields {
        status: status.or(diag.status),
        cause: diag.cause,
        ..Fields::default()
    }
}
