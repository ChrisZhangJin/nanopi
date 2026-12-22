use serde_json::json;

use super::*;

fn msg(e: ToolError) -> String {
    match e {
        ToolError::InvalidArgs(m) => m,
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn describe_never_echoes_strings() {
    assert_eq!(describe(&json!(5)), "5");
    assert_eq!(describe(&json!(true)), "true");
    assert_eq!(describe(&json!(null)), "null");
    assert_eq!(describe(&json!("secret")), "a string");
    assert_eq!(describe(&json!([1])), "an array");
    assert_eq!(describe(&json!({})), "an object");
}

#[test]
fn string_args_keep_their_wording() {
    let args = json!({"path": "a", "n": 1});
    assert_eq!(req_str(&args, "path").unwrap(), "a");
    assert_eq!(msg(req_str(&args, "n").unwrap_err()), "n must be a string");
    assert_eq!(msg(req_str(&args, "x").unwrap_err()), "x must be a string");
    assert_eq!(
        msg(required_str(&args, "x").unwrap_err()),
        "`x` is required"
    );
    assert_eq!(opt_str(&args, "path"), Some("a"));
    assert_eq!(opt_str(&args, "n"), None);
    assert_eq!(opt_str(&json!(null), "path"), None);
}

#[test]
fn int_in_validates_instead_of_clamping() {
    assert_eq!(int_in(&json!({}), "k", 7, 1..=9).unwrap(), 7);
    assert_eq!(int_in(&json!({"k": 3}), "k", 7, 1..=9).unwrap(), 3);
    for bad in [
        json!(0),
        json!(10),
        json!(5.0),
        json!("5"),
        json!(null),
        json!(-1),
    ] {
        let e = msg(int_in(&json!({"k": bad.clone()}), "k", 7, 1..=9).unwrap_err());
        assert_eq!(
            e,
            format!(
                "k must be an integer between 1 and 9, got {}",
                describe(&bad)
            )
        );
    }
}
