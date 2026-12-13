use super::*;

#[test]
fn listing_metadata_is_parsed_and_preferred() {
    let body = serde_json::json!({"data": [
        {"id": "my-voice", "mode": "audio_speech"},
        {"id": "tts-but-chat", "model_info": {"mode": "chat"}},
        {"id": "my-house-llm", "model_info": {"mode": "chat"}},
        {"id": "ft:gpt-4o-mini:org::x", "mode": "chat"},
        {"id": "openai/gpt-5-search-api", "mode": "chat"},
        {"id": "openai/gpt-audio", "architecture": {"output_modalities": ["text", "audio"]}},
        {"id": "hy-vision-2.0-instruct", "mode": "image"},
        {"id": "or/pic", "architecture": {"output_modalities": ["image"]}},
        {"id": "claude-x", "type": "model"},
        {"id": "gpt-image-1"},
    ]});
    let rows = parse_models(ApiKind::Openai, &body).unwrap();
    let chat: Vec<_> = rows
        .iter()
        .filter(|m| m.is_chat())
        .map(|m| m.id.as_str())
        .collect();
    // Name-level non-chat overrides a provider `chat`; Completion (`ft:`)
    // does not; provider non-chat beats a chat-looking name.
    assert_eq!(chat, ["my-house-llm", "ft:gpt-4o-mini:org::x", "claude-x"]);
    assert_eq!(rows[1].kind(), models::ModelKind::Audio);
    assert_eq!(rows[4].kind(), models::ModelKind::Search);
    assert_eq!(rows[6].kind(), models::ModelKind::Image);
    assert_eq!(rows[0].kind, Some(models::ModelKind::Audio));
    // Old caches without the field still deserialize.
    let old: ListedModel = serde_json::from_str(r#"{"id":"gpt-5"}"#).unwrap();
    assert_eq!(old.kind, None);
}
