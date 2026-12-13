use super::*;

/// Every payload below is copied from
/// <https://modelcontextprotocol.io/specification/2025-06-18/server/tools>
/// and <../basic/lifecycle>, byte for byte. Hand-written fixtures
/// would only ever test our own assumptions back at us.
fn parse_result<T: serde::de::DeserializeOwned>(raw: &str) -> T {
    let response: Response = serde_json::from_str(raw).expect("envelope must parse");
    let value = response
        .as_result()
        .expect("spec payload is a success response")
        .clone();
    serde_json::from_value(value).expect("result payload must parse")
}

#[test]
fn initialize_result_from_the_spec() {
    let got: InitializeResult = parse_result(
        r#"{
              "jsonrpc": "2.0",
              "id": 1,
              "result": {
                "protocolVersion": "2025-06-18",
                "capabilities": {
                  "logging": {},
                  "prompts": { "listChanged": true },
                  "resources": { "subscribe": true, "listChanged": true },
                  "tools": { "listChanged": true }
                },
                "serverInfo": {
                  "name": "ExampleServer",
                  "title": "Example Server Display Name",
                  "version": "1.0.0"
                },
                "instructions": "Optional instructions for the client"
              }
            }"#,
    );

    assert_eq!(got.protocol_version, PROTOCOL_VERSION);
    assert_eq!(got.server_info.name, "ExampleServer");
    assert_eq!(
        got.server_info.title.as_deref(),
        Some("Example Server Display Name")
    );
    assert!(
        got.capabilities
            .tools
            .expect("tools capability")
            .list_changed
    );
    assert_eq!(
        got.instructions.as_deref(),
        Some("Optional instructions for the client")
    );
    // Capabilities we do not model are kept, not dropped — /mcp
    // reports them so a server does not look emptier than it is.
    let mut unmodelled: Vec<&String> = got.capabilities.other.keys().collect();
    unmodelled.sort();
    assert_eq!(unmodelled, ["logging", "prompts", "resources"]);
}

/// A capability key no revision has invented yet must not stop a
/// server from connecting.
#[test]
fn an_unknown_capability_does_not_fail_initialize() {
    let got: ServerCapabilities =
        serde_json::from_str(r#"{ "tools": {}, "telepathy": { "range": "far" } }"#)
            .expect("unknown capability keys must parse");
    assert!(
        !got.tools.expect("tools").list_changed,
        "absent listChanged reads as false"
    );
    assert!(got.other.contains_key("telepathy"));
}

#[test]
fn tools_list_result_from_the_spec() {
    let got: ListToolsResult = parse_result(
        r#"{
              "jsonrpc": "2.0",
              "id": 1,
              "result": {
                "tools": [
                  {
                    "name": "get_weather",
                    "title": "Weather Information Provider",
                    "description": "Get current weather information for a location",
                    "inputSchema": {
                      "type": "object",
                      "properties": {
                        "location": {
                          "type": "string",
                          "description": "City name or zip code"
                        }
                      },
                      "required": ["location"]
                    }
                  }
                ],
                "nextCursor": "next-page-cursor"
              }
            }"#,
    );

    assert_eq!(
        got.next_cursor.as_deref(),
        Some("next-page-cursor"),
        "pagination must survive"
    );
    assert_eq!(got.tools.len(), 1);
    let tool = &got.tools[0];
    assert_eq!(tool.name, "get_weather");
    assert_eq!(tool.title.as_deref(), Some("Weather Information Provider"));
    // The schema is passed to the provider verbatim, so the nested
    // shape has to come through untouched, not flattened.
    assert_eq!(
        tool.input_schema["properties"]["location"]["type"],
        "string"
    );
    assert_eq!(tool.input_schema["required"][0], "location");
    assert!(tool.output_schema.is_none());
}

#[test]
fn tool_with_an_output_schema_from_the_spec() {
    let tool: Tool = serde_json::from_str(
        r#"{
              "name": "get_weather_data",
              "title": "Weather Data Retriever",
              "description": "Get current weather data for a location",
              "inputSchema": {
                "type": "object",
                "properties": { "location": { "type": "string" } },
                "required": ["location"]
              },
              "outputSchema": {
                "type": "object",
                "properties": {
                  "temperature": { "type": "number" },
                  "conditions": { "type": "string" },
                  "humidity": { "type": "number" }
                },
                "required": ["temperature", "conditions", "humidity"]
              }
            }"#,
    )
    .expect("spec tool must parse");
    assert_eq!(
        tool.output_schema.expect("outputSchema")["required"][0],
        "temperature"
    );
}

/// Out of spec, but one such server must not void the whole list.
#[test]
fn a_tool_without_an_input_schema_still_registers() {
    let tool: Tool = serde_json::from_str(r#"{ "name": "ping" }"#).expect("must not fail");
    assert_eq!(tool.input_schema, serde_json::json!({ "type": "object" }));
}

#[test]
fn tools_call_result_with_mixed_content() {
    // The spec's text result, plus its image block — a server is
    // free to return both in one array and M5 splits them into
    // `content` and `images`.
    let got: CallToolResult = parse_result(
        r#"{
              "jsonrpc": "2.0",
              "id": 2,
              "result": {
                "content": [
                  {
                    "type": "text",
                    "text": "Current weather in New York:\nTemperature: 72°F\nConditions: Partly cloudy"
                  },
                  {
                    "type": "image",
                    "data": "base64-encoded-data",
                    "mimeType": "image/png",
                    "annotations": {
                      "audience": ["user"],
                      "priority": 0.9
                    }
                  }
                ],
                "isError": false
              }
            }"#,
    );

    assert!(!got.is_error);
    assert_eq!(got.content.len(), 2);
    match &got.content[0] {
        ContentBlock::Text { text, .. } => {
            assert!(text.starts_with("Current weather in New York:\nTemperature"))
        }
        other => panic!("expected text, got {other:?}"),
    }
    match &got.content[1] {
        ContentBlock::Image {
            data,
            mime_type,
            annotations,
        } => {
            assert_eq!(data, "base64-encoded-data");
            assert_eq!(mime_type, "image/png");
            let a = annotations.as_ref().expect("annotations");
            assert_eq!(a.audience, ["user"]);
            assert_eq!(a.priority, Some(0.9));
        }
        other => panic!("expected image, got {other:?}"),
    }
}

#[test]
fn audio_resource_link_and_embedded_resource_from_the_spec() {
    let blocks: Vec<ContentBlock> = serde_json::from_str(
        r#"[
              { "type": "audio", "data": "base64-encoded-audio-data", "mimeType": "audio/wav" },
              {
                "type": "resource_link",
                "uri": "file:///project/src/main.rs",
                "name": "main.rs",
                "description": "Primary application entry point",
                "mimeType": "text/x-rust",
                "annotations": { "audience": ["assistant"], "priority": 0.9 }
              },
              {
                "type": "resource",
                "resource": {
                  "uri": "file:///project/src/main.rs",
                  "mimeType": "text/x-rust",
                  "text": "fn main() {\n    println!(\"Hello world!\");\n}"
                },
                "annotations": {
                  "audience": ["user", "assistant"],
                  "priority": 0.7,
                  "lastModified": "2025-05-03T14:30:00Z"
                }
              }
            ]"#,
    )
    .expect("spec content blocks must parse");

    assert_eq!(
        blocks.iter().map(ContentBlock::kind).collect::<Vec<_>>(),
        ["audio", "resource_link", "resource"],
        "a block that fell through to Unknown would show up here"
    );
    match &blocks[2] {
        ContentBlock::Resource {
            resource,
            annotations,
        } => {
            assert!(resource
                .text
                .as_deref()
                .unwrap_or_default()
                .contains("Hello world!"));
            assert!(resource.blob.is_none());
            let a = annotations.as_ref().expect("annotations");
            assert_eq!(a.last_modified.as_deref(), Some("2025-05-03T14:30:00Z"));
        }
        other => panic!("expected embedded resource, got {other:?}"),
    }
}

#[test]
fn structured_content_result_from_the_spec() {
    let got: CallToolResult = parse_result(
        r#"{
              "jsonrpc": "2.0",
              "id": 5,
              "result": {
                "content": [
                  { "type": "text", "text": "{\"temperature\": 22.5, \"conditions\": \"Partly cloudy\", \"humidity\": 65}" }
                ],
                "structuredContent": {
                  "temperature": 22.5,
                  "conditions": "Partly cloudy",
                  "humidity": 65
                }
              }
            }"#,
    );
    assert_eq!(
        got.structured_content.expect("structuredContent")["humidity"],
        65
    );
    assert!(!got.is_error, "an absent isError means the tool succeeded");
}

/// The tool ran and reported failure. This is a *successful*
/// response — the text is for the model to read and act on.
#[test]
fn tool_execution_error_from_the_spec() {
    let raw = r#"{
          "jsonrpc": "2.0",
          "id": 4,
          "result": {
            "content": [
              { "type": "text", "text": "Failed to fetch weather data: API rate limit exceeded" }
            ],
            "isError": true
          }
        }"#;
    let response: Response = serde_json::from_str(raw).unwrap();
    let value = response
        .as_result()
        .expect("isError lives INSIDE a success response")
        .clone();
    let got: CallToolResult = serde_json::from_value(value).unwrap();
    assert!(got.is_error);
    assert_eq!(
        got.content.len(),
        1,
        "the failure text must reach the model"
    );
}

/// The tool never ran. Same `tools/call`, completely different
/// meaning — conflating the two would feed a typo'd tool name to
/// the model as if it were an API response.
#[test]
fn protocol_error_from_the_spec() {
    let response: Response = serde_json::from_str(
        r#"{
              "jsonrpc": "2.0",
              "id": 3,
              "error": { "code": -32602, "message": "Unknown tool: invalid_tool_name" }
            }"#,
    )
    .expect("an error response must parse");

    assert_eq!(
        response.id,
        Some(RequestId::Number(3)),
        "errors still correlate"
    );
    let err = response
        .as_result()
        .expect_err("must not look like a result");
    assert_eq!(err.code, error_code::INVALID_PARAMS);
    assert_eq!(
        err.to_string(),
        "Unknown tool: invalid_tool_name (code -32602)"
    );
}

#[test]
fn protocol_error_carrying_data_from_the_spec() {
    let response: Response = serde_json::from_str(
        r#"{
              "jsonrpc": "2.0",
              "id": 1,
              "error": {
                "code": -32602,
                "message": "Unsupported protocol version",
                "data": { "supported": ["2024-11-05"], "requested": "1.0.0" }
              }
            }"#,
    )
    .unwrap();
    let err = response.as_result().expect_err("error");
    assert_eq!(
        err.data.as_ref().expect("data")["supported"][0],
        "2024-11-05"
    );
}

/// The headline requirement: the spec adds content types, and a
/// server may send one the day it ships. It must cost us that one
/// block, not the tool call.
///
/// Teeth: delete the `#[serde(untagged)] Unknown` arm and this
/// fails at the `expect`, taking the sibling text block with it.
#[test]
fn an_unknown_content_type_does_not_fail_the_result() {
    let got: CallToolResult = serde_json::from_str(
        r#"{
              "content": [
                { "type": "text", "text": "here is a clip" },
                { "type": "video", "data": "base64", "mimeType": "video/mp4" }
              ]
            }"#,
    )
    .expect("an unrecognised block must not fail the whole response");

    assert_eq!(
        got.content.len(),
        2,
        "the unknown block is kept, not silently dropped"
    );
    assert!(
        matches!(got.content[0], ContentBlock::Text { .. }),
        "the sibling survives"
    );
    match &got.content[1] {
        ContentBlock::Unknown(v) => assert_eq!(v["mimeType"], "video/mp4"),
        other => panic!("expected the catch-all, got {other:?}"),
    }
    // Enough to label the degraded summary M5 will render.
    assert_eq!(got.content[1].kind(), "video");
}

/// Same trade, applied to a known type the server got wrong: an
/// `image` with no `data` degrades instead of failing the call.
#[test]
fn a_malformed_known_block_degrades_rather_than_failing() {
    let blocks: Vec<ContentBlock> =
        serde_json::from_str(r#"[{ "type": "image", "mimeType": "image/png" }]"#)
            .expect("must not fail");
    assert!(matches!(blocks[0], ContentBlock::Unknown(_)));
    assert_eq!(blocks[0].kind(), "image");
}

// ------------------------------------------------------- round trips

/// The requests we actually send, through serialize → deserialize.
#[test]
fn requests_we_send_round_trip() {
    let initialize = Request::new(
        1,
        method::INITIALIZE,
        Some(serde_json::to_value(InitializeParams::new("nanopi", "0.14.0")).unwrap()),
    );
    let list = Request::new(
        2,
        method::TOOLS_LIST,
        Some(
            serde_json::to_value(ListToolsParams {
                cursor: Some("c1".into()),
            })
            .unwrap(),
        ),
    );
    let mut args = Map::new();
    args.insert("location".into(), Value::String("New York".into()));
    let call = Request::new(
        "call-3",
        method::TOOLS_CALL,
        Some(serde_json::to_value(CallToolParams::new("get_weather", args)).unwrap()),
    );

    for req in [initialize, list, call] {
        let text = serde_json::to_string(&req).unwrap();
        let back: Request = serde_json::from_str(&text).unwrap();
        assert_eq!(back, req, "round trip changed the request: {text}");
        assert!(
            text.contains(r#""jsonrpc":"2.0""#),
            "missing version: {text}"
        );
    }
}

/// A string id and a numeric id are different ids, and a server
/// echoes back whichever it was given. Normalising either way would
/// break correlation in M2.
#[test]
fn request_ids_keep_their_json_type() {
    for (raw, expected) in [
        ("1", RequestId::Number(1)),
        (r#""1""#, RequestId::String("1".into())),
        (r#""call-3""#, RequestId::String("call-3".into())),
    ] {
        let id: RequestId = serde_json::from_str(raw).unwrap();
        assert_eq!(id, expected);
        assert_eq!(
            serde_json::to_string(&id).unwrap(),
            raw,
            "must re-serialise unchanged"
        );
    }
}

/// The handshake's second half. `params` and `id` must both be
/// absent: an `id` would turn it into a request the server must
/// answer, and it has no answer to give.
#[test]
fn the_initialized_notification_is_exactly_the_spec_payload() {
    let text = serde_json::to_string(&Notification::new(method::INITIALIZED, None)).unwrap();
    assert_eq!(
        text,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
    );
}

#[test]
fn a_tools_call_with_no_arguments_still_sends_an_object() {
    let text = serde_json::to_string(&CallToolParams::new("ping", Map::new())).unwrap();
    assert_eq!(
        text, r#"{"name":"ping","arguments":{}}"#,
        "omitting it breaks some servers"
    );
}

#[test]
fn responses_round_trip_through_both_arms() {
    for payload in [
        ResponsePayload::Result(serde_json::json!({ "tools": [] })),
        ResponsePayload::Error(RpcError {
            code: error_code::METHOD_NOT_FOUND,
            message: "nope".into(),
            data: None,
        }),
    ] {
        let response = Response {
            id: Some(RequestId::Number(7)),
            payload,
        };
        let text = serde_json::to_string(&response).unwrap();
        assert_eq!(serde_json::from_str::<Response>(&text).unwrap(), response);
    }
}

/// `result` and `error` are mutually exclusive, and the only place
/// that can be violated is the parse boundary — which is why
/// `ResponsePayload` is an enum and not two `Option` fields.
#[test]
fn a_response_must_carry_exactly_one_of_result_and_error() {
    let both = r#"{"jsonrpc":"2.0","id":1,"result":{},"error":{"code":-1,"message":"x"}}"#;
    let neither = r#"{"jsonrpc":"2.0","id":1}"#;
    for raw in [both, neither] {
        assert!(
            serde_json::from_str::<Response>(raw).is_err(),
            "must reject: {raw}"
        );
    }
}

/// JSON-RPC mandates a null id when the server could not read our
/// request far enough to echo one. Uncorrelatable, but it is the
/// one error that says we sent something broken, so M2 needs to see
/// it rather than write it off as garbage on stdout.
#[test]
fn a_null_id_error_still_parses() {
    let response: Response = serde_json::from_str(
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}"#,
    )
    .expect("a null id must not make the message unreadable");
    assert!(response.id.is_none());
    assert_eq!(
        response.as_result().expect_err("error").code,
        error_code::PARSE_ERROR
    );
}

/// One stdout carries replies, notifications and the server's own
/// requests. The reader task has to tell them apart — in particular
/// a server *request* must not be mistaken for a notification, or
/// it waits forever for a reply we never send.
#[test]
fn incoming_messages_are_demultiplexed_by_shape() {
    let cases = [
        (r#"{"jsonrpc":"2.0","id":1,"result":{}}"#, "response"),
        (
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":"x"}}"#,
            "response",
        ),
        (
            r#"{"jsonrpc":"2.0","id":9,"method":"sampling/createMessage"}"#,
            "request",
        ),
        (
            r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#,
            "notification",
        ),
    ];
    for (raw, expected) in cases {
        let got = match serde_json::from_str::<Incoming>(raw).expect(raw) {
            Incoming::Response(_) => "response",
            Incoming::Request(_) => "request",
            Incoming::Notification(_) => "notification",
        };
        assert_eq!(got, expected, "misrouted: {raw}");
    }
}
