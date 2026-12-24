use super::*;
use serde_json::json;

fn entry(name: &str, description: &str, source: ToolSource) -> Entry {
    let spec = ToolSpec {
        name: name.into(),
        description: description.into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File to read."},
                "limit": {"type": "integer"}
            },
            "required": ["path"]
        }),
    };
    (spec, source)
}

fn sample() -> Vec<Entry> {
    vec![
        entry(
            "brand_new",
            "Does something new. More.",
            ToolSource::Builtin,
        ),
        entry(
            "greet",
            "问候用户，并且返回一段很长很长很长很长很长的说明文字。第二句。",
            ToolSource::Plugin {
                name: "hello".into(),
                path: "/plugins/hello.wasm".into(),
            },
        ),
        entry(
            "read",
            "Read a file, e.g. a log. Long second sentence.",
            ToolSource::Builtin,
        ),
    ]
}

fn text(lines: &[Line<'_>]) -> Vec<String> {
    lines
        .iter()
        .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
        .collect()
}

#[test]
fn inventory_groups_one_line_per_tool_and_keeps_origin() {
    let out = text(&inventory_lines(&sample(), 100));
    let at = |needle: &str| {
        out.iter()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} missing in {out:#?}"))
    };
    assert!(at("files") < at("Read a file, e.g. a log"));
    assert!(at("other") < at("brand_new"));
    assert!(at("brand_new") < at("plugin and MCP tools"));
    assert_eq!(at("[plugin:hello]") + 1, at("/plugins/hello.wasm"));
    let joined = out.join("\n");
    assert!(!joined.contains("Long second sentence"));
    assert!(!joined.contains("第二句"));
    assert!(!joined.contains("[builtin]"));
    assert!(!joined.contains("No plugin tools"));
}

#[test]
fn inventory_fits_narrow_terminals_by_display_width() {
    for width in [20, 33, 34, 40] {
        let out = text(&inventory_lines(&sample(), width));
        for line in &out {
            assert!(display_width(line) < width, "{width}: {line:?}");
        }
        assert!(
            out.iter().any(|l| l.contains("greet") && l.ends_with('…')),
            "{width}: {out:#?}"
        );
    }
}

#[test]
fn detail_shows_description_source_and_parameters_wrapped() {
    let out = text(&detail_lines(&sample(), "read", 30));
    assert!(out.iter().all(|l| display_width(l) < 30), "{out:#?}");
    let joined = out.iter().map(|l| l.trim()).collect::<Vec<_>>().join(" ");
    for needle in [
        "read [builtin]",
        "Long second sentence.",
        "path (string, required)",
        "limit (integer, optional)",
        "File to read.",
    ] {
        assert!(joined.contains(needle), "{needle:?} missing in {joined}");
    }
    let plugin = text(&detail_lines(&sample(), "greet", 80)).join("\n");
    assert!(plugin.contains("origin: /plugins/hello.wasm"));
}

#[test]
fn unknown_name_errors_with_a_close_match() {
    let out = text(&detail_lines(&sample(), "raed", 80)).join("\n");
    assert!(out.contains("Unknown tool: raed"), "{out}");
    assert!(out.contains("Did you mean /tools read?"), "{out}");
    let out = text(&detail_lines(&sample(), "zzzzzz", 80)).join("\n");
    assert!(!out.contains("Did you mean"));
}

#[test]
fn completes_tool_names_only_as_the_single_argument() {
    let (prefix, items) = name_candidates("/tools r", &sample()).unwrap();
    assert_eq!(prefix, "/tools ");
    let names: Vec<_> = items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(names, ["read"]);
    assert!(name_candidates("/tools", &sample()).is_none());
    assert!(name_candidates("/tools read x", &sample()).is_none());
}

#[test]
fn agent_control_tools_are_listed_under_agents() {
    let entries: Vec<Entry> = ["pause_agent", "resume_agent", "agent_transfer"]
        .iter()
        .map(|n| entry(n, "Control an agent.", ToolSource::Builtin))
        .collect();
    let out = text(&inventory_lines(&entries, 100));
    let at = |needle: &str| out.iter().position(|l| l.contains(needle));
    assert!(at("other").is_none(), "{out:#?}");
    for name in ["pause_agent", "resume_agent", "agent_transfer"] {
        assert!(at("agents") < at(name), "{out:#?}");
    }
}
