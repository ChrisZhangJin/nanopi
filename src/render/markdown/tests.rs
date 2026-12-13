use super::*;

fn concat_content(spans: &[Span]) -> String {
    spans
        .iter()
        .map(|s| s.content.to_string())
        .collect::<Vec<_>>()
        .join("")
}

#[test]
fn heading_h1() {
    let mut st = MdState::default();
    let s = render_line("# Hello", &mut st);
    assert_eq!(s.len(), 1);
    assert!(s[0].style.add_modifier.contains(Modifier::BOLD));
    assert!(concat_content(&s).contains("Hello"));
}

/// A blockquote must not look like the thinking stream.
///
/// The TUI renders thinking as `DarkGray + ITALIC`
/// (the status strip's ticker in `mode::tui`). Blockquotes used
/// the same pair, so a
/// reply quoting its tool output was indistinguishable from the
/// model's reasoning. Asserting the *absence* of that exact
/// combination is the point of the test — any future restyling
/// that drifts back into it fails here.
#[test]
fn blockquote_is_not_styled_like_thinking() {
    let mut st = MdState::default();
    let s = render_line("> Hello, elon musk! — from my-plugin", &mut st);
    let body = s.last().expect("a body span");
    assert!(
        !body.style.add_modifier.contains(Modifier::ITALIC),
        "quoted text is italic again — that is the thinking style"
    );
    assert_ne!(
        body.style.fg,
        Some(Color::DarkGray),
        "quoted text is DarkGray again — that is the thinking color"
    );
    // The gutter replaces the raw `>`; the text itself survives.
    let rendered = concat_content(&s);
    assert!(rendered.starts_with('▏'), "no gutter: {rendered:?}");
    assert!(rendered.contains("Hello, elon musk!"), "{rendered:?}");
    assert!(!rendered.contains('>'), "raw marker left in: {rendered:?}");
}

/// A bare `>` is a blank quote line in markdown, and models emit
/// it between quoted paragraphs. It must keep the gutter rather
/// than falling through to inline parsing as literal text.
#[test]
fn a_bare_gt_is_still_a_quote_line() {
    let mut st = MdState::default();
    let s = render_line(">", &mut st);
    assert_eq!(concat_content(&s).trim_end(), "▏");
}

#[test]
fn inline_bold_and_code() {
    let mut st = MdState::default();
    let s = render_line("run **npm test** to see `errors`", &mut st);
    // bold + code + others
    let has_bold = s
        .iter()
        .any(|sp| sp.style.add_modifier.contains(Modifier::BOLD));
    assert!(has_bold);
    assert!(concat_content(&s).contains("npm test"));
    assert!(concat_content(&s).contains("errors"));
}

#[test]
fn italic_asterisk() {
    let mut st = MdState::default();
    let s = render_line("this is *very* important", &mut st);
    assert!(s
        .iter()
        .any(|sp| sp.style.add_modifier.contains(Modifier::ITALIC)));
}

#[test]
fn list_marker_dashes() {
    let mut st = MdState::default();
    let s = render_line("- first item", &mut st);
    // The `- ` marker should be its own span, dim
    assert!(s.len() >= 2);
    assert!(concat_content(&s).contains("first item"));
}

#[test]
fn numbered_list() {
    let mut st = MdState::default();
    let s = render_line("1. hi", &mut st);
    assert!(s.len() >= 2);
    assert!(concat_content(&s).starts_with("1. "));
}

#[test]
fn fenced_code_toggles() {
    let mut st = MdState::default();
    let _ = render_line("```rust", &mut st);
    assert!(st.in_code);
    let s = render_line("fn main() {}", &mut st);
    // Inside code, no markdown parsing — just one span with code bg
    assert_eq!(s.len(), 1);
    let _ = render_line("```", &mut st);
    assert!(!st.in_code);
}

#[test]
fn link_extracts_label_and_url() {
    let mut st = MdState::default();
    let s = render_line("see [docs](https://example.com) for more", &mut st);
    assert!(concat_content(&s).contains("docs"));
    assert!(concat_content(&s).contains("https://example.com"));
}

#[test]
fn plain_text_passthrough() {
    let mut st = MdState::default();
    let s = render_line("just plain text", &mut st);
    assert_eq!(concat_content(&s), "just plain text");
}
