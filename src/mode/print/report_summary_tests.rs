use super::report_summary;

#[test]
fn report_summary_keeps_final_answer_not_checklist_reply() {
    let last: Result<String, String> = Ok("- [x] item".into());
    assert_eq!(report_summary(Some("THE ANSWER"), &last), "THE ANSWER");
    let failed: Result<String, String> = Err("boom".into());
    let s = report_summary(Some("THE ANSWER"), &failed);
    assert!(s.contains("THE ANSWER") && s.contains("error: boom"), "{s}");
    assert_eq!(report_summary(None, &failed), "error: boom");
}

#[test]
fn rendered_report_ends_with_answer() {
    use crate::agent::brief::{render_report, ChecklistItem, ReportMeta};
    let items = vec![ChecklistItem {
        label: "item".into(),
        done: true,
        note: String::new(),
    }];
    let meta = ReportMeta {
        id: "test".into(),
        state: "completed".into(),
        ended: "2026-10-04T10:00:00+08:00".into(),
        turns: None,
        tokens: None,
        limit: None,
        worktree: None,
        branch: None,
    };
    let r = render_report(
        tempfile::tempdir().unwrap().path(),
        &meta,
        &report_summary(Some("THE ANSWER"), &Ok::<_, String>("- [x] item".into())),
        &[],
        &[],
        &items,
    );
    let a = r.find("THE ANSWER").unwrap();
    let c = r.find("- [x] item").unwrap();
    assert!(c < a, "{r}");
}
