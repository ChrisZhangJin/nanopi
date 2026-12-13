use super::*;

fn hdr(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        h.insert(
            reqwest::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            reqwest::header::HeaderValue::from_str(v).unwrap(),
        );
    }
    h
}

/// The exact body MiniMax's gateway returns for a wrong path, which
/// is what shredded the terminal in the reported 404.
const NGINX_404: &str = "<html>\r\n<head><title>404 Not Found</title></head>\r\n<body>\r\n<center><h1>404 Not Found</h1></center>\r\n<hr><center>openresty</center>\r\n</body>\r\n</html>\r\n";

#[test]
fn flatten_error_body_makes_an_html_page_one_readable_line() {
    let out = flatten_error_body(NGINX_404, 300);
    assert_eq!(out, "404 Not Found 404 Not Found openresty");
    assert!(!out.contains('<'), "tags survived: {out}");
    assert!(
        !out.contains('\n') && !out.contains('\r'),
        "newlines: {out}"
    );
}

#[test]
fn flatten_error_body_caps_length() {
    let out = flatten_error_body(NGINX_404, 10);
    assert_eq!(out, "404 Not Fo…");
}

#[test]
fn flatten_error_body_leaves_plain_messages_alone() {
    // A JSON/plain message must not be tag-stripped — the `<` in a
    // real error message is content, not markup.
    let msg = "model `x` not found; expected one of <list>";
    assert_eq!(flatten_error_body(msg, 300), msg);
    assert_eq!(
        flatten_error_body("invalid api key", 300),
        "invalid api key"
    );
}

#[test]
fn flatten_error_body_collapses_multiline_json() {
    let body = "{\n  \"error\": {\n    \"message\": \"nope\"\n  }\n}";
    assert_eq!(
        flatten_error_body(body, 300),
        "{ \"error\": { \"message\": \"nope\" } }"
    );
}

#[test]
fn retryable_statuses() {
    assert!(is_retryable_status(429));
    assert!(is_retryable_status(500));
    assert!(is_retryable_status(503));
    assert!(is_retryable_status(408));
    assert!(!is_retryable_status(400));
    assert!(!is_retryable_status(401));
    assert!(!is_retryable_status(404));
    assert!(!is_retryable_status(200));
}

#[test]
fn retryable_messages() {
    assert!(is_retryable_message("overloaded_error"));
    assert!(is_retryable_message("rate_limit_error"));
    assert!(is_retryable_message("Try your request again in a moment"));
    assert!(is_retryable_message("socket hang up"));
    assert!(is_retryable_message("ENOTFOUND api.example.com"));
    assert!(is_retryable_message("queue_timeout"));
    // Transient gateway OAuth churn — first request fails, retry
    // succeeds.
    assert!(is_retryable_message(
        "OAuth access token has expired. Re-authenticate to continue."
    ));
    // Non-retryable trumps retryable
    assert!(!is_retryable_message(
        "insufficient_quota: your account is out of budget"
    ));
    // Bare unrelated
    assert!(!is_retryable_message("invalid_api_key"));
}

#[test]
fn retry_after_seconds_header() {
    let h = hdr(&[("retry-after", "5")]);
    assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(5)));
}

#[test]
fn retry_after_ms_header_preferred() {
    let h = hdr(&[("retry-after-ms", "1500"), ("retry-after", "2")]);
    assert_eq!(parse_retry_after(&h), Some(Duration::from_millis(1500)));
}

#[test]
fn retry_after_absent() {
    let h = hdr(&[]);
    assert_eq!(parse_retry_after(&h), None);
}

#[test]
fn compute_delay_exponential() {
    let cfg = RetryConfig::default(); // base=2s, jitter=0.25
    let d0 = compute_delay(0, &cfg, None, 0.0);
    let d1 = compute_delay(1, &cfg, None, 0.0);
    let d2 = compute_delay(2, &cfg, None, 0.0);
    assert_eq!(d0, Duration::from_secs(2));
    assert_eq!(d1, Duration::from_secs(4));
    assert_eq!(d2, Duration::from_secs(8));
}

#[test]
fn compute_delay_jitter_reduces() {
    let cfg = RetryConfig::default();
    let no_jitter = compute_delay(0, &cfg, None, 0.0);
    let full_jitter = compute_delay(0, &cfg, None, 1.0);
    assert!(full_jitter < no_jitter);
    // With jitter=0.25 and rand=1.0: delay = 2s * 0.75 = 1.5s
    assert_eq!(full_jitter, Duration::from_millis(1500));
}

#[test]
fn compute_delay_caps_at_max() {
    let cfg = RetryConfig {
        base_delay: Duration::from_secs(30),
        max_delay: Duration::from_secs(60),
        ..RetryConfig::default()
    };
    let d = compute_delay(5, &cfg, None, 0.0); // 30s * 32 = 960s, capped
    assert_eq!(d, Duration::from_secs(60));
}

#[test]
fn compute_delay_honors_server_hint() {
    let cfg = RetryConfig::default();
    let hint = Some(Duration::from_secs(7));
    let d = compute_delay(0, &cfg, hint, 0.0);
    assert_eq!(d, Duration::from_secs(7));
}

#[test]
fn compute_delay_caps_server_hint() {
    let cfg = RetryConfig {
        max_delay: Duration::from_secs(10),
        ..RetryConfig::default()
    };
    let hint = Some(Duration::from_secs(600));
    let d = compute_delay(0, &cfg, hint, 0.0);
    assert_eq!(d, Duration::from_secs(10));
}

#[test]
fn transient_errors_get_longer_budget() {
    let cfg = RetryConfig::default();
    assert_eq!(cfg.budget(false), 3);
    assert_eq!(cfg.budget(true), 6);
    let z = Duration::ZERO;
    assert!(cfg.should_retry(5, true, z, z));
    assert!(!cfg.should_retry(6, true, z, z));
    assert!(!cfg.should_retry(3, false, z, z));
}

#[test]
fn transient_total_wall_time_is_bounded() {
    let cfg = RetryConfig::default();
    let d = Duration::from_secs(30);
    assert!(cfg.should_retry(1, true, Duration::from_secs(500), d));
    assert!(!cfg.should_retry(1, true, Duration::from_secs(580), d));
}

/// All-timeout worst case with the escalating header wait (60/120/180/
/// 180 s) and zero-jitter backoff: tries made and the wall time spent.
fn all_header_timeouts(cfg: &RetryConfig) -> (u32, Duration) {
    let mut elapsed = Duration::ZERO;
    let mut attempt = 0;
    loop {
        elapsed += crate::provider::header_timeout_for(crate::provider::HEADER_TIMEOUT, attempt);
        let delay = cfg.delay_for(attempt, true, None, 0.0);
        if !cfg.should_retry(attempt, true, elapsed, delay) {
            return (attempt + 1, elapsed);
        }
        elapsed += delay;
        attempt += 1;
    }
}

/// The 600 s budget lets two tries at the 180 s cap run (5 tries, 720 s
/// of header wait); the old 300 s stopped after the first 180 s try.
/// Either way it ends: no try starts past `max_total`.
#[test]
fn escalating_header_waits_fit_the_total_budget() {
    let cfg = RetryConfig::default();
    let (tries, elapsed) = all_header_timeouts(&cfg);
    assert_eq!(tries, 5);
    assert!(
        elapsed <= cfg.max_total + Duration::from_secs(180),
        "{elapsed:?}"
    );
    let old = RetryConfig {
        max_total: Duration::from_secs(300),
        ..RetryConfig::default()
    };
    assert_eq!(all_header_timeouts(&old).0, 3);
}

#[test]
fn transient_delay_caps_at_30s_and_hint_at_60s() {
    let cfg = RetryConfig::default();
    assert_eq!(cfg.delay_for(0, true, None, 0.0), Duration::from_secs(2));
    assert_eq!(cfg.delay_for(5, true, None, 0.0), Duration::from_secs(30));
    assert_eq!(cfg.delay_for(9, true, None, 0.0), Duration::from_secs(30));
    assert_eq!(
        cfg.delay_for(0, true, Some(Duration::from_secs(45)), 0.0),
        Duration::from_secs(45)
    );
    assert_eq!(
        cfg.delay_for(0, true, Some(Duration::from_secs(600)), 0.0),
        Duration::from_secs(60)
    );
    // Non-transient keeps the classic delay (cap 60s).
    assert_eq!(cfg.delay_for(5, false, None, 0.0), Duration::from_secs(60));
}

#[test]
fn transient_classification() {
    for s in [429, 500, 502, 503, 504, 529] {
        assert!(is_transient_status(s), "{s}");
    }
    for s in [400, 401, 403, 404, 408, 409, 422] {
        assert!(!is_transient_status(s), "{s}");
    }
    assert!(is_transient_message(
        "send timeout: no response headers after 60s"
    ));
    assert!(is_transient_message("connection reset by peer"));
    assert!(is_transient_message("Overloaded"));
    assert!(!is_transient_message("rate limit: insufficient_quota"));
    assert!(!is_transient_message("invalid x-api-key"));
    assert!(!is_transient_message("OAuth access token has expired"));
}
