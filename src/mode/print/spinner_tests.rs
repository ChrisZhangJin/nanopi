use super::*;
use crate::event::{FinishReason, Usage};

#[test]
fn anything_that_streams_output_stops_the_spinner() {
    for ev in [
        AgentEvent::TextDelta {
            content_index: 0,
            text: "hi".into(),
        },
        AgentEvent::ThinkingDelta {
            content_index: 0,
            text: "musing".into(),
        },
        AgentEvent::ToolCall {
            content_index: 0,
            call: crate::event::ToolCall {
                id: "c".into(),
                name: "bash".into(),
                arguments: serde_json::json!({}),
            },
        },
        AgentEvent::Error {
            error: "boom".into(),
        },
    ] {
        assert!(stops_spinner(&ev), "should stop the spinner: {ev:?}");
    }
}

/// Events that print nothing leave it running — otherwise the
/// spinner would vanish at `Start` and the user would stare at a
/// blank screen for the whole first token latency, which is the
/// reason it exists.
#[test]
fn silent_events_leave_the_spinner_running() {
    for ev in [
        AgentEvent::Start {
            message_id: "m".into(),
        },
        AgentEvent::Done {
            finish_reason: FinishReason::Stop,
            usage: Usage::default(),
        },
    ] {
        assert!(!stops_spinner(&ev), "should NOT stop the spinner: {ev:?}");
    }
}
