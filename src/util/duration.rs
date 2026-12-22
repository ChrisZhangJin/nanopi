//! Compact elapsed-time labels.

use std::time::Duration;

/// `42s`, `3m05s`, `1h02m` (whole seconds in, seconds dropped past an hour).
pub fn hms(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Milliseconds as `Nms` / `N.Ns` / `m:ss` / `h:mm:ss`, the form the agent
/// detail buckets and the model-call tables use. Differs from [`hms`]
/// (`3m05s`, whole seconds) by showing sub-second precision and colon times.
pub fn phase_duration(ms: u64) -> String {
    let secs = ms / 1000;
    if ms < 1000 {
        format!("{ms}ms")
    } else if secs < 60 {
        format!("{}.{:01}s", secs, (ms % 1000) / 100)
    } else if secs < 3600 {
        format!("{}:{:02}", secs / 60, secs % 60)
    } else {
        format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
    }
}

/// [`hms`] of a [`Duration`], truncated to whole seconds.
pub fn format_duration(d: Duration) -> String {
    hms(d.as_secs())
}

#[cfg(test)]
mod tests;
