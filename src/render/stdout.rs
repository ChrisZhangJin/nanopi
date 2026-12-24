//! Plain stdout renderer — collects text deltas and prints to stdout
//! with green color for assistant text. No TUI, no alt-screen.

use std::io::{self, Write};

use crate::event::AgentEvent;

/// How much of a tool call's arguments to echo on the `[tool_call: …]`
/// line. Enough for a full-ish shell command, short enough to stay one
/// line in a log.
const MAX_ARG_PREVIEW: usize = 160;

/// How much of a FAILED tool's output to echo. Only errors get this
/// treatment: a `[bash ✗ 46 bytes]` marker tells you something broke
/// but not what, which is useless in a captured log — the failure text
/// is the whole point. Successful output stays a byte count because the
/// model already acted on it.
const MAX_ERROR_ECHO: usize = 1200;

/// Hex chars of a `call_xxxxxxxx…` id kept in the log. Long enough to
/// pair a result with its call and to `grep` the full id out of the
/// session JSONL, short enough not to dominate the line — the raw ids
/// are 24 hex chars and appeared on two lines each.
const CALL_ID_HEX: usize = 8;

/// Abbreviate a tool-call id for display, preserving any `call_` prefix
/// so the shortened form is still recognizable (and greppable) as one.
fn short_call_id(id: &str) -> String {
    let (prefix, hex) = match id.strip_prefix("call_") {
        Some(rest) => ("call_", rest),
        None => ("", id),
    };
    let head: String = hex.chars().take(CALL_ID_HEX).collect();
    format!("{prefix}{head}")
}

/// Strip the wrapper prefixes the tool layer stacks onto every failure
/// (`tool error: ` from the agent loop, `execution failed: ` from
/// `ToolError::Execution`). Both are pure boilerplate next to a `✗`,
/// and together they cost 30 columns before the real message starts.
/// The *informative* variants — `invalid arguments:`, `io error:`,
/// `tool not found:` — are deliberately left intact.
fn strip_error_boilerplate(content: &str) -> &str {
    let s = content
        .strip_prefix("tool error: ")
        .unwrap_or(content)
        .trim_start();
    s.strip_prefix("execution failed: ").unwrap_or(s)
}

/// One-line summary of a tool call's arguments — the bit you need when
/// a call fails: which command, which file, which pattern. Falls back
/// to compact JSON for tools without a well-known "subject" field.
fn arg_preview(tool_name: &str, args: &serde_json::Value) -> String {
    let s = |k: &str| args.get(k).and_then(|v| v.as_str());
    let raw = match tool_name {
        "bash" => s("command").map(str::to_owned),
        "read" | "write" | "edit" | "ls" => s("path").map(str::to_owned),
        "grep" | "find" => s("pattern").map(|p| match s("path") {
            Some(base) => format!("{p}  in {base}"),
            None => p.to_owned(),
        }),
        "agent" => crate::render::agent_preview(args),
        _ => None,
    }
    .unwrap_or_else(|| args.to_string());
    collapse_ws_truncate(&raw, MAX_ARG_PREVIEW)
}

/// Flatten to one line and cap at `max_chars`, marking the cut with `…`
/// so a truncated preview is never mistaken for the whole value.
fn collapse_ws_truncate(s: &str, max_chars: usize) -> String {
    let one_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= max_chars {
        return one_line;
    }
    let head: String = one_line.chars().take(max_chars).collect();
    format!("{head}…")
}

/// Render a failed tool's output.
///
/// A single-line error rides on the marker line itself — the common case
/// (`No such file or directory`) shouldn't cost two lines. Anything
/// multi-line gets a `↳` gutter block instead, because compiler errors
/// and stack traces are unreadable flattened. Returns
/// `(inline_suffix, block)`; exactly one is ever non-empty.
fn error_body(content: &str) -> (String, String) {
    let body = strip_error_boilerplate(content).trim_end();
    let truncated: String = body.chars().take(MAX_ERROR_ECHO).collect();
    let dropped = body.len().saturating_sub(truncated.len());

    let mut lines = truncated.lines();
    let first = lines.next().unwrap_or_default();
    if dropped == 0 && lines.next().is_none() {
        return (format!(" {first}"), String::new());
    }

    let mut block = String::new();
    for line in truncated.lines() {
        block.push_str("  ↳ ");
        block.push_str(line);
        block.push('\n');
    }
    if dropped > 0 {
        block.push_str(&format!("  ↳ …({dropped} more bytes truncated)\n"));
    }
    (String::new(), block)
}

pub struct StdoutRenderer {
    buffer: String,
    /// True when the last thing written was a thinking chunk.
    ///
    /// Reasoning arrives as deltas with no trailing newline, so the
    /// first token of the actual answer landed on the same line:
    /// `That's a simple greeting.Hello, Tom! — from my-plugin`. The
    /// two are different kinds of text — one is the model musing, one
    /// is its reply — and in `-p` mode dim styling is the only thing
    /// separating them, which is nothing at all once the output is
    /// piped or the terminal drops SGR.
    after_thinking: bool,
    /// True while the sticky assistant color opened by `Start` is still
    /// in effect.
    ///
    /// Every other arm here ends with `\x1b[0m`, which resets that color
    /// along with its own. `Start` opening the color exactly once and
    /// letting it ride therefore only held for a turn with nothing in it
    /// but text — the moment any reasoning, tool call, or compaction
    /// marker went out, the rest of the reply fell back to the
    /// terminal's default foreground. Tracking it explicitly means each
    /// arm can reset freely and `TextDelta` re-arms when it has to.
    color_armed: bool,
}

impl StdoutRenderer {
    pub fn new() -> Self {
        Self {
            buffer: String::new(),
            after_thinking: false,
            color_armed: false,
        }
    }

    /// Render one AgentEvent to stdout.
    pub fn render(&mut self, event: &AgentEvent) -> io::Result<()> {
        let stdout = io::stdout();
        let mut out = stdout.lock();
        self.render_to(&mut out, event)
    }

    /// Render one AgentEvent into an arbitrary sink.
    ///
    /// Exists so tests can assert the actual bytes. Everything in `-p`
    /// mode is bytes on a pipe — the separator between reasoning and
    /// reply, the `\n` a tool marker opens with, whether a newline is
    /// emitted once or per delta — and none of that is observable by
    /// inspecting the renderer's fields. `render` stays the caller's
    /// entry point so `mode::print` is unaffected.
    fn render_to<W: Write>(&mut self, out: &mut W, event: &AgentEvent) -> io::Result<()> {
        let out = &mut *out;
        // Every arm below except these two ends with `\x1b[0m`, so the
        // sticky assistant color is gone by the time it returns. Say so
        // once here rather than trusting nine arms to each remember.
        if !matches!(
            event,
            AgentEvent::Start { .. } | AgentEvent::ReplyStart { .. } | AgentEvent::TextDelta { .. }
        ) {
            self.color_armed = false;
        }
        match event {
            AgentEvent::ChatCommitted | AgentEvent::ReplyStart { .. } => {}
            // Print mode never sends a `ManualSteer` marker (there is
            // no keyboard), so there is no pending area to redraw
            // from — and the text is already in the transcript the
            // session replay shows. Nothing to print.
            AgentEvent::SteerTaken { .. } => {}
            AgentEvent::Start { .. } => {
                // Begin green text.
                write!(out, "\x1b[1;32m")?;
                self.color_armed = true;
            }
            AgentEvent::TextDelta { text, .. } => {
                // Break the line the reasoning left open. Only on the
                // first chunk after thinking — inside the answer,
                // deltas must concatenate exactly as they arrive, or
                // every token boundary becomes a line break.
                if std::mem::take(&mut self.after_thinking) {
                    writeln!(out)?;
                }
                if !self.color_armed {
                    write!(out, "\x1b[1;32m")?;
                    self.color_armed = true;
                }
                self.buffer.push_str(text);
                write!(out, "{}", text)?;
                out.flush()?;
            }
            AgentEvent::ThinkingDelta { text, .. } => {
                // Subtle gray, dim. Reset FIRST: `Start` leaves a
                // sticky `1;32` open, and `2m` merely adds to it, so
                // the first reasoning delta of a turn came out bold
                // green while every later one — arriving after this
                // arm's own trailing reset had cleared the green —
                // came out dim. Same event, two colors, split at an
                // arbitrary SSE chunk boundary. Opening with a reset
                // makes each delta self-contained.
                write!(out, "\x1b[0m\x1b[2m{}\x1b[0m", text)?;
                self.after_thinking = true;
                out.flush()?;
            }
            AgentEvent::ToolCall { call, .. } => {
                // The arg preview is what makes a later failure legible:
                // `[tool_call: bash call_92c4…]` alone never said WHICH
                // command was about to run.
                // The marker's own leading `\n` already closes any
                // open thinking line, so drop the flag rather than
                // letting it add a blank one after the result.
                self.after_thinking = false;
                let preview = arg_preview(&call.name, &call.arguments);
                write!(
                    out,
                    "\x1b[33m\n[{} {}]{}\x1b[0m\n",
                    call.name,
                    short_call_id(&call.id),
                    if preview.is_empty() {
                        String::new()
                    } else {
                        format!(" {preview}")
                    }
                )?;
                out.flush()?;
            }
            AgentEvent::ToolCallRewritten {
                call_id,
                tool_name,
                arguments,
            } => {
                // `-p` printed the original marker the moment the
                // provider emitted the call, so unlike the TUI it
                // cannot be corrected in place — say so on its own
                // line instead.
                self.after_thinking = false;
                write!(
                    out,
                    "\x1b[33m[{} ↻ {}] {}\x1b[0m\n",
                    tool_name,
                    short_call_id(call_id),
                    arg_preview(tool_name, arguments)
                )?;
                out.flush()?;
            }
            AgentEvent::ToolResult {
                call_id,
                tool_name,
                content,
                is_error,
                elapsed_ms,
            } => {
                // `[bash → call_92c4bda9  794 bytes  32ms]` on success,
                // `[bash ✗ call_92c4bda9  32ms] <why>` on failure —
                // colored by outcome. The id pairs the result with its
                // call: the model batches calls, so marker order alone
                // doesn't say which one this answers.
                let (sep, color) = if *is_error {
                    ("✗", "\x1b[31m")
                } else {
                    ("→", "\x1b[2m")
                };
                let took = if *elapsed_ms < 1000 {
                    format!("{}ms", elapsed_ms)
                } else {
                    format!("{:.1}s", *elapsed_ms as f64 / 1000.0)
                };
                // A byte count is meaningful for output the model
                // consumed and we don't show; on a failure the message
                // itself follows, so the count is just noise.
                if *is_error {
                    let (inline, block) = error_body(content);
                    write!(
                        out,
                        "{color}[{} {} {}  {}]{}\x1b[0m\n{}",
                        tool_name,
                        sep,
                        short_call_id(call_id),
                        took,
                        inline,
                        block,
                    )?;
                } else {
                    write!(
                        out,
                        "{color}[{} {} {}  {} bytes  {}]\x1b[0m\n",
                        tool_name,
                        sep,
                        short_call_id(call_id),
                        content.len(),
                        took
                    )?;
                }
                out.flush()?;
            }
            AgentEvent::Done { .. } => {
                // Trailing newline ensures the next terminal write (e.g. a
                // `> ` prompt) starts on a fresh row instead of
                // overwriting the last chunk of assistant text.
                write!(out, "\x1b[0m\n")?;
                out.flush()?;
            }
            AgentEvent::Error { error } => {
                write!(out, "\x1b[31m\n[error: {}]\x1b[0m\n", error)?;
                out.flush()?;
            }
            AgentEvent::CompactionStart { reason } => {
                write!(out, "\x1b[2m\n[compacting context ({})…]\x1b[0m\n", reason)?;
                out.flush()?;
            }
            AgentEvent::CompactionEnd {
                replaced_count,
                used_llm,
                chars_before,
                chars_after,
                usage,
            } => {
                let via = if *used_llm { "summary" } else { "truncation" };
                let tokens_before = chars_before / 4;
                let tokens_after = chars_after / 4;
                let savings_pct = if *chars_before > 0 {
                    ((chars_before - chars_after) * 100) / chars_before
                } else {
                    0
                };
                write!(
                    out,
                    "\x1b[2m[compacted {} messages via {} · {}→{} tokens (-{}%)]\x1b[0m\n",
                    replaced_count,
                    via,
                    crate::models::fmt_tokens(tokens_before as u32),
                    crate::models::fmt_tokens(tokens_after as u32),
                    savings_pct
                )?;
                // Separate notice for the summarization call's own
                // billed usage, matching PI's "Compaction: N tokens
                // billed" (no cost suffix — nanopi has no pricing table).
                if let Some(u) = usage {
                    let billed = u.input_tokens
                        + u.output_tokens
                        + u.cache_read_tokens
                        + u.cache_write_tokens;
                    write!(
                        out,
                        "\x1b[33mCompaction: {} tokens billed\x1b[0m\n",
                        crate::models::fmt_tokens(billed)
                    )?;
                }
                out.flush()?;
            }
            AgentEvent::SkillInvocation { name, .. } => {
                write!(out, "\x1b[2m[skill: {}]\x1b[0m\n", name)?;
                out.flush()?;
            }
        }
        Ok(())
    }
}

impl Default for StdoutRenderer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
