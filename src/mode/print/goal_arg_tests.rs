#[test]
fn goal_arg_only_matches_the_command() {
    assert_eq!(super::goal_arg("/goal tests pass"), Some(" tests pass"));
    assert_eq!(super::goal_arg("  /goal"), Some(""));
    assert_eq!(super::goal_arg("/goals are nice"), None);
    assert_eq!(super::goal_arg("fix /goal handling"), None);
}
