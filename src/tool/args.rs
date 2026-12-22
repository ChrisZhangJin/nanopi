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
mod tests;
