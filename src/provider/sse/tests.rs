use super::*;
use bytes::Bytes;
use futures_util::{stream, StreamExt};

#[test]
fn idle_timeout_configuration_is_bounded_and_optional() {
    assert_eq!(parse_idle_timeout(None), Some(DEFAULT_IDLE_TIMEOUT));
    assert_eq!(
        parse_idle_timeout(Some(" 9 ")),
        Some(Duration::from_secs(9))
    );
    assert_eq!(parse_idle_timeout(Some("0")), None);
    for invalid in ["", "bad", "-1", "1.5", "18446744073709551615"] {
        assert_eq!(
            parse_idle_timeout(Some(invalid)),
            Some(DEFAULT_IDLE_TIMEOUT),
            "{invalid:?}"
        );
    }
}

#[tokio::test]
async fn silent_stream_times_out_even_with_an_unterminated_event() {
    let source = stream::iter([Ok::<_, String>(Bytes::from_static(b"data: partial"))])
        .chain(stream::pending());
    let mut sse = SseStream::new(with_idle_timeout(source, Some(Duration::from_millis(30))));
    let event = tokio::time::timeout(Duration::from_secs(2), sse.next())
        .await
        .unwrap();
    let err = event.unwrap().unwrap_err().to_string();
    assert!(err.contains("stream idle timeout"), "{err}");
}

#[tokio::test]
async fn byte_stream_ends_after_an_idle_timeout() {
    let mut bytes = with_idle_timeout(
        stream::pending::<Result<Bytes, String>>(),
        Some(Duration::from_millis(20)),
    );
    assert!(bytes.next().await.unwrap().is_err());
    // Ends instead of starting another wait.
    assert!(tokio::time::timeout(Duration::from_secs(2), bytes.next())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn heartbeat_chunks_keep_a_long_response_alive() {
    let source = stream::unfold(0, |i| async move {
        if i == 16 {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        let bytes: &'static [u8] = if i == 15 {
            b"data: answer\n\n"
        } else {
            b": ping\n\n"
        };
        Some((Ok::<_, String>(Bytes::from_static(bytes)), i + 1))
    });
    let mut sse = SseStream::new(with_idle_timeout(source, Some(Duration::from_millis(200))));
    let before = tokio::time::Instant::now();
    assert_eq!(sse.next().await.unwrap().unwrap().data, "answer");
    assert!(
        before.elapsed() > Duration::from_millis(200),
        "the budget is idle time, not total time"
    );
    assert!(sse.next().await.is_none());
}

/// Finding 5: SSE heartbeats are liveness, not content. Comments,
/// `event: ping` events (and their data) and field lines count zero
/// content bytes; `data:` lines of real events count, across any chunk
/// split.
#[test]
fn sse_content_counts_only_real_event_data() {
    let mut c = SseContent::default();
    assert_eq!(c.feed(b": ping\n\n"), 0);
    assert_eq!(
        c.feed(b"event: ping\ndata: {}\n\n"),
        0,
        "a ping event's data is not content"
    );
    assert_eq!(c.feed(b"id: 7\nretry: 10\n\n"), 0);
    assert_eq!(c.feed(b"data: hello\n\n"), 6, "' hello' after the colon");
    // Split mid field name and mid value.
    let mut c = SseContent::default();
    assert_eq!(c.feed(b"da"), 0);
    assert_eq!(c.feed(b"ta:ab"), 2);
    assert_eq!(c.feed(b"c\r\n\r\n"), 1);
    // Split after an `event: ping` line: its data stays non-content
    // until the blank line ends that event.
    let mut c = SseContent::default();
    assert_eq!(c.feed(b"event: ping\r\n"), 0);
    assert_eq!(c.feed(b"data: x\r\n"), 0);
    assert_eq!(c.feed(b"\r\ndata: y\n\n"), 2);
    assert_eq!(c.feed(b"event: message_delta\ndata: z\n\n"), 2);
}

/// Finding 5 end to end: through `timeline_body`, heartbeats produce
/// samples without `bytes` (so the reducer's `progress_age_ms` keeps
/// growing and `stream_silence` stays reachable) while real data
/// produces a byte sample dated at its last content byte.
#[tokio::test]
async fn timeline_body_reports_heartbeats_as_liveness_not_progress() {
    use crate::agent::worker_timeline::{Fields, Ids, Phase, TimelineWriter};
    use std::sync::{Arc, Mutex};
    let writer = TimelineWriter::default();
    let samples: Arc<Mutex<Vec<Fields>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = samples.clone();
    // Accept every sample (the real sink rate-limits to one per 30 s).
    let progress = move |_: &crate::agent::worker_timeline::SpanGuard, f: Fields| {
        sink.lock().unwrap().push(f);
        true
    };
    let chunks: Vec<Result<Bytes, StreamFault<String>>> = vec![
        Ok(Bytes::from_static(b"data: a\n\n")),
        Ok(Bytes::from_static(b": ping\n\n")),
        Ok(Bytes::from_static(b"event: ping\ndata: {}\n\n")),
    ];
    let (body, _span) = timeline_body_with(
        stream::iter(chunks),
        writer.span(Phase::Body, Ids::default(), None),
        progress,
    );
    let got: Vec<_> = body.collect().await;
    assert_eq!(got.len(), 3, "a pass-through");
    let samples = samples.lock().unwrap().clone();
    assert_eq!(samples.len(), 3);
    assert!(samples[0].bytes.is_some(), "real data is content progress");
    assert!(
        samples[1].bytes.is_none() && samples[1].quiet_ms.is_some(),
        "a comment is liveness only"
    );
    assert!(
        samples[2].bytes.is_none() && samples[2].quiet_ms.is_some(),
        "a ping event is liveness only"
    );
}

#[tokio::test]
async fn inner_errors_pass_through_unchanged() {
    let source = stream::iter([Err::<Bytes, _>("boom".to_string())]);
    let mut bytes = with_idle_timeout(source, Some(Duration::from_secs(5)));
    assert_eq!(bytes.next().await.unwrap().unwrap_err().to_string(), "boom");
}

#[tokio::test]
async fn disabling_idle_timeout_keeps_the_source_pending() {
    let mut bytes = with_idle_timeout(stream::pending::<Result<Bytes, String>>(), None);
    assert!(
        tokio::time::timeout(Duration::from_millis(30), bytes.next())
            .await
            .is_err()
    );
}

/// Helper: collect all events from an SseStream into a Vec<Result>.
async fn collect<S, E>(sse: SseStream<S, E>) -> Vec<Result<SseEvent, SseError>>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: fmt::Display,
{
    sse.collect().await
}

/// Helper: convert Vec<&str> chunks into a byte stream.
fn chunks(items: Vec<&'static str>) -> impl Stream<Item = Result<Bytes, String>> + Unpin {
    stream::iter(items.into_iter().map(|s| Ok(Bytes::from(s))))
}

/// Unwrap all Ok results from a Vec<Result<SseEvent, _>>.
fn unwrap_ok(v: Vec<Result<SseEvent, SseError>>) -> Vec<SseEvent> {
    v.into_iter().map(|r| r.unwrap()).collect()
}

/// One event that never completes within `max_event` bytes is a
/// stream error (and ends the stream), whether the bytes are one
/// endless line or many short `data:` lines.
#[tokio::test]
async fn event_over_the_cap_is_a_stream_error() {
    let line =
        stream::iter((0..64).map(|_| Ok::<_, String>(Bytes::from_static(b"xxxxxxxxxxxxxxxx"))));
    let mut sse = SseStream::with_max_event(
        stream::iter([Ok(Bytes::from_static(b"data: "))]).chain(line),
        100,
    );
    let err = sse.next().await.unwrap().unwrap_err();
    assert!(matches!(err, SseError::Stream(_)), "{err}");
    assert!(err.to_string().contains("larger than 100 bytes"), "{err}");
    assert!(
        sse.next().await.is_none(),
        "the stream ends after the error"
    );

    let lines =
        stream::iter((0..64).map(|_| Ok::<_, String>(Bytes::from_static(b"data: abcdefgh\n"))));
    let mut sse = SseStream::with_max_event(lines, 100);
    assert!(sse.next().await.unwrap().is_err());
}

/// Events under the cap pass, and the budget resets per event, so a
/// long stream of small events is unbounded in total.
#[tokio::test]
async fn cap_is_per_event_not_per_stream() {
    let evs =
        stream::iter((0..50).map(|_| Ok::<_, String>(Bytes::from_static(b"data: 0123456789\n\n"))));
    let got = unwrap_ok(collect(SseStream::with_max_event(evs, 40)).await);
    assert_eq!(got.len(), 50);
    assert_eq!(
        SseStream::new(chunks(vec![])).max_event,
        usize::MAX,
        "opt-in: MCP bounds its own input"
    );
}

#[tokio::test]
async fn parses_single_event() {
    let s = chunks(vec!["data: hello\n\n"]);
    let events = unwrap_ok(collect(SseStream::new(s)).await);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].data, "hello");
}

#[tokio::test]
async fn parses_multiple_events() {
    let s = chunks(vec![
        "data: {\"a\":1}\n\n",
        "data: {\"a\":2}\n\n",
        "data: [DONE]\n\n",
    ]);
    let events = unwrap_ok(collect(SseStream::new(s)).await);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].data, "{\"a\":1}");
    assert_eq!(events[1].data, "{\"a\":2}");
}

#[tokio::test]
async fn handles_chunk_split_mid_line() {
    // Line `data: hello` split across two chunks.
    let s = chunks(vec!["da", "ta: hel", "lo\n\n"]);
    let events = unwrap_ok(collect(SseStream::new(s)).await);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].data, "hello");
}

#[tokio::test]
async fn newline_arriving_alone_in_a_later_chunk_is_found() {
    // The scan resumes where it stopped, so the newline that is the
    // whole of a chunk (and one right after a drained line) must
    // still be seen.
    let s = chunks(vec![
        "data: a", "\n", "\n", "data: b", "\n", "\n", "da", "ta: c\n",
    ]);
    let events = unwrap_ok(collect(SseStream::new(s)).await);
    let data: Vec<_> = events.iter().map(|e| e.data.as_str()).collect();
    assert_eq!(data, ["a", "b", "c"]);
}

#[tokio::test]
async fn handles_chunk_split_mid_event() {
    // Two events split such that second line is in the next chunk.
    let s = chunks(vec!["data: first\nevent: foo\n\n", "data: second\n\n"]);
    let events = unwrap_ok(collect(SseStream::new(s)).await);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].data, "first");
    assert_eq!(events[1].data, "second");
}

#[tokio::test]
async fn done_terminates_stream() {
    let s = chunks(vec![
        "data: a\n\n",
        "data: b\n\n",
        "data: [DONE]\n\n",
        "data: c\n\n",
    ]);
    let events = unwrap_ok(collect(SseStream::new(s)).await);
    // c should not appear.
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].data, "a");
    assert_eq!(events[1].data, "b");
}

#[tokio::test]
async fn skips_non_data_lines() {
    // OpenAI's actual stream format has fields like:
    //   data: {...}\n\n
    // but the parser must also tolerate `event:` and `id:` lines.
    let s = chunks(vec![
        "event: message\n",
        "data: {\"x\":1}\n",
        "id: 42\n",
        "\n", // event boundary
    ]);
    let events = unwrap_ok(collect(SseStream::new(s)).await);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].data, "{\"x\":1}");
}

#[tokio::test]
async fn crlf_line_endings() {
    let s = chunks(vec!["data: hello\r\n\r\n"]);
    let events = unwrap_ok(collect(SseStream::new(s)).await);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].data, "hello");
}

#[tokio::test]
async fn empty_stream_yields_no_events() {
    let s = chunks(vec![]);
    let events = unwrap_ok(collect(SseStream::new(s)).await);
    assert!(events.is_empty());
}

/// Helper: the `data` of every event, in order.
async fn data_of(items: Vec<&'static str>) -> Vec<String> {
    unwrap_ok(collect(SseStream::new(chunks(items))).await)
        .into_iter()
        .map(|e| e.data)
        .collect()
}

/// Helper: the `data` of every event from raw byte chunks.
async fn data_of_bytes(items: Vec<Vec<u8>>) -> Vec<String> {
    let s = stream::iter(items.into_iter().map(|b| Ok::<_, String>(Bytes::from(b))));
    unwrap_ok(collect(SseStream::new(s)).await)
        .into_iter()
        .map(|e| e.data)
        .collect()
}

#[tokio::test]
async fn data_with_and_without_the_space_after_the_colon() {
    assert_eq!(data_of(vec!["data:x\n\n"]).await, ["x"]);
    assert_eq!(data_of(vec!["data: x\n\n"]).await, ["x"]);
}

#[tokio::test]
async fn only_one_leading_space_is_stripped() {
    assert_eq!(data_of(vec!["data:  x\n\n"]).await, [" x"]);
    assert_eq!(data_of(vec!["data:   \n\n"]).await, ["  "]);
    // Trailing space is data too.
    assert_eq!(data_of(vec!["data: x \n\n"]).await, ["x "]);
}

#[tokio::test]
async fn several_data_lines_are_one_event_joined_with_newline() {
    assert_eq!(
        data_of(vec!["data: {\ndata:   \"a\": 1\ndata: }\n\n"]).await,
        ["{\n  \"a\": 1\n}"]
    );
    // The event ends at the blank line, not before it.
    assert_eq!(
        data_of(vec!["data: a\n", "data: b\n", "\n", "data: c\n\n"]).await,
        ["a\nb", "c"]
    );
}

#[tokio::test]
async fn an_empty_data_line_still_contributes_a_line() {
    assert_eq!(
        data_of(vec!["data: a\ndata:\ndata: b\n\n"]).await,
        ["a\n\nb"]
    );
    assert_eq!(data_of(vec!["data:\n\n"]).await, [""]);
}

#[tokio::test]
async fn a_field_with_no_colon_is_the_field_name_with_an_empty_value() {
    // `data` alone is an empty data line; `event` alone is ignored.
    assert_eq!(data_of(vec!["data\n\n"]).await, [""]);
    assert_eq!(data_of(vec!["data: a\ndata\n\n"]).await, ["a\n"]);
    assert_eq!(data_of(vec!["event\ndata: a\n\n"]).await, ["a"]);
}

#[tokio::test]
async fn other_fields_and_comments_between_data_lines_do_not_leak() {
    assert_eq!(
        data_of(vec![
            ": hello\nevent: message\nid: 7\ndata: a\nretry: 1000\n: mid\ndata: b\nevent: x\n\n"
        ])
        .await,
        ["a\nb"]
    );
    // Names that merely start with `data` are other fields.
    assert_eq!(
        data_of(vec!["database: no\ndata_x: no\ndata: yes\n\n"]).await,
        ["yes"]
    );
    // A comment that looks like a data line is still a comment.
    assert_eq!(data_of(vec![":data: no\ndata: yes\n\n"]).await, ["yes"]);
}

#[tokio::test]
async fn an_event_with_no_data_lines_yields_nothing() {
    assert!(data_of(vec!["event: ping\nid: 1\nretry: 5\n\n"])
        .await
        .is_empty());
    assert!(data_of(vec![": keep-alive\n\n", "\n\n\n"]).await.is_empty());
    // ... and does not eat the event after it, nor carry its fields over.
    assert_eq!(data_of(vec!["event: ping\n\n", "data: a\n\n"]).await, ["a"]);
}

#[tokio::test]
async fn every_line_ending_works_alone_and_mixed() {
    for wire in [
        "data: a\ndata: b\n\ndata: c\n\n",
        "data: a\r\ndata: b\r\n\r\ndata: c\r\n\r\n",
        "data: a\rdata: b\r\rdata: c\r\r",
        "data: a\r\ndata: b\n\rdata: c\r\n\n",
    ] {
        assert_eq!(data_of(vec![wire]).await, ["a\nb", "c"], "{wire:?}");
    }
}

#[tokio::test]
async fn crlf_split_between_chunks_is_one_line_ending() {
    // `\r` ends a line; the `\n` that starts the next chunk belongs to
    // it and must not read as a blank line (which would cut the event).
    assert_eq!(
        data_of(vec![
            "data: a\r",
            "\ndata: b\r",
            "\n\r",
            "\n",
            "data: c\r\n\r\n"
        ])
        .await,
        ["a\nb", "c"]
    );
}

#[tokio::test]
async fn every_split_point_gives_the_same_events() {
    let wire = "event: m\r\nid: 1\r\ndata: {\r\ndata:  \"a\": 1\r\ndata: }\r\n\r\n: c\rdata:b\r\rdata: [DONE]\n\n";
    let want = ["{\n \"a\": 1\n}", "b"];
    for cut in 0..=wire.len() {
        let (a, b) = wire.as_bytes().split_at(cut);
        assert_eq!(
            data_of_bytes(vec![a.to_vec(), b.to_vec()]).await,
            want,
            "cut at {cut}"
        );
    }
    // And one byte at a time.
    let bytes = wire.bytes().map(|b| vec![b]).collect();
    assert_eq!(data_of_bytes(bytes).await, want);
}

#[tokio::test]
async fn done_is_matched_on_the_whole_event() {
    assert_eq!(
        data_of(vec!["data:[DONE]\n\ndata: x\n\n"]).await,
        Vec::<String>::new()
    );
    // `[DONE]` as one line of several is data, not the sentinel.
    assert_eq!(
        data_of(vec!["data: a\ndata: [DONE]\n\n"]).await,
        ["a\n[DONE]"]
    );
    assert_eq!(
        data_of(vec!["data: a\n\ndata: [DONE]\r\n\r\ndata: x\n\n"]).await,
        ["a"]
    );
}

#[tokio::test]
async fn an_event_cut_off_by_the_end_of_the_stream_is_still_delivered() {
    // Lenient on purpose (the parser always did this): a server that
    // closes without the final blank line loses nothing.
    assert_eq!(data_of(vec!["data: a\n\ndata: b"]).await, ["a", "b"]);
    assert_eq!(data_of(vec!["data: a\ndata: b\n"]).await, ["a\nb"]);
    assert_eq!(data_of(vec!["data: [DONE]"]).await, Vec::<String>::new());
    assert!(data_of(vec!["event: x\n"]).await.is_empty());
}

#[tokio::test]
async fn a_line_that_is_not_utf8_is_skipped_not_fatal() {
    let got = data_of_bytes(vec![b"data: a\n\xff\xfe: x\ndata: b\n\n".to_vec()]).await;
    assert_eq!(got, ["a\nb"]);
}

#[tokio::test]
async fn stream_error_propagates() {
    let s = stream::iter(vec![
        Ok::<_, String>(Bytes::from("data: ok\n\n")),
        Err("connection lost".to_string()),
        Ok(Bytes::from("data: never\n\n")), // never reached if we terminate
    ]);
    let mut sse = SseStream::new(s);
    let mut events = Vec::new();
    while let Some(item) = sse.next().await {
        match item {
            Ok(ev) => events.push(ev),
            Err(_) => break,
        }
    }
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].data, "ok");
}
