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

/// Stored in place of a reply the user interrupted; not model output.
pub(crate) const ABORTED_REPLY: &str = "[Previous response was aborted by the user \
     before completion. Ignore this turn and \
     respond only to the next user message.]";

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
        /// Model that wrote an assistant reply. Absent for user turns and
        /// in older sessions.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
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
    /// A presentation checkpoint. Its inline payload and absolute tail
    /// anchor are committed together. Old marker-only entries are inert.
    #[serde(rename = "checkpoint")]
    Checkpoint {
        #[serde(default, deserialize_with = "checkpoint_field")]
        timestamp: String,
        /// 1-based JSONL line where the kept tail starts.
        #[serde(default, deserialize_with = "checkpoint_field")]
        cut_index: u64,
        #[serde(default, deserialize_with = "checkpoint_field")]
        replaced_count: usize,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "checkpoint_field"
        )]
        payload: Option<Box<crate::agent::checkpoint::CommittedCheckpoint>>,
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
    /// Written when the user quits with work still in flight (design
    /// agent-steps §8): what was stopped, so the next resume of this
    /// session can say so. Bookkeeping for the user, never replayed to
    /// the model. Every field defaults, so a reader tolerates an entry
    /// written by a later version with fewer or more fields.
    #[serde(rename = "quit_state")]
    QuitState {
        #[serde(default)]
        timestamp: String,
        /// `"stop"`, or `"keep"` for the keep-running exit (agents detached).
        #[serde(default)]
        mode: String,
        #[serde(default)]
        agents: Vec<QuitAgent>,
        #[serde(default)]
        tasks: Vec<QuitTask>,
        /// Background jobs that ended with the process.
        #[serde(default)]
        jobs_stopped: usize,
    },
    /// Written when the user switches the session work personality
    /// (`/personality efficient|cautious`, todo-0.19.1 #7). Symmetric
    /// with `ThinkingChange`: a knob position, replayed by session
    /// loading into the resumed `SessionHeader.personality`. `None` on
    /// the `to` side means "cleared back to unset" — serialized as
    /// `null` so "off" stays distinguishable from an old entry that
    /// predates this field.
    #[serde(rename = "personality_change")]
    PersonalityChange {
        timestamp: String,
        from: Option<String>,
        to: Option<String>,
    },
    /// ISSUE #5: an idle-compaction pass considered history `version`
    /// (skipped, committed, failed or cancelled). Local metadata only:
    /// replayed into the compaction gate so a reload never re-tries the
    /// same version, and its timestamp marks local activity. Never part
    /// of the provider-facing context, never a tree/export row.
    #[serde(rename = "idle_compact_attempt")]
    IdleCompactAttempt {
        #[serde(default)]
        timestamp: String,
        version: u64,
    },
}

/// One agent that was live when the user quit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuitAgent {
    pub id: String,
    pub label: String,
    /// The agent's archive directory (holds `brief.md`).
    pub dir: String,
    pub state: String,
    pub pid: Option<u32>,
}

/// One scheduled task that had not fired when the user quit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuitTask {
    pub id: u32,
    pub text: String,
    /// Wall-clock due time, seconds since the Unix epoch.
    pub due_unix: u64,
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
    /// Session work personality (`/personality`, todo-0.19.1 #7),
    /// carried by `PersonalityChange` entries replayed in order.
    /// `None` = unset: the session keeps the previous behavior. A
    /// header written before this field existed (or a fork of an old
    /// session) reads as `None`, which is the compatible answer.
    pub personality: Option<crate::personality::Personality>,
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
        personality: None,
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
        personality: None,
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
        personality: None,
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

// A damaged optional checkpoint must not hide the remaining transcript.
fn checkpoint_field<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    serde_json::Value::deserialize(deserializer)
        .map(|value| serde_json::from_value(value).unwrap_or_default())
}

fn session_io(path: &Path, source: std::io::Error) -> SessionError {
    SessionError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Resolve existing symlinks and lock a stable inode across transcript renames.
fn lock_session(path: &Path) -> Result<(PathBuf, File), SessionError> {
    let path = match path.canonicalize() {
        Ok(path) => path,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
        Err(err) => return Err(session_io(path, err)),
    };
    // An empty or file-name-less path (``, `/`, `dir/..`) would make the
    // lock `..lock` in the cwd; refuse before touching the filesystem.
    let Some(file_name) = path.file_name().filter(|n| !n.is_empty()) else {
        return Err(session_io(
            &path,
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "session path has no file name",
            ),
        ));
    };
    let mut name = std::ffi::OsString::from(".");
    name.push(file_name);
    name.push(".lock");
    let lock_path = path.with_file_name(name);
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|e| session_io(&lock_path, e))?;
    lock.lock().map_err(|e| session_io(&lock_path, e))?;
    Ok((path, lock))
}

/// Append one entry to a session file. Each entry is one line.
pub fn append_entry(path: &Path, entry: &SessionEntry) -> Result<(), SessionError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| SessionError::Io {
            path: parent.to_path_buf(),
            source: e,
        })?;
    }
    let (path, _lock) = lock_session(path)?;
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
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

/// The sole commit point is the same-directory rename. Preserve all old
/// bytes (including blank lines) and reject a stale replay under the same
/// lock used by appenders and header edits.
pub(crate) fn commit_checkpoint(
    path: &Path,
    snapshot: Vec<u8>,
    entry: &SessionEntry,
) -> Result<(), SessionError> {
    commit_checkpoint_with(path, snapshot, entry, crate::util::fsx::atomic_write)
}

pub(crate) fn commit_checkpoint_with(
    path: &Path,
    mut snapshot: Vec<u8>,
    entry: &SessionEntry,
    replace: impl FnOnce(&Path, &[u8]) -> std::io::Result<()>,
) -> Result<(), SessionError> {
    let (path, _lock) = lock_session(path)?;
    if std::fs::read(&path).map_err(|e| session_io(&path, e))? != snapshot {
        return Err(session_io(
            &path,
            std::io::Error::other("session changed during compaction"),
        ));
    }
    if !snapshot.ends_with(b"\n") {
        snapshot.push(b'\n');
    }
    serde_json::to_writer(&mut snapshot, entry).expect("serialize checkpoint");
    snapshot.push(b'\n');
    replace(&path, &snapshot).map_err(|e| session_io(&path, e))?;
    // Best effort after the commit: never report a rollback after rename.
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        let _ = File::open(parent).and_then(|dir| dir.sync_all());
    }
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
///
/// The *destination* id is fresh when `new_id` is `None`, or
/// caller-chosen when `Some` — this is `--fork X --session-id Y`.
pub fn fork_session_with_id(
    cwd: &Path,
    source: &Path,
    new_id: Option<&str>,
) -> Result<(PathBuf, SessionHeader), SessionError> {
    let (src_hdr, entries) = read_numbered_session(source)?;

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
        personality: src_hdr.personality,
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
    copy_fork_entries(&path, entries.into_iter())?;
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
    let (src_hdr, entries) = read_numbered_session(source)?;

    let copy_until = target_entry_index.min(entries.len());
    let prefill = entries.get(target_entry_index).and_then(|(_, e)| match e {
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
        personality: src_hdr.personality,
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
    copy_fork_entries(&path, entries.into_iter().take(copy_until))?;
    Ok((path, header, prefill))
}

fn copy_fork_entries(
    path: &Path,
    entries: impl Iterator<Item = (u64, SessionEntry)>,
) -> Result<(), SessionError> {
    let mut lines = std::collections::HashMap::new();
    for (i, (line, mut entry)) in entries.enumerate() {
        // Forks reserialize entries without blank lines. Rebase both
        // the tail anchor and evidence, leaving invalid markers inert.
        if let SessionEntry::Checkpoint {
            cut_index, payload, ..
        } = &mut entry
        {
            *cut_index = lines.get(cut_index).copied().unwrap_or(0);
            if let Some(payload) = payload {
                payload.state.original_message_refs = payload
                    .state
                    .original_message_refs
                    .iter()
                    .map(|line| lines.get(line).copied().unwrap_or(0))
                    .collect();
            }
        }
        lines.insert(line, i as u64 + 2);
        append_entry(path, &entry)?;
    }
    Ok(())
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
            SessionEntry::Checkpoint {
                cut_index,
                replaced_count,
                ..
            } => {
                // ISSUE #4: the switch marker itself — the raw history
                // is still in every row above it, so the marker names
                // WHERE the checkpoint begins rather than hiding anything.
                out.push(TreeRow {
                    entry_index: i,
                    role: "[checkpoint]".into(),
                    preview: format!(
                        "{} msgs summarized → kept from entry {}",
                        replaced_count, cut_index
                    ),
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
            SessionEntry::PersonalityChange { .. } => {}
            // Bookkeeping about how the last run ended, not a turn.
            SessionEntry::QuitState { .. } => {}
            // Local idle-compaction metadata (ISSUE #5), not a turn.
            SessionEntry::IdleCompactAttempt { .. } => {}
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
    let (locked_path, _lock) = lock_session(path)?;
    let mut buf = String::new();
    std::fs::File::open(&locked_path)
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
    crate::tool::file_state::atomic_write(&locked_path, lines.join("\n").as_bytes()).map_err(
        |e| SessionError::Io {
            path: path.to_path_buf(),
            source: e,
        },
    )?;
    Ok(())
}

/// Record a personality switch as a `PersonalityChange` entry appended
/// to the session. Append, not a header rewrite like `/name`: the
/// value is replayed in order by session loading, so a switch made
/// before a compaction survives it the same way a thinking change
/// does. Best-effort callers ignore the error — a full disk must not
/// turn a cosmetic setting into a failed command.
pub fn append_personality_change(
    path: &Path,
    from: Option<crate::personality::Personality>,
    to: Option<crate::personality::Personality>,
) -> Result<(), SessionError> {
    append_entry(
        path,
        &SessionEntry::PersonalityChange {
            timestamp: time::now_iso8601(),
            from: from.map(|p| p.as_str().to_string()),
            to: to.map(|p| p.as_str().to_string()),
        },
    )
}

/// Record an idle-compaction attempt for history `version` (ISSUE #5).
pub fn append_idle_compact_attempt(path: &Path, version: u64) -> Result<(), SessionError> {
    append_entry(
        path,
        &SessionEntry::IdleCompactAttempt {
            timestamp: time::now_iso8601(),
            version,
        },
    )
}

/// The history version of the last idle-compaction attempt, if any.
pub(crate) fn last_idle_compact_version<'a>(
    entries: impl DoubleEndedIterator<Item = &'a SessionEntry>,
) -> Option<u64> {
    entries.rev().find_map(|e| match e {
        SessionEntry::IdleCompactAttempt { version, .. } => Some(*version),
        _ => None,
    })
}

/// Local last-activity time (ISSUE #5): the later of the last user
/// message and the last idle-compaction attempt, as recorded in the
/// session. Local metadata for idle decisions only — never sent to a
/// provider. ISO-8601 UTC strings compare chronologically.
pub(crate) fn last_local_activity<'a>(
    entries: impl DoubleEndedIterator<Item = &'a SessionEntry> + Clone,
) -> Option<String> {
    let user = entries.clone().rev().find_map(|e| match e {
        SessionEntry::Message {
            role, timestamp, ..
        } if role == "user" => Some(timestamp),
        _ => None,
    });
    let idle = entries.rev().find_map(|e| match e {
        SessionEntry::IdleCompactAttempt { timestamp, .. } => Some(timestamp),
        _ => None,
    });
    user.into_iter()
        .chain(idle)
        .filter(|t| !t.is_empty())
        .max()
        .cloned()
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
                personality: None,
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
    let (header, entries) = read_numbered_session(path)?;
    Ok((
        header,
        entries.into_iter().map(|(_, entry)| entry).collect(),
    ))
}

pub(crate) type NumberedEntries = Vec<(u64, SessionEntry)>;

pub(crate) fn read_numbered_session(
    path: &Path,
) -> Result<(SessionHeader, NumberedEntries), SessionError> {
    let file = File::open(path).map_err(|e| session_io(path, e))?;
    parse_session(path, BufReader::new(file))
}

pub(crate) fn parse_session(
    path: &Path,
    reader: impl BufRead,
) -> Result<(SessionHeader, NumberedEntries), SessionError> {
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
        // Personality is a knob replayed in order (todo-0.19.1 #7):
        // apply every switch seen while reading, so the returned
        // header carries the value in force at the end of the
        // transcript — the same answer a resumed session must load
        // with. A switch is a knob position like `ThinkingChange`,
        // not conversation content, so it stays out of `entries`
        // readers' way exactly as they are used to.
        if let SessionEntry::PersonalityChange { to, .. } = &entry {
            if let Some(header) = header.as_mut() {
                header.personality = to
                    .as_deref()
                    .and_then(crate::personality::Personality::parse);
            }
        }
        entries.push(((line_no + 1) as u64, entry));
    }
    Ok((header.ok_or(SessionError::NotASession)?, entries))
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
            && name
                .to_str()
                .and_then(|n| n.strip_suffix(".jsonl"))
                .is_some_and(|id| validate_session_id(id).is_ok())
        {
            return dir.join(name);
        }
    }
    path.to_owned()
}

#[cfg(test)]
mod tests;
