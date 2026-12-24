use super::*;
use crate::event::{FinishReason, Usage};

struct FakeProvider {
    response: String,
}
#[async_trait::async_trait]
impl Provider for FakeProvider {
    fn id(&self) -> &'static str {
        "fake"
    }
    async fn stream_turn(
        &self,
        _ctx: &Context,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<Usage, String> {
        let _ = tx
            .send(AgentEvent::TextDelta {
                content_index: 0,
                text: self.response.clone(),
            })
            .await;
        let _ = tx
            .send(AgentEvent::Done {
                finish_reason: FinishReason::Stop,
                usage: Usage::default(),
            })
            .await;
        Ok(Usage::default())
    }
}

fn user(content: &str) -> SessionEntry {
    SessionEntry::Message {
        id: "1".into(),
        timestamp: "".into(),
        role: "user".into(),
        content: content.into(),
        model: None,
        origin: None,
    }
}

#[tokio::test]
async fn summarize_returns_provider_response() {
    let entries = vec![user("hi"), user("what's up")];
    let p = FakeProvider {
        response: "  they said hi twice  ".into(),
    };
    let out = summarize_branch(&entries, None, &p).await.expect("ok");
    assert_eq!(out.as_deref(), Some("they said hi twice"));
}

#[tokio::test]
async fn summarize_none_on_empty_entries() {
    let p = FakeProvider {
        response: "unused".into(),
    };
    assert!(summarize_branch(&[], None, &p).await.expect("ok").is_none());
}

#[tokio::test]
async fn summarize_none_on_provider_error() {
    struct Broken;
    #[async_trait::async_trait]
    impl Provider for Broken {
        fn id(&self) -> &'static str {
            "broken"
        }
        async fn stream_turn(
            &self,
            _ctx: &Context,
            _tx: mpsc::Sender<AgentEvent>,
        ) -> Result<Usage, String> {
            Err("provider down".into())
        }
    }
    let entries = vec![user("x")];
    // A provider failure must now surface as Err, not be swallowed
    // as "nothing to summarize".
    assert!(summarize_branch(&entries, None, &Broken).await.is_err());
}

#[tokio::test]
async fn custom_prompt_replaces_default() {
    let entries = vec![user("hi")];
    let p = FakeProvider {
        response: "answer".into(),
    };
    let custom = "Summarize in exactly 10 words. No preamble.";
    let out = summarize_branch(&entries, Some(custom), &p)
        .await
        .expect("ok");
    // We can't inspect the system prompt directly via FakeProvider,
    // but we can verify the call goes through with custom set.
    assert_eq!(out.as_deref(), Some("answer"));
}
