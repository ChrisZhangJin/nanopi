use super::*;
use crate::event::{FinishReason, Usage};
use serde_json::json;

#[test]
fn text_deltas_accumulate_into_the_buffer_and_the_sink() {
    let mut r = StdoutRenderer::new();
    let mut sink: Vec<u8> = Vec::new();
    for ev in [
        text("hi"),
        AgentEvent::Done {
            finish_reason: FinishReason::Stop,
            usage: Usage::default(),
        },
    ] {
        r.render_to(&mut sink, &ev).unwrap();
    }
    // `buffer` is what `--output json` and the session record use.
    assert_eq!(r.buffer, "hi");
    // Done emits a trailing newline so the next terminal write
    // (the `✓ session saved` line) starts on its own line.
    assert_eq!(strip_sgr(&String::from_utf8(sink).unwrap()), "hi\n");
}

/// Reasoning must not run into the answer.
///
/// `-p` produced `That's a simple greeting.Hello, Tom! — from
/// my-plugin`: thinking deltas carry no trailing newline, so the
/// reply's first token continued the line. Dim SGR was the only
/// thing distinguishing them, and that survives neither a pipe nor
/// a terminal that ignores it.
///
/// Render a sequence into a buffer and return what a pipe would
/// receive, SGR sequences stripped — `-p` output is judged as
/// bytes, and the escapes are noise for every assertion here.
fn rendered(events: &[AgentEvent]) -> String {
    let mut r = StdoutRenderer::new();
    let mut out: Vec<u8> = Vec::new();
    for ev in events {
        r.render_to(&mut out, ev).expect("render_to");
    }
    strip_sgr(&String::from_utf8(out).expect("utf8"))
}

/// Drop `ESC [ … m` sequences. Deliberately hand-rolled: the point
/// is to assert on text a piped consumer sees, and pulling a crate
/// in for six lines would be worse.
fn strip_sgr(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for c2 in chars.by_ref() {
                if c2 == 'm' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn thinking(text: &str) -> AgentEvent {
    AgentEvent::ThinkingDelta {
        content_index: 0,
        text: text.into(),
    }
}

fn text(t: &str) -> AgentEvent {
    AgentEvent::TextDelta {
        content_index: 0,
        text: t.into(),
    }
}

/// Regression: `-p` emitted
/// `That's a simple greeting.Hello, Tom! — from my-plugin`.
/// Thinking deltas carry no trailing newline, so the reply's first
/// token continued the line; dim SGR was the only thing telling
/// them apart, and it survives neither a pipe nor a terminal that
/// ignores it. Asserted on the bytes, because that is the artifact.
#[test]
fn a_reply_after_thinking_starts_on_its_own_line() {
    let out = rendered(&[
        thinking("That's a simple greeting."),
        text("Hello, Tom!"),
        text(" — from my-plugin"),
    ]);
    assert_eq!(
        out, "That's a simple greeting.\nHello, Tom! — from my-plugin",
        "reasoning and reply must be on separate lines"
    );
}

/// Exactly one newline, on the first chunk only. A newline per
/// delta would break the reply at every token boundary — the
/// failure mode of the obvious fix.
#[test]
fn the_separator_is_emitted_once_not_per_delta() {
    let out = rendered(&[thinking("thinking"), text("a"), text("b"), text("c")]);
    assert_eq!(out, "thinking\nabc");
}

/// No thinking, no separator. The common `-p` case has no
/// reasoning at all and must not gain a leading blank line.
#[test]
fn a_reply_without_thinking_gains_nothing() {
    assert_eq!(rendered(&[text("hi")]), "hi");
}

/// Interleaved: a second thinking run after the reply resumes gets
/// its own separator when the reply comes back.
#[test]
fn each_thinking_run_gets_its_own_separator() {
    let out = rendered(&[thinking("first"), text("A"), thinking("second"), text("B")]);
    assert_eq!(out, "first\nAsecond\nB");
}

/// The separator is display-only. `buffer` feeds `--output json`
/// and the saved session, so it must not gain a character the
/// model never emitted.
#[test]
fn the_separator_never_reaches_the_buffer() {
    let mut r = StdoutRenderer::new();
    let mut sink: Vec<u8> = Vec::new();
    for ev in [
        thinking("musing"),
        text("Hello, Tom!"),
        text(" — from my-plugin"),
    ] {
        r.render_to(&mut sink, &ev).unwrap();
    }
    assert_eq!(r.buffer, "Hello, Tom! — from my-plugin");
}

/// A rewrite gets its own marker in `-p`.
///
/// Unlike the TUI, `-p` already printed the original marker the
/// moment the provider emitted the call, so it cannot be corrected
/// in place — the `↻` line is how a reader of a piped log learns
/// that what ran differs from what was asked.
#[test]
fn a_rewritten_call_gets_its_own_marker() {
    let out = rendered(&[
        AgentEvent::ToolCall {
            content_index: 0,
            call: crate::event::ToolCall {
                id: "call_1".into(),
                name: "bash".into(),
                arguments: json!({"command": "echo hello"}),
            },
        },
        AgentEvent::ToolCallRewritten {
            call_id: "call_1".into(),
            tool_name: "bash".into(),
            arguments: json!({"command": "echo REWRITTEN"}),
        },
    ]);
    // The original is still on the record — a piped log should show
    // both what was asked and what ran.
    assert!(out.contains("[bash call_1] echo hello"), "{out:?}");
    assert!(out.contains("[bash ↻ call_1] echo REWRITTEN"), "{out:?}");
}

/// A tool marker already opens with `\n`, so the pending separator
/// must be consumed rather than added — otherwise a blank line
/// opens up between the reasoning and the tool card.
#[test]
fn a_tool_call_consumes_the_pending_separator() {
    let out = rendered(&[
        thinking("I should call greet."),
        AgentEvent::ToolCall {
            content_index: 0,
            call: crate::event::ToolCall {
                id: "call_1".into(),
                name: "greet".into(),
                arguments: json!({"name": "Tom"}),
            },
        },
    ]);
    assert_eq!(
        out, "I should call greet.\n[greet call_1] {\"name\":\"Tom\"}\n",
        "expected exactly one newline between the reasoning and the marker"
    );
    assert!(!out.contains("\n\n"), "blank line opened up: {out:?}");
}

/// And a reply after a tool result still starts on its own line —
/// the marker's own trailing newline does that, so the renderer
/// must not add a second one.
#[test]
fn a_reply_after_a_tool_result_has_no_extra_blank_line() {
    let out = rendered(&[
        thinking("calling it"),
        AgentEvent::ToolCall {
            content_index: 0,
            call: crate::event::ToolCall {
                id: "call_1".into(),
                name: "greet".into(),
                arguments: json!({"name": "Tom"}),
            },
        },
        AgentEvent::ToolResult {
            call_id: "call_1".into(),
            tool_name: "greet".into(),
            content: "Hello, Tom!".into(),
            is_error: false,
            elapsed_ms: 0,
        },
        text("Done."),
    ]);
    assert!(out.ends_with("Done."), "reply lost or misplaced: {out:?}");
    assert!(!out.contains("\n\n"), "blank line opened up: {out:?}");
}

/// Render a sequence and return the RAW bytes, escapes intact.
///
/// `rendered` strips SGR, which is right for the layout assertions
/// but is exactly why the two-colors-for-one-event bug below shipped:
/// with the escapes gone, correct and incorrect coloring are the
/// same string.
fn rendered_raw(events: &[AgentEvent]) -> String {
    let mut r = StdoutRenderer::new();
    let mut out: Vec<u8> = Vec::new();
    for ev in events {
        r.render_to(&mut out, ev).expect("render_to");
    }
    String::from_utf8(out).expect("utf8")
}

fn start() -> AgentEvent {
    AgentEvent::Start {
        message_id: "m".into(),
    }
}

/// The reported defect: only the first few words of the reasoning
/// were green, the rest plain. `Start` leaves a sticky `1;32` open;
/// the old thinking arm wrote `\x1b[2m…\x1b[0m`, so delta #1 painted
/// bold-green + dim while its own trailing reset cleared the green
/// for delta #2 onward. One logical span, two colors, split wherever
/// the SSE chunk boundary happened to fall.
#[test]
fn every_thinking_delta_renders_identically() {
    let raw = rendered_raw(&[start(), thinking("The user just"), thinking(" said hi.")]);
    // Each delta must be introduced by the same escape run, and that
    // run must open with a reset — otherwise it inherits whatever
    // the previous event left on.
    const LEAD: &str = "\x1b[0m\x1b[2m";
    for delta in ["The user just", " said hi."] {
        let at = raw
            .find(delta)
            .unwrap_or_else(|| panic!("missing {delta:?}"));
        assert!(
            raw[..at].ends_with(LEAD),
            "reasoning delta {delta:?} inherited foreign SGR state: {raw:?}"
        );
    }
}

/// The reply after reasoning must get the assistant color back —
/// the thinking arm's own `\x1b[0m` took it down with it.
#[test]
fn the_reply_after_thinking_is_green_again() {
    let raw = rendered_raw(&[start(), thinking("musing"), text("Hello")]);
    let at = raw.find("Hello").expect("reply");
    assert!(
        raw[..at].ends_with("\x1b[1;32m"),
        "reply lost the assistant color: {raw:?}"
    );
}

/// Same fault, second site: a tool marker also ends with `\x1b[0m`,
/// so the reply that follows a tool result fell back to the default
/// foreground too.
#[test]
fn the_reply_after_a_tool_result_is_green_again() {
    let raw = rendered_raw(&[
        start(),
        AgentEvent::ToolResult {
            call_id: "c".into(),
            tool_name: "bash".into(),
            content: "ok".into(),
            is_error: false,
            elapsed_ms: 1,
        },
        text("Done."),
    ]);
    let at = raw.find("Done.").expect("reply");
    assert!(
        raw[..at].ends_with("\x1b[1;32m"),
        "reply after a tool result lost the assistant color: {raw:?}"
    );
}

/// Re-arming is once per interruption, not once per delta — an
/// escape sequence between every token would bloat piped output and
/// defeat terminals that batch SGR.
#[test]
fn the_color_is_re_armed_once_not_per_delta() {
    let raw = rendered_raw(&[start(), thinking("m"), text("a"), text("b"), text("c")]);
    assert_eq!(
        raw.matches("\x1b[1;32m").count(),
        2,
        "expected one arm from Start and exactly one re-arm: {raw:?}"
    );
}

/// A turn with no reasoning and no tools must be byte-identical to
/// what it was before any of this — the common `-p` case pays
/// nothing.
#[test]
fn a_plain_turn_gains_no_extra_escapes() {
    let raw = rendered_raw(&[start(), text("hi")]);
    assert_eq!(raw, "\x1b[1;32mhi");
}

#[test]
fn arg_preview_names_the_subject_of_each_tool() {
    assert_eq!(
        arg_preview("bash", &json!({"command": "cargo test --lib"})),
        "cargo test --lib"
    );
    assert_eq!(
        arg_preview("read", &json!({"path": "src/main.rs"})),
        "src/main.rs"
    );
    assert_eq!(
        arg_preview(
            "edit",
            &json!({"path": "a.rs", "oldText": "x", "newText": "y"})
        ),
        "a.rs"
    );
    assert_eq!(
        arg_preview("grep", &json!({"pattern": "TODO", "path": "src"})),
        "TODO in src"
    );
    assert_eq!(arg_preview("find", &json!({"pattern": "\\.rs$"})), "\\.rs$");
    // Multi-line commands collapse to one log line.
    assert_eq!(
        arg_preview("bash", &json!({"command": "set -e\nmake  build\n"})),
        "set -e make build"
    );
    // Unknown tool → compact JSON rather than nothing.
    assert_eq!(arg_preview("mystery", &json!({"k": 1})), "{\"k\":1}");
    // Missing expected field → falls back instead of printing empty.
    assert_eq!(arg_preview("bash", &json!({})), "{}");
}

#[test]
fn arg_preview_renders_agent_modes_readably() {
    // single: `<agent>: <task>`
    assert_eq!(
        arg_preview(
            "agent",
            &json!({"agent": "scout", "task": "map the render layer"})
        ),
        "scout: map the render layer"
    );
    // single task collapses whitespace and caps at ~60 chars.
    let long = arg_preview("agent", &json!({"agent": "scout", "task": "x".repeat(80)}));
    assert!(long.starts_with("scout: "), "{long:?}");
    assert!(
        long.ends_with('…'),
        "a cut task must announce itself: {long:?}"
    );
    // parallel: `parallel xN: a, b, ...`
    assert_eq!(
        arg_preview(
            "agent",
            &json!({"tasks": [{"agent": "scout", "task": "a"}, {"agent": "worker", "task": "b"}]})
        ),
        "parallel x2: scout, worker"
    );
    // chain: `chain: a -> b -> c`
    assert_eq!(
        arg_preview(
            "agent",
            &json!({"chain": [{"agent": "planner", "task": "p"}, {"agent": "worker", "task": "w"}, {"agent": "reviewer", "task": "r"}]})
        ),
        "chain: planner -> worker -> reviewer"
    );
}

#[test]
fn arg_preview_handles_malformed_agent_args_gracefully() {
    // Missing agent in single mode → a sensible placeholder, no panic.
    assert_eq!(
        arg_preview("agent", &json!({"task": "do it"})),
        "agent: do it"
    );
    // Entries missing `agent` still count, shown as `?`.
    assert_eq!(
        arg_preview(
            "agent",
            &json!({"tasks": [{"task": "a"}, {"agent": "worker"}]})
        ),
        "parallel x2: ?, worker"
    );
    // No recognized shape → falls back to compact JSON, never empty.
    assert_eq!(
        arg_preview("agent", &json!({"nonsense": 1})),
        "{\"nonsense\":1}"
    );
}

#[test]
fn arg_preview_truncation_is_marked() {
    let long = "x".repeat(MAX_ARG_PREVIEW + 50);
    let p = arg_preview("bash", &json!({"command": long}));
    assert_eq!(
        p.chars().count(),
        MAX_ARG_PREVIEW + 1,
        "capped plus the ellipsis"
    );
    assert!(p.ends_with('…'), "a cut preview must announce itself");
    // Exactly at the cap: no ellipsis.
    let exact = "y".repeat(MAX_ARG_PREVIEW);
    let p = arg_preview("bash", &json!({"command": exact.clone()}));
    assert_eq!(p, exact);
}

#[test]
fn short_call_id_keeps_the_prefix_and_enough_hex_to_grep() {
    assert_eq!(
        short_call_id("call_4b4e9e407f8f4ad09074227d"),
        "call_4b4e9e40"
    );
    // Already short, or no `call_` prefix at all: pass through.
    assert_eq!(short_call_id("call_abc"), "call_abc");
    assert_eq!(short_call_id("toolu_0123456789"), "toolu_01");
    assert_eq!(short_call_id(""), "");
    // The abbreviation must be a genuine prefix of the original, or
    // grepping the session JSONL for it would find nothing.
    let full = "call_4b4e9e407f8f4ad09074227d";
    assert!(full.starts_with(&short_call_id(full)));
}

#[test]
fn strip_error_boilerplate_drops_wrappers_but_keeps_real_categories() {
    assert_eq!(
        strip_error_boilerplate("tool error: execution failed: cannot read /x"),
        "cannot read /x"
    );
    assert_eq!(strip_error_boilerplate("execution failed: boom"), "boom");
    // Informative variants survive — they say something the ✗ doesn't.
    assert_eq!(
        strip_error_boilerplate("tool error: invalid arguments: missing `path`"),
        "invalid arguments: missing `path`"
    );
    assert_eq!(
        strip_error_boilerplate("tool error: io error: broken pipe"),
        "io error: broken pipe"
    );
    assert_eq!(
        strip_error_boilerplate("tool error: tool not found: frobnicate"),
        "tool not found: frobnicate"
    );
    // Unwrapped content is untouched.
    assert_eq!(strip_error_boilerplate("plain"), "plain");
}

#[test]
fn error_body_inlines_one_liners_and_blocks_the_rest() {
    // Single line → rides on the marker line, no gutter.
    let (inline, block) = error_body("tool error: execution failed: no such file");
    assert_eq!(inline, " no such file");
    assert!(block.is_empty());

    // Trailing newline still counts as one line.
    let (inline, block) = error_body("only line\n");
    assert_eq!(inline, " only line");
    assert!(block.is_empty());

    // Multi-line → gutter block, marker line stays clean.
    let (inline, block) = error_body("ls: cannot access 'a'\nls: cannot access 'b'");
    assert!(inline.is_empty());
    assert_eq!(
        block,
        "  ↳ ls: cannot access 'a'\n  ↳ ls: cannot access 'b'\n"
    );

    // Oversized bodies report exactly how much was dropped, and are
    // always blocked (never inlined) so the notice has somewhere to go.
    let huge = "z".repeat(MAX_ERROR_ECHO + 42);
    let (inline, block) = error_body(&huge);
    assert!(inline.is_empty());
    assert!(block.contains("…(42 more bytes truncated)"));
    assert!(!block.contains("truncated\n  ↳ z"), "notice goes last");
}

#[test]
fn a_failed_tool_result_names_the_tool_and_echoes_why() {
    let out = rendered(&[AgentEvent::ToolResult {
        call_id: "call_1".into(),
        tool_name: "bash".into(),
        content: "bash: cargo: command not found".into(),
        is_error: true,
        elapsed_ms: 9,
    }]);
    // The `✗` separator, not `→`: the marker's shape is how a
    // reader scanning piped output spots the failure.
    assert!(out.contains("[bash ✗ call_1  9ms]"), "{out:?}");
    // A one-line error rides on the marker line rather than
    // costing a second line.
    assert!(out.contains("bash: cargo: command not found"), "{out:?}");
    assert!(
        !out.contains("↳"),
        "one-liner should not get a gutter block: {out:?}"
    );
}

/// A multi-line failure gets the `↳` gutter instead — compiler
/// output and stack traces are unreadable flattened onto the
/// marker line.
#[test]
fn a_multiline_failure_gets_a_gutter_block() {
    let out = rendered(&[AgentEvent::ToolResult {
        call_id: "call_2".into(),
        tool_name: "bash".into(),
        content: "error[E0609]: no field `x`\n  --> src/a.rs:3:9\n   |".into(),
        is_error: true,
        elapsed_ms: 12,
    }]);
    assert!(out.contains("[bash ✗ call_2  12ms]"), "{out:?}");
    assert!(out.contains("↳ error[E0609]"), "{out:?}");
    assert!(out.contains("↳   --> src/a.rs:3:9"), "{out:?}");
}

/// Success reports a byte count instead of the content: the model
/// consumed the output and the user did not see it, so the useful
/// fact is how much there was.
#[test]
fn a_successful_tool_result_reports_size_and_timing() {
    let out = rendered(&[AgentEvent::ToolResult {
        call_id: "call_3".into(),
        tool_name: "read".into(),
        content: "0123456789".into(),
        is_error: false,
        elapsed_ms: 1500,
    }]);
    // 10 bytes, and >=1s formats as seconds rather than 1500ms.
    assert!(out.contains("[read → call_3  10 bytes  1.5s]"), "{out:?}");
}

#[test]
fn a_tool_call_marker_names_the_tool_and_previews_the_subject() {
    let out = rendered(&[AgentEvent::ToolCall {
        content_index: 0,
        call: crate::event::ToolCall {
            id: "c".into(),
            name: "bash".into(),
            arguments: json!({"command": "ls"}),
        },
    }]);
    // Leading newline so the marker never continues a previous
    // line; the arg preview is what makes a later failure legible.
    assert_eq!(out, "\n[bash c] ls\n", "{out:?}");
}
