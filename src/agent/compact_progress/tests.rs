use super::*;

fn p() -> Progress {
    Progress::new("manual", 186, 412_000, Instant::now())
}

#[test]
fn waiting_has_no_number_until_the_first_token() {
    let mut p = p();
    assert_eq!(p.fraction(), None);
    p.push("## Go");
    assert_eq!(p.phase, Phase::Writing);
    assert!(p.fraction().unwrap() >= 0.05);
}

#[test]
fn progress_follows_the_sections_and_only_moves_forward() {
    let mut p = p();
    let mut last = 0.0;
    for (i, name) in SECTIONS.iter().enumerate() {
        let hashes = if matches!(*name, "Done" | "In Progress" | "Blocked") {
            "###"
        } else {
            "##"
        };
        // Headings can arrive split across stream chunks.
        p.push(&format!("{hashes} {}", &name[..1]));
        p.push(&format!("{}\n- a point about it\n", &name[1..]));
        assert_eq!(p.section_name(), Some(*name), "after heading {i}");
        let f = p.fraction().unwrap();
        assert!(f > last, "{name}: {f} > {last}");
        last = f;
    }
    assert!(
        last < 0.96,
        "writing never claims the rebuild's share: {last}"
    );
    // A repeated or earlier heading never moves the bar back.
    p.push("## Goal\n");
    assert_eq!(p.section_name(), Some("Critical Context"));
    // Unknown headings and body text are not sections.
    let mut q = self::p();
    q.push("## Something Else\nsome text\n");
    assert_eq!(q.section, None);
}

#[test]
fn creep_within_a_section_is_bounded_by_the_next() {
    let mut p = p();
    p.push("## Goal\n");
    let start = p.fraction().unwrap();
    p.push(&"x".repeat(100_000));
    let crept = p.fraction().unwrap();
    p.push("\n## Constraints & Preferences\n");
    assert!(start < crept && crept < p.fraction().unwrap());
}

#[test]
fn global_pass_lifecycle_and_linger() {
    let _g = crate::test_lock();
    abandon();
    push("ignored: no pass");
    assert!(snapshot(Instant::now()).is_none());
    let pass = begin("threshold", 10, 1000);
    assert!(running());
    push("## Goal\nx");
    assert_eq!(
        snapshot(Instant::now()).unwrap().section_name(),
        Some("Goal")
    );
    rebuilding();
    assert_eq!(snapshot(Instant::now()).unwrap().fraction(), Some(0.96));
    finish(300, true);
    assert!(!running(), "finished: input is released at once");
    let s = snapshot(Instant::now()).unwrap();
    assert_eq!((s.phase, s.chars_after), (Phase::Done, Some(300)));
    drop(pass);
    assert!(
        snapshot(Instant::now()).is_some(),
        "a finished pass still flashes"
    );
    assert!(
        snapshot(Instant::now() + LINGER + Duration::from_millis(10)).is_none(),
        "gone after the flash"
    );
    // A pass whose future is dropped (turn cancelled) releases input.
    let pass = begin("manual", 1, 1);
    push("## Goal\n");
    drop(pass);
    assert!(!running());
    assert!(snapshot(Instant::now()).is_none());
}
