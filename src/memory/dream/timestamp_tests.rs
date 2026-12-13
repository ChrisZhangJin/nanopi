use super::*;

#[test]
fn displays_local_offset_without_changing_log_body() {
    let tz = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    let utc = "2026-11-23T15:19:16Z";
    let local = "2026-11-23 23:19:16 +08:00";
    assert_eq!(display_time(utc, &tz), local);
    assert_eq!(display_time("unknown", &tz), "unknown");
    let log = format!("## Dream {utc} · unprocessed notes\n- summary mentions {utc}\n## Scheduled Dream {utc}\n- paused");
    assert_eq!(localize_log_headings(&log, &tz),
        format!("## Dream {local} · unprocessed notes\n- summary mentions {utc}\n## Scheduled Dream {local}\n- paused"));
}
