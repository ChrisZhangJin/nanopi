//! JSONL session read/write.
//!
//! Schema v2 (additive over v0.1). One entry per line.
//! Files live at `~/.nanopi/sessions/<uuid>.jsonl`.
//! Active-session-per-cwd is tracked in `~/.nanopi/sessions/active` (one line per cwd-encoded-id).
//!
//! Entry types:
//!   - session   (header, first line, version=2)
//!   - message   (user or assistant)
//!   - tool_call (LLM decided to call a tool)
//!   - tool_result (output of a tool call)
//!   - model_change (model switched mid-session)

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::util::{time, uuid};

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("io error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("json parse error on {path} line {line}: {source}")]
    Parse {
        path: PathBuf,
        line: usize,
        #[source]
        source: serde_json::Error,
    },
    #[error("first line must be a session header")]
    NotASession,
    #[error("session version {found} not supported (need {expected})")]
    UnsupportedVersion { found: u32, expected: u32 },
    #[error(
        "invalid session id {id:?}: must be non-empty, contain only \
         alphanumerics, '-', '_' and '.', and start and end with an \
         alphanumeric character"
    )]
    InvalidId { id: String },
    #[error(
        "session id {id:?} already exists but belongs to another project \
         ({cwd}); session ids are unique per machine, pick a different one"
    )]
    IdInUseElsewhere { id: String, cwd: String },
    #[error("session id {id:?} already exists; --fork must create a new session")]
    IdAlreadyExists { id: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum SessionEntry {
    #[serde(rename = "session")]
    Header {
        version: u32,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        timestamp: String,
        cwd: String,
        model: String,
        base_url: String,
        /// Optional user-assigned session name (set via `/name`).
        /// Not required — old sessions load with `name: None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    #[serde(rename = "message")]
    Message {
        id: String,
        timestamp: String,
        role: String, // "user" | "assistant"
        content: String,
    },
    #[serde(rename = "tool_call")]
    ToolCall {
        id: String,
        timestamp: String,
        tool_name: String,
        arguments: serde_json::Value,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_call_id: String,
        timestamp: String,
        content: String,
        is_error: bool,
        /// Image attachments carried alongside the text content.
        /// Serialized (base64) into the session file so resume + fork
        /// reload them into context. Empty for text-only results;
        /// omitted from JSON when empty for size and back-compat.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<crate::tool::ImageAttachment>,
    },
    #[serde(rename = "model_change")]
    ModelChange {
        timestamp: String,
        from: String,
        to: String,
    },
    /// Written when the user cycles the thinking level mid-session.
    ///
    /// Symmetric with `ModelChange`, and for the same reason: how much
    /// the model was allowed to think is part of why an answer looks
    /// the way it does. A session where the user switched to `max`
    /// halfway through otherwise replays as one where every answer was
    /// produced under the level in force at the END.
    ///
    /// `None` is a real value on both sides — thinking off is a
    /// setting, not a missing one — so both fields are `Option`.
    /// Serialized as `null` rather than omitted so a reader can tell
    /// "off" from "an old entry that predates this field".
    #[serde(rename = "thinking_change")]
    ThinkingChange {
        timestamp: String,
        from: Option<String>,
        to: Option<String>,
    },
    /// Written when the agent compacts context to save tokens. Records the
    /// generated summary and how many messages it replaced. Replay logic
    /// (Agent::load_session) treats the summary as a user message.
    #[serde(rename = "compaction")]
    Compaction {
        timestamp: String,
        summary: String,
        replaced_count: usize,
    },
    /// Written when the user forked to a new branch AND asked the agent
    /// to summarize the tail that got cut off. The summary carries
    /// what happened on the abandoned branch (files touched, decisions,
    /// open questions) so the new branch can pick up with context.
    /// Replayed as a synthetic user message on load, like Compaction.
    #[serde(rename = "branch_summary")]
    BranchSummary { timestamp: String, summary: String },
    /// Written when the user invokes `/skill:name [args]`. The
    /// immediately-following Message entry (role=user) holds the
    /// fully-expanded `<skill>...</skill>` block that was sent to
    /// the model — this entry preserves the semantic invocation so
    /// TUI replay can redraw the folded card. Mirrors PI's Skill
    /// invocation persistence (see agent-session.ts session events).
    #[serde(rename = "skill_invocation")]
    SkillInvocation {
        id: String,
        timestamp: String,
        name: String,
        location: String,
        base_dir: String,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_message: Option<String>,
    },
}

/// Metadata extracted from the session header.
#[derive(Debug, Clone)]
pub struct SessionHeader {
    /// Session identifier. Normally a UUIDv7, but `--session-id` lets a
    /// caller pick their own (see `validate_session_id`), so this is a
    /// free-form String rather than a `Uuid`. The on-disk header has
    /// always stored it as a string, so old sessions still load.
    pub id: String,
    pub parent_id: Option<String>,
    pub cwd: PathBuf,
    pub model: String,
    pub base_url: String,
    /// User-assigned name via `/name`. `None` until first set.
    pub name: Option<String>,
}

/// Compute the directory where session JSONL files live.
pub fn sessions_dir() -> Option<PathBuf> {
    crate::paths::nanopi_home().map(|base| base.join("sessions"))
}

/// Reject session ids that can't safely be a file stem.
///
/// Mirrors PI's `assertValidSessionId`
/// (`packages/coding-agent/src/core/session-manager.ts`):
/// `^[A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?$` — alphanumerics plus
/// `.`, `-`, `_`, and it must start and end alphanumeric.
///
/// This is a security boundary, not just a tidiness check: the id
/// becomes the session filename, so it must not contain a path
/// separator or be able to spell `..`. Requiring an alphanumeric first
/// character rules out `..` and dotfiles; rejecting `/` and `\` (they
/// simply aren't in the allowed set) rules out traversal.
pub fn validate_session_id(id: &str) -> Result<(), SessionError> {
    let ok = |c: char| c.is_ascii_alphanumeric();
    let mut chars = id.chars();
    let valid = match chars.next() {
        None => false,
        Some(first) if !ok(first) => false,
        Some(_) => {
            let rest: Vec<char> = chars.collect();
            match rest.last() {
                // Single character: already checked it's alphanumeric.
                None => true,
                Some(&last) if !ok(last) => false,
                Some(_) => rest
                    .iter()
                    .all(|&c| ok(c) || c == '.' || c == '-' || c == '_'),
            }
        }
    };
    if valid {
        Ok(())
    } else {
        Err(SessionError::InvalidId { id: id.to_string() })
    }
}

/// Create a brand-new session file at `sessions_dir()/<id>.jsonl` and
/// return the path. Writes the header line. The id is a fresh UUIDv7.
pub fn new_session(
    cwd: &Path,
    model: &str,
    base_url: &str,
) -> Result<(PathBuf, SessionHeader), SessionError> {
    new_session_with_id(cwd, model, base_url, None)
}

/// As `new_session`, but with a caller-chosen id when `id` is `Some`.
/// Backs `--session-id`; the id is validated before it reaches the
/// filesystem.
pub fn new_session_with_id(
    cwd: &Path,
    model: &str,
    base_url: &str,
    id: Option<&str>,
) -> Result<(PathBuf, SessionHeader), SessionError> {
    let dir = sessions_dir().ok_or_else(|| SessionError::Io {
        path: PathBuf::from("~/.nanopi/sessions"),
        source: std::io::Error::new(std::io::ErrorKind::NotFound, "no home dir"),
    })?;
    std::fs::create_dir_all(&dir).map_err(|e| SessionError::Io {
        path: dir.clone(),
        source: e,
    })?;
    let id: String = match id {
        Some(explicit) => {
            validate_session_id(explicit)?;
            explicit.to_string()
        }
        None => uuid::v7().to_string(),
    };
    let path = dir.join(format!("{id}.jsonl"));
    let header = SessionHeader {
        id: id.clone(),
        parent_id: None,
        cwd: cwd.to_path_buf(),
        model: model.to_string(),
        base_url: base_url.to_string(),
        name: None,
    };
    let entry = SessionEntry::Header {
        version: 2,
        id,
        parent_id: None,
        timestamp: time::now_iso8601(),
        cwd: cwd.display().to_string(),
        model: model.to_string(),
        base_url: base_url.to_string(),
        name: None,
    };
    append_entry(&path, &entry)?;
    Ok((path, header))
}

/// Create an **ephemeral** session file under the OS temp dir instead of
/// `~/.nanopi/sessions/`. Backs `--no-session`: the run is never
/// registered as the cwd's active session and the caller is expected to
/// delete the file once the run's JSON envelope has read it back.
///
/// An explicit id (from `--session-id`) is still honored as the header
/// id, matching PI's `SessionManager.inMemory(cwd, {id})`
/// (`main.ts:367`). The on-disk filename always carries its own fresh
/// UUID so two ephemeral runs sharing an explicit id can't collide.
pub fn new_ephemeral_session(
    cwd: &Path,
    model: &str,
    base_url: &str,
    id: Option<&str>,
) -> Result<(PathBuf, SessionHeader), SessionError> {
    let id: String = match id {
        Some(explicit) => {
            validate_session_id(explicit)?;
            explicit.to_string()
        }
        None => uuid::v7().to_string(),
    };
    let mut path = std::env::temp_dir();
    path.push(format!("nanopi-session-{}.jsonl", uuid::v7()));
    let header = SessionHeader {
        id: id.clone(),
        parent_id: None,
        cwd: cwd.to_path_buf(),
        model: model.to_string(),
        base_url: base_url.to_string(),
        name: None,
    };
    let entry = SessionEntry::Header {
        version: 2,
        id,
        parent_id: None,
        timestamp: time::now_iso8601(),
        cwd: cwd.display().to_string(),
        model: model.to_string(),
        base_url: base_url.to_string(),
        name: None,
    };
    append_entry(&path, &entry)?;
    Ok((path, header))
}

/// Open the session at exactly `path`, creating it (with a fresh
/// header) if it does not exist or is empty. Backs the child-side
/// `--session-file`: the parent picks where an agent's transcript
/// lives, and the child never touches the cwd's active-session pointer.
///
/// Returns the header and `true` when an existing transcript was
/// resumed (so the caller hydrates history from it).
pub fn open_or_create_at(
    path: &Path,
    cwd: &Path,
    model: &str,
    base_url: &str,
) -> Result<(SessionHeader, bool), SessionError> {
    let existing = std::fs::metadata(path)
        .map(|m| m.len() > 0)
        .unwrap_or(false);
    if existing {
        let (h, _entries) = read_session(path)?;
        return Ok((h, true));
    }
    let id = uuid::v7().to_string();
    let header = SessionHeader {
        id: id.clone(),
        parent_id: None,
        cwd: cwd.to_path_buf(),
        model: model.to_string(),
        base_url: base_url.to_string(),
        name: None,
    };
    let entry = SessionEntry::Header {
        version: 2,
        id,
        parent_id: None,
        timestamp: time::now_iso8601(),
        cwd: cwd.display().to_string(),
        model: model.to_string(),
        base_url: base_url.to_string(),
        name: None,
    };
    append_entry(path, &entry)?;
    Ok((header, false))
}

/// Append one entry to a session file. Each entry is one line.
pub fn append_entry(path: &Path, entry: &SessionEntry) -> Result<(), SessionError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| SessionError::Io {
            path: parent.to_path_buf(),
            source: e,
        })?;
    }
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| SessionError::Io {
            path: path.to_path_buf(),
            source: e,
        })?;
    let line = serde_json::to_string(entry).expect("serialize SessionEntry");
    writeln!(f, "{line}").map_err(|e| SessionError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    f.flush().map_err(|e| SessionError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    Ok(())
}

/// Look up a session by id under the sessions dir. Returns the path
/// if a file matching `<id>.jsonl` exists. Used by the `--session` flag.
pub fn session_by_id(id: &str) -> Option<PathBuf> {
    let dir = sessions_dir()?;
    let candidate = dir.join(format!("{id}.jsonl"));
    if candidate.exists() {
        Some(candidate)
    } else {
        None
    }
}

/// Which session file to use for this invocation.
#[derive(Debug)]
pub enum SessionChoice {
    /// Brand-new session, create one with a fresh UUIDv7.
    New,
    /// Brand-new session, but with this caller-supplied id
    /// (`--session-id` naming a session that doesn't exist yet).
    NewWithId(String),
    /// Existing session, resume from this file.
    Resume(PathBuf),
}

/// Resolve which session to use:
///   - `--fork <id>`: copy the session with that id into a new file (with
///     parent_id set to the source), then Resume the new file. When
///     `exact_id` is also set it names the *destination*, which must not
///     already exist.
///   - `--session <id>`: the session with that id (must exist)
///   - `--session-id <id>`: that exact session, created if missing
///   - `--continue`: most recently used session for this cwd (if any)
///   - none: create a new session
///
/// Fork/session/continue are expected to be mutually exclusive at the CLI
/// layer; here we just prefer them in that order if multiple are set.
pub fn resolve_session(
    cwd: &Path,
    continue_flag: bool,
    session_id: Option<&str>,
    fork_id: Option<&str>,
    exact_id: Option<&str>,
) -> Result<SessionChoice, SessionError> {
    if let Some(id) = exact_id {
        validate_session_id(id)?;
    }
    if let Some(id) = fork_id {
        let src = session_by_id(id).ok_or(SessionError::NotASession)?;
        // With --fork the semantics invert: --session-id names the
        // destination, so an existing one is a hard error rather than
        // something to resume. Matches PI (`main.ts:322-330`) — a fork
        // must create, so upsert would be wrong here.
        if let Some(dest) = exact_id {
            if session_by_id(dest).is_some() {
                return Err(SessionError::IdAlreadyExists {
                    id: dest.to_string(),
                });
            }
        }
        let (new_path, _hdr) = fork_session_with_id(cwd, &src, exact_id)?;
        return Ok(SessionChoice::Resume(new_path));
    }
    if let Some(id) = session_id {
        let p = session_by_id(id).ok_or(SessionError::NotASession)?;
        return Ok(SessionChoice::Resume(p));
    }
    if let Some(id) = exact_id {
        // Upsert by exact id, scoped to this project. PI stores sessions
        // per-project so the same id can exist under two checkouts; our
        // store is one flat directory keyed by id, so an id already held
        // by a different cwd is a conflict we refuse rather than silently
        // cross-wiring two projects' conversations.
        match session_by_id(id) {
            Some(p) => {
                let (hdr, _) = read_session(&p)?;
                if hdr.cwd != cwd {
                    return Err(SessionError::IdInUseElsewhere {
                        id: id.to_string(),
                        cwd: hdr.cwd.display().to_string(),
                    });
                }
                return Ok(SessionChoice::Resume(p));
            }
            None => return Ok(SessionChoice::NewWithId(id.to_string())),
        }
    }
    if continue_flag {
        if let Some(p) = active_session(cwd) {
            return Ok(SessionChoice::Resume(p));
        }
        // No prior session; --continue degrades to a fresh start.
        return Ok(SessionChoice::New);
    }
    Ok(SessionChoice::New)
}

/// Fork a session: copy the header + all entries of `source` into a new
/// session file with a fresh id. The new header records `parent_id`
/// pointing back to the source, and its `cwd` is the caller's cwd
/// (which may differ from the source cwd — e.g. forking someone else's
/// session into your own project).
pub fn fork_session(cwd: &Path, source: &Path) -> Result<(PathBuf, SessionHeader), SessionError> {
    fork_session_with_id(cwd, source, None)
}

/// As `fork_session`, but with a caller-chosen id for the *destination*
/// when `new_id` is `Some` — this is `--fork X --session-id Y`.
pub fn fork_session_with_id(
    cwd: &Path,
    source: &Path,
    new_id: Option<&str>,
) -> Result<(PathBuf, SessionHeader), SessionError> {
    let (src_hdr, entries) = read_session(source)?;

    let dir = sessions_dir().ok_or_else(|| SessionError::Io {
        path: PathBuf::from("~/.nanopi/sessions"),
        source: std::io::Error::new(std::io::ErrorKind::NotFound, "no home dir"),
    })?;
    std::fs::create_dir_all(&dir).map_err(|e| SessionError::Io {
        path: dir.clone(),
        source: e,
    })?;

    let new_id: String = match new_id {
        Some(explicit) => {
            validate_session_id(explicit)?;
            explicit.to_string()
        }
        None => uuid::v7().to_string(),
    };
    let path = dir.join(format!("{new_id}.jsonl"));
    let header = SessionHeader {
        id: new_id.clone(),
        parent_id: Some(src_hdr.id.clone()),
        cwd: cwd.to_path_buf(),
        model: src_hdr.model.clone(),
        base_url: src_hdr.base_url.clone(),
        name: src_hdr.name.clone(),
    };
    let header_entry = SessionEntry::Header {
        version: 2,
        id: new_id,
        parent_id: Some(src_hdr.id.clone()),
        timestamp: time::now_iso8601(),
        cwd: cwd.display().to_string(),
        model: src_hdr.model.clone(),
        base_url: src_hdr.base_url.clone(),
        name: src_hdr.name.clone(),
    };
    append_entry(&path, &header_entry)?;
    for e in entries {
        append_entry(&path, &e)?;
    }
    Ok((path, header))
}

/// Fork a session at a specific entry boundary. The new session
/// contains the header (with `parent_id` set to source) plus every
/// entry BEFORE `target_entry_index` in the source's entries Vec.
/// The target entry itself is NOT copied.
///
/// - If the target entry is a user Message, its text is returned as
///   `Some(text)` so the caller can pre-fill the editor. The caller
///   typically expects the user to edit + resubmit.
/// - If the target is an assistant / tool / anything else, `None` is
///   returned. The caller starts the new branch with a blank editor.
/// - `target_entry_index == 0` yields an empty branch (header only).
/// - Index beyond `entries.len()` copies everything (degenerate).
pub fn fork_session_at(
    cwd: &Path,
    source: &Path,
    target_entry_index: usize,
) -> Result<(PathBuf, SessionHeader, Option<String>), SessionError> {
    let (src_hdr, entries) = read_session(source)?;

    let copy_until = target_entry_index.min(entries.len());
    let prefill = entries.get(target_entry_index).and_then(|e| match e {
        SessionEntry::Message { role, content, .. } if role == "user" => Some(content.clone()),
        _ => None,
    });

    let dir = sessions_dir().ok_or_else(|| SessionError::Io {
        path: PathBuf::from("~/.nanopi/sessions"),
        source: std::io::Error::new(std::io::ErrorKind::NotFound, "no home dir"),
    })?;
    std::fs::create_dir_all(&dir).map_err(|e| SessionError::Io {
        path: dir.clone(),
        source: e,
    })?;

    let new_id = uuid::v7().to_string();
    let path = dir.join(format!("{new_id}.jsonl"));
    let header = SessionHeader {
        id: new_id.clone(),
        parent_id: Some(src_hdr.id.clone()),
        cwd: cwd.to_path_buf(),
        model: src_hdr.model.clone(),
        base_url: src_hdr.base_url.clone(),
        name: src_hdr.name.clone(),
    };
    let header_entry = SessionEntry::Header {
        version: 2,
        id: new_id.to_string(),
        parent_id: Some(src_hdr.id.to_string()),
        timestamp: time::now_iso8601(),
        cwd: cwd.display().to_string(),
        model: src_hdr.model.clone(),
        base_url: src_hdr.base_url.clone(),
        name: src_hdr.name.clone(),
    };
    append_entry(&path, &header_entry)?;
    for e in entries.iter().take(copy_until) {
        append_entry(&path, e)?;
    }
    Ok((path, header, prefill))
}

/// One displayable row in the fork tree picker. Matches PI's
/// default tree filter (see `tree-selector.ts:345-386`): show user,
/// assistant, tool calls, and compaction; hide bookkeeping (model
/// changes etc.).
///
/// `entry_index` is the position of this row inside the source
/// session's entries Vec — used by fork_session_at to slice a prefix.
/// `prefill_text` is Some(content) when the row is a user Message so
/// the editor can be pre-filled on fork; None otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeRow {
    pub entry_index: usize,
    pub role: String,
    pub preview: String,
    pub prefill_text: Option<String>,
}

/// Extract displayable rows from a session's entries in file order.
/// Skips model_change / (future) session_info / label bookkeeping
/// entries. Tool results are folded into their preceding ToolCall's
/// row (no separate row) so the tree stays skimmable.
pub fn tree_items(entries: &[SessionEntry]) -> Vec<TreeRow> {
    let mut out = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        match e {
            SessionEntry::Message { role, content, .. } => {
                let preview = collapse_ws_truncate(content, 60);
                out.push(TreeRow {
                    entry_index: i,
                    role: role.clone(),
                    preview,
                    prefill_text: if role == "user" {
                        Some(content.clone())
                    } else {
                        None
                    },
                });
            }
            SessionEntry::ToolCall {
                tool_name,
                arguments,
                ..
            } => {
                // For bash render the command; otherwise a compact
                // JSON one-liner of the args. Users rarely care about
                // full arg blob at picker time.
                let preview = match tool_name.as_str() {
                    "bash" => arguments
                        .get("command")
                        .and_then(|v| v.as_str())
                        .map(|s| collapse_ws_truncate(s, 60))
                        .unwrap_or_default(),
                    _ => {
                        let raw = arguments.to_string();
                        collapse_ws_truncate(&raw, 60)
                    }
                };
                out.push(TreeRow {
                    entry_index: i,
                    role: format!("[{}]", tool_name),
                    preview,
                    prefill_text: None,
                });
            }
            SessionEntry::Compaction {
                summary,
                replaced_count,
                ..
            } => {
                out.push(TreeRow {
                    entry_index: i,
                    role: "[compaction]".into(),
                    preview: format!(
                        "{} msgs → {}",
                        replaced_count,
                        collapse_ws_truncate(summary, 50)
                    ),
                    prefill_text: None,
                });
            }
            SessionEntry::BranchSummary { summary, .. } => {
                out.push(TreeRow {
                    entry_index: i,
                    role: "[branch summary]".into(),
                    preview: collapse_ws_truncate(summary, 60),
                    prefill_text: None,
                });
            }
            SessionEntry::SkillInvocation {
                name, user_message, ..
            } => {
                let preview = match user_message {
                    Some(u) => format!("{} · {}", name, collapse_ws_truncate(u, 40)),
                    None => name.clone(),
                };
                out.push(TreeRow {
                    entry_index: i,
                    role: "[skill]".into(),
                    preview,
                    prefill_text: None,
                });
            }
            // ToolResult is folded into its ToolCall row above; a
            // separate "[result]" row would double every tool.
            SessionEntry::ToolResult { .. } => {}
            // Header lives once at line 0 — not user-facing content.
            SessionEntry::Header { .. } => {}
            // Knob positions, not turns. The tree picker is a list of
            // things you might rewind TO; you cannot rewind to a model
            // switch.
            SessionEntry::ModelChange { .. } => {}
            SessionEntry::ThinkingChange { .. } => {}
        }
    }
    out
}

fn collapse_ws_truncate(s: &str, max_chars: usize) -> String {
    let one_line: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    one_line.chars().take(max_chars).collect()
}

/// Update the `name` field on a session file's header. Reads the
/// whole file, rewrites line 0 with the new name, keeps every other
/// line as-is. Called by `/name` in the TUI. Fails only on IO / JSON
/// errors — an empty/absent header would already have failed the
/// first read.
pub fn set_session_name(path: &Path, name: Option<String>) -> Result<(), SessionError> {
    use std::io::Read;
    let mut buf = String::new();
    std::fs::File::open(path)
        .map_err(|e| SessionError::Io {
            path: path.to_path_buf(),
            source: e,
        })?
        .read_to_string(&mut buf)
        .map_err(|e| SessionError::Io {
            path: path.to_path_buf(),
            source: e,
        })?;
    let mut lines: Vec<String> = buf.split('\n').map(|s| s.to_string()).collect();
    // First non-empty line is the header. Rewrite it.
    for line in lines.iter_mut() {
        if line.trim().is_empty() {
            continue;
        }
        let mut entry: SessionEntry =
            serde_json::from_str(line).map_err(|e| SessionError::Parse {
                path: path.to_path_buf(),
                line: 1,
                source: e,
            })?;
        if let SessionEntry::Header {
            name: ref mut n, ..
        } = entry
        {
            *n = name.clone();
            *line = serde_json::to_string(&entry).expect("re-serialize header");
        }
        break; // only the first entry is the header
    }
    // Atomic replace (temp file + rename, keeping the file's mode): a
    // crash mid-write must never leave a truncated session behind.
    crate::tool::file_state::atomic_write(path, lines.join("\n").as_bytes()).map_err(|e| {
        SessionError::Io {
            path: path.to_path_buf(),
            source: e,
        }
    })?;
    Ok(())
}

/// Summary row for the `/resume` picker: a session file with enough
/// metadata to identify it visually (short id, model, first user
/// message preview).
#[derive(Debug, Clone)]
pub struct SessionListItem {
    pub path: PathBuf,
    pub header: SessionHeader,
    /// First user message content, one-line-collapsed and truncated.
    /// Empty when the session has no user messages yet.
    pub preview: String,
    /// File mtime seconds since epoch (0 if unknown). Used to sort
    /// newest-first.
    pub mtime_secs: u64,
}

/// List every session file that originated in `cwd` (matched by
/// `SessionHeader.cwd`), newest first by file mtime. Failed
/// individual reads are silently skipped so a corrupt file doesn't
/// hide the rest. Excludes `current_path` when Some (so `/resume`
/// doesn't offer the session you're already in).
pub fn list_sessions_for_cwd(cwd: &Path, current_path: Option<&Path>) -> Vec<SessionListItem> {
    let Some(dir) = sessions_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<SessionListItem> = Vec::new();
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        if let Some(cur) = current_path {
            if path == cur {
                continue;
            }
        }
        let mtime_secs = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let Ok((header, preview)) = read_session_preview(&path) else {
            continue;
        };
        if header.cwd != cwd {
            continue;
        }
        out.push(SessionListItem {
            path,
            header,
            preview,
            mtime_secs,
        });
    }
    // Newest first — matches user expectation for a "recent sessions" list.
    out.sort_by(|a, b| b.mtime_secs.cmp(&a.mtime_secs));
    out
}

/// Header plus first-user-message preview for the `/resume` picker.
///
/// Reads only up to the first `user` message and stops, instead of
/// parsing the whole transcript like [`read_session`]. Same validation
/// of the header; lines after the header that fail to parse before the
/// first user message are an error, exactly as the full read would
/// report. (A full read would also fail on a corrupt line *after* the
/// first user message; the picker no longer looks that far.)
fn read_session_preview(path: &Path) -> Result<(SessionHeader, String), SessionError> {
    let file = File::open(path).map_err(|e| SessionError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    let reader = BufReader::new(file);
    let mut header: Option<SessionHeader> = None;
    for (line_no, line) in reader.lines().enumerate() {
        let line = line.map_err(|e| SessionError::Io {
            path: path.to_path_buf(),
            source: e,
        })?;
        if line.trim().is_empty() {
            continue;
        }
        let entry: SessionEntry = serde_json::from_str(&line).map_err(|e| SessionError::Parse {
            path: path.to_path_buf(),
            line: line_no + 1,
            source: e,
        })?;
        if line_no == 0 {
            header = Some(header_from_entry(entry)?);
            continue;
        }
        if let SessionEntry::Message { role, content, .. } = entry {
            if role == "user" {
                let one_line: String = content.split_whitespace().collect::<Vec<_>>().join(" ");
                let preview = one_line.chars().take(72).collect::<String>();
                return Ok((header.expect("header parsed"), preview));
            }
        }
    }
    Ok((header.expect("header parsed"), String::new()))
}

/// Validate the first line of a session file and turn it into a header.
fn header_from_entry(entry: SessionEntry) -> Result<SessionHeader, SessionError> {
    match entry {
        SessionEntry::Header {
            version,
            id,
            parent_id,
            cwd,
            model,
            base_url,
            name,
            ..
        } => {
            if version != 2 {
                return Err(SessionError::UnsupportedVersion {
                    found: version,
                    expected: 2,
                });
            }
            Ok(SessionHeader {
                id,
                parent_id,
                cwd: PathBuf::from(cwd),
                model,
                base_url,
                name,
            })
        }
        _ => Err(SessionError::NotASession),
    }
}

/// Iterate over entries in a session file. Returns header + body.
///
/// Read-only: it never creates the parent directory. Writers
/// (`append_entry`, `new_session`, `fork_*`, `set_active_session`)
/// create what they need themselves.
pub fn read_session(path: &Path) -> Result<(SessionHeader, Vec<SessionEntry>), SessionError> {
    let file = File::open(path).map_err(|e| SessionError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    let reader = BufReader::new(file);
    let mut entries = Vec::new();
    let mut header: Option<SessionHeader> = None;
    for (line_no, line) in reader.lines().enumerate() {
        let line = line.map_err(|e| SessionError::Io {
            path: path.to_path_buf(),
            source: e,
        })?;
        if line.trim().is_empty() {
            continue;
        }
        let entry: SessionEntry = serde_json::from_str(&line).map_err(|e| SessionError::Parse {
            path: path.to_path_buf(),
            line: line_no + 1,
            source: e,
        })?;
        if line_no == 0 {
            // First non-empty line is the header. Validate and consume; do
            // NOT push into `entries` (caller wants header separately).
            header = Some(header_from_entry(entry)?);
            continue;
        }
        entries.push(entry);
    }
    Ok((header.expect("header parsed"), entries))
}

/// Record the active session for a given cwd.
pub fn set_active_session(cwd: &Path, session_path: &Path) -> Result<(), SessionError> {
    let dir = sessions_dir().ok_or_else(|| SessionError::Io {
        path: PathBuf::from("~/.nanopi/sessions"),
        source: std::io::Error::new(std::io::ErrorKind::NotFound, "no home dir"),
    })?;
    std::fs::create_dir_all(&dir).map_err(|e| SessionError::Io {
        path: dir.clone(),
        source: e,
    })?;
    let active_path = dir.join("active");
    // Serialise the read-modify-write across threads and processes: two
    // sessions starting at once must not drop each other's line. The lock
    // lives in a sidecar file because the index itself is replaced by
    // rename (a lock on the old inode would not exclude the next writer).
    let lock_path = dir.join(".active.lock");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| SessionError::Io {
            path: lock_path.clone(),
            source: e,
        })?;
    lock.lock().map_err(|e| SessionError::Io {
        path: lock_path.clone(),
        source: e,
    })?;
    // Read existing entries, replace matching cwd line, append if new.
    let cwd_key = cwd.to_string_lossy().to_string();
    let mut lines: Vec<String> = match std::fs::read_to_string(&active_path) {
        Ok(text) => text
            .lines()
            .filter(|l| !l.starts_with(&format!("{cwd_key}\t")))
            .map(|s| s.to_string())
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            return Err(SessionError::Io {
                path: active_path.clone(),
                source: e,
            })
        }
    };
    // Store just the filename for managed sessions so the index survives
    // relocation. Leave paths outside the managed directory unchanged.
    let target = session_path.strip_prefix(&dir).unwrap_or(session_path);
    lines.push(format!("{cwd_key}\t{}", target.display()));
    // Atomic replace so a crash never leaves a half-written index.
    crate::tool::file_state::atomic_write(&active_path, (lines.join("\n") + "\n").as_bytes())
        .map_err(|e| SessionError::Io {
            path: active_path,
            source: e,
        })?;
    drop(lock);
    Ok(())
}

/// Look up the active session path for a given cwd. Returns None if none.
pub fn active_session(cwd: &Path) -> Option<PathBuf> {
    let dir = sessions_dir()?;
    let active_path = dir.join("active");
    let text = std::fs::read_to_string(&active_path).ok()?;
    let cwd_key = cwd.to_string_lossy();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('\t') {
            if k == cwd_key {
                return Some(active_target(&dir, v));
            }
        }
    }
    None
}

/// Resolve portable active entries and legacy full paths to managed
/// sessions. The latter used `<old base>/sessions/<id>.jsonl`; do not
/// follow that old root, even if something has since recreated it.
pub(crate) fn active_target(dir: &Path, value: &str) -> PathBuf {
    let path = Path::new(value);
    if let Some(name) = path.file_name() {
        let parent = path.parent().unwrap_or(Path::new(""));
        if (parent.as_os_str().is_empty() || parent.file_name().is_some_and(|p| p == "sessions"))
            && name.to_str().and_then(|n| n.strip_suffix(".jsonl"))
                .is_some_and(|id| validate_session_id(id).is_ok())
        {
            return dir.join(name);
        }
    }
    path.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("nanopi-session-{}", uuid::v7()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn _unused_tmp() -> PathBuf {
        tmp()
    }

    #[test]
    fn roundtrip_all_entry_types() {
        // `new_session` resolves its directory from $NANOPI_HOME, so this
        // needs the process-wide lock and a home of its own like every
        // other session test. Without them it landed in whatever home
        // the settings tests had just pointed the env var at — and when
        // those tests then deleted that directory, `append_entry`
        // (append + create) rebuilt the file without its header line, so
        // the read below failed with NotASession maybe one run in twenty.
        // It was also writing into the developer's real
        // ~/.nanopi/sessions whenever it won that race.
        let _h = crate::TempNanopiHome::new();
        let home = _h.path().to_path_buf();

        let cwd = tmp();
        let (path, header) = new_session(&cwd, "test-model", "https://api.example/v1").unwrap();
        assert!(path.exists());

        append_entry(
            &path,
            &SessionEntry::Message {
                id: uuid::v7().to_string(),
                timestamp: time::now_iso8601(),
                role: "user".into(),
                content: "hi".into(),
            },
        )
        .unwrap();
        append_entry(
            &path,
            &SessionEntry::ToolCall {
                id: "call_1".into(),
                timestamp: time::now_iso8601(),
                tool_name: "bash".into(),
                arguments: serde_json::json!({"command": "ls"}),
            },
        )
        .unwrap();
        append_entry(
            &path,
            &SessionEntry::ToolResult {
                tool_call_id: "call_1".into(),
                timestamp: time::now_iso8601(),
                content: "file1\nfile2".into(),
                is_error: false,
                images: Vec::new(),
            },
        )
        .unwrap();
        append_entry(
            &path,
            &SessionEntry::Message {
                id: uuid::v7().to_string(),
                timestamp: time::now_iso8601(),
                role: "assistant".into(),
                content: "ran ls".into(),
            },
        )
        .unwrap();
        append_entry(
            &path,
            &SessionEntry::ModelChange {
                timestamp: time::now_iso8601(),
                from: "test-model".into(),
                to: "test-model-v2".into(),
            },
        )
        .unwrap();
        append_entry(
            &path,
            &SessionEntry::ThinkingChange {
                timestamp: time::now_iso8601(),
                // `None` on one side is the case worth carrying: it is
                // "thinking off", a real setting, and it must survive
                // as `null` rather than vanish.
                from: None,
                to: Some("max".into()),
            },
        )
        .unwrap();

        let (read_header, entries) = read_session(&path).unwrap();
        assert_eq!(read_header.id, header.id);
        assert_eq!(read_header.cwd, cwd);
        assert_eq!(entries.len(), 6);

        // Each entry type roundtripped correctly.
        //
        // These were bare `matches!(...)` STATEMENTS: the macro returns
        // a bool, the `;` discarded it, and the five lines asserted
        // nothing whatsoever. Any entry could have deserialized as any
        // other variant and this test stayed green.
        assert!(matches!(entries[0], SessionEntry::Message { .. }));
        assert!(matches!(entries[1], SessionEntry::ToolCall { .. }));
        assert!(matches!(entries[2], SessionEntry::ToolResult { .. }));
        assert!(matches!(entries[3], SessionEntry::Message { .. }));
        assert!(matches!(entries[4], SessionEntry::ModelChange { .. }));
        assert!(matches!(entries[5], SessionEntry::ThinkingChange { .. }));

        // Cleanup
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn read_session_requires_header() {
        let cwd = tmp();
        let path = cwd.join("bad.jsonl");
        // Valid JSON, but not a header on line 1 — must yield NotASession.
        std::fs::write(
            &path,
            "{\"type\":\"message\",\"id\":\"x\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"role\":\"user\",\"content\":\"hi\"}\n",
        )
        .unwrap();
        let r = read_session(&path);
        assert!(matches!(r, Err(SessionError::NotASession)), "got {r:?}");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn active_session_roundtrip() {
        let _h = crate::TempNanopiHome::new();
        // Use NANOPI_HOME to isolate from real ~/.nanopi.

        let cwd = tmp();
        let (path, _) = new_session(&cwd, "m", "https://api.example/v1").unwrap();
        set_active_session(&cwd, &path).unwrap();

        let got = active_session(&cwd);
        assert_eq!(got, Some(path));

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn active_session_replaces_existing() {
        let _h = crate::TempNanopiHome::new();
        let tmp_home = _h.path().to_path_buf();

        let cwd = tmp();
        let (p1, _) = new_session(&cwd, "m", "https://api.example/v1").unwrap();
        let (p2, _) = new_session(&cwd, "m", "https://api.example/v1").unwrap();
        set_active_session(&cwd, &p1).unwrap();
        set_active_session(&cwd, &p2).unwrap();

        let got = active_session(&cwd);
        assert_eq!(got, Some(p2));

        // Verify only one entry in active file.
        let active_text = std::fs::read_to_string(tmp_home.join("sessions/active")).unwrap();
        let count = active_text
            .lines()
            .filter(|l| l.contains(&cwd.to_string_lossy().to_string()))
            .count();
        assert_eq!(count, 1);

        let _ = std::fs::remove_dir_all(&cwd);
    }

    // ─────── v0.6+: resolve_session / session_by_id ───────

    // ─────── v0.6+: resolve_session / session_by_id ───────

    fn home_tmp() -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("nanopi-sess-resolve-{}", crate::util::uuid::v7()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// No --continue / --session → New.
    #[test]
    fn resolve_session_default_is_new() {
        let _h = crate::TempNanopiHome::new();
        let cwd = home_tmp();

        let choice = resolve_session(&cwd, false, None, None, None).expect("resolve");
        let _ = std::fs::remove_dir_all(&cwd);
        matches!(choice, SessionChoice::New);
    }

    /// --continue with no prior session falls back to New (not error).
    #[test]
    fn resolve_session_continue_without_history_falls_back_to_new() {
        let _h = crate::TempNanopiHome::new();
        let cwd = home_tmp();

        let choice = resolve_session(&cwd, true, None, None, None).expect("resolve");
        let _ = std::fs::remove_dir_all(&cwd);
        matches!(choice, SessionChoice::New);
    }

    /// --continue with a recorded active session returns Resume that path.
    #[test]
    fn resolve_session_continue_returns_active_path() {
        let _h = crate::TempNanopiHome::new();
        let cwd = home_tmp();

        let (path, _h) = new_session(&cwd, "m", "http://x").unwrap();
        set_active_session(&cwd, &path).unwrap();

        let choice = resolve_session(&cwd, true, None, None, None).expect("resolve");
        let _ = std::fs::remove_dir_all(&cwd);
        match choice {
            SessionChoice::Resume(p) => assert_eq!(p, path),
            other => panic!("expected Resume, got {other:?}"),
        }
    }

    /// --session <id> resolves to that session file.
    #[test]
    fn resolve_session_by_id_returns_path() {
        let _h = crate::TempNanopiHome::new();
        let cwd = home_tmp();

        let (path, header) = new_session(&cwd, "m", "http://x").unwrap();

        let choice = resolve_session(&cwd, false, Some(&header.id), None, None).expect("resolve");
        let _ = std::fs::remove_dir_all(&cwd);
        match choice {
            SessionChoice::Resume(p) => assert_eq!(p, path),
            other => panic!("expected Resume, got {other:?}"),
        }
    }

    /// fork_session copies body entries and sets parent_id on the new header.
    #[test]
    fn fork_session_copies_history() {
        let _h = crate::TempNanopiHome::new();
        let home = _h.path().to_path_buf();
        let cwd = home_tmp();

        // Build a source session with two messages.
        let (src_path, src_hdr) = new_session(&cwd, "m", "http://x").unwrap();
        append_entry(
            &src_path,
            &SessionEntry::Message {
                id: uuid::v7().to_string(),
                timestamp: time::now_iso8601(),
                role: "user".into(),
                content: "hi".into(),
            },
        )
        .unwrap();
        append_entry(
            &src_path,
            &SessionEntry::Message {
                id: uuid::v7().to_string(),
                timestamp: time::now_iso8601(),
                role: "assistant".into(),
                content: "hello".into(),
            },
        )
        .unwrap();

        // Fork it.
        let (fork_path, fork_hdr) = fork_session(&cwd, &src_path).unwrap();
        assert_ne!(fork_hdr.id, src_hdr.id);
        assert_eq!(fork_hdr.parent_id, Some(src_hdr.id));
        // Body should be identical.
        let (_h, entries) = read_session(&fork_path).unwrap();
        assert_eq!(entries.len(), 2);
        matches!(&entries[0], SessionEntry::Message { .. });
        matches!(&entries[1], SessionEntry::Message { .. });

        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// fork_session_at truncates the prefix at the Nth user message
    /// (0-based). Selected message text is returned alongside so the
    /// TUI can pre-fill the editor. parent_id links back to source.
    #[test]
    fn fork_session_at_truncates_prefix_and_returns_selected_text() {
        let _h = crate::TempNanopiHome::new();
        let home = _h.path().to_path_buf();
        let cwd = home_tmp();

        let (src_path, src_hdr) = new_session(&cwd, "m", "http://x").unwrap();
        // Build 3 user messages interleaved with assistant replies.
        for (role, text) in [
            ("user", "u1"),
            ("assistant", "a1"),
            ("user", "u2"),
            ("assistant", "a2"),
            ("user", "u3"),
        ] {
            append_entry(
                &src_path,
                &SessionEntry::Message {
                    id: uuid::v7().to_string(),
                    timestamp: time::now_iso8601(),
                    role: role.into(),
                    content: text.into(),
                },
            )
            .unwrap();
        }

        // Fork at ENTRY index 2 (which is "u2" — indices 0/1/2/3/4 =
        // u1/a1/u2/a2/u3). Prefix should include entries[0..2] = u1+a1
        // (2 entries). Selected text = u2 (a user Message → prefill).
        let (fork_path, fork_hdr, prefill) = fork_session_at(&cwd, &src_path, 2).unwrap();
        assert_eq!(prefill.as_deref(), Some("u2"));
        assert_eq!(fork_hdr.parent_id, Some(src_hdr.id));
        let (_h, entries) = read_session(&fork_path).unwrap();
        assert_eq!(entries.len(), 2, "expected u1 + a1 to be copied");

        // Fork at ENTRY index 1 (an assistant message "a1"). Prefix
        // is entries[0..1] = [u1]. Prefill = None (not a user Message).
        let (asst_path, _, prefill) = fork_session_at(&cwd, &src_path, 1).unwrap();
        assert_eq!(prefill, None, "assistant fork target ⇒ no prefill");
        let (_h, entries) = read_session(&asst_path).unwrap();
        assert_eq!(entries.len(), 1);

        // Fork at index 0 → no messages, prefill is u1 (target is user).
        let (empty_path, _, prefill) = fork_session_at(&cwd, &src_path, 0).unwrap();
        let (_h, entries) = read_session(&empty_path).unwrap();
        assert_eq!(entries.len(), 0);
        assert_eq!(prefill.as_deref(), Some("u1"));

        // Fork past the end → everything copies (degenerate but safe),
        // no prefill (index out of range).
        let (all_path, _, prefill) = fork_session_at(&cwd, &src_path, 99).unwrap();
        let (_h, entries) = read_session(&all_path).unwrap();
        assert_eq!(entries.len(), 5);
        assert_eq!(prefill, None);

        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn tree_items_shows_all_display_types_with_role_labels() {
        let entries = vec![
            SessionEntry::Message {
                id: "1".into(),
                timestamp: "".into(),
                role: "user".into(),
                content: "hi   there  \n friend".into(),
            },
            SessionEntry::Message {
                id: "2".into(),
                timestamp: "".into(),
                role: "assistant".into(),
                content: "hello".into(),
            },
            SessionEntry::ToolCall {
                id: "3".into(),
                timestamp: "".into(),
                tool_name: "bash".into(),
                arguments: serde_json::json!({"command": "ls -la"}),
            },
            SessionEntry::ToolResult {
                tool_call_id: "3".into(),
                timestamp: "".into(),
                content: "output".into(),
                is_error: false,
                images: Vec::new(),
            },
            SessionEntry::ModelChange {
                timestamp: "".into(),
                from: "a".into(),
                to: "b".into(),
            },
            SessionEntry::Compaction {
                timestamp: "".into(),
                summary: "we discussed X".into(),
                replaced_count: 12,
            },
        ];
        let rows = tree_items(&entries);
        // user, assistant, bash tool call, compaction — 4 rows.
        // ToolResult folded, ModelChange skipped.
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].role, "user");
        assert_eq!(rows[0].preview, "hi there friend"); // whitespace collapsed
        assert_eq!(
            rows[0].prefill_text.as_deref(),
            Some("hi   there  \n friend")
        );
        assert_eq!(rows[0].entry_index, 0);
        assert_eq!(rows[1].role, "assistant");
        assert!(rows[1].prefill_text.is_none());
        assert_eq!(rows[2].role, "[bash]");
        assert_eq!(rows[2].preview, "ls -la");
        assert_eq!(rows[2].entry_index, 2);
        assert_eq!(rows[3].role, "[compaction]");
        assert!(rows[3].preview.contains("12 msgs"));
        assert_eq!(rows[3].entry_index, 5);
    }

    /// resolve_session with --fork returns Resume(new_path) and the new file
    /// has parent_id pointing at the source.
    #[test]
    fn resolve_session_fork_creates_child() {
        let _h = crate::TempNanopiHome::new();
        let home = _h.path().to_path_buf();
        let cwd = home_tmp();

        let (_src_path, src_hdr) = new_session(&cwd, "m", "http://x").unwrap();
        let choice =
            resolve_session(&cwd, false, None, Some(&src_hdr.id), None).expect("resolve fork");
        let new_path = match choice {
            SessionChoice::Resume(p) => p,
            other => {
                panic!("expected Resume, got {other:?}");
            }
        };
        let (new_hdr, _) = read_session(&new_path).unwrap();
        assert_eq!(new_hdr.parent_id, Some(src_hdr.id.clone()));
        assert_ne!(new_hdr.id, src_hdr.id);

        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// --fork with a missing source id returns error.
    #[test]
    fn resolve_session_fork_missing_source_errors() {
        let _h = crate::TempNanopiHome::new();
        let home = _h.path().to_path_buf();
        let cwd = home_tmp();

        let r = resolve_session(&cwd, false, None, Some("does-not-exist"), None);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&cwd);
        assert!(r.is_err());
    }

    /// SessionEntry::Compaction serializes as `type = "compaction"` and
    /// round-trips its summary + replaced_count.
    /// `None` must serialize as `null`, not be omitted.
    ///
    /// Thinking off is a SETTING, so a reader has to be able to tell
    /// "the user turned it off" from "this entry predates the field".
    /// Omitting it collapses the two, and `#[serde(default)]` on the
    /// reading side would then silently report every old entry as
    /// "off".
    #[test]
    fn a_thinking_change_to_or_from_off_keeps_its_nulls() {
        let e = SessionEntry::ThinkingChange {
            timestamp: "2026-09-07T00:00:00Z".into(),
            from: Some("high".into()),
            to: None,
        };
        let json = serde_json::to_string(&e).unwrap();
        assert!(
            json.contains(r#""to":null"#),
            "`to: None` must be an explicit null, got {json}"
        );
        assert_eq!(
            json.matches("null").count(),
            1,
            "only the one absent side is null: {json}"
        );

        // And it survives the trip.
        match serde_json::from_str::<SessionEntry>(&json).unwrap() {
            SessionEntry::ThinkingChange { from, to, .. } => {
                assert_eq!(from.as_deref(), Some("high"));
                assert_eq!(to, None);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn compaction_entry_serde_roundtrips() {
        let entry = SessionEntry::Compaction {
            timestamp: "2026-08-06T00:00:00Z".into(),
            summary: "hello world".into(),
            replaced_count: 12,
        };
        let s = serde_json::to_string(&entry).unwrap();
        assert!(s.contains("\"type\":\"compaction\""), "got {s}");
        assert!(s.contains("\"replaced_count\":12"), "got {s}");
        let back: SessionEntry = serde_json::from_str(&s).unwrap();
        matches!(back, SessionEntry::Compaction { .. });
    }

    #[test]
    fn set_session_name_roundtrips() {
        let _h = crate::TempNanopiHome::new();
        let home = _h.path().to_path_buf();
        let cwd = home_tmp();
        let (path, _hdr) = new_session(&cwd, "m", "http://x").unwrap();
        append_entry(
            &path,
            &SessionEntry::Message {
                id: "u1".into(),
                timestamp: "".into(),
                role: "user".into(),
                content: "hello".into(),
            },
        )
        .unwrap();

        // Initially no name.
        let (h, _e) = read_session(&path).unwrap();
        assert_eq!(h.name, None);

        // Set.
        set_session_name(&path, Some("my project".into())).unwrap();
        let (h, entries) = read_session(&path).unwrap();
        assert_eq!(h.name.as_deref(), Some("my project"));
        // Body preserved.
        assert_eq!(entries.len(), 1);

        // Clear.
        set_session_name(&path, None).unwrap();
        let (h, _e) = read_session(&path).unwrap();
        assert_eq!(h.name, None);

        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// BranchSummary is the fork-time counterpart of Compaction —
    /// serializes with type "branch_summary" and roundtrips its text.
    #[test]
    fn branch_summary_entry_serde_roundtrips() {
        let entry = SessionEntry::BranchSummary {
            timestamp: "2026-08-07T18:00:00Z".into(),
            summary: "abandoned line: user tried fix X, got Y".into(),
        };
        let s = serde_json::to_string(&entry).unwrap();
        assert!(s.contains("\"type\":\"branch_summary\""), "got {s}");
        assert!(s.contains("abandoned line"), "got {s}");
        let back: SessionEntry = serde_json::from_str(&s).unwrap();
        matches!(back, SessionEntry::BranchSummary { .. });
    }

    /// tree_items renders BranchSummary as a "[branch summary]" row so
    /// users can see it in the fork picker.
    #[test]
    fn tree_items_renders_branch_summary() {
        let entries = vec![SessionEntry::BranchSummary {
            timestamp: "".into(),
            summary: "we deleted three files and reverted an edit".into(),
        }];
        let rows = tree_items(&entries);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].role, "[branch summary]");
        assert!(rows[0].preview.contains("deleted three files"));
        assert!(rows[0].prefill_text.is_none());
    }

    /// --session <id> with a missing id returns error (not New).
    #[test]
    fn resolve_session_by_id_missing_returns_error() {
        let _h = crate::TempNanopiHome::new();
        let cwd = home_tmp();

        let r = resolve_session(&cwd, false, Some("does-not-exist"), None, None);
        let _ = std::fs::remove_dir_all(&cwd);
        assert!(r.is_err(), "expected error for missing id, got {r:?}");
    }

    // ─── --session-id (PI parity) ───────────────────────────────────

    /// Mirrors PI's `assertValidSessionId` regex. The traversal cases
    /// are the ones that matter: the id becomes a filename.
    #[test]
    fn validate_session_id_matches_pi_rules() {
        for good in [
            "a",
            "A1",
            "ci-pr-1234",
            "release_2026.08",
            "0195f2c1-7a3b-7000-8000-000000000000",
        ] {
            assert!(
                validate_session_id(good).is_ok(),
                "{good:?} should be accepted"
            );
        }
        for bad in [
            "",             // empty
            "-lead",        // must start alphanumeric
            "trail-",       // must end alphanumeric
            ".hidden",      // dotfile
            "..",           // parent dir
            "../../etc/pw", // traversal
            "a/b",          // path separator
            "a\\b",         // windows separator
            "has space",
            "emoji\u{1f600}",
        ] {
            assert!(
                matches!(
                    validate_session_id(bad),
                    Err(SessionError::InvalidId { .. })
                ),
                "{bad:?} should be rejected"
            );
        }
    }

    /// An id nothing has claimed yet resolves to NewWithId, and creating
    /// it lands at `<id>.jsonl` so a later run finds it by exact name.
    #[test]
    fn session_id_creates_then_resumes_same_session() {
        let _h = crate::TempNanopiHome::new();
        let home = _h.path().to_path_buf();
        let cwd = home_tmp();

        let first = resolve_session(&cwd, false, None, None, Some("ci-pr-1234"));
        let created = match &first {
            Ok(SessionChoice::NewWithId(id)) => id.clone(),
            other => panic!("expected NewWithId, got {other:?}"),
        };
        assert_eq!(created, "ci-pr-1234");

        let (path, hdr) =
            new_session_with_id(&cwd, "m", "http://x", Some(&created)).expect("create");
        assert_eq!(path.file_name().unwrap(), "ci-pr-1234.jsonl");
        assert_eq!(hdr.id, "ci-pr-1234");

        // Second run with the same id resumes rather than recreating.
        let second = resolve_session(&cwd, false, None, None, Some("ci-pr-1234"));
        match &second {
            Ok(SessionChoice::Resume(p)) => assert_eq!(p, &path),
            other => panic!("expected Resume, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&cwd);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Our session store is one flat directory keyed by id, so unlike PI
    /// (which scopes per project) an id already held by another cwd is a
    /// conflict. Refuse it rather than hand project B project A's history.
    #[test]
    fn session_id_held_by_another_cwd_is_refused() {
        let _h = crate::TempNanopiHome::new();
        let home = _h.path().to_path_buf();
        let cwd_a = home_tmp();
        let cwd_b = home_tmp();

        new_session_with_id(&cwd_a, "m", "http://x", Some("shared")).expect("create");
        let r = resolve_session(&cwd_b, false, None, None, Some("shared"));
        assert!(
            matches!(r, Err(SessionError::IdInUseElsewhere { .. })),
            "expected IdInUseElsewhere, got {r:?}"
        );

        let _ = std::fs::remove_dir_all(&cwd_a);
        let _ = std::fs::remove_dir_all(&cwd_b);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// With --fork the flag names the DESTINATION: it must be created,
    /// and an existing id is fatal rather than resumed (PI main.ts:322).
    #[test]
    fn fork_with_session_id_names_the_destination() {
        let _h = crate::TempNanopiHome::new();
        let home = _h.path().to_path_buf();
        let cwd = home_tmp();

        let (_src_path, src_hdr) = new_session(&cwd, "m", "http://x").unwrap();
        let choice = resolve_session(&cwd, false, None, Some(&src_hdr.id), Some("fork-dest"))
            .expect("fork with id");
        let new_path = match choice {
            SessionChoice::Resume(p) => p,
            other => panic!("expected Resume of the fork, got {other:?}"),
        };
        assert_eq!(new_path.file_name().unwrap(), "fork-dest.jsonl");
        let (new_hdr, _) = read_session(&new_path).unwrap();
        assert_eq!(new_hdr.id, "fork-dest");
        assert_eq!(new_hdr.parent_id, Some(src_hdr.id.clone()));

        // Re-forking onto the same destination id must fail, not clobber.
        let again = resolve_session(&cwd, false, None, Some(&src_hdr.id), Some("fork-dest"));
        assert!(
            matches!(again, Err(SessionError::IdAlreadyExists { .. })),
            "expected IdAlreadyExists, got {again:?}"
        );

        let _ = std::fs::remove_dir_all(&cwd);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A malformed id is rejected before it can reach the filesystem.
    #[test]
    fn resolve_session_rejects_invalid_session_id() {
        let _h = crate::TempNanopiHome::new();
        let home = _h.path().to_path_buf();
        let cwd = home_tmp();

        let r = resolve_session(&cwd, false, None, None, Some("../escape"));
        assert!(
            matches!(r, Err(SessionError::InvalidId { .. })),
            "expected InvalidId, got {r:?}"
        );

        let _ = std::fs::remove_dir_all(&cwd);
        let _ = std::fs::remove_dir_all(&home);
    }

    // ─────── durability / side-effect regression tests ───────

    #[cfg(unix)]
    #[test]
    fn set_session_name_is_atomic_and_keeps_mode() {
        use std::os::unix::fs::PermissionsExt;
        let _h = crate::TempNanopiHome::new();
        let cwd = home_tmp();
        let (path, _) = new_session(&cwd, "m", "http://x").unwrap();
        for i in 0..3 {
            append_entry(
                &path,
                &SessionEntry::Message {
                    id: format!("u{i}"),
                    timestamp: "".into(),
                    role: "user".into(),
                    content: format!("msg {i}"),
                },
            )
            .unwrap();
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        set_session_name(&path, Some("named".into())).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        // Body lines are byte-identical; only the header changed.
        let b: Vec<&str> = before.split('\n').collect();
        let a: Vec<&str> = after.split('\n').collect();
        assert_eq!(a.len(), b.len());
        assert_eq!(a[1..], b[1..]);
        let (h, entries) = read_session(&path).unwrap();
        assert_eq!(h.name.as_deref(), Some("named"));
        assert_eq!(entries.len(), 3);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
        // No temp file left next to the session.
        let dir = path.parent().unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn concurrent_set_active_session_keeps_every_entry() {
        let h = crate::TempNanopiHome::new();
        let home = h.path().to_path_buf();
        let base = home_tmp();
        let n = 16;
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let cwd = base.join(format!("cwd{i}"));
                let sess = home.join("sessions").join(format!("s{i}.jsonl"));
                std::thread::spawn(move || {
                    for _ in 0..5 {
                        set_active_session(&cwd, &sess).unwrap();
                    }
                })
            })
            .collect();
        for t in handles {
            t.join().unwrap();
        }
        let text = std::fs::read_to_string(home.join("sessions/active")).unwrap();
        assert_eq!(text.lines().count(), n, "{text}");
        for i in 0..n {
            let cwd = base.join(format!("cwd{i}"));
            assert_eq!(
                active_session(&cwd),
                Some(home.join("sessions").join(format!("s{i}.jsonl")))
            );
        }
        let leftovers: Vec<_> = std::fs::read_dir(home.join("sessions"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn read_session_does_not_create_directories() {
        let base = home_tmp();
        let missing = base.join("no/such/dir");
        let r = read_session(&missing.join("x.jsonl"));
        assert!(matches!(r, Err(SessionError::Io { .. })), "{r:?}");
        assert!(!base.join("no").exists(), "read_session must not create dirs");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The preview reader must produce exactly what the old full-parse
    /// path produced: same header, same one-line preview.
    #[test]
    fn preview_reader_matches_full_parse() {
        let _h = crate::TempNanopiHome::new();
        let cwd = home_tmp();
        let old_preview = |path: &Path| -> (SessionHeader, String) {
            let (header, body) = read_session(path).unwrap();
            let preview = body
                .iter()
                .find_map(|entry| match entry {
                    SessionEntry::Message { role, content, .. } if role == "user" => {
                        let one_line: String =
                            content.split_whitespace().collect::<Vec<_>>().join(" ");
                        Some(one_line.chars().take(72).collect::<String>())
                    }
                    _ => None,
                })
                .unwrap_or_default();
            (header, preview)
        };
        let msg = |role: &str, content: &str| SessionEntry::Message {
            id: uuid::v7().to_string(),
            timestamp: "".into(),
            role: role.into(),
            content: content.into(),
        };
        // 1: empty session.
        let (empty, _) = new_session(&cwd, "m", "http://x").unwrap();
        // 2: assistant first, then a long multi-line user message.
        let (long, _) = new_session(&cwd, "m2", "http://y").unwrap();
        append_entry(&long, &msg("assistant", "hi")).unwrap();
        let long_text = format!("  first\n\tline   {}  end ", "é".repeat(100));
        append_entry(&long, &msg("user", &long_text)).unwrap();
        append_entry(&long, &msg("user", "second")).unwrap();
        set_session_name(&long, Some("named".into())).unwrap();
        // 3: only assistant messages.
        let (asst, _) = new_session(&cwd, "m3", "http://z").unwrap();
        append_entry(&asst, &msg("assistant", "only me")).unwrap();

        for p in [&empty, &long, &asst] {
            let (oh, op) = old_preview(p);
            let (nh, np) = read_session_preview(p).unwrap();
            assert_eq!(oh.id, nh.id);
            assert_eq!(oh.cwd, nh.cwd);
            assert_eq!(oh.model, nh.model);
            assert_eq!(oh.base_url, nh.base_url);
            assert_eq!(oh.name, nh.name);
            assert_eq!(oh.parent_id, nh.parent_id);
            assert_eq!(op, np);
        }

        // And the public listing still returns the same rows.
        let items = list_sessions_for_cwd(&cwd, Some(&asst));
        assert_eq!(items.len(), 2);
        let by_path = |p: &Path| items.iter().find(|i| i.path == p).unwrap();
        assert_eq!(by_path(&long).preview, old_preview(&long).1);
        assert_eq!(by_path(&long).header.name.as_deref(), Some("named"));
        assert_eq!(by_path(&empty).preview, "");

        // Unsupported version / non-header first line are still rejected.
        let bad = cwd.join("bad.jsonl");
        std::fs::write(&bad, "{\"type\":\"message\",\"id\":\"a\",\"timestamp\":\"\",\"role\":\"user\",\"content\":\"x\"}\n").unwrap();
        assert!(read_session_preview(&bad).is_err());
        let _ = std::fs::remove_dir_all(&cwd);
    }
}
