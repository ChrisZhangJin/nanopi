use super::*;

/// Strip SGR so assertions read as the text a user sees.
fn plain(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .map(|l| {
            let mut out = String::new();
            let mut chars = l.chars();
            while let Some(c) = chars.next() {
                if c == '\x1b' {
                    for c2 in chars.by_ref() {
                        if c2 == 'm' {
                            break;
                        }
                    }
                } else {
                    out.push(c);
                }
            }
            out
        })
        .collect()
}

#[test]
fn an_empty_block_prints_nothing() {
    assert!(block_lines("Warnings", &[], 80).is_empty());
}

/// The shape: title, subject once, one gutter marker per notice.
#[test]
fn notices_group_under_one_subject_heading() {
    let p = "/long/path/to/events-plugin.component.wasm";
    let lines = plain(&block_lines(
        "Extensions",
        &[
            Notice::warn(p, "first warning"),
            Notice::warn(p, "second warning"),
        ],
        80,
    ));
    assert_eq!(
        lines,
        vec![
            "[Extensions]",
            // Basename only — the full path is 42 columns of noise
            // repeated per notice in the flat version.
            "  events-plugin.component.wasm",
            "    ! first warning",
            "    ! second warning",
        ]
    );
}

/// A wrapped message must be visibly continuation, and must not
/// lose the space at the break — the flat version's worst failure
/// was `if you can.` looking like its own notice.
#[test]
fn wrapped_text_is_indented_under_the_message_not_the_marker() {
    let lines = plain(&block_lines(
        "Warnings",
        &[Notice::warn("p.wasm", "alpha beta gamma delta epsilon")],
        26,
    ));
    assert_eq!(
        lines,
        vec![
            "[Warnings]",
            "  p.wasm",
            "    ! alpha beta gamma",
            "      delta epsilon",
        ]
    );
    // Rejoining the body reproduces the message exactly — no word
    // welded to its neighbour.
    let body: String = lines[2..]
        .iter()
        .map(|l| l.trim_start().trim_start_matches("! "))
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(body, "alpha beta gamma delta epsilon");
}

/// Same basename from two directories keeps both full paths —
/// otherwise the heading claims two plugins are one.
#[test]
fn ambiguous_basenames_keep_their_paths() {
    let lines = plain(&block_lines(
        "Extensions",
        &[
            Notice::warn("/a/plugin.wasm", "from a"),
            Notice::warn("/b/plugin.wasm", "from b"),
        ],
        80,
    ));
    assert!(lines.contains(&"  /a/plugin.wasm".to_string()), "{lines:?}");
    assert!(lines.contains(&"  /b/plugin.wasm".to_string()), "{lines:?}");
}

/// Errors sort above warnings above info inside a group: the thing
/// you must act on is not below three lines you needn't read.
#[test]
fn louder_notices_come_first_within_a_group() {
    let lines = plain(&block_lines(
        "Extensions",
        &[
            Notice::info("p.wasm", "registered tool"),
            Notice::error("p.wasm", "failed to load"),
            Notice::warn("p.wasm", "broad allowlist"),
        ],
        80,
    ));
    assert_eq!(
        &lines[2..],
        &[
            "    ✗ failed to load",
            "    ! broad allowlist",
            "    · registered tool",
        ]
    );
}

/// Severity survives a pipe. Color alone does not — `NO_COLOR`, a
/// log file, or a terminal that drops SGR all flatten it.
#[test]
fn the_marker_carries_severity_without_color() {
    for (n, want) in [
        (Notice::error("p", "e"), "✗"),
        (Notice::warn("p", "w"), "!"),
        (Notice::info("p", "i"), "·"),
    ] {
        let lines = plain(&block_lines("T", &[n], 80));
        assert!(lines[2].trim_start().starts_with(want), "{lines:?}");
    }
}

/// Subject-less notices get no heading and sit one level in.
#[test]
fn a_notice_without_a_subject_needs_no_heading() {
    let lines = plain(&block_lines(
        "Warnings",
        &[Notice {
            level: Level::Warn,
            subject: None,
            message: "no subject".into(),
        }],
        80,
    ));
    assert_eq!(lines, vec!["[Warnings]", "  ! no subject"]);
}

#[test]
fn wrap_never_loses_or_duplicates_a_word() {
    let text = "the quick brown fox jumps over the lazy dog";
    for w in 5..=50 {
        let joined = wrap(text, w).join(" ");
        assert_eq!(joined, text, "width {w} corrupted the text");
    }
}

/// A word longer than the width goes on its own line rather than
/// being dropped or silently truncated — long URLs and absolute
/// paths appear in these messages.
#[test]
fn an_overlong_word_survives_intact() {
    let long = "https://example.com/a/very/long/url/that/exceeds/the/width";
    let lines = wrap(&format!("see {long} now"), 20);
    assert!(lines.iter().any(|l| l == long), "{lines:?}");
    assert_eq!(lines.join(" "), format!("see {long} now"));
}

#[test]
fn text_width_is_clamped_to_a_readable_range() {
    let w = text_width();
    assert!((40..=100).contains(&w), "got {w}");
}
