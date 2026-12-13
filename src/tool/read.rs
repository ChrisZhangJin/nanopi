//! `read` tool — reads a file with optional offset/limit.
//!
//! Text files: returns content as UTF-8 lines with offset/limit slicing.
//!
//! Image files (PNG / JPEG / GIF / WebP, detected by magic bytes): base64-
//! encodes the raw bytes and attaches them as a multimodal image block on
//! the ToolOutput. The Anthropic adapter forwards these into the next
//! request as `{"type":"image","source":{"type":"base64",...}}`. Vision
//! gating (see `agent::thinking::supports_vision`) strips the image on
//! text-only models and leaves a placeholder message instead.
//!
//! Path resolution: relative paths resolve against `ctx.cwd`. Absolute
//! paths may point outside cwd, like the other read-only tools.

use std::path::PathBuf;

use async_trait::async_trait;
use base64::Engine;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;

use crate::agent::context::ToolSpec;
use crate::tool::{ImageAttachment, Tool, ToolContext, ToolError, ToolOutput};

/// Ceiling on the RAW image size we'll accept before base64. Anthropic's
/// per-image limit is 5 MB encoded, so 3.5 MB raw ≈ 4.67 MB base64,
/// leaving headroom for the JSON envelope. Larger images error out
/// rather than getting truncated (silent truncation would produce a
/// corrupt image that the model would fail to decode).
const MAX_IMAGE_RAW_BYTES: usize = 3_500_000;

/// Default cap applied when the model doesn't (or over-)request more
/// than this via `offset`/`limit`. Matches PI's `read.ts` /
/// `truncate.ts` defaults (`DEFAULT_MAX_LINES` / `DEFAULT_MAX_BYTES`)
/// and the description Claude Code / PI ship for their own `read`
/// tool: "output is truncated to 2000 lines or 50KB (whichever is hit
/// first)".
///
/// Before this cap existed, `read` had NO default limit at all — a
/// full `README.md` or `config.toml` went into context verbatim on
/// every read, no matter the file's size. That's the single biggest
/// contributor to context bloat we found while investigating
/// premature auto-compaction (see MEMORY.md): four whole-file reads
/// alone accounted for ~50k of a 62k-char session. `bash` already had
/// an equivalent cap (`DEFAULT_MAX_BYTES`/`DEFAULT_MAX_LINES` in
/// `tool/bash.rs`); `read` was the odd one out.
const DEFAULT_MAX_LINES: usize = 2000;
const DEFAULT_MAX_BYTES: usize = 50 * 1024;

/// A bounded page plus a complete line count. Never buffer an entire
/// input line: minified files can contain a single multi-gigabyte line.
struct TextPage {
    offset: usize,
    requested: usize,
    total: usize,
    used: usize,
    output: String,
    line: Vec<u8>,
    line_len: usize,
    last_byte: Option<u8>,
    utf8_tail: Vec<u8>,
    truncated_by: Option<&'static str>,
    partial_line: bool,
}

impl TextPage {
    fn new(offset: usize, limit: Option<usize>) -> Self {
        Self {
            offset,
            requested: limit.unwrap_or(usize::MAX),
            total: 0,
            used: 0,
            output: String::new(),
            line: Vec::new(),
            line_len: 0,
            last_byte: None,
            utf8_tail: Vec::new(),
            truncated_by: None,
            partial_line: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Result<(), ToolError> {
        // Validate even skipped pages, carrying at most three UTF-8 bytes
        // across reads. Invalid UTF-8 remains an error, as before.
        let mut valid = std::mem::take(&mut self.utf8_tail);
        valid.extend_from_slice(bytes);
        if let Err(e) = std::str::from_utf8(&valid) {
            if e.error_len().is_some() {
                return Err(binary_text_error());
            }
            self.utf8_tail.extend_from_slice(&valid[e.valid_up_to()..]);
        }
        for part in bytes.split_inclusive(|&b| b == b'\n') {
            let newline = part.last() == Some(&b'\n');
            let data = if newline {
                &part[..part.len() - 1]
            } else {
                part
            };
            self.line_len = self.line_len.saturating_add(data.len());
            if let Some(&last) = data.last() {
                self.last_byte = Some(last);
            }
            if self.total >= self.offset
                && self.used < self.requested
                && self.used < DEFAULT_MAX_LINES
                && self.truncated_by.is_none()
            {
                let keep = data
                    .len()
                    .min((DEFAULT_MAX_BYTES + 1).saturating_sub(self.line.len()));
                self.line.extend_from_slice(&data[..keep]);
            }
            if newline {
                self.finish_line(true);
            }
        }
        Ok(())
    }

    fn finish_line(&mut self, newline: bool) {
        let index = self.total;
        self.total += 1;
        if index >= self.offset && self.used < self.requested && self.truncated_by.is_none() {
            let crlf = newline && self.last_byte == Some(b'\r');
            let len = self.line_len.saturating_sub(usize::from(crlf));
            let room = DEFAULT_MAX_BYTES - self.output.len();
            if self.used >= DEFAULT_MAX_LINES {
                self.truncated_by = Some("line");
            } else if len.saturating_add(1) > room {
                self.truncated_by = Some("byte");
                // Include a bounded UTF-8 prefix of an oversized first
                // line instead of bypassing the budget or returning blank.
                if self.used == 0 {
                    let mut end = len.min(room.saturating_sub(1)).min(self.line.len());
                    if let Err(e) = std::str::from_utf8(&self.line[..end]) {
                        end = e.valid_up_to();
                    }
                    self.output
                        .push_str(std::str::from_utf8(&self.line[..end]).unwrap());
                    self.output.push('\n');
                    self.used += 1;
                    self.partial_line = true;
                }
            } else {
                self.output
                    .push_str(std::str::from_utf8(&self.line[..len]).unwrap());
                self.output.push('\n');
                self.used += 1;
            }
        }
        self.line.clear();
        self.line_len = 0;
        self.last_byte = None;
    }

    fn finish(&mut self) -> Result<(), ToolError> {
        if !self.utf8_tail.is_empty() {
            return Err(binary_text_error());
        }
        if self.line_len > 0 {
            self.finish_line(false);
        }
        Ok(())
    }
}

fn binary_text_error() -> ToolError {
    ToolError::Execution("file is binary but not a supported image format".into())
}

pub struct ReadTool;

#[async_trait]
impl Tool for ReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: format!(
                "Read a file from disk. Text files return their content; PNG / JPEG / GIF / WebP images return a multimodal block for vision-capable models. Text output is capped at {DEFAULT_MAX_LINES} lines or {}KB (whichever is hit first); use offset/limit to page through larger files.",
                DEFAULT_MAX_BYTES / 1024
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute path or path relative to cwd."
                    },
                    "offset": {
                        "type": "integer",
                        "description": "Optional 0-based line offset (text files only; ignored for images)."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Optional max number of lines to return (text files only; ignored for images)."
                    }
                },
                "required": ["path"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let path_str = args["path"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("path must be a string".into()))?;
        let abs = resolve_path(&ctx.cwd, path_str)?;
        let offset = args["offset"].as_u64().unwrap_or(0) as usize;
        let limit = args["limit"].as_u64().map(|n| n as usize);

        // Reject devices/FIFOs, including a path swapped after resolution.
        // Async chunk reads keep cancellation responsive while computing the
        // full fingerprint and line count for ordinary files.
        let mut options = tokio::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NONBLOCK);
        let mut file = options
            .open(&abs)
            .await
            .map_err(|e| ToolError::Execution(format!("cannot read {}: {e}", abs.display())))?;
        let metadata = file
            .metadata()
            .await
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        if !metadata.is_file() {
            return Err(ToolError::Execution(format!(
                "{} is not a regular file",
                abs.display()
            )));
        }
        let mut head = [0u8; 16];
        let mut nhead = 0;
        while nhead < head.len() {
            let n = file
                .read(&mut head[nhead..])
                .await
                .map_err(|e| ToolError::Execution(e.to_string()))?;
            if n == 0 {
                break;
            }
            nhead += n;
        }
        let mut fingerprint = crate::tool::file_state::FileFingerprint::default();
        fingerprint.update(&head[..nhead]);
        if let Some(media_type) = crate::util::image_detect::detect_media_type(&head[..nhead]) {
            if metadata.len() > MAX_IMAGE_RAW_BYTES as u64 {
                return Err(ToolError::Execution(format!(
                    "image too large: {} bytes at {} (max {} bytes)",
                    metadata.len(),
                    abs.display(),
                    MAX_IMAGE_RAW_BYTES,
                )));
            }
            let mut raw = head[..nhead].to_vec();
            file.take((MAX_IMAGE_RAW_BYTES + 1 - nhead) as u64)
                .read_to_end(&mut raw)
                .await
                .map_err(|e| ToolError::Execution(e.to_string()))?;
            if raw.len() > MAX_IMAGE_RAW_BYTES {
                return Err(ToolError::Execution(
                    "image too large: grew beyond the image size limit".into(),
                ));
            }
            fingerprint.update(&raw[nhead..]);
            crate::tool::file_state::global().record_fingerprint(&abs, &metadata, fingerprint);
            let data_base64 = base64::engine::general_purpose::STANDARD.encode(&raw);
            return Ok(ToolOutput {
                content: format!("Read image file [{}]", media_type),
                is_error: false,
                images: vec![ImageAttachment {
                    media_type: media_type.to_string(),
                    data_base64,
                }],
                metadata: Some(
                    json!({"path": abs.display().to_string(), "media_type": media_type, "bytes": raw.len()}),
                ),
            });
        }

        let mut page = TextPage::new(offset, limit);
        page.push(&head[..nhead])?;
        let mut chunk = [0u8; 8192];
        loop {
            let n = file
                .read(&mut chunk)
                .await
                .map_err(|e| ToolError::Execution(e.to_string()))?;
            if n == 0 {
                break;
            }
            fingerprint.update(&chunk[..n]);
            page.push(&chunk[..n])?;
        }
        page.finish()?;
        let version = fingerprint.version();
        crate::tool::file_state::global().record_fingerprint(&abs, &metadata, fingerprint);
        let total = page.total;
        let start = offset.min(total);
        let truncated = page.truncated_by.is_some();
        crate::diagnostics::emit_detail(
            crate::diagnostics::Metric::ReadInput,
            crate::diagnostics::Label::Read,
            crate::diagnostics::Numbers {
                bytes: Some(metadata.len()),
                items: Some(total as u64),
                truncated: Some(truncated),
                ..Default::default()
            },
            || crate::diagnostics::Detail::default().file(&abs.to_string_lossy()),
        );
        let mut out = page.output;
        if let Some(reason) = page.truncated_by {
            let start_display = start + 1;
            let end_display = start + page.used;
            if page.partial_line {
                out.push_str(&format!(
                    "\n[read: line {start_display} truncated ({reason} limit hit); use bash with a bounded byte range to inspect the rest of this line]\n"
                ));
            } else {
                let next_offset = start + page.used;
                out.push_str(&format!(
                    "\n[read: showing lines {start_display}-{end_display} of {total} ({reason} limit hit); pass offset={next_offset} to continue]\n"
                ));
            }
        }

        // Whole-file version token (docs/design/safe-code-editing.md §3),
        // derived from the same content hash the stale-write guard uses,
        // so `edit expectedVersion` and the guard can never disagree.
        // Always about the whole file, even for a paged read. Only text
        // files carry one; images keep the pre-existing metadata shape.
        // (`version` was captured from the fingerprint above, before it
        // was moved into `record_fingerprint`.)
        let mut meta = json!({"path": abs.display().to_string(), "lines": total, "offset": start, "limit": limit, "truncated": truncated});
        if let Some(obj) = meta.as_object_mut() {
            obj.insert("version".into(), json!(version));
        }

        Ok(ToolOutput {
            content: out,
            is_error: false,
            images: Vec::new(),
            metadata: Some(meta),
        })
    }
}

/// Resolve a (possibly relative) path against cwd.
///
/// v0.9.2: no cwd-escape guard. `read` is read-only; PI / Claude Code
/// both let the model read files anywhere (see PI's
/// `core/tools/path-utils.ts::resolveToCwd`). The prior guard broke
/// legitimate flows — most visibly, the `<available_skills>` block
/// gives absolute paths under `~/.nanopi/skills/`, and the model's
/// natural "read the SKILL.md" step failed with "path escapes cwd".
/// Bash could always read those paths anyway, so the guard was
/// security theater with a real UX cost.
///
/// The escape check still applies to the mutating `write` / `edit`
/// tools (see `tool/write.rs`, `tool/edit.rs`).
fn resolve_path(cwd: &std::path::Path, p: &str) -> Result<PathBuf, ToolError> {
    let candidate = if std::path::Path::new(p).is_absolute() {
        PathBuf::from(p)
    } else {
        cwd.join(p)
    };
    match std::fs::canonicalize(&candidate) {
        Ok(p) => Ok(p),
        Err(_) => Ok(candidate), // may not exist yet; downstream will error
    }
}

#[cfg(test)]
mod tests;
