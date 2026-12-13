/// A `-p` run has no dialog to wait for: the agreement is complete
/// before the first turn, marked as assumed, and the criteria it
/// carries are the ones the evaluator will demand.
#[test]
fn a_headless_goal_never_waits_for_a_dialog() {
    let facts = crate::goal::scout(std::path::Path::new("/tmp"));
    let a = crate::goal::implicit_agreement("make the build fast", &facts, None);
    assert!(
        a.is_complete(),
        "the kickoff must not start on nothing: {a:?}"
    );
    assert!(!a.confirmed, "nobody was asked, and the prompts say so");
    let kickoff = crate::goal::kickoff_prompt_with("make the build fast", Some(&a));
    let eval = crate::goal::evaluator_request_with("make the build fast", Some(&a), "T");
    for c in &a.criteria {
        assert!(
            kickoff.contains(&c.evidence) && eval.contains(&c.evidence),
            "{c:?}"
        );
    }
    // Supplied criteria replace the derived ones, exactly.
    let supplied = crate::goal::parse_criteria("fast => `cargo build` under 10s").unwrap();
    let a = crate::goal::implicit_agreement("make the build fast", &facts, Some(supplied));
    assert_eq!(a.criteria.len(), 1);
    assert!(
        crate::goal::named_check("make the build fast").is_none(),
        "the warning line is due"
    );
    assert!(
        crate::goal::named_check("make `cargo build` fast").is_some(),
        "and not here"
    );
}
