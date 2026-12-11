//! Shared fixtures for integration tests.
//!
//! `with_contract` fills in a valid `goals` + `plan` wherever a dispatch
//! item (top level with `task`, or each `tasks`/`chain` entry) lacks one —
//! the minimal dispatch contract the goal/step rules require (see
//! `parse_item` in src/tool/agent.rs). Kept here, out of production code,
//! so a fixture that drops the contract fails with a clear panic in the
//! test instead of the tool's "`goals` is required" in-band error.

/// Fill in a valid `goals` + `plan` wherever a dispatch item lacks one.
pub fn with_contract(mut v: serde_json::Value) -> serde_json::Value {
    fn fill(it: &mut serde_json::Value) {
        if let Some(o) = it.as_object_mut() {
            o.entry("goals").or_insert_with(|| {
                serde_json::json!([{"goal": "do the task", "acceptance": "it is done"}])
            });
            o.entry("plan").or_insert_with(|| {
                serde_json::json!({"steps": [{"text": "do it", "goal": 1}]})
            });
        }
    }
    if v.get("task").is_some() {
        fill(&mut v);
    }
    if let Some(arr) = v.as_array_mut() {
        arr.iter_mut().for_each(fill);
    }
    if let Some(o) = v.as_object_mut() {
        for key in ["tasks", "chain"] {
            if let Some(arr) = o.get_mut(key).and_then(serde_json::Value::as_array_mut) {
                arr.iter_mut().for_each(fill);
            }
        }
    }
    v
}
