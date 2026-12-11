# Safer code-editing tools

**Status: IMPLEMENTED (v1) — with the deviations listed in §10.**
What shipped: the §3 optional version validation (`read` metadata
`version` token, `edit expectedVersion` with a pre-rename re-check) and
the §4 multi-file `apply_patch` tool (add / update / delete, dryRun,
exact-context hunks, full pre-validation, staged commit with best-effort
rollback). Renames are not supported (§9 open question deferred). Code:
`src/tool/read.rs`, `src/tool/edit.rs`, `src/tool/file_state.rs`
(`version_token` / `check_version`), `src/tool/apply_patch.rs`
(+ `apply_patch/tests.rs`), registration in `src/tool/mod.rs`, guidance
in `src/agent/system_prompt.rs`. Sections marked "today" below describe
the pre-implementation baseline and are kept for reference.

## 1. Goal

Make file mutation by the model safer and more predictable:

1. Keep `edit` and `write` as they are (names, arguments, behaviour stay
   backward compatible).
2. Add **optional** file-version validation to `read` / `edit` (optimistic
   concurrency).
3. Add a new **multi-file `apply_patch`** tool that previews and validates
   every hunk's exact context **before any write**.
4. Steer the model: `edit` for local single-file changes, `apply_patch` for
   coordinated multi-file changes, shell scripts (`bash` + `sed` etc.) only
   when neither fits.

Non-goals: fuzzy/approximate patch matching, merge/conflict resolution,
cross-file transactional guarantees (see §5), replacing `write`.

## 2. What exists today (baseline to preserve)

| Piece | Location | Behaviour |
|---|---|---|
| `edit` | `src/tool/edit.rs` | Exact `oldText` → `newText`; errors on 0 matches and on >1 match (`"ambiguous: matches N locations"`). Reads with `read_to_string`, so non-UTF-8 files fail with a read error. |
| `write` | `src/tool/write.rs` | Create/overwrite; creates parent dirs only after path is accepted. |
| cwd boundary | `tool::resolve_in_cwd` (`src/tool/mod.rs`) | Mutations refused outside cwd, including via symlinked dirs and dangling symlinks. `read` is intentionally unbounded. |
| Stale-write guard | `src/tool/file_state.rs` (ISO-03) | Per-process stamp (mtime, len, content hash) recorded on read; `edit`/`write` refuse if file changed since. Files never read are not tracked. |
| Safe write path | `file_state::guarded_write` / `atomic_write` | Refuse symlink target and `nlink > 1`; temp file in same dir, fsync, copy permissions, rename. |
| Batch serialization | `tool::mutation_key` + `agent/loop_.rs` | Concurrent tool calls touching the same canonical path are serialized. Known blind spot: hard-link aliases for `edit` (documented there). |
| Orchestrator registry | `agent/system_prompt.rs`, `ToolRegistry::orchestrator` | Orchestrator has no `write`/`edit`. |
| Hooks | `src/agent/hook.rs` | `tool_execution_start` hooks can block a call by tool name. |

All of the above must keep working unchanged. New features build on
`resolve_in_cwd`, `file_state` and `guarded_write`; they do not introduce a
second, weaker write path.

## 3. Optional version validation for `read` / `edit`

- `read` output gains a version token for text files (e.g. in `metadata`:
  `{"version": "<hash>:<len>"}`), derived from the same content hash the
  stale-write guard already computes. For partial reads (`offset`/`limit`)
  the token still describes the **whole file**.
- `edit` gains an optional `expectedVersion` argument. If given and the
  current file does not match, the edit is refused with a message telling
  the model to re-read; nothing is written.
- If omitted, behaviour is exactly today's (including the per-process
  stale-write guard). The argument is opt-in, not required.
- The check is optimistic concurrency, **not a lock**: there remains a
  window between the version check and the rename in which another process
  can write. The design narrows that window (re-check immediately before
  rename) but does not claim to close it. Other writers (editors, `git`,
  other tools) do not participate in any protocol.

## 4. `apply_patch` — multi-file patch tool

### 4.1 Input

A patch covering one or more files; each file entry is one of
add / update / delete (rename optional, may be deferred). Update entries
carry hunks with exact context lines. Exact format to be decided at
implementation time (candidates: the "*** Begin Patch" envelope format, or a
restricted unified diff). Optional per-file `expectedVersion`.

Optional `dryRun: true` → return the preview only, write nothing.

### 4.2 Phases (no write happens before phase 3)

1. **Resolve & authorize.** Every path through `resolve_in_cwd`; the same
   symlink / hard-link refusals as `guarded_write`; reject duplicate or
   aliased paths within one patch (after canonicalization). Any failure →
   whole patch rejected, nothing written.
2. **Validate & preview.** Read each target as bytes; require valid UTF-8
   for updates; check `expectedVersion` / stale-write guard; locate every
   hunk by **exact** context match — zero matches or multiple matches is an
   error naming the file and hunk; overlapping hunks are an error. Compute
   the full new content of every file in memory and produce a preview
   (per-file `+/-` counts and a diff). Any failure → whole patch rejected,
   nothing written.
3. **Stage.** Write every new content to a temp file in the target's own
   directory (same filesystem as the target, so rename is atomic per file),
   fsync, copy permissions. Failure while staging → delete all temp files,
   nothing on disk changed.
4. **Commit.** Re-check each target's version immediately before its
   rename, then rename temps into place one by one. Keep the original bytes
   (from phase 2) for rollback.
5. **On commit failure: best-effort rollback.** Restore already-committed
   files from their original bytes (via `atomic_write`), remove created
   files, remove leftover temps. Report per-file outcome.

### 4.3 What is and is not guaranteed

- **Guaranteed (intended):** if phases 1–3 fail, no target file is
  modified. Each individual file replacement is atomic (temp + rename on
  the same filesystem).
- **Not guaranteed:** atomicity **across** files. A crash, power loss,
  `ENOSPC`, permission change or concurrent writer during phase 4–5 can
  leave some files new and some old. Files on different filesystems or
  mount points cannot be renamed together atomically. Rollback is
  best-effort and can itself fail.
- When the end state is not "all applied" or "nothing applied", the tool
  must return `is_error: true` with an explicit list: applied, rolled back,
  **failed to roll back** (residual), and leftover temp paths if any. It
  must never report success for a partial apply.

### 4.4 Concurrency inside nanopi

`apply_patch` touches several paths, so `tool::mutation_key` (single path)
needs extending — e.g. the patch conflicts with any concurrent call whose
key is in its path set, or `apply_patch` runs as an exclusive mutation.
Decide at implementation time; whichever is chosen must be tested.

## 5. Security boundaries

- Same boundary as `edit`/`write`: every add/update/delete path must pass
  `resolve_in_cwd`; deletes included. No absolute-outside-cwd, `..`
  traversal, symlinked-dir, dangling-symlink or hard-link escape.
- Reuse `guarded_write`/`atomic_write` semantics; do not add a
  write path that skips the symlink / `nlink` checks.
- Temp files are created with `create_new` (no clobber) in the target dir.
- Existing permission and policy layers keep applying: project trust and
  hook enable/disable (`agent/permission.rs`), `tool_execution_start`
  hooks (must be able to match and block `apply_patch`), and the
  orchestrator registry must **not** gain `apply_patch` (it has no
  `write`/`edit` either). `mutation_key` serialization keeps covering
  `edit`/`write`.
- No new network, subprocess or privilege capability.

## 6. Model guidance (system prompt / tool descriptions)

- Prefer `edit` for a local change in one file.
- Prefer `apply_patch` for coordinated changes across several files, or
  many hunks in one file.
- Use `write` for new files or full rewrites.
- Use shell scripts for edits only when the change is mechanical and large
  (e.g. a rename across hundreds of files) and the tools above are clearly
  unsuitable.
- After a version-mismatch or stale error: re-read, then retry; do not fall
  back to `write`/`bash` to force the change.

Update `agent/system_prompt.rs` guidance line and its tests accordingly.

## 7. Error semantics (safe fallback)

Every failure is reported, never silently swallowed, and fails closed:

| Case | Expected result |
|---|---|
| `oldText` / hunk context: 0 matches | Error, nothing written |
| `oldText` / hunk context: >1 match | Error with match count, nothing written |
| Version mismatch / stale file | Error, "re-read the file", nothing written |
| Non-UTF-8 target (edit / patch update) | Error naming the file, nothing written; file bytes untouched |
| Permission denied on read | Error before any write |
| Permission denied on write/rename mid-commit | Rollback attempted; per-file report; `is_error: true` |
| Path outside cwd / symlink / hard link | Error before any write |
| Partial apply after rollback failure | `is_error: true`, residual files listed explicitly |

## 8. Acceptance checklist

- [ ] `edit` and `write` behaviour and existing tests unchanged (no
      `expectedVersion` → identical results).
- [ ] `read` returns a whole-file version token; `edit` with a stale
      `expectedVersion` is refused and the file is unchanged.
- [ ] `apply_patch` with `dryRun` writes nothing and returns a preview.
- [ ] Tests: zero-match and multiple-match context for `edit` and for
      `apply_patch` (multi-file patch where only the last file fails →
      no file modified).
- [ ] Tests: concurrent modification between read and edit/patch (external
      write) → refused; concurrent nanopi tool calls on overlapping paths
      are serialized.
- [ ] Tests: partial failure injected during commit (e.g. read-only target
      dir for file N) → earlier files rolled back; report lists outcomes;
      `is_error: true`.
- [ ] Tests: rollback failure is reported as residual, never as success.
- [ ] Tests: non-UTF-8 file → clear error, bytes unchanged.
- [ ] Tests: permission errors on read and on write.
- [ ] Tests: cwd boundary (absolute, `..`, symlinked dir, dangling symlink,
      hard link) for every `apply_patch` operation including delete.
- [ ] Hooks can block `apply_patch`; orchestrator registry does not expose it.
- [ ] No temp files left behind after success or handled failure.
- [ ] System prompt / tool descriptions updated with §6 guidance.
- [ ] Docs state the cross-file non-atomicity limit (§4.3) in the tool
      description, not only here.

## 9. Open questions

- Patch format (envelope vs. restricted unified diff).
- Whether `write` also gets `expectedVersion`.
- Exact `mutation_key` extension for multi-path calls.
- Whether to support rename in v1.
- Line-ending (CRLF) and trailing-newline handling for context matching.

## 10. Implementation notes and deviations (v1, 2026-12)

Decisions taken where §9 left the format open, plus the deltas from the
plan above:

1. **Patch format (§4.1).** A JSON envelope, not a unified diff:
   `{"files": [{path, add|update|delete, expectedVersion?}, ...],
   "dryRun"?}` where `update` carries `[{oldText, newText}]` hunks
   (1..=32 per file, ≤64 files per patch). `add` is the full new-file
   content, `delete: true` removes the file. Exact context matching
   only; a single-line `oldText` also matches with its trailing
   newline (the one spelling concession — no CRLF normalization).
2. **`write` does not get `expectedVersion`** (deferred). `edit` and
   `apply_patch` do.
3. **Concurrency (§4.4).** `apply_patch` declares
   `ExecutionMode::Sequential`: any batch containing it runs fully
   serialized, rather than extending `mutation_key` to path sets.
   Tested (`apply_patch_declares_sequential_execution`).
4. **No rename in v1** (deferred, as allowed).
5. **Orchestrator.** `ToolRegistry::orchestrator()` keeps its closed
   list; `apply_patch` is only in `standard()` (workers, print mode).
   Asserted by the registry tests.
6. **Tool-description limit (§8).** `apply_patch`'s description states
   the cross-file non-atomicity ("Not atomic across files: … best-effort
   rollback … residual files") and `read`'s schema documents
   `expectedVersion` usage on `edit`/`apply_patch`.
7. **Staged-write checks.** Beyond §4.2, staging re-refuses a symlink
   target and a multiply-linked (`nlink > 1`) target — the same
   `guarded_write` semantics, so no weaker write path was introduced.
8. **Rollback coverage.** An update/add rolls back via
   `file_state::atomic_write` from the kept original bytes; a delete
   rolls back by recreating the file from those bytes. A rollback
   failure is reported as residual; a partial apply always returns
   `is_error: true`.
9. **`read` version tokens** cover text files only (images keep the
   pre-existing metadata shape); the token is `"<hash>:<len>"` from the
   same `DefaultHasher` fingerprint the stale-write guard stores.
