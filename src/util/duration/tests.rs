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
