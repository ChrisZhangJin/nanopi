use super::*;

/// The table is process-wide, so these must not interleave with
/// anything else that touches it.
fn guard() -> std::sync::MutexGuard<'static, ()> {
    let g = crate::test_lock();
    reset_all();
    g
}

#[test]
fn an_activated_id_is_live_and_its_predecessor_is_not() {
    let _g = guard();
    let first = next_id();
    let second = next_id();
    activate("p", first);
    assert!(is_live("p", first));
    activate("p", second);
    assert!(
        !is_live("p", first),
        "the replaced instance must lose the row"
    );
    assert!(is_live("p", second));
}

/// Ids are unique across plugins as well as across reloads: two
/// plugins reloaded in the same pass must not be able to end up
/// holding the same id, or activating one would silently validate
/// the other's stale bridge.
#[test]
fn ids_are_never_handed_out_twice() {
    let _g = guard();
    let ids: Vec<u64> = (0..64).map(|_| next_id()).collect();
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), ids.len(), "duplicate instance id handed out");
}

/// A bridge whose load never reached `activate` must be stale, not
/// live. This is the failed-load path.
#[test]
fn a_bridge_that_was_never_activated_is_not_live() {
    let _g = guard();
    let id = next_id();
    assert!(!is_live("never-loaded", id));
}

#[test]
fn retiring_a_plugin_leaves_nothing_live_for_it() {
    let _g = guard();
    let id = next_id();
    activate("gone", id);
    retire("gone");
    assert!(!is_live("gone", id));
    // And not by luck of an empty row: a fresh bridge that has not
    // been activated must not be live either.
    assert!(!is_live("gone", next_id()));
}

/// Per-plugin, not global — the rollback story depends on it.
#[test]
fn replacing_one_plugin_leaves_another_alone() {
    let _g = guard();
    let a = next_id();
    let b = next_id();
    activate("a", a);
    activate("b", b);
    activate("a", next_id());
    assert!(is_live("b", b), "b's bridge must survive a's replacement");
}
