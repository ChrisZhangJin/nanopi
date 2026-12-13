use super::*;

#[test]
fn default_is_ask_hooks_on() {
    let p = PermissionGate::from_cli(false, None);
    assert!(p.hooks_active());
}

#[test]
fn no_hooks_disables_hooks() {
    let p = PermissionGate::from_cli(true, None);
    assert!(!p.hooks_active());
}

#[test]
fn tool_execution_start_block_always_honored() {
    let p = PermissionGate::from_cli(false, None);
    assert!(p.should_honor_tool_execution_start_block());
}
