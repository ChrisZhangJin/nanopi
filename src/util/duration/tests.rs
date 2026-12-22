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

#[test]
fn phase_duration_crosses_every_unit_boundary() {
    assert_eq!(phase_duration(999), "999ms");
    assert_eq!(phase_duration(1_000), "1.0s");
    assert_eq!(phase_duration(59_900), "59.9s");
    assert_eq!(phase_duration(60_000), "1:00");
    assert_eq!(phase_duration(3_599_000), "59:59");
    assert_eq!(phase_duration(3_600_000), "1:00:00");
    assert_eq!(phase_duration(4_500_000), "1:15:00");
}
