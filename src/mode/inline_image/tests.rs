use super::*;

#[test]
fn detection_precedence() {
    let support = |vars: &[(&str, &str)], tty| {
        detect(
            |key| {
                vars.iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| (*v).into())
            },
            tty,
        )
    };
    for (name, value) in [
        ("NEXUSTERM_INLINE_IMAGES", "iterm2"),
        ("TERM_PROGRAM", "iTerm.app"),
        ("LC_TERMINAL", "iTerm2"),
        ("TERM_PROGRAM", "WezTerm"),
    ] {
        assert_eq!(support(&[(name, value)], true), Support::Iterm2);
        assert_eq!(
            support(&[(name, value)], false),
            Support::Off("stdout is not a TTY")
        );
        assert_eq!(
            support(&[(name, value), ("TMUX", "")], true),
            Support::Off("tmux may drop or garble inline images")
        );
        assert_eq!(
            support(
                &[
                    (name, value),
                    ("TMUX", "1"),
                    ("NANOPI_INLINE_IMAGES", "off")
                ],
                false
            ),
            Support::Off("disabled by NANOPI_INLINE_IMAGES=off")
        );
    }
    assert_eq!(
        support(&[("NANOPI_INLINE_IMAGES", "iterm2"), ("TMUX", "1")], false),
        Support::Iterm2
    );
    assert_eq!(
        support(
            &[
                ("NANOPI_INLINE_IMAGES", "unknown"),
                ("TERM_PROGRAM", "WezTerm")
            ],
            true
        ),
        Support::Iterm2
    );
    assert_eq!(
        support(&[("TERM", "xterm-256color")], true),
        Support::Off(NOT_ADVERTISED)
    );
}

#[test]
fn encoder_frames_raw_byte_count_and_round_trips() {
    let input = b"\0\n\xffbanana";
    let sequence = encode(input, 24, 6).unwrap();
    assert!(!sequence.contains('\n'));
    let payload = sequence
        .strip_prefix("\x1b]1337;File=inline=1;size=9;width=24;height=6;preserveAspectRatio=1:")
        .unwrap()
        .strip_suffix('\x07')
        .unwrap();
    assert_eq!(STANDARD.decode(payload).unwrap(), input);
}

#[test]
fn dimensions_come_from_the_header() {
    assert_eq!(dimensions(LOGO_PNG), Some((535, 160)));
    assert_eq!(dimensions(b"GIF89a\x40\x01\xf0\x00rest"), Some((320, 240)));
    // JPEG: SOI, an APP0 segment, then SOF0 with height 0x01E0, width 0x0280.
    let jpeg = [
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, b'J', b'F', 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x01, 0xE0,
        0x02, 0x80, 0x03,
    ];
    assert_eq!(dimensions(&jpeg), Some((640, 480)));
    assert_eq!(dimensions(&jpeg[..12]), None, "cut short");
    assert_eq!(dimensions(b"not an image at all"), None);
    assert!(displayable("image/png") && displayable("image/jpeg") && displayable("image/gif"));
    assert!(!displayable("image/webp"));
}

#[test]
fn image_box_keeps_aspect_and_fits_above_the_dock() {
    // Natural size: 96 px wide is 12 cells, 2:1 is 3 rows.
    assert_eq!(image_box(200, 50, 10, Some((96, 48))), Some((12, 3)));
    // Wide screenshot: capped at 64 cells.
    assert_eq!(image_box(200, 50, 10, Some((1920, 1080))), Some((64, 18)));
    // Tall image narrowed to fit the space above the dock.
    let (w, h) = image_box(200, 20, 10, Some((400, 1600))).unwrap();
    assert!(h <= 10 && w < 64, "{w}x{h}");
    // Tiny images are not shrunk below 4 cells; unknown size is 2:1.
    assert_eq!(image_box(200, 50, 10, Some((8, 8))), Some((4, 2)));
    assert_eq!(image_box(200, 50, 10, None), Some((4, 1)));
    assert_eq!(image_box(7, 50, 10, Some((96, 48))), None);
    assert_eq!(image_box(80, 10, 10, Some((96, 48))), None);
}

/// The terminal's answers: its name from XTVERSION, the end marked by
/// DA1. iTerm2, WezTerm, NexusTerm and mintty draw images; tmux and
/// unknown terminals do not.
#[test]
fn terminal_answers_are_parsed() {
    let reply = b"\x1bP>|NexusTerm 0.9.1\x1b\\\x1b[?62;22c";
    assert_eq!(parse_xtversion(reply).as_deref(), Some("NexusTerm 0.9.1"));
    assert!(da1_seen(reply));
    assert!(
        !da1_seen(b"\x1bP>|NexusTerm 0.9.1\x1b\\"),
        "XTVERSION alone is not the end"
    );
    assert!(!da1_seen(b"\x1b[?62;2"), "DA1 cut short");
    assert_eq!(
        parse_xtversion(b"\x1b[?1;2c"),
        None,
        "terminal without XTVERSION"
    );
    assert_eq!(
        parse_xtversion(b"\x1bP>|iTerm2 3.5.0\x07").as_deref(),
        Some("iTerm2 3.5.0")
    );
    assert_eq!(
        parse_xtversion(b"\x1bP>|evil\x1b[2J\x1b\\").as_deref(),
        Some("evil")
    );
    for name in [
        "iTerm2 3.5.0",
        "WezTerm 20240203",
        "NexusTerm 0.9.1",
        "mintty 3.7.0",
    ] {
        assert!(name_draws_images(name), "{name}");
    }
    for name in ["tmux 3.4", "XTerm(390)", "foot(1.18.0)", ""] {
        assert!(!name_draws_images(name), "{name}");
    }
}

#[test]
fn oversized_data_is_rejected() {
    assert!(encode(&vec![0; MAX_RAW_BYTES + 1], 24, 6).is_err());
}
