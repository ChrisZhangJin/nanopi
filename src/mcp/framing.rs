//! Newline-delimited framing shared by the stdio transport and the
//! parent↔child channel (`mcp::ipc`).
//!
//! The one rule everything here exists to enforce: **a read is bounded
//! before it happens, not checked after.** `read_until` alone buffers
//! until it sees a newline, so checking the length afterwards lets a
//! peer that never sends one grow the buffer without limit. Every read
//! goes through `take(max + 1)`, so at most `max + 1` bytes are ever
//! held for one line.

use std::io;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

/// One decoded line.
pub(crate) enum Line {
    Eof,
    /// More than `max` bytes arrived without a newline. The excess is
    /// still unread; see [`skip_rest_of_line`] to resynchronise.
    TooLong,
    Text(String),
}

/// What to do with a last line that ends at EOF with no newline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Partial {
    /// Treat it as EOF: a message cut off by the peer dying is not a
    /// message. The ipc channel's rule.
    Discard,
    /// Deliver it. A stdio server that exits right after its last write
    /// often omits the newline, and that write is usually the reply.
    Keep,
}

/// One raw frame, held in the caller's buffer.
pub(crate) enum Frame {
    Eof,
    TooLong,
    /// `buf` holds the line, trailing `\n` included when there was one.
    Line,
}

/// Read one line into `buf` (cleared first), holding at most `max`
/// bytes of it. No trimming and no skipping of blank lines; see
/// [`read_line`] for that.
pub(crate) async fn read_frame<R>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
    partial: Partial,
) -> io::Result<Frame>
where
    R: AsyncBufRead + Unpin,
{
    buf.clear();
    let n = (&mut *reader)
        .take(max as u64 + 1)
        .read_until(b'\n', buf)
        .await?;
    if n == 0 {
        return Ok(Frame::Eof);
    }
    if buf.len() > max {
        return Ok(Frame::TooLong);
    }
    if buf.last() != Some(&b'\n') && partial == Partial::Discard {
        return Ok(Frame::Eof);
    }
    Ok(Frame::Line)
}

/// Read one non-empty line, trimmed and lossily decoded, holding at
/// most `max` bytes of it. Lossy rather than strict so one bad byte
/// costs that line, not the connection.
pub(crate) async fn read_line<R>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
    partial: Partial,
) -> io::Result<Line>
where
    R: AsyncBufRead + Unpin,
{
    loop {
        match read_frame(reader, buf, max, partial).await? {
            Frame::Eof => return Ok(Line::Eof),
            Frame::TooLong => return Ok(Line::TooLong),
            Frame::Line => {
                let text = String::from_utf8_lossy(buf);
                let text = text.trim();
                if !text.is_empty() {
                    return Ok(Line::Text(text.to_string()));
                }
            }
        }
    }
}

/// Consume and discard input up to and including the next newline (or
/// EOF), without buffering it. For a reader that chose to drop an
/// overlong line and keep going. Returns `false` if EOF came first.
pub(crate) async fn skip_rest_of_line<R>(reader: &mut R) -> io::Result<bool>
where
    R: AsyncBufRead + Unpin,
{
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(false);
        }
        match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => {
                reader.consume(i + 1);
                return Ok(true);
            }
            None => {
                let len = chunk.len();
                reader.consume(len);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncWriteExt, BufReader};

    async fn lines(input: &[u8], max: usize, partial: Partial) -> Vec<String> {
        let mut reader = BufReader::new(input);
        let mut buf = Vec::new();
        let mut out = Vec::new();
        loop {
            match read_line(&mut reader, &mut buf, max, partial).await.unwrap() {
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
        assert_eq!(lines(b"abcd\n", 4, Partial::Discard).await, vec!["<too long>"]);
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
            read_line(&mut reader, &mut buf, 100, Partial::Keep).await.unwrap(),
            Line::TooLong
        ));
        assert!(skip_rest_of_line(&mut reader).await.unwrap());
        match read_line(&mut reader, &mut buf, 100, Partial::Keep).await.unwrap() {
            Line::Text(t) => assert_eq!(t, "next"),
            _ => panic!("lost the line after the overlong one"),
        }
        assert!(!skip_rest_of_line(&mut reader).await.unwrap());
    }
}
