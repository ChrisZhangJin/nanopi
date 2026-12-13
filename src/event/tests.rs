use super::*;

#[test]
fn serialize_uses_tagged_format() {
    let e = AgentEvent::TextDelta {
        content_index: 0,
        text: "hi".into(),
    };
    let s = serde_json::to_string(&e).unwrap();
    assert_eq!(s, r#"{"type":"text_delta","content_index":0,"text":"hi"}"#);
}

#[test]
fn deserialize_roundtrip_all_variants() {
    let variants = vec![
        AgentEvent::Start {
            message_id: "msg_1".into(),
        },
        AgentEvent::TextDelta {
            content_index: 0,
            text: "hello".into(),
        },
        AgentEvent::ThinkingDelta {
            content_index: 0,
            text: "hmm".into(),
        },
        AgentEvent::ToolCall {
            content_index: 0,
            call: ToolCall {
                id: "call_1".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": "ls"}),
            },
        },
        AgentEvent::Done {
            finish_reason: FinishReason::Stop,
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cache_sample: None,
            },
        },
        AgentEvent::Error {
            error: "timeout".into(),
        },
    ];
    for v in &variants {
        let s = serde_json::to_string(v).unwrap();
        let back: AgentEvent = serde_json::from_str(&s).unwrap();
        // Compare as Values, not strings: a roundtrip may reorder
        // keys, which is not a difference we care about.
        assert_eq!(
            serde_json::to_value(v).unwrap(),
            serde_json::to_value(&back).unwrap(),
            "roundtrip failed for {s}"
        );
    }
}

#[test]
fn finish_reason_serializes_as_snake_case() {
    let r = FinishReason::ToolCalls;
    let s = serde_json::to_string(&r).unwrap();
    assert_eq!(s, "\"tool_calls\"");
}

#[test]
fn usage_default_is_zero() {
    let u = Usage::default();
    assert_eq!(u.input_tokens, 0);
    assert_eq!(u.output_tokens, 0);
}

fn request(input: u32, hits: Option<u64>) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: 1,
        cache_read_tokens: hits.unwrap_or(0) as u32,
        cache_write_tokens: 0,
        cache_sample: hits.map(|hits| CacheSample {
            hits,
            input: u64::from(input),
        }),
    }
}

#[test]
fn main_ledger_segments_by_endpoint_and_sums_repeats() {
    let mut ledger = MainUsageLedger::default();
    ledger.select("alpha", "m1");
    ledger.record(&request(100, Some(50)));
    ledger.select("alpha", "m1"); // same endpoint: same segment
    assert_eq!(ledger.current().input_tokens, 100);

    ledger.select("beta", "m2");
    assert_eq!(ledger.current().input_tokens, 0);
    assert!(
        ledger.current().cache_sample.is_none(),
        "fresh segment has no sample"
    );
    ledger.record(&request(40, None));
    assert!(
        ledger.current().cache_sample.is_none(),
        "unreported cache stays unknown"
    );
    ledger.record(&request(40, Some(0)));
    let zero = ledger.current().cache_sample.unwrap();
    assert_eq!(
        (zero.hits, zero.input),
        (0, 40),
        "reported zero is a sample"
    );

    ledger.select("alpha", "m1");
    assert_eq!(ledger.current().input_tokens, 0);
    ledger.record(&request(300, Some(30)));
    ledger.select("alpha", "m2"); // a model change on one account is a new endpoint
    let rows = ledger.by_endpoint();
    let keys: Vec<_> = rows
        .iter()
        .map(|e| (e.account.as_str(), e.model.as_str()))
        .collect();
    assert_eq!(keys, [("alpha", "m1"), ("beta", "m2"), ("alpha", "m2")]);
    let a = rows[0].usage.cache_sample.unwrap();
    assert_eq!(
        (rows[0].usage.input_tokens, a.hits, a.input),
        (400, 80, 400)
    );
}

#[test]
fn main_ledger_relabels_renamed_account_without_a_new_segment() {
    let mut ledger = MainUsageLedger::default();
    ledger.record(&request(10, Some(5))); // before the host labels it
    ledger.select("@work", "m");
    assert_eq!(
        ledger.current().input_tokens,
        10,
        "labelling keeps the segment"
    );
    ledger.rename_account("@work", "@office");
    ledger.select("@office", "m");
    assert_eq!(ledger.current().input_tokens, 10);
    let rows = ledger.by_endpoint();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].account, "@office");
}
