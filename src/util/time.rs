//! Timestamp helpers — chrono wrapper.
//!
//! All nanopi timestamps are UTC, RFC 3339 / ISO 8601 second-precision.
//! Format: `2026-08-05T04:52:02Z`.

use chrono::{DateTime, SecondsFormat, Utc};

/// Current UTC time.
pub fn now_utc() -> DateTime<Utc> {
    Utc::now()
}

/// Format a DateTime as `YYYY-MM-DDTHH:MM:SSZ` (RFC 3339, second precision, Z).
pub fn to_iso8601(t: &DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Convenience: now_utc() formatted as ISO 8601.
pub fn now_iso8601() -> String {
    to_iso8601(&now_utc())
}

/// Seconds since the Unix epoch; 0 if the clock is before it.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Milliseconds since the Unix epoch; 0 if the clock is before it,
/// `u64::MAX` if it no longer fits.
pub fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests;
