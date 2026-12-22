//! Argument parsing shared by the tools.
//!
//! Every error string here is read by models and asserted by tests, so the
//! wording is fixed: change it only together with those.

use serde_json::Value;

use super::ToolError;

/// A JSON value named without echoing arbitrary strings back.
pub(crate) fn describe(v: &Value) -> String {
    match v {
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".into(),
        Value::String(_) => "a string".into(),
        Value::Array(_) => "an array".into(),
        Value::Object(_) => "an object".into(),
    }
}

/// `args[key]` as a string, or `None` when absent or not a string.
pub(crate) fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

/// `args[key]` as a string; otherwise `InvalidArgs("<key> must be a string")`.
pub(crate) fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    opt_str(args, key).ok_or_else(|| ToolError::InvalidArgs(format!("{key} must be a string")))
}

/// Like [`req_str`] but the error reads "`<key>` is required" (the
/// agent-control tools' wording).
pub(crate) fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    opt_str(args, key).ok_or_else(|| ToolError::InvalidArgs(format!("`{key}` is required")))
}

/// One integer argument, validated rather than clamped: a float, a
/// string, `null`, zero or an out-of-range value is an error, never a
/// silent substitution. Absent -> `default`.
pub(crate) fn int_in(
    args: &Value,
    key: &str,
    default: u64,
    range: std::ops::RangeInclusive<u64>,
) -> Result<u64, ToolError> {
    let Some(v) = args.get(key) else {
        return Ok(default);
    };
    match v.as_u64() {
        Some(n) if range.contains(&n) => Ok(n),
        _ => Err(ToolError::InvalidArgs(format!(
            "{key} must be an integer between {} and {}, got {}",
            range.start(),
            range.end(),
            describe(v)
        ))),
    }
}

#[cfg(test)]
mod tests {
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
}
