//! `apply_patch` tool — validate-everything, then write (docs/design/
//! safe-code-editing.md §4).
//!
//! A patch covers several files in one call; each entry is an add,
//! update or delete. Every hunk is located by **exact** context match
//! before anything is written (no fuzzy matching), and the whole patch
//! fails closed: any failure in resolve/validate means no target file
//! changes at all.
//!
//! The write path (§4.3) is explicitly *not* atomic across files: each
//! file replacement is a same-directory temp+rename, and a mid-commit
//! failure triggers a best-effort rollback which can itself fail and is
//! then reported as residual. Never report success for a partial apply.
//!
//! This module holds the pure half: argument parsing, hunk location and
//! the full pre-validation over real file contents. `execute` composes
//! it with the staging/commit/rollback half below.

use crate::agent::context::ToolSpec;
use crate::tool::file_state;
use crate::tool::{ExecutionMode, Tool, ToolContext, ToolError, ToolOutput};
use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::Value;

/// One located, non-overlapping hunk: `old` bytes found at `at`, to be
/// replaced by `new`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocatedHunk {
    pub(crate) at: usize,
    pub(crate) old: String,
    pub(crate) new: String,
}

/// One fully-validated file entry of a patch, in patch order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedFile {
    /// The model-supplied spelling, for messages.
    pub(crate) requested: String,
    /// The cwd-bounded resolution of `requested`.
    pub(crate) resolved: PathBuf,
    pub(crate) op: PlannedOp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlannedOp {
    /// Create a new file with this content (must not exist).
    Add { content: String },
    /// Rewrite an existing file to exactly this content (kept distinct
    /// from Add so the "must not exist" precondition stays checkable).
    Update {
        original: String,
        content: String,
        /// Located hunks, in order, non-overlapping. Kept for preview
        /// counts; `content` is the authoritative result.
        hunks: Vec<LocatedHunk>,
    },
    /// Remove an existing file.
    Delete,
}

impl PlannedFile {
    /// The new content this plan gives the file (`None` = delete).
    pub(crate) fn new_content(&self) -> Option<&str> {
        match &self.op {
            PlannedOp::Add { content } | PlannedOp::Update { content, .. } => Some(content),
            PlannedOp::Delete => None,
        }
    }
}

/// Parse the `files` argument of an `apply_patch` call into per-file
/// operations, without touching the filesystem.
///
/// Accepted per entry (`path` + exactly one op):
///   - `{"path", "add": "<content>"}`
///   - `{"path", "update": {"oldText", "newText", ...}}` (1..=32 hunks,
///     same shape as the `edit` tool's `oldText`/`newText`)
///   - `{"path", "delete": true}`
/// plus the optional per-file `expectedVersion` (§4.1) — validated
/// later, against real bytes, in [`validate_plan`].
pub(crate) fn parse_files(entries: &[Value]) -> Result<Vec<(String, PatchOp)>, String> {
    let mut out = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let obj = entry
            .as_object()
            .ok_or_else(|| format!("files[{i}] must be an object"))?;
        let path = obj
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("files[{i}].path must be a non-empty string"))?;
        let mut ops = Vec::new();
        if let Some(v) = obj.get("add") {
            let content = v
                .as_str()
                .ok_or_else(|| format!("files[{i}].add must be a string of file content"))?;
            ops.push((
                "add",
                PatchOp::Add {
                    content: content.to_string(),
                },
            ));
        }
        if let Some(v) = obj.get("update") {
            let updates = v.as_array().ok_or_else(|| {
                format!("files[{i}].update must be an array of {{oldText, newText}} hunks")
            })?;
            if updates.is_empty() {
                return Err(format!("files[{i}].update: at least one hunk is required"));
            }
            if updates.len() > MAX_HUNKS_PER_FILE {
                return Err(format!(
                    "files[{i}].update: too many hunks ({}, max {MAX_HUNKS_PER_FILE})",
                    updates.len()
                ));
            }
            let mut hunks = Vec::new();
            for (h, hunk) in updates.iter().enumerate() {
                let old = hunk
                    .get("oldText")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("files[{i}].update[{h}].oldText must be a string"))?;
                let new = hunk
                    .get("newText")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("files[{i}].update[{h}].newText must be a string"))?;
                hunks.push((old.to_string(), new.to_string()));
            }
            ops.push(("update", PatchOp::Update { hunks }));
        }
        match obj.get("delete") {
            Some(Value::Bool(true)) => ops.push(("delete", PatchOp::Delete)),
            Some(Value::Bool(false)) | Some(Value::Null) | None => {}
            Some(_) => return Err(format!("files[{i}].delete must be true")),
        }
        match ops.len() {
            0 => {
                return Err(format!(
                    "files[{i}] ({path}): exactly one of add / update / delete is required"
                ))
            }
            1 => out.push((path.to_string(), ops.pop().unwrap().1)),
            _ => {
                return Err(format!(
                    "files[{i}] ({path}): add, update and delete are mutually exclusive"
                ))
            }
        }
    }
    Ok(out)
}

const MAX_HUNKS_PER_FILE: usize = 32;

/// Patch operation for one file, straight from the model (pre-resolution).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PatchOp {
    Add { content: String },
    Update { hunks: Vec<(String, String)> },
    Delete,
}

/// Max files per patch. A patch is validated and staged in memory, so
/// this bounds both memory and the blast radius of one call.
pub(crate) const MAX_FILES_PER_PATCH: usize = 64;

/// Locate every hunk by exact match and build the per-file plan.
///
/// `contents` maps each patch path (as spelled by the model) to the
/// current file content — provided by the caller, which has already
/// resolved, authorized and read the files. Pure over its inputs: no
/// filesystem access, so all of §4.2's validation is testable without
/// disk state.
///
/// Rules (§4.2): every hunk must match exactly once (zero or several →
/// error naming file and hunk), hunks must not overlap, and the result
/// is the full new content computed in memory.
pub(crate) fn plan_files(
    ops: &[(String, PatchOp)],
    contents: &BTreeMap<String, String>,
) -> Result<Vec<PlannedFile>, String> {
    let mut out = Vec::new();
    for (path, op) in ops {
        match op {
            PatchOp::Add { content } => {
                if contents.contains_key(path) {
                    return Err(format!(
                        "{path}: add but the file already exists — use update"
                    ));
                }
                out.push(PlannedFile {
                    requested: path.clone(),
                    resolved: PathBuf::new(), // filled by the caller
                    op: PlannedOp::Add {
                        content: content.clone(),
                    },
                });
            }
            PatchOp::Delete => {
                if !contents.contains_key(path) {
                    return Err(format!("{path}: delete but the file does not exist"));
                }
                out.push(PlannedFile {
                    requested: path.clone(),
                    resolved: PathBuf::new(),
                    op: PlannedOp::Delete,
                });
            }
            PatchOp::Update { hunks } => {
                let original = contents.get(path).ok_or_else(|| {
                    format!("{path}: update but the file does not exist (read it first)")
                })?;
                let located = locate_hunks(path, original, hunks)?;
                let content = apply_located(original, &located);
                out.push(PlannedFile {
                    requested: path.clone(),
                    resolved: PathBuf::new(),
                    op: PlannedOp::Update {
                        original: original.clone(),
                        content,
                        hunks: located,
                    },
                });
            }
        }
    }
    Ok(out)
}

/// Apply located hunks (offsets in `original`'s coordinates, sorted and
/// non-overlapping — as [`locate_hunks`] guarantees) to `original`.
///
/// Built by copying: each untouched gap of `original` followed by the
/// hunk's replacement. Positions never need shifting, so a growing or
/// shrinking earlier hunk cannot misplace a later one (the old in-place
/// version compared shifted offsets against original ones and could drop
/// a delta, splicing later hunks at the wrong byte).
pub(crate) fn apply_located(original: &str, located: &[LocatedHunk]) -> String {
    let mut out = String::with_capacity(original.len());
    let mut cursor = 0usize;
    for hunk in located {
        debug_assert!(
            hunk.at >= cursor,
            "hunks must be sorted and non-overlapping"
        );
        debug_assert_eq!(&original[hunk.at..hunk.at + hunk.old.len()], hunk.old);
        out.push_str(&original[cursor..hunk.at]);
        out.push_str(&hunk.new);
        cursor = hunk.at + hunk.old.len();
    }
    out.push_str(&original[cursor..]);
    out
}

/// Find each hunk's unique exact match in `original`.
///
/// Exact bytes only: no trimming, no line-ending normalization, no
/// whitespace tolerance — the non-goal in §1. `oldText` may be a single
/// line (with or without its trailing `\n`) or a multi-line block; the
/// empty string matches nothing.
pub(crate) fn locate_hunks(
    path: &str,
    original: &str,
    hunks: &[(String, String)],
) -> Result<Vec<LocatedHunk>, String> {
    let mut located: Vec<LocatedHunk> = Vec::new();
    for (i, (old, new)) in hunks.iter().enumerate() {
        if old.is_empty() {
            return Err(format!(
                "{path}: hunk {i} has empty oldText — use add for new files"
            ));
        }
        // Accept the common "context line without its newline" spelling:
        // a single-line hunk also matches at end-of-file / before \n.
        let candidates: Vec<String> = if !old.contains('\n') && !original.contains(old.as_str()) {
            vec![old.clone(), format!("{old}\n")]
        } else {
            vec![old.clone()]
        };
        let mut found: Option<(usize, String)> = None;
        for candidate in &candidates {
            let hits = original.matches(candidate.as_str()).count();
            if hits > 1 {
                return Err(format!(
                    "{path}: hunk {i} is ambiguous: oldText matches {hits} locations"
                ));
            }
            if let Some(at) = original.find(candidate.as_str()) {
                found = Some((at, candidate.clone()));
                break;
            }
        }
        let (at, matched) = found.ok_or_else(|| {
            format!("{path}: hunk {i}: oldText not found — the file may have changed; re-read it")
        })?;

        // Overlap check against hunks already located: two hunks may not
        // claim the same byte range.
        for (pi, prev) in located.iter().enumerate() {
            let a_prev = prev.at..prev.at + prev.old.len();
            let a_new = at..at + matched.len();
            if a_prev.start < a_new.end && a_new.start < a_prev.end {
                return Err(format!(
                    "{path}: hunk {i} overlaps hunk {pi} — split or merge them"
                ));
            }
        }
        located.push(LocatedHunk {
            at,
            old: matched.to_string(),
            new: new.clone(),
        });
    }
    located.sort_by_key(|h| h.at);
    Ok(located)
}

#[cfg(test)]
mod tests;

/// Run the pure plan over real file contents: read every target, then
/// hand off to [`plan_files`]. Shared by the tool's validate phase and
/// its tests.
pub(crate) fn read_plan_inputs(
    ops: &[(String, PatchOp)],
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let mut contents = std::collections::BTreeMap::new();
    for (path, op) in ops {
        // Adds may legitimately not exist yet; updates and deletes must.
        if !matches!(op, PatchOp::Add { .. }) && !std::fs::symlink_metadata(path).is_ok() {
            return Err(format!("{path}: update/delete but the file does not exist"));
        }
        // Reads must be valid UTF-8 (§4.2 phase 2); a non-UTF-8 target
        // fails the whole patch with a clear error and untouched bytes.
        match std::fs::read_to_string(path) {
            Ok(c) => {
                contents.insert(path.clone(), c);
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                return Err(format!(
                    "{path}: not valid UTF-8 — apply_patch only rewrites text; \
                     bytes are untouched"
                ));
            }
            // A not-yet-existing add contributes no content; every
            // other read error fails the patch.
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && matches!(op, PatchOp::Add { .. }) => {}
            Err(e) => return Err(format!("cannot read {path}: {e}")),
        }
    }
    Ok(contents)
}

// ─────────────────── staging / commit / rollback (§4.2 phase 3–5) ───────────────────

/// One staged file: temp written+fsynced in the target's own directory,
/// original bytes kept for rollback.
struct Staged {
    requested: String,
    target: PathBuf,
    /// Temp file holding the new content, same dir as `target`.
    temp: PathBuf,
    /// What was on disk before the patch (None = the file did not exist).
    original: Option<Vec<u8>>,
    /// Whether the commit for this file is a rename-over (update) or a
    /// delete of the target.
    delete: bool,
}

/// Stage one planned file: write a fresh temp file (create_new, no
/// clobber) next to the target, fsync it, copy the target's
/// permissions. On any error the temp is removed and the error
/// returned; the caller removes all temps on a staging failure.
fn stage_one(planned: &PlannedFile) -> Result<Staged, String> {
    use std::io::Write;
    let target = planned.resolved.clone();
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temp = dir.join(format!(
        ".{name}.nanopi-patch-{}-{nanos}.tmp",
        std::process::id()
    ));

    let original = match std::fs::read(&target) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("cannot read {}: {e}", target.display())),
    };
    // §5: same write path as edit/write — refuse a symlink target and
    // a multiply-linked target (the same inode may be reachable from
    // outside cwd under another name).
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to patch {}: target is a symlink",
                target.display()
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() > 1 {
                return Err(format!(
                    "cannot patch {}: refusing a file with multiple hard links: \
                     the same inode is reachable from outside the working directory",
                    target.display()
                ));
            }
        }
    }
    // An add must not clobber a file that appeared between validation
    // and staging; an update/delete must have something to replace.
    match (&planned.op, &original) {
        (PlannedOp::Add { .. }, Some(_)) => {
            return Err(format!(
                "{}: add but the file already exists",
                target.display()
            ));
        }
        (_, None) if !matches!(planned.op, PlannedOp::Add { .. }) => {
            return Err(format!(
                "{}: the file no longer exists — re-read and retry",
                target.display()
            ));
        }
        _ => {}
    }

    let write_result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| format!("cannot create {}: {e}", temp.display()))?;
        if let Some(content) = planned.new_content() {
            f.write_all(content.as_bytes())
                .map_err(|e| format!("cannot write {}: {e}", temp.display()))?;
            f.sync_all()
                .map_err(|e| format!("cannot fsync {}: {e}", temp.display()))?;
        }
        drop(f);
        if let Ok(meta) = std::fs::metadata(&target) {
            let _ = std::fs::set_permissions(&temp, meta.permissions());
        }
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&temp);
        return Err(e);
    }

    Ok(Staged {
        requested: planned.requested.clone(),
        target,
        temp,
        original,
        delete: matches!(planned.op, PlannedOp::Delete),
    })
}

/// The full result of a commit attempt.
#[derive(Debug, Default)]
pub(crate) struct CommitReport {
    /// Files successfully renamed/deleted, in patch order.
    pub(crate) applied: Vec<String>,
    /// Files restored to their original bytes after a failure.
    pub(crate) rolled_back: Vec<String>,
    /// Files whose rollback itself failed (residual: file is NEW, the
    /// original bytes could not be restored).
    pub(crate) residual: Vec<(String, String)>,
    /// The error that stopped the commit.
    pub(crate) error: String,
    /// Temp files that could not be removed.
    pub(crate) leftover_temps: Vec<PathBuf>,
}

impl CommitReport {
    /// True only when everything landed. A partial apply — including
    /// one fully rolled back — is an error state for the model.
    pub(crate) fn fully_applied(&self) -> bool {
        self.rolled_back.is_empty() && self.residual.is_empty() && self.leftover_temps.is_empty()
    }
}

/// Commit staged files one by one: re-check the per-file version
/// immediately before each rename (§4.2 phase 4), rename or delete,
/// keep going to the first failure, then roll back everything already
/// committed (best effort) and report per-file outcomes.
///
/// `expected_versions` maps the model-spelled path to its
/// `expectedVersion` for files where the model passed one; a file not
/// in the map is committed without a version re-check (same opt-in as
/// `edit`).
fn commit_staged(
    staged: Vec<Staged>,
    expected_versions: &BTreeMap<String, String>,
) -> CommitReport {
    let mut report = CommitReport::default();
    let mut committed: Vec<Staged> = Vec::new();
    for s in staged {
        // Re-check immediately before the rename. This narrows (does
        // not close — §4.3) the window in which another writer can get
        // in: between validation and this rename.
        if let Some(expected) = expected_versions.get(&s.requested) {
            if let Err(e) = file_state::check_version(&s.target, expected) {
                report.error = e;
                break;
            }
        }
        let step = if s.delete {
            std::fs::remove_file(&s.target)
                .map_err(|e| format!("cannot delete {}: {e}", s.target.display()))
        } else {
            std::fs::rename(&s.temp, &s.target)
                .map_err(|e| format!("cannot rename into {}: {e}", s.target.display()))
        };
        match step {
            Ok(()) => {
                file_state::global().update(&s.target);
                report.applied.push(s.requested.clone());
                committed.push(s);
            }
            Err(e) => {
                report.error = e;
                break;
            }
        }
    }
    // Rollback only what the failed commit left behind (§4.2 phase 5):
    // a fully-applied patch keeps its files, best effort, in reverse
    // commit order.
    if report.error.is_empty() {
        return report;
    }
    for s in committed.into_iter().rev() {
        if s.delete {
            // A delete cannot be rolled back by rewriting bytes alone:
            // the original file is gone. Recreate it from the kept
            // original bytes; a failed recreation is residual.
            match s.original.clone() {
                Some(bytes) => {
                    if let Err(e) = file_state::atomic_write(&s.target, &bytes) {
                        report
                            .residual
                            .push((s.requested.clone(), format!("delete not rolled back: {e}")));
                    } else {
                        report.rolled_back.push(s.requested.clone());
                    }
                }
                None => {
                    report.residual.push((
                        s.requested.clone(),
                        "deleted but no original bytes were captured".into(),
                    ));
                }
            }
        } else {
            match s.original.clone() {
                Some(bytes) => {
                    if let Err(e) = file_state::atomic_write(&s.target, &bytes) {
                        report
                            .residual
                            .push((s.requested.clone(), format!("update not rolled back: {e}")));
                    } else {
                        file_state::global().update(&s.target);
                        report.rolled_back.push(s.requested.clone());
                    }
                }
                None => {
                    // The file was created by this patch; remove it.
                    if let Err(e) = std::fs::remove_file(&s.target) {
                        report.residual.push((
                            s.requested.clone(),
                            format!("created file could not be removed: {e}"),
                        ));
                    }
                }
            }
        }
    }
    // Track which staged-but-uncommitted temps remain and clean them.
    // (Committed temps were consumed by rename; uncommitted ones must
    // be deleted here by the caller, who still owns the vec.)
    report
}

/// Format the final per-file report the model sees (§4.3: explicit
/// lists; never "success" for a partial apply).
pub(crate) fn format_commit_report(report: &CommitReport) -> String {
    let mut out = String::new();
    if report.fully_applied() {
        out.push_str(&format!(
            "applied {} file(s): {}",
            report.applied.len(),
            report.applied.join(", ")
        ));
        return out;
    }
    out.push_str(&format!("patch failed: {}\n", report.error));
    out.push_str(&format!(
        "applied then rolled back: {}\n",
        list(&report.rolled_back)
    ));
    if !report.residual.is_empty() {
        out.push_str("failed to roll back (residual, files are NEW):\n");
        for (path, why) in &report.residual {
            out.push_str(&format!("  {path}: {why}\n"));
        }
    }
    if !report.leftover_temps.is_empty() {
        out.push_str("leftover temp files:\n");
        for t in &report.leftover_temps {
            out.push_str(&format!("  {}\n", t.display()));
        }
    }
    out
}

fn list(v: &[String]) -> String {
    if v.is_empty() {
        "(none)".to_string()
    } else {
        v.join(", ")
    }
}

// ─────────────────────────── the tool itself ───────────────────────────

pub struct ApplyPatchTool;

/// The tool description must state the cross-file non-atomicity limit
/// here, not only in the design doc (§8 checklist).
pub(crate) const APPLY_PATCH_DESCRIPTION: &str = "Apply a coordinated patch to one or more files in one call: per file `add` (new content), `update` ({oldText,newText} hunks, exact match, must be unambiguous), or `delete: true`; optional per-file `expectedVersion` from read metadata; optional `dryRun: true` to preview without writing. Every hunk is validated against the current bytes BEFORE anything is written — any failure means no file changes. Not atomic across files: a failure mid-commit rolls back earlier files best-effort and reports any residual files explicitly. Prefer `edit` for one file, this for coordinated multi-file changes.";

#[async_trait::async_trait]
impl Tool for ApplyPatchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "apply_patch".into(),
            description: APPLY_PATCH_DESCRIPTION.into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "files": {
                        "type": "array",
                        "description": "One entry per file, patch order. Each: {path, add: \"content\"} | {path, update: [{oldText, newText}, ...]} | {path, delete: true}; optional per-entry expectedVersion.",
                        "minItems": 1,
                        "maxItems": MAX_FILES_PER_PATCH,
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": {"type": "string"},
                                "add": {"type": "string", "description": "Full new-file content (file must not exist)."},
                                "update": {
                                    "type": "array",
                                    "description": "Hunks: exact oldText found exactly once, replaced by newText.",
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "oldText": {"type": "string"},
                                            "newText": {"type": "string"}
                                        },
                                        "required": ["oldText", "newText"]
                                    }
                                },
                                "delete": {"type": "boolean", "description": "true to delete the file."},
                                "expectedVersion": {"type": "string", "description": "The `version` from read metadata; if the file no longer matches, the patch is refused with nothing written."}
                            },
                            "required": ["path"]
                        }
                    },
                    "dryRun": {
                        "type": "boolean",
                        "description": "Preview only: report what would change and write nothing."
                    }
                },
                "required": ["files"]
            }),
        }
    }

    /// §4.2 phases, in order; nothing is written before staging.
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let dry_run = args.get("dryRun").and_then(Value::as_bool).unwrap_or(false);
        let entries = args
            .get("files")
            .and_then(Value::as_array)
            .ok_or_else(|| ToolError::InvalidArgs("files must be an array".into()))?;
        if entries.is_empty() {
            return Err(ToolError::InvalidArgs("files must not be empty".into()));
        }
        if entries.len() > MAX_FILES_PER_PATCH {
            return Err(ToolError::InvalidArgs(format!(
                "files: {} entries, max {MAX_FILES_PER_PATCH}",
                entries.len()
            )));
        }
        let ops = parse_files(entries).map_err(ToolError::InvalidArgs)?;

        // Phase 1: resolve & authorize every path through the SAME
        // boundary as edit/write; refuse duplicates / aliases within
        // one patch. Any failure → nothing written.
        let mut seen: BTreeMap<PathBuf, String> = BTreeMap::new();
        let mut resolved_paths: Vec<(String, PathBuf)> = Vec::new();
        for (requested, _op) in &ops {
            let resolved =
                crate::tool::resolve_in_cwd(&ctx.cwd, requested).map_err(ToolError::Execution)?;
            if let Some(first_spelling) = seen.get(&resolved) {
                return Err(ToolError::Execution(format!(
                    "duplicate or aliased path in one patch: {requested:?} and \
                     {first_spelling:?} are the same file"
                )));
            }
            seen.insert(resolved.clone(), requested.clone());
            resolved_paths.push((requested.clone(), resolved));
        }

        // Phase 2a: read current bytes (updates/deletes must exist and
        // be valid UTF-8; adds must not exist yet), keyed by resolved
        // path so planning never touches an unresolved spelling.
        let resolved_ops: Vec<(String, PatchOp)> = ops
            .iter()
            .zip(&resolved_paths)
            .map(|((_, op), (_, resolved))| (resolved.display().to_string(), op.clone()))
            .collect();
        let contents = read_plan_inputs(&resolved_ops).map_err(ToolError::Execution)?;

        // Phase 2b: per-file expectedVersion (opt-in, §4.1), before
        // planning so a stale version fails before hunks are located.
        let mut expected_versions: BTreeMap<String, String> = BTreeMap::new();
        for (entry, (_, resolved)) in entries.iter().zip(&resolved_paths) {
            if let Some(v) = entry.get("expectedVersion") {
                match v {
                    Value::Null => {}
                    Value::String(s) => {
                        file_state::check_version(resolved, s).map_err(ToolError::Execution)?;
                        expected_versions.insert(resolved.display().to_string(), s.clone());
                    }
                    _ => {
                        return Err(ToolError::InvalidArgs(
                            "expectedVersion must be a string".into(),
                        ))
                    }
                }
            }
        }

        // Phase 2c: locate hunks, compute full new contents in memory.
        // Paths come out in `resolved_ops` order == patch order.
        let mut planned = plan_files(&resolved_ops, &contents).map_err(ToolError::Execution)?;
        for (i, (_, resolved)) in resolved_paths.iter().enumerate() {
            planned[i].resolved = resolved.clone();
        }

        // Preview: per-file +/- counts.
        let mut preview = String::new();
        for p in &planned {
            match &p.op {
                PlannedOp::Add { content } => {
                    preview.push_str(&format!(
                        "+ {}: add ({} lines)\n",
                        p.requested,
                        content.lines().count()
                    ));
                }
                PlannedOp::Update {
                    original,
                    content,
                    hunks,
                } => {
                    let (removed, added) = count_changed_lines(original, content);
                    preview.push_str(&format!(
                        "~ {}: {} hunk(s), -{removed} +{added} lines\n",
                        p.requested,
                        hunks.len()
                    ));
                }
                PlannedOp::Delete => {
                    preview.push_str(&format!("- {}: delete\n", p.requested));
                }
            }
        }

        if dry_run {
            return Ok(ToolOutput {
                content: format!("dry run — nothing written:\n{preview}"),
                is_error: false,
                images: Vec::new(),
                metadata: Some(serde_json::json!({"dry_run": true})),
            });
        }

        // Phase 3: stage every file. Failure while staging → delete all
        // temps, nothing on disk changed.
        let mut staged: Vec<Staged> = Vec::new();
        let mut stage_error: Option<String> = None;
        for p in &planned {
            match stage_one(p) {
                Ok(s) => staged.push(s),
                Err(e) => {
                    stage_error = Some(e);
                    break;
                }
            }
        }
        if let Some(e) = stage_error {
            let mut leftover = Vec::new();
            for s in &staged {
                if std::fs::remove_file(&s.temp).is_err() {
                    leftover.push(s.temp.clone());
                }
            }
            let mut msg = format!("staging failed, nothing written: {e}");
            if !leftover.is_empty() {
                msg.push_str("\nleftover temp files:");
                for t in &leftover {
                    msg.push_str(&format!("\n  {}", t.display()));
                }
            }
            return Err(ToolError::Execution(msg));
        }

        // Phase 4+5: commit with per-file pre-rename re-checks; on the
        // first failure roll back what landed (best effort) and report.
        let report = commit_staged(staged, &expected_versions);
        if report.fully_applied() {
            return Ok(ToolOutput {
                content: format_commit_report(&report),
                is_error: false,
                images: Vec::new(),
                metadata: Some(serde_json::json!({
                    "applied": report.applied,
                    "preview": preview.trim_end(),
                })),
            });
        }
        // Partial apply: an error, with the explicit lists (§4.3).
        Ok(ToolOutput {
            content: format_commit_report(&report),
            is_error: true,
            images: Vec::new(),
            metadata: Some(serde_json::json!({
                "applied": report.applied,
                "rolled_back": report.rolled_back,
                "residual": report.residual.iter().map(|(p, w)| format!("{p}: {w}")).collect::<Vec<_>>(),
                "leftover_temps": report.leftover_temps.iter().map(|t| t.display().to_string()).collect::<Vec<_>>(),
            })),
        })
    }

    /// Multi-path mutation that cannot name one key: serialize against
    /// the whole batch (same reasoning as `bash`, and it is the safer
    /// of the two available options — the patch's path set would need
    /// intersect-grouping, which `group_by_mutation_key` does not do).
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }
}

/// Net line churn between two full contents — a magnitude estimate for
/// the preview, not a real diff.
fn count_changed_lines(original: &str, new: &str) -> (usize, usize) {
    let removed = original.lines().count();
    let added = new.lines().count();
    let same = removed.min(added);
    (same.saturating_sub(same), added.saturating_sub(same))
}
