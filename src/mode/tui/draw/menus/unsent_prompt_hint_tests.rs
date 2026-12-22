use super::*;

fn drafts(items: &[&str]) -> std::collections::VecDeque<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// Full form: newest draft's collapsed prefix in quotes, both keys.
#[test]
fn hint_shows_the_newest_prefix_and_both_keys() {
    let d = drafts(&["binary updated. 指导我继续\n第二行"]);
    let h = unsent_prompt_hint(&d, 200);
    assert_eq!(
            h,
            "Unsent prompt saved: \"binary updated. 指导我继续 第二行\" · Alt+R restore · Alt+D discard",
            "{h}"
        );
}

/// Several pending drafts are counted after `saved`.
#[test]
fn hint_counts_several_saved_drafts() {
    let d = drafts(&["one", "two", "three"]);
    let h = unsent_prompt_hint(&d, 200);
    assert!(h.starts_with("Unsent prompt saved (3): \"three\""), "{h}");
}

/// A long draft is cut by display width; the whole row fits and the
/// key hints survive whole. CJK counts double.
#[test]
fn hint_truncates_by_display_width_keeping_the_keys() {
    let long = format!("{}{}", "汉".repeat(80), "tail");
    let d = drafts(&[&long]);
    let width = 60;
    let h = unsent_prompt_hint(&d, width);
    use unicode_width::UnicodeWidthStr;
    assert!(UnicodeWidthStr::width(h.as_str()) <= width, "{h}");
    assert!(h.ends_with(" · Alt+R restore · Alt+D discard"), "{h}");
    assert!(h.contains('…'), "a cut prefix is marked: {h}");
}

/// Newlines collapse to spaces; empty stack or zero width → nothing.
#[test]
fn hint_collapses_newlines_and_is_empty_without_drafts() {
    let d = drafts(&["a\nb"]);
    assert!(
        unsent_prompt_hint(&d, 200).contains("\"a b\""),
        "newline becomes a space"
    );
    assert!(unsent_prompt_hint(&drafts(&[]), 40).is_empty());
    assert!(unsent_prompt_hint(&drafts(&["x"]), 0).is_empty());
}
