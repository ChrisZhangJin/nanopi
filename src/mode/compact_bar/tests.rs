use super::*;

fn text(buf: &Buffer) -> String {
    let a = buf.area;
    let mut s = String::new();
    for y in a.y..a.y + a.height {
        for x in a.x..a.x + a.width {
            s.push_str(buf[(x, y)].symbol());
        }
        s.push('\n');
    }
    s
}

fn render(p: &Progress, now: Instant, queued: &[String]) -> String {
    let area = Rect::new(0, 0, 90, 3);
    let mut buf = Buffer::empty(area);
    draw(
        &mut buf,
        area,
        p,
        now,
        queued.len(),
        queued.last().map(String::as_str),
    );
    text(&buf)
}

#[test]
fn waiting_shows_a_comet_not_a_number() {
    let t0 = Instant::now();
    let p = Progress::new("manual", 186, 412_000, t0);
    let s = render(&p, t0 + Duration::from_millis(500), &[]);
    assert!(s.contains("Compacting context"), "{s}");
    assert!(s.contains("waiting for the model"), "{s}");
    assert!(!s.contains('%'), "no percent before the first token: {s}");
    assert!(
        s.contains("✓ 186 msgs") && s.contains("~103.0k tokens"),
        "{s}"
    );
    // The comet moves.
    let later = render(&p, t0 + Duration::from_millis(900), &[]);
    assert_ne!(s.lines().next(), later.lines().next());
}

#[test]
fn writing_shows_the_section_percent_and_queue() {
    let t0 = Instant::now();
    let mut p = Progress::new("threshold", 186, 412_000, t0);
    for name in &SECTIONS[..7] {
        p.push(&format!("## {name}\n- point\n"));
    }
    let queued = vec!["fix the failing test\nand more".to_string()];
    let s = render(&p, t0 + Duration::from_millis(12_400), &queued);
    assert!(s.contains("✎ Key Decisions"), "{s}");
    assert!(s.contains("●●●●●●◉○○") && s.contains("7/9"), "{s}");
    let pct = (p.fraction().unwrap() * 100.0).floor() as u32;
    assert!(s.contains(&format!("{pct}%")) && s.contains("12.4s"), "{s}");
    assert!(s.contains("⏎ 1 queued: “fix the failing test”"), "{s}");
    assert!(s.contains("threshold"), "auto passes say why: {s}");
}

#[test]
fn done_turns_green_and_shows_the_saving() {
    let t0 = Instant::now();
    let mut p = Progress::new("manual", 186, 412_000, t0);
    p.push("## Goal\n");
    p.phase = Phase::Done;
    p.chars_after = Some(38_000);
    p.used_llm = true;
    p.finished = Some(t0 + Duration::from_millis(14_200));
    let s = render(
        &p,
        t0 + Duration::from_secs(15),
        &["next".into(), "after".into()],
    );
    assert!(
        s.contains("Context compacted") && s.contains("100%") && s.contains("14.2s"),
        "{s}"
    );
    assert!(s.contains("~103.0k → 9.5k tokens (−90%)"), "{s}");
    assert!(s.contains("●●●●●●●●●") && s.contains("✓ saved"), "{s}");
    assert!(s.contains("⏎ sending 2 messages"), "{s}");
}

#[test]
fn bar_fills_in_proportion_with_a_partial_edge() {
    let cells = bar_cells(40, Some(0.5), false, 0);
    assert_eq!(cells.len(), 40);
    assert_eq!(cells.iter().filter(|c| c.0 == "█").count(), 20);
    assert_eq!(cells[20].0, "░");
    let cells = bar_cells(40, Some(0.51), false, 0);
    assert!(
        EIGHTHS.contains(&cells[20].0) && cells[20].0 != " ",
        "{:?}",
        cells[20]
    );
    assert!(bar_cells(40, Some(1.0), true, 0).iter().all(|c| c.0 == "█"));
    // Indeterminate: never panics at small widths, stays in bounds.
    for w in 0..12 {
        for ms in (0..5000).step_by(37) {
            assert_eq!(bar_cells(w, None, false, ms).len(), w);
        }
    }
}

#[test]
fn dream_panel_shows_phase_counts_and_motion() {
    use crate::memory::dream_progress::{Phase, Progress};
    let t0 = Instant::now();
    let mut p = Progress {
        model: "claude-opus-5-5".into(),
        range: "unprocessed notes".into(),
        started: t0,
        phase: Phase::Asking,
        notes_total: 3,
        notes_done: 0,
        calls: 1,
        max_calls: 3,
        changes: 0,
    };
    let render = |p: &Progress, ms| {
        let area = Rect::new(0, 0, 100, 2);
        let mut buf = Buffer::empty(area);
        draw_dream(&mut buf, area, p, t0 + Duration::from_millis(ms));
        text(&buf)
    };
    let s = render(&p, 400);
    assert!(
        s.contains("Dream · claude-opus-5-5 · 3 notes · unprocessed notes"),
        "{s}"
    );
    assert!(s.contains("asking the model · call 1 of at most 3"), "{s}");
    assert_ne!(s, render(&p, 900), "the comet moves while it waits");
    p.phase = Phase::Applying;
    p.notes_done = 3;
    p.changes = 2;
    let s = render(&p, 1000);
    assert!(
        s.contains("writing changes into the library · 2 changes"),
        "{s}"
    );
}

#[test]
fn compaction_track_is_capped_and_shrinks_on_narrow_docks() {
    let t0 = Instant::now();
    let p = Progress::new("manual", 3, 4000, t0);
    for (width, expected_cells) in [(120, 20), (30, 12)] {
        let area = Rect::new(0, 0, width, 1);
        let mut buf = Buffer::empty(area);
        draw(
            &mut buf,
            area,
            &p,
            t0 + Duration::from_millis(12_400),
            0,
            None,
        );
        let row = text(&buf);
        let track = row.split_once('▕').unwrap().1.split_once('▏').unwrap().0;
        assert_eq!(display_width(track), expected_cells, "{row}");
        assert!(row.contains("12.4s"), "{row}");
        assert_eq!(row.contains("Compacting context"), width == 120, "{row}");
    }
}

#[test]
fn short_areas_keep_the_bar_row() {
    let t0 = Instant::now();
    let p = Progress::new("manual", 3, 4000, t0);
    let area = Rect::new(0, 0, 30, 1);
    let mut buf = Buffer::empty(area);
    draw(&mut buf, area, &p, t0, 0, None);
    let s = text(&buf);
    assert!(s.contains('▕') && s.contains('▏'), "{s}");
}
