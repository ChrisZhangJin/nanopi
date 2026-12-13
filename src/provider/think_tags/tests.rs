use super::*;

fn concat_segments(segs: &[Segment]) -> String {
    segs.iter().map(|s| s.as_str()).collect()
}

#[test]
fn leading_tag_in_one_chunk_splits() {
    let mut sp = InlineThinkSplitter::new();
    let mut segs = sp.push("<think>b</think>c");
    segs.extend(sp.finish());
    assert_eq!(
        segs,
        vec![Segment::Think("b".into()), Segment::Text("c".into())]
    );
}

/// Position rule, positive case: leading whitespace before the
/// opener must not defeat leading-block detection.
#[test]
fn leading_whitespace_before_opener_still_counts_as_leading() {
    let mut sp = InlineThinkSplitter::new();
    let mut segs = sp.push("\n\n<think>reasoning</think>answer");
    segs.extend(sp.finish());
    assert_eq!(
        segs,
        vec![
            Segment::Text("\n\n".into()),
            Segment::Think("reasoning".into()),
            Segment::Text("answer".into()),
        ]
    );
}

/// Position rule, negative case: any non-whitespace text before the
/// opener means it's never a thinking block, however far into the
/// stream. Formerly split (`a<think>b</think>c` → three segments)
/// under the two-vendor allowlist; now the whole thing is literal.
#[test]
fn opener_after_non_whitespace_text_is_literal() {
    let mut sp = InlineThinkSplitter::new();
    let mut segs = sp.push("a<think>b</think>c");
    segs.extend(sp.finish());
    assert_eq!(segs, vec![Segment::Text("a<think>b</think>c".into())]);
}

/// The case this whole rule exists to protect: a model discussing
/// or quoting the tag mid-answer (e.g. inside a code fence
/// explaining the R1 output format) must not have that span eaten.
#[test]
fn code_fence_mid_answer_is_untouched() {
    let mut sp = InlineThinkSplitter::new();
    let input = "Sure — R1 wraps reasoning like:\n```\n<think>...</think>\n```\ndone";
    let mut segs = sp.push(input);
    segs.extend(sp.finish());
    assert_eq!(segs, vec![Segment::Text(input.into())]);
}

/// A second `<think>…</think>` after the first one closed is no
/// longer treated as reasoning — the leading window closed the
/// moment the first block completed. Formerly this yielded two
/// `Think` segments and one `Text` segment under the vendor-gated
/// design; now only the first block is reasoning, and everything
/// from `x` onward (including the second block's literal tags) is
/// one Text span.
#[test]
fn second_block_after_first_closes_stays_literal() {
    let mut sp = InlineThinkSplitter::new();
    let mut segs = sp.push("<think>a</think>x<think>b</think>");
    segs.extend(sp.finish());
    assert_eq!(
        segs,
        vec![
            Segment::Think("a".into()),
            Segment::Text("x<think>b</think>".into()),
        ]
    );
}

/// The test that matters: split at EVERY char-boundary offset in the
/// fixed input, feed the two halves separately, drain, and assert the
/// concatenated result is identical across every split point. Uses a
/// leading fixture so the splitter's OPEN/CLOSE state machine is
/// actually exercised (not short-circuited by the position rule).
#[test]
fn split_at_every_offset_produces_identical_result() {
    let input = "<think>mid</think>post";
    let expected = {
        let mut sp = InlineThinkSplitter::new();
        let mut segs = sp.push(input);
        segs.extend(sp.finish());
        concat_segments(&segs)
    };

    let boundaries: Vec<usize> = input
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(input.len()))
        .collect();

    for &i in &boundaries {
        let mut sp = InlineThinkSplitter::new();
        let mut segs = sp.push(&input[..i]);
        segs.extend(sp.push(&input[i..]));
        segs.extend(sp.finish());
        let got = concat_segments(&segs);
        assert_eq!(got, expected, "mismatch splitting at offset {i}");
        // No segment is ever empty.
        assert!(segs.iter().all(|s| !s.as_str().is_empty()));
    }
}

#[test]
fn byte_at_a_time_matches_whole_chunk() {
    let input = "<think>mid</think>post";
    let expected = {
        let mut sp = InlineThinkSplitter::new();
        let mut segs = sp.push(input);
        segs.extend(sp.finish());
        concat_segments(&segs)
    };

    let mut sp = InlineThinkSplitter::new();
    let mut segs = Vec::new();
    for ch in input.chars() {
        let mut buf = [0u8; 4];
        segs.extend(sp.push(ch.encode_utf8(&mut buf)));
    }
    segs.extend(sp.finish());
    // Feeding one char per `push` call yields more (but never empty,
    // never mis-tagged) segments than a whole-chunk feed — the
    // no-loss invariant is on the concatenated text, not segment
    // count.
    assert_eq!(concat_segments(&segs), expected);
    assert!(segs.iter().all(|s| !s.as_str().is_empty()));
}

#[test]
fn cjk_reasoning_trace_split_at_every_offset() {
    // Multi-byte CJK content inside and outside the tag — the exact
    // case that motivated char-boundary-only slicing. Leading
    // fixture (opens the stream) so it still exercises the state
    // machine under the position rule.
    let input = "<think>推理内容</think>后缀";
    let expected = {
        let mut sp = InlineThinkSplitter::new();
        let mut segs = sp.push(input);
        segs.extend(sp.finish());
        concat_segments(&segs)
    };
    let boundaries: Vec<usize> = input
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(input.len()))
        .collect();
    for &i in &boundaries {
        let mut sp = InlineThinkSplitter::new();
        let mut segs = sp.push(&input[..i]);
        segs.extend(sp.push(&input[i..]));
        segs.extend(sp.finish());
        assert_eq!(concat_segments(&segs), expected, "mismatch at offset {i}");
    }
}

/// CJK whitespace-only preamble (full-width space, ideographic
/// space) before the opener must also count as leading — the
/// whitespace check is Unicode-aware via `char::is_whitespace`.
#[test]
fn cjk_whitespace_preamble_still_counts_as_leading() {
    let mut sp = InlineThinkSplitter::new();
    // U+3000 IDEOGRAPHIC SPACE
    let mut segs = sp.push("\u{3000}<think>推理</think>后缀");
    segs.extend(sp.finish());
    assert_eq!(
        segs,
        vec![
            Segment::Text("\u{3000}".into()),
            Segment::Think("推理".into()),
            Segment::Text("后缀".into()),
        ]
    );
}

/// A nested opener while already inside a (leading) block is literal
/// thinking content; the FIRST `</think>` closes.
#[test]
fn nested_opener_is_literal_inside_thinking() {
    let mut sp = InlineThinkSplitter::new();
    let mut segs = sp.push("<think>a<think>b</think>c");
    segs.extend(sp.finish());
    assert_eq!(
        segs,
        vec![
            Segment::Think("a<think>b".into()),
            Segment::Text("c".into()),
        ]
    );
}

/// Unclosed LEADING tag flushes as Think at end of stream — the
/// no-loss invariant, and confirmation that an in-flight leading
/// block doesn't need a closer to be recognized as reasoning.
#[test]
fn unclosed_leading_tag_flushes_as_think_at_finish() {
    let mut sp = InlineThinkSplitter::new();
    let mut segs = sp.push("<think>partial");
    segs.extend(sp.finish());
    assert_eq!(segs, vec![Segment::Think("partial".into())]);
}

/// An unclosed opener that ISN'T leading (text precedes it) is just
/// literal text, same as the closed case.
#[test]
fn unclosed_non_leading_tag_is_literal_text() {
    let mut sp = InlineThinkSplitter::new();
    let mut segs = sp.push("x<think>partial");
    segs.extend(sp.finish());
    let total: String = concat_segments(&segs);
    assert_eq!(total, "x<think>partial");
    assert!(segs.iter().all(|s| matches!(s, Segment::Text(_))));
}

#[test]
fn partial_prefix_at_end_of_stream_is_not_lost() {
    let mut sp = InlineThinkSplitter::new();
    let mut segs = sp.push("abc<thi");
    segs.extend(sp.finish());
    let total: String = concat_segments(&segs);
    assert_eq!(total, "abc<thi");
    // Nothing should have been classified as Think — we never saw a
    // full opener.
    assert!(segs.iter().all(|s| matches!(s, Segment::Text(_))));
}

#[test]
fn bare_closer_with_no_opener_is_literal_text() {
    let mut sp = InlineThinkSplitter::new();
    let mut segs = sp.push("no opener </think> here");
    segs.extend(sp.finish());
    let total: String = concat_segments(&segs);
    assert_eq!(total, "no opener </think> here");
    assert!(segs.iter().all(|s| matches!(s, Segment::Text(_))));
}

/// Mere mid-text mention of the tag no longer splits under the
/// position rule — this is the whole point of the change. Formerly
/// (vendor-gated design) this DID split; now "the " precedes the
/// opener, so it's never leading, and the entire string is literal.
#[test]
fn mere_mid_text_mention_of_tag_no_longer_splits() {
    let mut sp = InlineThinkSplitter::new();
    let input = "the <think> tag is used by mimo";
    let mut segs = sp.push(input);
    segs.extend(sp.finish());
    assert_eq!(segs, vec![Segment::Text(input.into())]);
}

#[test]
fn empty_chunks_and_segments_never_emitted() {
    let mut sp = InlineThinkSplitter::new();
    assert_eq!(sp.push(""), Vec::<Segment>::new());
    let segs = sp.push("<think></think>");
    for s in &segs {
        assert!(!s.as_str().is_empty());
    }
    let fin = sp.finish();
    for s in &fin {
        assert!(!s.as_str().is_empty());
    }
}

/// Round-trip invariant, both regimes: for a genuinely leading
/// stream, concatenating every emitted segment reproduces the input
/// minus only complete delimiters. For a NON-leading stream (tags
/// preceded by other text), the position rule means nothing is ever
/// classified as Think, so concatenation reproduces the input
/// byte-for-byte, delimiters included — no loss either way.
#[test]
fn round_trip_invariant_holds() {
    fn assert_round_trip(input: &str, split_at: &[usize], expected: &str) {
        let mut sp = InlineThinkSplitter::new();
        let mut segs = Vec::new();
        let mut last = 0;
        for &i in split_at {
            segs.extend(sp.push(&input[last..i]));
            last = i;
        }
        segs.extend(sp.push(&input[last..]));
        segs.extend(sp.finish());
        let got: String = concat_segments(&segs);
        assert_eq!(got, expected, "round-trip mismatch for {input:?}");
    }

    // Leading: first block's delimiters are stripped; a later
    // "second block" is literal (position rule), so ITS delimiters
    // survive in the output.
    assert_round_trip(
        "<think>d</think>c<think>d2</think>",
        &[1, 5, 10, 20],
        "dc<think>d2</think>",
    );
    assert_round_trip("no tags here at all", &[3, 7], "no tags here at all");
    assert_round_trip("<think>only think</think>", &[], "only think");

    // Non-leading: text precedes the tag, so nothing is ever
    // classified as Think — every byte, including delimiters,
    // survives verbatim.
    assert_round_trip(
        "a<think>b</think>c<think>d</think>",
        &[1, 5, 10, 20],
        "a<think>b</think>c<think>d</think>",
    );
}
