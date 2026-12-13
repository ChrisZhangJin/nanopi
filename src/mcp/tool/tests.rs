use super::*;
use serde_json::json;

fn text(s: &str) -> ContentBlock {
    ContentBlock::Text {
        text: s.to_string(),
        annotations: None,
    }
}

/// A one-pixel PNG, base64. Real bytes rather than `"AAAA"` so
/// `decoded_len` is exercised on input that actually decodes.
const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

fn image(mime: &str) -> ContentBlock {
    ContentBlock::Image {
        data: PNG_B64.to_string(),
        mime_type: mime.to_string(),
        annotations: None,
    }
}

fn result(content: Vec<ContentBlock>) -> CallToolResult {
    CallToolResult {
        content,
        structured_content: None,
        is_error: false,
    }
}

#[test]
fn text_only_passes_through_verbatim() {
    let out = to_tool_output(result(vec![text("hello world")]));
    assert_eq!(out.content, "hello world");
    assert!(!out.is_error);
    assert!(out.images.is_empty());
    assert!(out.metadata.is_none());
}

/// The join is a BLANK line: two text blocks are two documents, and
/// `\n` alone would weld the last line of one to the first of the
/// next.
#[test]
fn two_text_blocks_are_separated_by_a_blank_line() {
    let out = to_tool_output(result(vec![text("first\nstill first"), text("second")]));
    assert_eq!(out.content, "first\nstill first\n\nsecond");
}

#[test]
fn image_only_becomes_an_attachment_plus_a_marker() {
    let out = to_tool_output(result(vec![image("image/png")]));
    assert_eq!(out.images.len(), 1);
    assert_eq!(out.images[0].media_type, "image/png");
    assert_eq!(out.images[0].data_base64, PNG_B64);
    // Not the empty string: the model must be told an image came
    // back, because a text-only provider drops the attachment.
    assert!(
        out.content.starts_with("[image: image/png,"),
        "{:?}",
        out.content
    );
}

/// The ordering case. `[text, image, text]` flattened must not read
/// as one two-paragraph document — the server put something between
/// them.
#[test]
fn a_mixed_array_keeps_its_order_visible() {
    let out = to_tool_output(result(vec![
        text("before"),
        image("image/png"),
        text("after"),
    ]));
    assert_eq!(out.images.len(), 1);
    let before = out.content.find("before").unwrap();
    let marker = out.content.find("[image:").unwrap();
    let after = out.content.find("after").unwrap();
    assert!(before < marker && marker < after, "{:?}", out.content);
}

/// A media type no provider accepts is dropped from `images` rather
/// than forwarded — forwarding it 400s the request and kills the
/// turn — but it is still named in the text.
#[test]
fn an_unrenderable_image_type_degrades_to_a_note() {
    let out = to_tool_output(result(vec![image("image/svg+xml")]));
    assert!(out.images.is_empty());
    assert!(out.content.contains("image/svg+xml"), "{:?}", out.content);
    assert!(out.content.contains("omitted"), "{:?}", out.content);
    assert!(!out.is_error, "an unrenderable block is not a tool failure");
}

#[test]
fn an_oversized_image_degrades_to_a_note() {
    let out = to_tool_output(result(vec![ContentBlock::Image {
        data: "A".repeat(MAX_IMAGE_BASE64 + 1),
        mime_type: "image/png".into(),
        annotations: None,
    }]));
    assert!(out.images.is_empty());
    assert!(out.content.contains("over the"), "{:?}", out.content);
}

/// Legal MCP: a tool called for its effect. The empty string is the
/// one answer that cannot be given — it is indistinguishable from a
/// bug in this adapter.
#[test]
fn an_empty_content_array_says_so() {
    let out = to_tool_output(result(vec![]));
    assert_eq!(out.content, "(tool returned no content)");
    assert!(!out.is_error);
    assert!(out.images.is_empty());
}

#[test]
fn is_error_is_carried_through_with_the_text() {
    let out = to_tool_output(CallToolResult {
        content: vec![text("ENOENT: no such file")],
        structured_content: None,
        is_error: true,
    });
    assert!(out.is_error);
    assert_eq!(out.content, "ENOENT: no such file");
}

/// `structuredContent` goes to `metadata`, and does NOT get spliced
/// into the text when the server already sent a readable block —
/// the spec's backward-compat advice is to send both, and the model
/// should not see one result twice.
#[test]
fn structured_content_becomes_metadata_and_does_not_duplicate_text() {
    let out = to_tool_output(CallToolResult {
        content: vec![text(r#"{"temp":22}"#)],
        structured_content: Some(json!({"temp": 22})),
        is_error: false,
    });
    assert_eq!(out.metadata, Some(json!({"temp": 22})));
    assert_eq!(out.content, r#"{"temp":22}"#);
}

/// `metadata` is not forwarded to the model by `agent::context`, so
/// a structured-only result would otherwise arrive as an empty
/// string. This is the one case where it IS inlined.
#[test]
fn structured_content_alone_is_inlined_as_text() {
    let out = to_tool_output(CallToolResult {
        content: vec![],
        structured_content: Some(json!({"temp": 22})),
        is_error: false,
    });
    assert_eq!(out.metadata, Some(json!({"temp": 22})));
    assert!(out.content.contains("\"temp\""), "{:?}", out.content);
    assert_ne!(out.content, "(tool returned no content)");
}

/// A block type from a spec revision nanopi has never seen. It must
/// not vanish: the model reasoning over a result it cannot tell is
/// partial is worse than the model seeing JSON it cannot parse.
#[test]
fn an_unknown_block_is_surfaced_with_its_type_and_body() {
    let out = to_tool_output(result(vec![
        text("here you go"),
        ContentBlock::Unknown(json!({"type": "video", "url": "https://x/y.mp4"})),
    ]));
    assert!(out.content.contains("here you go"));
    assert!(
        out.content.contains("[unsupported content: video]"),
        "{:?}",
        out.content
    );
    assert!(out.content.contains("y.mp4"), "{:?}", out.content);
}

/// `kind()` falls back to "unknown" for a block with no `type` at
/// all, and so must the rendered marker.
#[test]
fn an_unknown_block_without_a_type_still_renders() {
    let out = to_tool_output(result(vec![ContentBlock::Unknown(json!({"shrug": true}))]));
    assert!(
        out.content.contains("[unsupported content: unknown]"),
        "{:?}",
        out.content
    );
}

#[test]
fn an_embedded_resource_with_text_is_inlined() {
    let out = to_tool_output(result(vec![ContentBlock::Resource {
        resource: ResourceContents {
            uri: "file:///tmp/a.rs".into(),
            name: Some("a.rs".into()),
            title: None,
            mime_type: Some("text/x-rust".into()),
            text: Some("fn main() {}".into()),
            blob: None,
        },
        annotations: None,
    }]));
    assert!(out.content.contains("fn main() {}"), "{:?}", out.content);
    assert!(
        out.content.contains("file:///tmp/a.rs"),
        "{:?}",
        out.content
    );
}

/// A blob is summarised, never inlined: base64 of arbitrary binary
/// is tokens spent on noise, and nothing says it is an image.
#[test]
fn an_embedded_resource_with_a_blob_is_summarised_not_inlined() {
    let out = to_tool_output(result(vec![ContentBlock::Resource {
        resource: ResourceContents {
            uri: "file:///tmp/a.bin".into(),
            name: None,
            title: None,
            mime_type: Some("application/octet-stream".into()),
            text: None,
            blob: Some(PNG_B64.into()),
        },
        annotations: None,
    }]));
    assert!(
        !out.content.contains(PNG_B64),
        "blob must not be inlined: {:?}",
        out.content
    );
    assert!(out.content.contains("binary"), "{:?}", out.content);
    assert!(
        out.content.contains("file:///tmp/a.bin"),
        "{:?}",
        out.content
    );
    assert!(out.images.is_empty(), "a blob is not an image attachment");
}

#[test]
fn a_resource_with_neither_text_nor_blob_still_renders() {
    let out = to_tool_output(result(vec![ContentBlock::Resource {
        resource: ResourceContents {
            uri: "file:///tmp/gone".into(),
            name: None,
            title: None,
            mime_type: None,
            text: None,
            blob: None,
        },
        annotations: None,
    }]));
    assert!(out.content.contains("empty"), "{:?}", out.content);
}

#[test]
fn a_resource_link_summarises_uri_name_and_mime() {
    let out = to_tool_output(result(vec![ContentBlock::ResourceLink {
        uri: "https://example.com/report.pdf".into(),
        name: "report.pdf".into(),
        title: Some("Q3 report".into()),
        description: Some("the quarterly numbers".into()),
        mime_type: Some("application/pdf".into()),
        annotations: None,
    }]));
    assert!(
        out.content.contains("https://example.com/report.pdf"),
        "{:?}",
        out.content
    );
    assert!(out.content.contains("report.pdf"), "{:?}", out.content);
    assert!(out.content.contains("application/pdf"), "{:?}", out.content);
    assert!(
        out.content.contains("the quarterly numbers"),
        "{:?}",
        out.content
    );
}

/// Audio has no field on `ToolOutput` and no provider adapter. The
/// note is the whole mapping — dropping it would make a
/// transcription tool look like it returned nothing.
#[test]
fn audio_degrades_to_a_note_rather_than_vanishing() {
    let out = to_tool_output(result(vec![ContentBlock::Audio {
        data: PNG_B64.into(),
        mime_type: "audio/wav".into(),
        annotations: None,
    }]));
    assert!(out.content.contains("audio/wav"), "{:?}", out.content);
    assert!(out.content.contains("omitted"), "{:?}", out.content);
    assert!(!out.is_error);
}

#[test]
fn oversized_text_is_capped_by_bytes_and_marked() {
    let out = to_tool_output(result(vec![text(&"x".repeat(MAX_BYTES + 5_000))]));
    assert!(
        out.content.ends_with("[output truncated]"),
        "missing marker"
    );
    assert!(
        out.content.len() < MAX_BYTES + 100,
        "len {}",
        out.content.len()
    );
}

#[test]
fn oversized_text_is_capped_by_lines_and_marked() {
    let body = (0..MAX_LINES + 500)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let out = to_tool_output(result(vec![text(&body)]));
    assert!(out.content.ends_with("[output truncated]"));
    assert!(out.content.contains(&format!("\n{}", MAX_LINES - 1)));
    assert!(
        !out.content.contains(&format!("\n{}\n", MAX_LINES)),
        "cap did not fire"
    );
}

/// `String::truncate` panics when the index splits a character, so
/// a multibyte result over the byte cap would take down the agent
/// rather than being shortened. Same bug class as `bash.rs`'s.
#[test]
fn a_multibyte_result_over_the_cap_does_not_panic() {
    let out = to_tool_output(result(vec![text(&"日".repeat(MAX_BYTES))]));
    assert!(out.content.ends_with("[output truncated]"));
}

/// Output that fits is returned byte for byte — including the
/// trailing newline `lines()` would have eaten.
#[test]
fn output_under_the_cap_is_untouched() {
    let out = to_tool_output(result(vec![text("a\nb\n")]));
    assert_eq!(out.content, "a\nb\n");
}

/// The whole `CallToolResult` from the spec's own `tools/call`
/// example, parsed rather than hand-built, so the mapping is tested
/// against the wire shape and not against our constructors.
#[test]
fn maps_the_spec_example_payload() {
    let parsed: CallToolResult = serde_json::from_value(json!({
        "content": [{
            "type": "text",
            "text": "Current weather in New York:\nTemperature: 72°F\nConditions: Partly cloudy"
        }],
        "isError": false
    }))
    .expect("spec payload must parse");
    let out = to_tool_output(parsed);
    assert!(out.content.starts_with("Current weather in New York:"));
    assert!(!out.is_error);
}

// ------------------------------------------------------- naming

fn valid_provider_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

#[test]
fn sanitising_replaces_every_character_a_provider_would_reject() {
    assert_eq!(
        registered_tool_name("my server", "do.thing/now"),
        "mcp__my_server__do_thing_now"
    );
    // One underscore per *character*, not per byte: a CJK name must
    // not balloon past the limit on its encoded length.
    assert_eq!(registered_tool_name("服务", "查询"), "mcp________");
    assert!(valid_provider_name(&registered_tool_name("服务", "查询")));
    assert_eq!(
        registered_tool_name("gh", "search-code_v2"),
        "mcp__gh__search-code_v2"
    );
}

/// The OpenAI provider lowercases tool names at the SSE source, so
/// a mixed-case registered name could never be dispatched.
#[test]
fn registered_names_are_lowercase_so_the_provider_rewrite_is_the_identity() {
    let name = registered_tool_name("GitHub", "SearchCode");
    assert_eq!(name, "mcp__github__searchcode");
    assert_eq!(crate::tool::normalize_tool_name(&name), name);
}

#[test]
fn a_name_exactly_at_the_limit_is_left_alone() {
    let tool = "t".repeat(MAX_TOOL_NAME_LEN - "mcp__s__".len());
    let name = registered_tool_name("s", &tool);
    assert_eq!(name.len(), MAX_TOOL_NAME_LEN);
    assert_eq!(
        name,
        format!("mcp__s__{tool}"),
        "no hash when it already fits"
    );
}

#[test]
fn an_over_long_name_is_cut_to_exactly_the_provider_limit() {
    for (s, t) in [
        ("s".to_string(), "t".repeat(200)),
        ("s".repeat(200), "t".to_string()),
        ("server".repeat(10), "tool".repeat(30)),
        ("x".to_string(), "日本語".repeat(40)),
    ] {
        let name = registered_tool_name(&s, &t);
        assert_eq!(name.len(), MAX_TOOL_NAME_LEN, "{name}");
        assert!(valid_provider_name(&name), "{name}");
        assert!(name.starts_with("mcp__"), "{name}");
    }
}

/// Neither half may be starved: a long server name still leaves
/// room to tell its tools apart, and vice versa.
#[test]
fn a_long_part_cannot_crowd_the_other_out() {
    let long_server = registered_tool_name(&"s".repeat(100), "search");
    assert!(long_server.contains("__search_"), "{long_server}");
    let long_tool = registered_tool_name("github", &"t".repeat(100));
    assert!(long_tool.starts_with("mcp__github__t"), "{long_tool}");
}

#[test]
fn shortening_is_deterministic_and_separates_shared_prefixes() {
    let a = registered_tool_name("srv", &format!("{}a", "x".repeat(80)));
    let b = registered_tool_name("srv", &format!("{}b", "x".repeat(80)));
    assert_eq!(
        a,
        registered_tool_name("srv", &format!("{}a", "x".repeat(80)))
    );
    // Same 48-char prefix, differ only past the cut: the hash is the
    // only thing keeping them apart.
    assert_ne!(a, b);
}

/// Sanitising merges `a.b` and `a_b`; once the name is long enough
/// to be shortened, the hash over the *original* strings still
/// tells them apart, so the long form is collision-free where the
/// short form is not.
#[test]
fn names_that_sanitise_alike_stay_distinct_once_shortened() {
    let pad = "p".repeat(80);
    assert_eq!(
        registered_tool_name("s", "a.b"),
        registered_tool_name("s", "a_b"),
        "short names merge, which is why the manager must report the second"
    );
    assert_ne!(
        registered_tool_name("s", &format!("a.b{pad}")),
        registered_tool_name("s", &format!("a_b{pad}"))
    );
}

#[test]
fn a_name_is_never_reshaped_by_the_registrys_canonicalisation() {
    // `search_tool` is a real server tool name; M0's guarantee must
    // hold for the names this module actually produces.
    let name = registered_tool_name("github", "search_tool");
    let mut r = crate::tool::ToolRegistry::new();
    r.register_external(Arc::new(DeadTool(name.clone())))
        .unwrap();
    assert_eq!(r.canonical_name(&name).as_deref(), Some(name.as_str()));
}

/// Minimal `Tool` for registry-facing assertions.
struct DeadTool(String);
#[async_trait]
impl Tool for DeadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.0.clone(),
            description: String::new(),
            parameters: json!({}),
        }
    }
    async fn execute(&self, _: Value, _: &ToolContext) -> Result<ToolOutput, ToolError> {
        unreachable!()
    }
}

// ------------------------------------------------------ schema

#[test]
fn a_non_object_input_schema_cannot_reach_a_provider() {
    assert_eq!(parameters_schema(json!(true)), json!({"type": "object"}));
    assert_eq!(
        parameters_schema(json!({"type": "string"})),
        json!({"type": "object"})
    );
    assert_eq!(
        parameters_schema(json!({"type": ["object", "null"]})),
        json!({"type": "object"})
    );
    assert_eq!(
        parameters_schema(json!({"properties": {"q": {"type": "string"}}})),
        json!({"type": "object", "properties": {"q": {"type": "string"}}})
    );
    let ok = json!({"type": "object", "properties": {}});
    assert_eq!(parameters_schema(ok.clone()), ok);
}

#[test]
fn first_line_is_one_capped_line_with_no_control_characters() {
    assert_eq!(first_line("boom\nsecond", 100), "boom");
    assert_eq!(first_line("\x1b[31mred\x1b[0m", 100), "[31mred [0m");
    assert_eq!(
        first_line(&"x".repeat(50), 10),
        format!("{}…", "x".repeat(10))
    );
    assert_eq!(first_line("", 10), "");
}

// ---------------------------------------------- against a server

#[cfg(unix)]
mod live {
    use super::*;
    use crate::mcp::config::ServerConfig;
    use crate::mcp::protocol::ToolAnnotations;
    use std::collections::BTreeMap;

    /// Answers the handshake, then `tools/call` by the tool's name:
    /// `echo` reports the name it was called with, `bad` is a tool
    /// that ran and failed (`isError`), `refuse` is a protocol
    /// error, `die` kills the server mid-call.
    const SERVER: &str = r#"
            while IFS= read -r line; do
                id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}}\n' "$id" ;;
                    *'"method":"tools/call"'*)
                        name=$(printf '%s' "$line" | sed -n 's/.*"name":"\([^"]*\)".*/\1/p')
                        case "$name" in
                            bad) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"ENOENT"}],"isError":true}}\n' "$id" ;;
                            refuse) printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"Unknown tool"}}\n' "$id" ;;
                            die) echo "kaboom: out of memory" >&2; exit 3 ;;
                            *) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"called %s"}]}}\n' "$id" "$name" ;;
                        esac ;;
                esac
            done
        "#;

    async fn client(script: &str) -> Arc<McpClient> {
        let c = McpClient::connect(&ServerConfig::stdio(
            "fake",
            "sh",
            vec!["-c".to_string(), script.to_string()],
            BTreeMap::new(),
        ))
        .await;
        Arc::new(c)
    }

    fn def(name: &str) -> McpToolDef {
        McpToolDef {
            name: name.to_string(),
            title: None,
            description: None,
            input_schema: json!({"type": "object"}),
            output_schema: None,
            annotations: None,
        }
    }

    fn ctx() -> ToolContext {
        ToolContext {
            cwd: std::env::temp_dir(),
        }
    }

    /// The server only knows `a.b`; the model only knows
    /// `mcp__fake__a_b`. The adapter is the translation between
    /// them, and sending the wrong one is an "unknown tool" for
    /// exactly the tools whose names had to change.
    #[tokio::test]
    async fn the_call_carries_the_servers_name_not_the_registered_one() {
        let tool = McpTool::new(client(SERVER).await, "sh", def("a.b"));
        assert_eq!(tool.spec().name, "mcp__fake__a_b");
        assert_eq!(tool.remote_name(), "a.b");
        let out = tool.execute(json!({}), &ctx()).await.unwrap();
        assert!(!out.is_error, "{out:?}");
        assert_eq!(out.content, "called a.b");
    }

    /// Same, for a name that had to be shortened.
    #[tokio::test]
    async fn a_shortened_tool_still_calls_the_full_remote_name() {
        let long = format!("t{}", "x".repeat(100));
        let tool = McpTool::new(client(SERVER).await, "sh", def(&long));
        assert_eq!(tool.spec().name.len(), MAX_TOOL_NAME_LEN);
        let out = tool.execute(Value::Null, &ctx()).await.unwrap();
        assert_eq!(out.content, format!("called {long}"));
    }

    #[tokio::test]
    async fn a_tool_that_ran_and_failed_is_passed_through_as_its_own_answer() {
        let tool = McpTool::new(client(SERVER).await, "sh", def("bad"));
        let out = tool.execute(json!({}), &ctx()).await.unwrap();
        assert!(out.is_error);
        assert_eq!(out.content, "ENOENT");
        // The server's own result: no adapter tag, which is what
        // keeps it distinct from the protocol failure below.
        assert!(out.metadata.is_none(), "{:?}", out.metadata);
    }

    #[tokio::test]
    async fn a_protocol_error_is_an_in_band_failure_distinct_from_is_error() {
        let tool = McpTool::new(client(SERVER).await, "sh", def("refuse"));
        let out = tool.execute(json!({}), &ctx()).await.unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("rejected"), "{}", out.content);
        assert!(out.content.contains("Unknown tool"), "{}", out.content);
        assert!(
            out.content.contains("fake"),
            "must name the server: {}",
            out.content
        );
        let meta = out.metadata.expect("tagged");
        assert_eq!(meta["mcp_error"], "rpc");
        assert_eq!(meta["code"], -32602);
    }

    /// A server dying mid-call costs one tool result, not the turn,
    /// and the next call says the server is down rather than hanging.
    #[tokio::test]
    async fn a_server_that_dies_mid_call_is_an_in_band_failure_naming_it() {
        let client = client(SERVER).await;
        let die = McpTool::new(client.clone(), "sh", def("die"));
        let out = die.execute(json!({}), &ctx()).await.unwrap();
        assert!(out.is_error, "{out:?}");
        assert!(out.content.contains("fake"), "{}", out.content);
        assert_eq!(out.metadata.unwrap()["mcp_error"], "transport");

        let echo = McpTool::new(client, "sh", def("echo"));
        let out = echo.execute(json!({}), &ctx()).await.unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("not ready"), "{}", out.content);
        assert!(out.content.contains("\"fake\""), "{}", out.content);
        assert_eq!(out.metadata.unwrap()["mcp_error"], "not_ready");
        // The headline only: the stderr tail is for `/mcp`, not for
        // the model's context.
        assert!(!out.content.contains('\n'), "{}", out.content);
    }

    #[tokio::test]
    async fn a_client_that_never_started_fails_the_call_instead_of_panicking() {
        let c = Arc::new(
            McpClient::connect(&ServerConfig::stdio(
                "ghost",
                "/definitely/not/a/real/binary",
                Vec::new(),
                BTreeMap::new(),
            ))
            .await,
        );
        let tool = McpTool::new(c, "ghost", def("anything"));
        let out = tool.execute(json!({}), &ctx()).await.unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("ghost"), "{}", out.content);
    }

    #[tokio::test]
    async fn non_object_arguments_are_refused_without_calling_the_server() {
        let tool = McpTool::new(client(SERVER).await, "sh", def("echo"));
        let out = tool.execute(json!([1, 2]), &ctx()).await.unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("an array"), "{}", out.content);
    }

    /// Opaque by default, like `bash`; the server's own read-only
    /// declaration is the only thing that buys parallelism.
    #[tokio::test]
    async fn execution_mode_is_sequential_unless_declared_read_only() {
        let c = client(SERVER).await;
        let opaque = McpTool::new(c.clone(), "sh", def("w"));
        assert_eq!(opaque.execution_mode(), ExecutionMode::Sequential);

        let mut ro = def("r");
        ro.annotations = Some(ToolAnnotations {
            read_only_hint: Some(true),
            ..Default::default()
        });
        assert_eq!(
            McpTool::new(c.clone(), "sh", ro).execution_mode(),
            ExecutionMode::Parallel
        );

        let mut not_ro = def("n");
        not_ro.annotations = Some(ToolAnnotations {
            read_only_hint: Some(false),
            ..Default::default()
        });
        assert_eq!(
            McpTool::new(c, "sh", not_ro).execution_mode(),
            ExecutionMode::Sequential
        );
    }

    #[tokio::test]
    async fn source_names_the_server_and_endpoint() {
        let tool = McpTool::new(client(SERVER).await, "npx -y thing", def("t"));
        assert_eq!(
            tool.source(),
            ToolSource::Mcp {
                server: "fake".into(),
                endpoint: "npx -y thing".into()
            }
        );
    }
}
