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

/// [`hms`] of a [`Duration`], truncated to whole seconds.
pub fn format_duration(d: Duration) -> String {
    hms(d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_cross_the_minute_and_hour_boundaries() {
        assert_eq!(hms(0), "0s");
        assert_eq!(hms(59), "59s");
        assert_eq!(hms(60), "1m00s");
        assert_eq!(hms(3599), "59m59s");
        assert_eq!(hms(3600), "1h00m");
        assert_eq!(hms(3725), "1h02m");
        assert_eq!(format_duration(Duration::from_millis(125_900)), "2m05s");
    }
}
