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

#[test]
fn floor_char_boundary_never_splits_a_character() {
    assert_eq!(floor_char_boundary("abc", 2), 2);
    assert_eq!(floor_char_boundary("abc", 10), 3);
    assert_eq!(floor_char_boundary("", 0), 0);
    assert_eq!(floor_char_boundary("abc", 0), 0);
    // "你" is 3 bytes: cuts inside it fall back to its start.
    assert_eq!(floor_char_boundary("你好", 3), 3);
    assert_eq!(floor_char_boundary("你好", 5), 3);
    assert_eq!(floor_char_boundary("你好", 2), 0);
    assert_eq!(floor_char_boundary("你好", 0), 0);
    assert_eq!(floor_char_boundary("a😀", 3), 1);
}
