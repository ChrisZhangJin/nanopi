use super::*;

#[test]
fn clip_counts_chars_not_bytes() {
    assert_eq!(clip("abc", 3), "abc");
    assert_eq!(clip("abcd", 3), "abc…");
    assert_eq!(clip("你好世界", 2), "你好…");
    assert_eq!(clip("", 0), "");
    assert_eq!(clip("x", 0), "…");
}

#[test]
fn collapse_ws_joins_with_single_spaces() {
    assert_eq!(collapse_ws("  a \n\tb   c "), "a b c");
    assert_eq!(collapse_ws(" \n "), "");
}
