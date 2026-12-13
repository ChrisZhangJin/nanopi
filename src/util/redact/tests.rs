use super::*;

#[test]
fn longest_secret_is_masked_whole() {
    assert_eq!(
        mask_longest_first("bad abcd (abc)", ["abc", "abcd"], "***"),
        "bad *** (***)"
    );
    // `mask` keeps the caller's order.
    assert_eq!(mask("bad abcd", ["abc", "abcd"], "***"), "bad ***d");
}

#[test]
fn empty_secrets_and_empty_lists_change_nothing() {
    assert_eq!(mask("keep", ["", "zz"], "***"), "keep");
    assert_eq!(mask("keep", [], "***"), "keep");
}
