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
mod tests;
