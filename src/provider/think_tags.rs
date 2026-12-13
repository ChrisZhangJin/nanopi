//! Splits a LEADING `<think>…</think>` block inlined in OpenAI-compat
//! `delta.content` text into `Text` / `Think` segments, streaming-safe
//! across arbitrary chunk boundaries.
//!
//! `<think>…</think>` is not an OpenAI wire feature — it's a model-level
//! convention (R1 and its distills, QwQ, GLM, etc.) that gets served
//! through any OpenAI-compatible endpoint: ollama, vLLM, DeepSeek direct,
//! gateways. Some endpoints lift it into `reasoning_content`; many pass
//! it straight through in `content`. Left alone, that text prints as
//! ordinary reply text and pollutes `assistant_text`, the session
//! transcript, and `--output json`.
//!
//! # The position rule
//!
//! Only a **leading** `<think>` block counts as reasoning. Leading means:
//! nothing but whitespace has been emitted as ordinary text in this
//! stream before the opener. R1-lineage reasoning is always the first
//! thing in the message — that's the output format. A model *discussing*
//! the tag (explaining prompt formats, writing it inside a code fence)
//! produces it mid-answer, after some other text — so position
//! discriminates the two cases far more accurately than a vendor
//! allowlist, is vendor-independent, and needs no maintenance as vendors
//! come and go.
//!
//! Consequences, deliberate:
//! - A `<think>` opener appearing after any non-whitespace text is
//!   literal text, not a thinking block — including a second block after
//!   a first one closed. Once the leading window is over, it's over for
//!   the rest of the stream.
//! - Leading whitespace before the opener does not defeat the rule
//!   (`"\n\n<think>…"` still counts as leading).
//! - A nested opener while already inside a (leading) block is literal
//!   thinking content; the first `</think>` closes it.
//!
//! This splitter never drops a byte: an unclosed tag or a partial
//! delimiter prefix at end of stream is flushed via
//! [`InlineThinkSplitter::finish`].
//!
//! Residual failure mode: a model whose reasoning block arrives after
//! some other text (rare, but observed on flaky gateways that prepend a
//! stray token) degrades to the old behavior — it renders literally
//! instead of as a thinking block. That's an accepted, narrow cost: a
//! fence-aware / vendor-aware parser would need to guess intent, which
//! is itself a source of silent loss (see the `mere_mention_of_tag_*`→
//! now-literal history in this file's tests).

const OPEN: &str = "<think>";
const CLOSE: &str = "</think>";

/// One classified span of streamed text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    Text(String),
    Think(String),
}

impl Segment {
    /// The inner string, regardless of variant. Handy for building the
    /// no-loss round-trip assertion in tests.
    #[cfg(test)]
    fn as_str(&self) -> &str {
        match self {
            Segment::Text(s) => s,
            Segment::Think(s) => s,
        }
    }
}

/// Streaming state machine that recognizes a LEADING `<think>` /
/// `</think>` pair across arbitrary chunk boundaries.
///
/// Holds a `carry` buffer containing any bytes not yet safely classified
/// (either because they might be the start of a delimiter, or because a
/// full delimiter has not yet arrived). The carry is bounded by
/// `CLOSE.len()` — the longer of the two delimiters — so it never grows
/// with total stream length (see T-L1S-01).
///
/// `leading` tracks whether a block may still start: true until either
/// non-whitespace text is emitted outside a block, or a block has
/// already opened and closed once. See the module docs for the full
/// position rule.
#[derive(Debug)]
pub struct InlineThinkSplitter {
    carry: String,
    inside: bool,
    leading: bool,
}

impl Default for InlineThinkSplitter {
    fn default() -> Self {
        Self::new()
    }
}

impl InlineThinkSplitter {
    pub fn new() -> Self {
        Self {
            carry: String::new(),
            inside: false,
            leading: true,
        }
    }

    /// Feed one SSE content delta; returns zero or more complete segments.
    /// Any trailing partial-tag prefix is retained internally.
    pub fn push(&mut self, chunk: &str) -> Vec<Segment> {
        if chunk.is_empty() {
            return Vec::new();
        }
        self.carry.push_str(chunk);
        self.drain(false)
    }

    /// End of stream: emit everything still buffered. Never drops bytes.
    pub fn finish(&mut self) -> Vec<Segment> {
        self.drain(true)
    }

    /// Core scan loop. When `flush_all` is true (end of stream), any
    /// remaining carry is emitted outright instead of held back as a
    /// possible partial delimiter prefix.
    fn drain(&mut self, flush_all: bool) -> Vec<Segment> {
        let mut out = Vec::new();
        loop {
            if self.inside {
                // Already inside a (leading) block: only CLOSE matters.
                if let Some(idx) = self.carry.find(CLOSE) {
                    let before = self.carry[..idx].to_string();
                    if !before.is_empty() {
                        out.push(Segment::Think(before));
                    }
                    self.carry = self.carry[idx + CLOSE.len()..].to_string();
                    self.inside = false;
                    // The leading window is over: one block has now run
                    // to completion, so no future opener — however much
                    // whitespace precedes it — is ever leading again.
                    self.leading = false;
                    continue;
                }
                if flush_all {
                    if !self.carry.is_empty() {
                        let text = std::mem::take(&mut self.carry);
                        out.push(Segment::Think(text));
                    }
                } else {
                    let keep = longest_prefix_suffix(&self.carry, CLOSE);
                    let split_at = self.carry.len() - keep;
                    if split_at > 0 {
                        let emit = self.carry[..split_at].to_string();
                        if !emit.is_empty() {
                            out.push(Segment::Think(emit));
                        }
                        self.carry = self.carry[split_at..].to_string();
                    }
                }
                break;
            }

            if !self.leading {
                // Past the leading window (either a block already ran,
                // or non-whitespace text already went out): `<think>` is
                // now indistinguishable from any other literal substring.
                // Flush verbatim, no delimiter scanning at all.
                if !self.carry.is_empty() {
                    let text = std::mem::take(&mut self.carry);
                    out.push(Segment::Text(text));
                }
                break;
            }

            // Still eligible for a leading block: look for the opener.
            if let Some(idx) = self.carry.find(OPEN) {
                let before_is_whitespace =
                    self.carry[..idx].chars().all(char::is_whitespace);
                if before_is_whitespace {
                    let before = self.carry[..idx].to_string();
                    if !before.is_empty() {
                        out.push(Segment::Text(before));
                    }
                    self.carry = self.carry[idx + OPEN.len()..].to_string();
                    self.inside = true;
                    continue;
                }
                // Non-whitespace precedes this opener: the stream can
                // never start a leading block. Disarm and reprocess —
                // the `!self.leading` branch above will flush
                // everything, including this `<think>`, as literal text.
                self.leading = false;
                continue;
            }

            // No full opener yet. Emit anything that can't possibly be
            // a delimiter prefix; hold back the rest. If what we emit
            // contains non-whitespace, the leading window is over.
            if flush_all {
                if !self.carry.is_empty() {
                    let text = std::mem::take(&mut self.carry);
                    if !text.chars().all(char::is_whitespace) {
                        self.leading = false;
                    }
                    out.push(Segment::Text(text));
                }
            } else {
                let keep = longest_prefix_suffix(&self.carry, OPEN);
                let split_at = self.carry.len() - keep;
                if split_at > 0 {
                    let emit = self.carry[..split_at].to_string();
                    if !emit.is_empty() {
                        if !emit.chars().all(char::is_whitespace) {
                            self.leading = false;
                        }
                        out.push(Segment::Text(emit));
                    }
                    self.carry = self.carry[split_at..].to_string();
                }
            }
            break;
        }
        out
    }
}

/// Length (in bytes) of the longest suffix of `s` that is also a proper
/// prefix of `delim`. Used to decide how much of the carry buffer might
/// still turn into a delimiter as more chunks arrive, so we hold it back
/// rather than emitting it prematurely.
///
/// Operates on char boundaries: candidate suffix lengths are chosen from
/// `s`'s `char_indices`, so a multi-byte character is never split.
fn longest_prefix_suffix(s: &str, delim: &str) -> usize {
    // Only need to consider suffixes up to delim.len() - 1 bytes long
    // (a full match would have been caught by `find` already).
    let max_len = delim.len().saturating_sub(1);
    // Walk char boundaries from the end, longest candidate first.
    let boundaries: Vec<usize> = s
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(s.len()))
        .collect();
    for &start in boundaries.iter().rev() {
        let suffix = &s[start..];
        if suffix.len() > max_len {
            continue;
        }
        if suffix.is_empty() {
            continue;
        }
        if delim.starts_with(suffix) {
            return suffix.len();
        }
    }
    0
}

#[cfg(test)]
mod tests;
