use super::*;

#[test]
fn a_run_reports_progress_and_clears_when_it_ends() {
    let _g = crate::test_lock();
    assert!(snapshot().is_none());
    {
        let _run = begin("m", "unprocessed notes", 3);
        notes(4);
        asking(1);
        let p = snapshot().unwrap();
        assert_eq!((p.phase, p.calls, p.notes_total), (Phase::Asking, 1, 4));
        assert_eq!(p.fraction(), Some(0.0));
        applying();
        applied(2, 3);
        let p = snapshot().unwrap();
        assert_eq!(
            (p.phase, p.changes, p.fraction()),
            (Phase::Applying, 3, Some(0.5))
        );
    }
    assert!(snapshot().is_none(), "cleared however the run ends");
}
