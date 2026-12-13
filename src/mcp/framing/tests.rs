use super::*;
use tokio::io::{AsyncWriteExt, BufReader};

async fn lines(input: &[u8], max: usize, partial: Partial) -> Vec<String> {
    let mut reader = BufReader::new(input);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    loop {
        match read_line(&mut reader, &mut buf, max, partial)
            .await
            .unwrap()
        {
            Line::Eof => return out,
            Line::TooLong => {
                out.push("<too long>".to_string());
                return out;
            }
            Line::Text(t) => out.push(t),
        }
    }
}

#[tokio::test]
async fn lines_are_trimmed_and_blank_lines_skipped() {
    let got = lines(b"  a \r\n\n\r\nb\n", 64, Partial::Discard).await;
    assert_eq!(got, vec!["a", "b"]);
}

#[tokio::test]
async fn a_final_line_without_a_newline_is_dropped_or_kept_on_request() {
    assert_eq!(lines(b"a\nb", 64, Partial::Discard).await, vec!["a"]);
    assert_eq!(lines(b"a\nb", 64, Partial::Keep).await, vec!["a", "b"]);
}

#[tokio::test]
async fn a_line_at_the_limit_passes_and_one_over_does_not() {
    // `max` counts the newline, as both callers always have.
    assert_eq!(lines(b"abc\n", 4, Partial::Discard).await, vec!["abc"]);
    assert_eq!(
        lines(b"abcd\n", 4, Partial::Discard).await,
        vec!["<too long>"]
    );
    assert_eq!(lines(b"abcde", 4, Partial::Keep).await, vec!["<too long>"]);
}

/// The bug this module exists for: a peer that never sends a
/// newline and never closes. An unbounded `read_until` would wait
/// forever, buffering everything; the bounded one returns
/// `TooLong` as soon as `max + 1` bytes are in.
#[tokio::test]
async fn an_endless_line_returns_too_long_instead_of_reading_forever() {
    let (mut tx, rx) = tokio::io::duplex(64 * 1024);
    let writer = tokio::spawn(async move {
        let chunk = vec![b'x'; 8 * 1024];
        // Far more than `max`, and the pipe is never closed.
        while tx.write_all(&chunk).await.is_ok() {}
    });
    let mut reader = BufReader::new(rx);
    let mut buf = Vec::new();
    let max = 100 * 1024;
    let got = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        read_line(&mut reader, &mut buf, max, Partial::Keep),
    )
    .await
    .expect("read_line kept reading past the limit");
    assert!(matches!(got.unwrap(), Line::TooLong));
    assert_eq!(buf.len(), max + 1, "held more than max + 1 bytes");
    writer.abort();
}

#[tokio::test]
async fn skipping_resynchronises_on_the_next_line() {
    let mut input = vec![b'y'; 10_000];
    input.extend_from_slice(b"\nnext\n");
    let mut reader = BufReader::with_capacity(512, &input[..]);
    let mut buf = Vec::new();
    assert!(matches!(
        read_line(&mut reader, &mut buf, 100, Partial::Keep)
            .await
            .unwrap(),
        Line::TooLong
    ));
    assert!(skip_rest_of_line(&mut reader).await.unwrap());
    match read_line(&mut reader, &mut buf, 100, Partial::Keep)
        .await
        .unwrap()
    {
        Line::Text(t) => assert_eq!(t, "next"),
        _ => panic!("lost the line after the overlong one"),
    }
    assert!(!skip_rest_of_line(&mut reader).await.unwrap());
}
