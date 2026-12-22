use super::*;

/// `extract_gateway_error` is shared by both adapters (moved here from
/// `anthropic.rs`; its shape tests stay there).
#[test]
fn gateway_error_extractor_is_shared() {
    let v: serde_json::Value = serde_json::from_str(r#"{"error":"bad","status":502}"#).unwrap();
    assert_eq!(
        extract_gateway_error(&v).as_deref(),
        Some("bad (status 502)")
    );
    assert_eq!(
        extract_gateway_error(&serde_json::json!({"choices": []})),
        None
    );
}

/// `read_error_body` keeps at most `cap` bytes, decodes lossily, and
/// stops reading once the cap is reached (the server here never ends
/// the body).
#[tokio::test]
async fn read_error_body_caps_and_stops_reading() {
    const HEAD: &str =
        "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n";
    let body: &'static str = Box::leak("é".repeat(100).into_boxed_str());
    let base = sse::test_serve_raw(vec![(HEAD, body)], true).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let resp = client.get(&base).send().await.unwrap();
    // 7 bytes = three whole `é` and half of the fourth.
    let text = tokio::time::timeout(std::time::Duration::from_secs(5), read_error_body(resp, 7))
        .await
        .expect("does not wait for the end of an endless body");
    assert_eq!(text, "ééé\u{FFFD}");

    const SHORT: &str = "HTTP/1.1 400 Bad Request\r\nContent-Length: 5\r\n\r\n";
    let base = sse::test_serve_raw(vec![(SHORT, "hello")], false).await;
    let resp = client.get(&base).send().await.unwrap();
    assert_eq!(read_error_body(resp, ERROR_BODY_CAP).await, "hello");
}

#[test]
fn header_timeout_escalates_per_try_and_caps() {
    let s = std::time::Duration::from_secs;
    let got: Vec<_> = (0..5)
        .map(|a| header_timeout_for(HEADER_TIMEOUT, a))
        .collect();
    assert_eq!(got, [s(60), s(120), s(180), s(180), s(180)]);
    assert_eq!(header_timeout_for(HEADER_TIMEOUT, u32::MAX), s(180));
    // Scales from whatever base is set (tests use tiny ones).
    let ms = std::time::Duration::from_millis;
    assert_eq!(header_timeout_for(ms(100), 0), ms(100));
    assert_eq!(header_timeout_for(ms(100), 1), ms(200));
    assert_eq!(header_timeout_for(ms(100), 7), ms(300));
}

#[test]
fn no_headers_text_reports_the_actual_timeout_and_classifies() {
    assert_eq!(
        no_headers_text(std::time::Duration::from_secs(120)),
        "no response headers after 120s"
    );
    assert_eq!(
        no_headers_text(std::time::Duration::from_millis(250)),
        "no response headers after 250ms"
    );
    for t in [60, 120, 180] {
        let e = format!(
            "provider transport failed: send timeout: {}",
            no_headers_text(std::time::Duration::from_secs(t))
        );
        assert_eq!(
            Diagnostic::from_error(&e).cause,
            Some(Cause::NoHeaders),
            "{e}"
        );
        assert_eq!(ErrorKind::classify(&e), ErrorKind::Network, "{e}");
        assert!(
            retry::is_transient_message(&e) && retry::is_retryable_message(&e),
            "{e}"
        );
    }
}

#[test]
fn error_kind_uses_adapter_status_not_response_text() {
    assert_eq!(ErrorKind::classify("HTTP 402: private"), ErrorKind::Billing);
    assert!(explicit_model_error(
        r#"{"error":{"code":"model_not_found"}}"#
    ));
    assert_eq!(
        ErrorKind::classify("HTTP 404: [model unavailable]"),
        ErrorKind::ModelUnavailable
    );
    assert_eq!(
        ErrorKind::classify("HTTP 404: model_not_found"),
        ErrorKind::Other
    );
    assert_eq!(
        ErrorKind::classify("provider connection failed: DNS"),
        ErrorKind::Connect
    );
    assert_eq!(
        ErrorKind::classify("provider returned status 429: slow"),
        ErrorKind::RateLimit
    );
    assert_eq!(
        ErrorKind::classify("HTTP 503: unavailable"),
        ErrorKind::Server
    );
    assert_eq!(ErrorKind::classify("HTTP 403: forbidden"), ErrorKind::Auth);
    assert_eq!(
        ErrorKind::classify("provider transport failed: connection refused"),
        ErrorKind::Network
    );
    assert_eq!(
        ErrorKind::classify("HTTP 400: rate limit HTTP 401"),
        ErrorKind::Other
    );
    assert_eq!(ErrorKind::classify("api: HTTP 429"), ErrorKind::Other);
    assert_eq!(
        serde_json::from_str::<ErrorKind>("\"future\"").unwrap(),
        ErrorKind::Other
    );
}

#[test]
fn api_kind_parse_defaults_to_openai() {
    assert_eq!(ApiKind::from_config(None), ApiKind::Openai);
    assert_eq!(ApiKind::from_config(Some("")), ApiKind::Openai);
    assert_eq!(ApiKind::from_config(Some("nonsense")), ApiKind::Openai);
    assert_eq!(ApiKind::from_config(Some("openai")), ApiKind::Openai);
    assert_eq!(ApiKind::from_config(Some("OPENAI")), ApiKind::Openai);
}

#[test]
fn api_kind_parse_recognizes_anthropic() {
    assert_eq!(ApiKind::from_config(Some("anthropic")), ApiKind::Anthropic);
    assert_eq!(ApiKind::from_config(Some("Anthropic")), ApiKind::Anthropic);
    assert_eq!(ApiKind::from_config(Some("claude")), ApiKind::Anthropic);
}

#[test]
fn from_config_opt_preserves_unset_and_rejects_typos() {
    assert_eq!(ApiKind::from_config_opt(None), None);
    assert_eq!(ApiKind::from_config_opt(Some("")), None);
    assert_eq!(ApiKind::from_config_opt(Some("anthropik")), None);
    assert_eq!(
        ApiKind::from_config_opt(Some(" Anthropic ")),
        Some(ApiKind::Anthropic)
    );
    assert_eq!(
        ApiKind::from_config_opt(Some("openai")),
        Some(ApiKind::Openai)
    );
}

/// When config is SILENT, a vendor's transport wins. Regression for
/// the MiniMax 401: the Minimax vendor exposes the Anthropic
/// protocol (`api.minimax.chat/anthropic`), so with no `api_kind`
/// set we must still build an AnthropicProvider — otherwise the
/// gateway rejects the request with "Please carry the API secret key
/// in the 'X-Api-Key' field of the request header".
#[test]
fn vendor_transport_wins_when_config_is_silent() {
    let v: Box<dyn crate::vendor::Vendor> = Box::new(crate::vendor::MinimaxVendor);
    let p = build(
        None,
        "https://x",
        "k",
        "minimax-M3",
        Some(v),
        None,
        None,
        None,
    );
    assert_eq!(p.id(), "anthropic");

    // Vendor agrees with config → no surprise, still Anthropic.
    let v: Box<dyn crate::vendor::Vendor> = Box::new(crate::vendor::MinimaxVendor);
    let p = build(
        Some(ApiKind::Anthropic),
        "https://x",
        "k",
        "minimax-M3",
        Some(v),
        None,
        None,
        None,
    );
    assert_eq!(p.id(), "anthropic");

    // No vendor, no config → OpenAI-compat default.
    let p = build(None, "https://x", "k", "gpt-4o", None, None, None, None);
    assert_eq!(p.id(), "openai");
}

/// The MiMo 404. `api_kind = "anthropic"` + a `/anthropic` base_url
/// used to be overridden by XiaomiVendor's OpenAI transport, sending
/// the request to `…/anthropic/chat/completions` (openresty 404)
/// while the startup banner advertised `…/anthropic/v1/messages`.
#[test]
fn explicit_api_kind_survives_the_vendor_sniff() {
    let base = "https://token-plan-cn.xiaomimimo.com/anthropic";
    let v = crate::vendor::pick_vendor(None, Some(base), "mimo-v2.5");
    assert_eq!(v.id(), "xiaomi", "base_url sniff still picks Xiaomi");
    let p = build(
        Some(ApiKind::Anthropic),
        base,
        "k",
        "mimo-v2.5",
        Some(v),
        None,
        None,
        None,
    );
    assert_eq!(p.id(), "anthropic");
}

/// Same endpoint with NO api_kind at all: the vendor must notice the
/// `/anthropic` surface on its own rather than defaulting to
/// `/chat/completions`.
#[test]
fn anthropic_surface_url_switches_transport_without_config() {
    for base in [
        "https://token-plan-cn.xiaomimimo.com/anthropic",
        "https://token-plan-sgp.xiaomimimo.com/anthropic/",
    ] {
        let v = crate::vendor::pick_vendor(None, Some(base), "mimo-v2.5-pro");
        let p = build(None, base, "k", "mimo-v2.5-pro", Some(v), None, None, None);
        assert_eq!(p.id(), "anthropic", "{base} should route Anthropic-native");
    }

    // The OpenAI-compat surface on the same host stays OpenAI.
    let base = "https://token-plan-cn.xiaomimimo.com/v1";
    let v = crate::vendor::pick_vendor(None, Some(base), "mimo-v2.5-pro");
    let p = build(None, base, "k", "mimo-v2.5-pro", Some(v), None, None, None);
    assert_eq!(p.id(), "openai");
}

/// An explicit `openai` is honored even when it contradicts the
/// URL — the user gets what they asked for (main.rs warns).
#[test]
fn explicit_openai_overrides_anthropic_surface_url() {
    let base = "https://token-plan-cn.xiaomimimo.com/anthropic";
    let v = crate::vendor::pick_vendor(None, Some(base), "mimo-v2.5");
    let p = build(
        Some(ApiKind::Openai),
        base,
        "k",
        "mimo-v2.5",
        Some(v),
        None,
        None,
        None,
    );
    assert_eq!(p.id(), "openai");
}
