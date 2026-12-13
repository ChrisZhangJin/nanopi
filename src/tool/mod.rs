//! Built-in tools (read/write/edit/bash) and registry.
//!
//! See `docs/v0.5-research.md` §2.3 for the tool interface contract.
//!
//! Each tool:
//!   - declares a `spec()` (name, description, JSON Schema parameters)
//!   - `execute(args, ctx)` returns `ToolOutput { content, is_error, metadata }`
//!
//! `ToolRegistry` owns the set of available tools and dispatches by name.

pub mod apply_patch;
pub mod bash;
pub mod edit;
pub mod file_state;
pub mod find;
pub mod grep;
pub mod job;
pub mod ls;
pub mod read;
pub mod session_recall;
pub mod agent;
pub mod agent_ctl;
pub mod ask_user;
pub(crate) mod fast_rounds;
pub(crate) mod step_done;
pub mod write;

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::agent::context::ToolSpec;

/// Resolve a model-supplied path for a *mutating* tool, refusing
/// anything that lands outside `cwd`.
///
/// `read` deliberately has no such guard — the model can shell out and
/// read anything anyway, so guarding it was theater with a real UX cost
/// (see `tool/read.rs::resolve_path`). Writing is different: this is
/// the boundary that keeps a confused model from editing files outside
/// the project it was pointed at.
///
/// The guard this replaces compared raw paths with `starts_with`, and
/// only on the absolute-path branch. Both halves were holes:
///
///   - `<cwd>/../../etc/passwd` *is* literally prefixed by `<cwd>`, so
///     a textual prefix test accepts it.
///   - a relative `../../etc/passwd` was never checked at all — it went
///     straight through `cwd.join(...)`.
///
/// So the path is normalized before comparison. `..` is applied
/// lexically first, which is what makes the tail of a not-yet-existing
/// path meaningful; then the deepest ancestor that does exist is
/// canonicalized, which resolves symlinks pointing out of the tree.
/// Both steps are needed: canonicalize alone fails on a file being
/// created, and lexical normalization alone cannot see a symlink.
///
/// `wasm/loader.rs::resolve_readable` is the same idea for plugin
/// reads. It stays separate: it only ever resolves paths that already
/// exist, and it is compiled out without the `wasm` feature.
pub(crate) fn resolve_in_cwd(cwd: &Path, requested: &str) -> Result<PathBuf, String> {
    let joined = if Path::new(requested).is_absolute() {
        PathBuf::from(requested)
    } else {
        cwd.join(requested)
    };

    let real_cwd = std::fs::canonicalize(cwd)
        .map_err(|e| format!("cannot resolve working directory: {e}"))?;
    let resolved = canonicalize_deepest_existing(&lexical_normalize(&joined))?;

    if !resolved.starts_with(&real_cwd) {
        return Err(format!("path escapes cwd: {requested}"));
    }
    Ok(resolved)
}

/// Apply `.` and `..` textually, without touching the filesystem.
///
/// Done before any FS lookup so that a `..` in the not-yet-existing
/// tail of a path still collapses — `canonicalize` cannot help there,
/// since it requires every component to exist.
fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            // `pop` at the root is a no-op, so this cannot escape above
            // `/` and turn into a relative path.
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Canonicalize the deepest ancestor of `p` that exists, then re-attach
/// the components that do not exist yet.
///
/// `write` creates files, so the target itself usually does not exist
/// and `canonicalize(p)` would fail outright. Resolving the existing
/// prefix is what still catches a symlinked parent aimed out of the
/// tree. `p` must already be lexically normalized — with no `..` left,
/// `file_name()` is guaranteed to be `Some` for every non-root
/// component, which is what makes the walk terminate.
///
/// The walk stops on `symlink_metadata`, not `exists()`. `exists()`
/// follows symlinks and so reports `false` for a *dangling* one, which
/// made the walk step straight over it and re-attach the name as if it
/// were an ordinary not-yet-created component — landing inside cwd and
/// passing the containment check. `fs::write` then follows that same
/// symlink on open(2) and the write escapes. A dangling link inside a
/// cloned repo is enough; no shell access is needed. `symlink_metadata`
/// sees the link itself, so the walk halts there and the
/// `canonicalize` below fails, which is the refusal we want.
fn canonicalize_deepest_existing(p: &Path) -> Result<PathBuf, String> {
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = p.to_path_buf();
    loop {
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            let mut out = std::fs::canonicalize(&cur).map_err(|e| {
                // A dangling symlink is the case that stops the walk
                // here but has nothing to canonicalize. Saying "No such
                // file or directory" about a path whose directory
                // plainly exists sends the reader — and the model,
                // which relays it — hunting for a missing directory.
                // Name what is actually wrong.
                if meta.is_symlink() {
                    format!(
                        "{} is a symlink whose target does not exist; refusing to \
                         write through it, since it may point outside the working \
                         directory",
                        cur.display()
                    )
                } else {
                    format!("cannot resolve {}: {e}", cur.display())
                }
            })?;
            for name in tail.iter().rev() {
                out.push(name);
            }
            return Ok(out);
        }
        match (cur.file_name(), cur.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name.to_os_string());
                cur = parent.to_path_buf();
            }
            // Walked to the root without finding anything that exists.
            // Only reachable if the filesystem root itself is missing.
            _ => return Err(format!("cannot resolve {}", p.display())),
        }
    }
}

/// The *mutation key* for one tool call: an identifier for the single
/// file this call will mutate, or `None` if it mutates no one knowable
/// path. `agent::loop_::execute_tool_calls` groups a parallel batch by
/// this key and runs same-key calls serially, in model order.
///
/// Only `edit` and `write` get a key. This mirrors the reference
/// implementation (PI's `file-mutation-queue.ts`, applied at
/// `edit.ts:312` and `write.ts:203` and nowhere else): those two are
/// the tools that do a read-modify-write of a path the caller names, so
/// they are the ones where two same-batch calls can silently lose an
/// update.
///
/// Load-bearing precondition: **one call mutates at most one knowable
/// path**, which is why the return is a single `Option<PathBuf>` and why
/// grouping can be a HashMap bucketing by equality. Both tools take a
/// singular `path` at the top level of their arguments, so it holds
/// today.
///
/// It is worth knowing what would break it. Giving `edit` PI's
/// multi-replacement shape does NOT: PI keeps `path` singular and puts
/// only `oldText`/`newText` pairs in the array (`edit.ts`'s
/// `editSchema`), so nothing here would need to change — this function
/// never reads `oldText`/`newText`, only the tool name and `path`.
/// Moving `path` *into* such an array — one call editing several files —
/// is the change that breaks it: the key becomes a set, and grouping
/// stops being "equal keys" and becomes "key sets that intersect", i.e.
/// connected components rather than a hash bucket. Do not extend the
/// schema that way without rewriting `group_by_mutation_key` to match.
///
/// Everything else is deliberately `None`:
///
///   - `bash` could mutate anything, or nothing, and the command string
///     is not statically analyzable. Serializing it would mean
///     serializing the whole batch, which is what `tool_exec_mode =
///     "sequential"` already offers as an explicit opt-in. So concurrent
///     `bash` against one file remains a real (documented, tested) way
///     to lose an update — see
///     `parallel_bash_calls_on_one_file_lose_an_update`.
///   - `read`, `grep`, `find`, `ls` do not mutate.
///   - externally registered WASM plugin tools cannot mutate the
///     filesystem at all: the host exposes exactly `host-log`,
///     `host-fs-read` and `host-http-get` (verified in
///     `wasm/loader.rs`), with no write capability. If a `host-fs-write`
///     is ever added, THIS DECISION MUST BE REVISITED — a plugin tool
///     would then need a key too, and the key would have to come from
///     somewhere other than a hardcoded tool-name match.
///
/// Known blind spot: **hard links**. Two paths sharing one inode
/// canonicalize to two different keys, so `edit a.txt` and
/// `edit b.txt` on the same inode are placed in different groups and
/// still race. `write` happens to be immune — it refuses `nlink > 1`
/// outright (`write.rs`) — but `edit` has no such check and none is
/// being added: an nlink check on `edit` would break the legitimate and
/// not-rare case of editing a hard-linked file in a repo that uses
/// them, to close a race that requires the model to name both aliases
/// in one batch. Documented rather than fixed.
///
/// The key is `resolve_in_cwd` + `canonicalize`, so `foo.txt`,
/// `./foo.txt` and `/abs/cwd/foo.txt` all collapse to one key, as do
/// two different symlinks to one file.
///
/// On the collapsing: `resolve_in_cwd` alone already does all of it
/// today, because it ends in `canonicalize_deepest_existing`, which
/// fully canonicalizes any path that exists. The explicit
/// `canonicalize` below is therefore currently redundant — removing it
/// breaks no test, verified. It stays anyway, because
/// `resolve_in_cwd`'s canonicalization is *incidental* to its actual
/// job (the cwd boundary check) and not part of its contract: were it
/// ever relaxed to a cheaper lexical check, the boundary check would
/// still be sound while every symlink alias here would silently split
/// into a separate key — a lost update with no failing test. This call
/// is the belt to that suspenders, and it costs one `stat`.
pub(crate) fn mutation_key(cwd: &Path, tool_name: &str, args: &Value) -> Option<PathBuf> {
    if tool_name != "edit" && tool_name != "write" {
        return None;
    }
    // No `path`, or a non-string one: the tool itself will reject the
    // call in its own arg parsing, before touching the filesystem, so
    // there is nothing to serialize against.
    let path_str = args.get("path")?.as_str()?;
    // Same resolution the tools themselves use, so the key names the
    // path they will actually open. A resolution failure (escapes cwd,
    // dangling symlink) means the tool will refuse too — again nothing
    // to serialize.
    let resolved = resolve_in_cwd(cwd, path_str).ok()?;
    match std::fs::canonicalize(&resolved) {
        Ok(real) => Some(real),
        // The `write`-creates-a-new-file case: nothing to canonicalize
        // yet. PI does exactly this (ENOENT/ENOTDIR → the merely
        // resolved path). `resolve_in_cwd` has already canonicalized
        // the deepest existing ancestor, so the fallback key is stable
        // across spellings of the same not-yet-existing file.
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Some(resolved)
        }
        // PI rethrows here. We cannot: an error out of this function
        // would have to become `None`, i.e. *less* serialization, on a
        // path we have every reason to believe is a real mutation
        // target. The resolved path is already a stable key, so use it.
        Err(_) => Some(resolved),
    }
}

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("execution failed: {0}")]
    Execution(String),
    #[error("tool not found: {0}")]
    NotFound(String),
}

/// A base64-encoded image blob returned alongside text from a tool
/// (typically `read` when the target file is an image). Sent to
/// vision-capable models as a multimodal content block; stripped and
/// replaced with a placeholder text for text-only models.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageAttachment {
    /// Anthropic-canonical media type ("image/png", "image/jpeg",
    /// "image/gif", "image/webp"). Detected via magic bytes — see
    /// `util::image_detect`.
    pub media_type: String,
    /// Standard base64 encoding of the raw file bytes (no data-URL
    /// prefix). Anthropic accepts up to ~5 MB base64-encoded per
    /// image.
    pub data_base64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
    /// Optional structured metadata (e.g. unified diff for `edit`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    /// Image blobs the tool wants sent to the model as multimodal
    /// content (e.g. `read` on a PNG). Empty for text-only results.
    /// Serialized as an omitted field when empty for backwards
    /// compatibility with pre-v0.8 tool outputs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
}

/// Context passed to every tool execution. Holds the session's cwd so
/// tools resolve relative paths against the right root.
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
}

/// Where a registered tool came from.
///
/// Exists for `/tools`, which is the user's only way to see what the
/// model can actually call. A name alone is not enough there: "is
/// `greet` something nanopi ships, or something a plugin added?" is
/// exactly the question the listing has to answer, and guessing from
/// the name is how the model ended up claiming a plugin tool was
/// built in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolSource {
    Builtin,
    /// A WASM extension: the plugin's display name (its `.wasm` file
    /// stem) plus the path it was loaded from, so a user who sees an
    /// unexpected tool can find the file that supplied it.
    Plugin { name: String, path: String },
    /// A tool borrowed from an MCP server: the server's name as written
    /// in `mcp.json`, plus where that server actually is.
    ///
    /// `endpoint` is the same "which file supplied this?" answer
    /// `Plugin.path` gives, for a thing that is not a file: the command
    /// line for a stdio server, the masked URL for an HTTP one (userinfo
    /// and everything after `?` hidden; never a header).
    /// It matters more here than it does for plugins — a stdio server is
    /// an unsandboxed subprocess with the user's full privileges
    /// (`docs/mcp.md`), so "what am I actually running?" is a security
    /// question, not a curiosity.
    Mcp { server: String, endpoint: String },
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError>;

    /// Defaulted so built-ins say nothing: the trait has one external
    /// implementor (`WasmTool`) and every other impl, tests included,
    /// is a built-in by construction.
    fn source(&self) -> ToolSource {
        ToolSource::Builtin
    }

    /// Whether this tool is safe to run alongside other tools in the
    /// same batch.
    ///
    /// Defaulted to [`ExecutionMode::Parallel`] because most tools
    /// either only read, or declare what they touch through
    /// [`mutation_key`] so the batcher can serialize them per path.
    /// `bash` can do neither: its `command` is opaque, so nothing can
    /// be inferred about what it will open. See [`ExecutionMode`].
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }
}

/// Whether a tool may run concurrently with the rest of its batch.
///
/// Matches PI's per-tool `executionMode` (`docs/v0.5-research.md`
/// §"hasSequentialToolCall"), and closes the bug
/// `parallel_bash_calls_on_one_file_lose_an_update` was written to
/// document: `mutation_key` only understands `edit` and `write`, so two
/// concurrent `bash` calls landed in separate groups, raced on the same
/// file, and **both reported success** — the loss never reached the
/// model.
///
/// `Sequential` is a property of the batch, not of one pair: a
/// `Sequential` tool anywhere in the batch serializes the whole batch,
/// which is what PI does. Finer would be wrong here rather than merely
/// slower — the reason `bash` is unsafe is that nobody knows what it
/// touches, so there is no other call it can be proven safe against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    Parallel,
    Sequential,
}

/// Prefix every MCP-sourced tool is registered under:
/// `mcp__<server>__<tool>`.
///
/// Named rather than spelled inline because two places have to agree on
/// it: whatever registers MCP tools, and `canonical_name`, which uses it
/// to recognise a name that is *already* canonical and must not be
/// normalized further.
pub const MCP_TOOL_PREFIX: &str = "mcp__";

/// Compile a model- or user-supplied regex the one way every built-in
/// matcher (`grep`, `find`, hook matchers) does it.
///
/// The crate is built with `regex` default features off (binary size),
/// so no Unicode tables are compiled in: a Unicode-mode regex rejects
/// `\w`, `\d`, `\b` and `(?i)`. And a *str* regex with `unicode(false)`
/// rejects anything that could match a non-UTF-8 byte — `.`, `[^x]`,
/// `\xFF` — with "pattern can match invalid UTF-8", which is how
/// `same.content` became an invalid grep pattern. A `bytes::Regex` with
/// `unicode(false)` has neither problem: Perl classes and case folding
/// are ASCII, `.` is any byte but `\n`, and that is exactly ripgrep's
/// `--no-unicode` language, so the grep engines accept the same set.
/// Non-ASCII *literals* still match their UTF-8 bytes; only Unicode
/// classes (`\p{L}`, `[é]`) are rejected, by rg as well.
pub(crate) fn build_regex(pattern: &str, case_insensitive: bool) -> Result<regex::bytes::Regex, regex::Error> {
    regex::bytes::RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .unicode(false)
        .build()
}

/// The stateless half of [`ToolRegistry::canonical_name`]: lowercase,
/// then strip a trailing `_tool` unless the name is MCP-namespaced.
///
/// Exists as its own function because the rule has to be applied in two
/// places — here, against the registry, and in `provider::openai`,
/// which normalizes gateway-mangled names at the SSE source before any
/// registry is in reach. Those were two independent copies, and they
/// drifted the moment this MCP exception was added: the provider kept
/// stripping unconditionally, so `mcp__github__search_tool` arrived as
/// `mcp__github__search` and `canonical_name` then found an exact match
/// for a *different* tool and dispatched it. One definition, two
/// callers, so the next exception cannot reintroduce that.
pub fn normalize_tool_name(name: &str) -> String {
    let lowered = name.to_ascii_lowercase();
    if lowered.starts_with(MCP_TOOL_PREFIX) {
        return lowered;
    }
    lowered
        .strip_suffix("_tool")
        .map(str::to_string)
        .unwrap_or(lowered)
}

/// Registry of tools, keyed by name.
#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
    /// `--tools` restriction on plugin tools (D-14). `None` = every
    /// plugin tool registers; `Some(set)` = only plugin tools whose
    /// name is in the set are accepted by `register_external`.
    plugin_allow: Option<std::collections::HashSet<String>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.spec().name.clone();
        self.tools.insert(name, tool);
    }

    /// Install the delivery tool after normal allowlist filtering. The
    /// source of its archive is the process's `--brief`, not tool input.
    pub(crate) fn register_step_done(&mut self, brief: Option<&Path>) -> bool {
        let Some(tool) = brief.and_then(step_done::StepDoneTool::for_brief) else { return false; };
        self.register(Arc::new(tool));
        true
    }

    /// Register a tool supplied by a WASM extension (v0.11.0).
    ///
    /// Separate from the private `register` so the built-in set stays
    /// closed: `standard()` is the only thing that decides what ships
    /// in the binary, and this is the only door for third-party tools.
    ///
    /// Returns `Err` with the offending name if it would shadow an
    /// already-registered tool. Refusing rather than overwriting is
    /// deliberate — a plugin silently replacing `bash` would be a
    /// privilege-escalation path, and a plugin colliding with another
    /// plugin should surface as a config error, not last-write-wins.
    pub fn register_external(&mut self, tool: Arc<dyn Tool>) -> Result<(), String> {
        let name = tool.spec().name.clone();
        if name.eq_ignore_ascii_case(step_done::NAME) || self.tools.contains_key(&name) {
            return Err(name);
        }
        if let Some(allow) = &self.plugin_allow {
            // Not listed in `--tools`: quietly not registered. This is a
            // restriction the caller asked for, not a collision.
            if !allow.contains(&name) && !allow.contains(&name.to_ascii_lowercase()) {
                return Ok(());
            }
        }
        self.tools.insert(name, tool);
        Ok(())
    }

    /// Restrict which plugin tools `register_external` will accept.
    /// Must be set before extensions load.
    pub fn set_plugin_allowlist(&mut self, names: &[String]) {
        self.plugin_allow = Some(names.iter().map(|n| n.to_ascii_lowercase()).collect());
    }

    /// Remove one tool by exact name. Only ever used to *narrow* the
    /// toolset (e.g. stripping `agent` from a child agent, D-05);
    /// returns whether something was removed.
    pub fn remove(&mut self, name: &str) -> bool {
        self.tools.remove(name).is_some()
    }

    /// Names of every registered plugin-supplied tool, sorted.
    pub fn plugin_tool_names(&self) -> Vec<String> {
        let mut n: Vec<String> = self
            .tools
            .iter()
            .filter(|(_, t)| matches!(t.source(), ToolSource::Plugin { .. }))
            .map(|(n, _)| n.clone())
            .collect();
        n.sort();
        n
    }

    /// Remove every tool supplied by one plugin. Returns the names
    /// removed, in sorted order.
    ///
    /// Keyed on the plugin, never on a tool name, and that is the whole
    /// safety argument: an `unregister(name)` could be handed `"bash"`,
    /// so refusing built-ins would have to be a runtime check somebody
    /// remembers to write. Here the wrong thing is unwritable — a
    /// built-in reports `ToolSource::Builtin` and no plugin name can
    /// ever match it.
    ///
    /// The counterpart to `register_external`, and the missing half
    /// that made `/reload` skip `[[extensions]]`: without a way back
    /// out, reloading could only ever add, so a plugin whose tool was
    /// renamed would leave the old name registered and callable.
    pub fn unregister_plugin(&mut self, plugin: &str) -> Vec<String> {
        let mut removed: Vec<String> = self
            .tools
            .iter()
            .filter(|(_, t)| matches!(t.source(), ToolSource::Plugin { name, .. } if name == plugin))
            .map(|(n, _)| n.clone())
            .collect();
        removed.sort();
        for name in &removed {
            self.tools.remove(name);
        }
        removed
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        // Fast path: exact match. Normal case, zero overhead.
        if let Some(t) = self.tools.get(name) {
            return Some(t.clone());
        }
        // Fallback: gateway-mangled names (see `canonical_name`).
        if let Some(canonical) = self.canonical_name(name) {
            if canonical != name {
                crate::note!(
                    "warning: tool name {name:?} normalized to {canonical:?} \
                     (upstream provider/gateway may be mangling names)"
                );
            }
            return self.tools.get(&canonical).cloned();
        }
        None
    }

    /// Resolve a (possibly mangled) tool name to its canonical registered
    /// form. Used both by `get()` for dispatch and by the agent loop to
    /// normalize names before writing them into the assistant's tool_call
    /// history — otherwise the LLM sees a name in its own history that
    /// doesn't match the tools spec and thrashes with self-corrections.
    ///
    /// Rule: lowercase, strip trailing `_tool` — except for
    /// [`MCP_TOOL_PREFIX`] names, which are never suffix-stripped. If
    /// the result matches a registered tool, return it; else None.
    pub fn canonical_name(&self, name: &str) -> Option<String> {
        if self.tools.contains_key(name) {
            return Some(name.to_string());
        }
        let lowered = name.to_ascii_lowercase();
        // The two normalizations are not equally safe, so MCP keeps one
        // and loses the other.
        //
        // Suffix-stripping *invents* a name the model never sent, and
        // under MCP's `mcp__<server>__<tool>` scheme the invented name
        // is a plausible other tool: a server's genuine `search_tool`
        // arrives as `mcp__github__search_tool` and would resolve to
        // `mcp__github__search` — a different tool, dispatched silently.
        // Built-ins can't hit this (no built-in is a `_tool`-suffixed
        // form of another built-in), which is why the rule only ever
        // helped there.
        //
        // Lowercasing stays: it can only map to a name the registry
        // already holds, so the failure mode is a miss, not a wrong
        // dispatch. It does mean an MCP server exposing two tools
        // differing only in case gets one unreachable by mangled name —
        // acceptable against losing the `ECHO_TOOL` recovery this
        // whole fallback exists for.
        //
        // Keyed on the `mcp__` prefix, not on "contains `__`". The
        // broad rule would change behaviour for any plugin whose author
        // happened to put a double underscore in a tool name, with
        // nothing at the call site naming MCP as the reason — a silent
        // behaviour change nobody could trace back. The prefix is a
        // namespace we mint ourselves, so it stays ours to reason about.
        //
        // The rule itself lives in `normalize_tool_name` because
        // `provider::openai` has to apply the identical one at the SSE
        // source; see that function's comment.
        let normalized = normalize_tool_name(&lowered);
        if self.tools.contains_key(&normalized) {
            return Some(normalized);
        }
        None
    }

    /// Every registered tool's spec, sorted by name.
    ///
    /// Sorted because this becomes the request's `tools` list, and the
    /// registry is a `HashMap`: an unsorted list changes order between
    /// processes, so workers and restarts never share a prompt-cache
    /// prefix (docs/design/claude-prompt-cache.md §5 #1).
    pub fn all_specs(&self) -> Vec<ToolSpec> {
        let mut v: Vec<ToolSpec> = self.tools.values().map(|t| t.spec()).collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// Every registered tool as `(spec, source)`, sorted by name.
    ///
    /// Sorted because this backs `/tools`, and the registry is a
    /// `HashMap` — an unsorted listing would reshuffle between runs
    /// and be unreadable.
    pub fn entries(&self) -> Vec<(ToolSpec, ToolSource)> {
        let mut v: Vec<_> = self
            .tools
            .values()
            .map(|t| (t.spec(), t.source()))
            .collect();
        v.sort_by(|a, b| a.0.name.cmp(&b.0.name));
        v
    }

    /// Every plugin that currently has at least one tool registered,
    /// once each, sorted.
    ///
    /// The reload path's starting point: it has to know what is
    /// registered NOW to work out which plugins vanished from
    /// `[[extensions]]` since the last load, and asking the registry is
    /// the only account of that which cannot drift — a list kept
    /// alongside would be one more thing to update in both Agent
    /// construction paths.
    ///
    /// Built-ins contribute nothing, by construction: they report
    /// `ToolSource::Builtin`, which carries no name.
    pub fn plugin_names(&self) -> Vec<String> {
        let mut n: Vec<String> = self
            .tools
            .values()
            .filter_map(|t| match t.source() {
                ToolSource::Plugin { name, .. } => Some(name),
                // An MCP server is not a plugin and must not be returned
                // here: the only caller feeds this straight into
                // `unregister_plugin`, so an MCP server name leaking out
                // would have the WASM reload path tear down tools it
                // never loaded and cannot put back.
                ToolSource::Mcp { .. } | ToolSource::Builtin => None,
            })
            .collect();
        n.sort();
        n.dedup();
        n
    }

    pub fn names(&self) -> Vec<String> {
        let mut n: Vec<_> = self.tools.keys().cloned().collect();
        n.sort();
        n
    }

    /// Build the standard tool registry (read, write, edit, bash + grep, find, ls).
    pub fn standard() -> Self {
        let mut r = Self::new();
        r.register(Arc::new(read::ReadTool));
        r.register(Arc::new(write::WriteTool));
        r.register(Arc::new(edit::EditTool));
        r.register(Arc::new(apply_patch::ApplyPatchTool));
        r.register(Arc::new(bash::BashTool::new()));
        // Managed background commands (design §6). `job_start` is as
        // privileged as `bash` (same process-group rules, same sudo
        // policy); the rest only read or stop this agent's own jobs.
        for tool in job::tools(job::JobManager::shared()) {
            r.register(tool);
        }
        r.register(Arc::new(grep::GrepTool));
        r.register(Arc::new(find::FindTool));
        r.register(Arc::new(ls::LsTool));
        r.register(Arc::new(agent::AgentTool::new()));
        // Read-only, so sub-agents get it too (Q31).
        r.register(Arc::new(crate::memory::MemorySearchTool));
        // Read-only; reads only the calling run's own session.
        r.register(Arc::new(session_recall::SessionRecallTool));
        r
    }

    /// `standard()` plus the main-process-only agent control tools
    /// (CTL-02/03/04/06): `list_agents`, `stop_agent`, `send_message`,
    /// `pause_agent` and `resume_agent`. Finished agents are not rated:
    /// nothing runs a background review, and no tool exposes one.
    /// Never used to build a child's registry (T-04-06) — children are
    /// always built from `standard()`/`standard_with_allowlist()`.
    pub fn standard_with_control() -> Self {
        let mut r = Self::standard();
        r.register(Arc::new(agent_ctl::ListAgentsTool::new()));
        r.register(Arc::new(agent_ctl::StopAgentTool::new()));
        r.register(Arc::new(agent_ctl::SendMessageTool::new()));
        r.register(Arc::new(agent_ctl::PauseAgentTool::new()));
        r.register(Arc::new(agent_ctl::ResumeAgentTool::new()));
        // Memory writes: main session only, never a child.
        r.register(Arc::new(crate::memory::RememberTool));
        r.register(Arc::new(crate::memory::ForgetTool));
        r
    }

    /// Tool set for orchestrator mode (ORC-02).
    ///
    /// Hand-registered rather than derived from `standard()` /
    /// `standard_with_control()` by filtering: deriving-and-filtering
    /// would silently inherit any future addition to those sets, which
    /// is exactly the privilege-escalation path T-06-01 exists to rule
    /// out. This constructor must never reference
    /// `agent::CONTROL_TOOLS` / `DENIED_TOOLS` for the same reason — it
    /// is its own closed list. Plugin and MCP tools never enter it.
    ///
    /// Registers exactly: the dispatch and control tools (`agent`, `list_agents`,
    /// `stop_agent`, `send_message`, `pause_agent`, `resume_agent`) plus `read`, `grep`,
    /// `find`, `ls` and `bash`, plus the memory tools `memory_search`,
    /// `remember` and `forget` (docs/memory-design.md), plus the read-only
    /// `session_recall` over its own session history. The orchestrator
    /// is the main session, the one that records lessons from agent
    /// reports (Q30); without them memory would be off in the TUI's
    /// default mode. They write only to the memory store, never to
    /// project files, so they do not break the no-write rule below.
    ///
    /// The orchestrator is hybrid: it scouts (reads, searches, runs a
    /// quick command) to scope a job and write a better brief, and does
    /// small jobs itself when dispatching an agent would cost more than
    /// the job. `write` and `edit` stay out — changing files is always
    /// an agent's job. `bash` can technically modify things too; the
    /// orchestrator prompt confines it to inspection and quick checks.
    pub fn orchestrator() -> Self {
        let mut r = Self::new();
        r.register(Arc::new(agent::AgentTool::new()));
        r.register(Arc::new(agent_ctl::ListAgentsTool::new()));
        r.register(Arc::new(agent_ctl::StopAgentTool::new()));
        r.register(Arc::new(agent_ctl::SendMessageTool::new()));
        r.register(Arc::new(agent_ctl::PauseAgentTool::new()));
        r.register(Arc::new(agent_ctl::ResumeAgentTool::new()));
        r.register(Arc::new(read::ReadTool));
        r.register(Arc::new(grep::GrepTool));
        r.register(Arc::new(find::FindTool));
        r.register(Arc::new(ls::LsTool));
        r.register(Arc::new(bash::BashTool::new()));
        // The orchestrator has `bash`, so it gets the same job group:
        // `job_start` is exactly as privileged as `bash` and a long build
        // must not hold a scouting turn (design §6.6, §6.8).
        for tool in job::tools(job::JobManager::shared()) {
            r.register(tool);
        }
        r.register(Arc::new(crate::memory::MemorySearchTool));
        r.register(Arc::new(crate::memory::RememberTool));
        r.register(Arc::new(crate::memory::ForgetTool));
        // Read-only history of the orchestrator's own session.
        r.register(Arc::new(session_recall::SessionRecallTool));
        r
    }

    /// Add the interactive `ask_user` tool. Typed to that one tool so
    /// this cannot become a general door into a closed list. Only the
    /// TUI calls it, on its orchestrator registry
    /// (`mode::tui::apply_orchestrator_mode`); no generic constructor
    /// here ever registers `ask_user`, so children, workers and print
    /// mode cannot get it.
    pub(crate) fn add_ask_user(&mut self, tool: ask_user::AskUserTool) {
        self.register(Arc::new(tool));
    }

    /// Add `schedule_task` ([`crate::schedule`]). Typed to that one tool
    /// for the same reason as [`Self::add_ask_user`]: only the TUI calls
    /// it, on its main agent's registries (default and orchestrator),
    /// because only the TUI has an idle loop to fire a scheduled task
    /// from. Workers, children and print mode never get it.
    pub(crate) fn add_schedule_task(&mut self, tool: crate::schedule::ScheduleTaskTool) {
        self.register(Arc::new(tool));
    }

    /// Build the standard registry, then — if `allow` is non-empty —
    /// retain only the named built-in tools. Mirrors PI's `--tools
    /// a,b,c` allowlist (`pi/packages/coding-agent/src/cli/args.ts`).
    ///
    /// Names are matched by [`canonical_name`] (lowercase, `_tool`
    /// suffix stripped), so `bash,Read_tool,GREP` all resolve. An
    /// empty `allow` means "no restriction" and returns the full
    /// `standard()` set unchanged — the backward-compatible default.
    ///
    /// A name matching no built-in is a hard error listing the valid
    /// names, rather than a silent drop: a typo'd `--tools reed` that
    /// quietly left the model with no `read` tool would be a maddening
    /// thing to debug.
    ///
    /// [`canonical_name`]: Self::canonical_name
    pub fn standard_with_allowlist(allow: &[String]) -> Result<Self, String> {
        let full = Self::standard();
        if allow.is_empty() {
            return Ok(full);
        }
        let mut keep: std::collections::HashSet<String> = std::collections::HashSet::new();
        for requested in allow {
            match full.canonical_name(requested) {
                Some(canonical) => {
                    keep.insert(canonical);
                }
                None => {
                    return Err(format!(
                        "unknown tool {requested:?} in --tools; valid tools: {}",
                        full.names().join(", ")
                    ));
                }
            }
        }
        let mut filtered = Self::new();
        for (name, tool) in full.tools {
            if keep.contains(&name) {
                filtered.tools.insert(name, tool);
            }
        }
        Ok(filtered)
    }
}

/// The tool name a `tool_execution_start` hook (and a rule written against
/// `bash`) is matched against.
///
/// `job_start` runs a shell command with exactly `bash`'s privileges
/// (design §6.6), so a deny rule or hook written for `bash` must gate it
/// too. The gap this exists to close: the emit site in
/// `agent::loop_::run_one_tool_inner` matches the literal call name, so a
/// `matcher = "bash"` hook never fires for `job_start`. Wiring is one
/// line at each of the two call sites (`&crate::tool::hook_tool_name(&call.name)`);
/// `src/agent/loop_.rs` is owned by another change, so the alias lives
/// here, tested, ready to be used.
pub fn hook_tool_name(name: &str) -> &str {
    match name {
        "job_start" => "bash",
        other => other,
    }
}

/// Split a `--tools` list into `(builtin, plugin, unknown)` (D-14).
///
/// Built-ins are matched via [`ToolRegistry::canonical_name`] against
/// `standard()`; anything else is matched case-insensitively against
/// `plugin_names` (the loaded plugin tool names). Pure so the routing
/// is unit-testable without loading WASM.
pub fn split_tool_allowlist(
    names: &[String],
    plugin_names: &[String],
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let std = ToolRegistry::standard();
    let (mut builtin, mut plugin, mut unknown) = (Vec::new(), Vec::new(), Vec::new());
    for n in names {
        let n = n.trim();
        if n.is_empty() {
            continue;
        }
        if let Some(c) = std.canonical_name(n) {
            builtin.push(c);
        } else if let Some(p) = plugin_names.iter().find(|p| p.eq_ignore_ascii_case(n)) {
            plugin.push(p.clone());
        } else {
            unknown.push(n.to_string());
        }
    }
    (builtin, plugin, unknown)
}

/// `p` (absolute, or relative to `cwd`) canonicalised, and required to be a
/// directory. Shared by the read-only `ls` and `find` tools.
// v0.9.2: no cwd-escape guard on read-only tools (see tool/read.rs
// for the rationale — PI / Claude Code don't sandbox these, and
// bash bypasses them anyway).
pub(crate) fn resolve_dir(cwd: &Path, p: &str) -> Result<PathBuf, ToolError> {
    let candidate = if Path::new(p).is_absolute() {
        PathBuf::from(p)
    } else {
        cwd.join(p)
    };
    let normalized = std::fs::canonicalize(&candidate).map_err(|e| {
        ToolError::Execution(format!("cannot resolve {}: {e}", candidate.display()))
    })?;
    if !normalized.is_dir() {
        return Err(ToolError::Execution(format!(
            "not a directory: {}",
            normalized.display()
        )));
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn split_tool_allowlist_routes_builtin_plugin_unknown() {
        let names: Vec<String> = ["read", "Bash_tool", "my_wasm_tool", "nope"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (b, p, u) = split_tool_allowlist(&names, &["my_wasm_tool".to_string()]);
        assert_eq!(b, vec!["read", "bash"]);
        assert_eq!(p, vec!["my_wasm_tool"]);
        assert_eq!(u, vec!["nope"]);
        let (b, p, u) = split_tool_allowlist(&names, &[]);
        assert_eq!(b.len(), 2);
        assert!(p.is_empty());
        assert_eq!(u, vec!["my_wasm_tool", "nope"]);
    }

    #[test]
    fn plugin_allowlist_skips_unlisted_external_tools_and_remove_narrows() {
        let mut r = ToolRegistry::new();
        r.set_plugin_allowlist(&["other".to_string()]);
        r.register_external(Arc::new(EchoTool)).unwrap();
        assert!(
            r.get("echo").is_none(),
            "unlisted plugin tool must not register"
        );
        let mut r = ToolRegistry::standard();
        assert!(r.remove("agent"));
        assert!(r.get("agent").is_none());
        assert!(!r.remove("agent"));
    }

    struct EchoTool;
    #[async_trait]
    impl Tool for EchoTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "echo".into(),
                description: "returns its input".into(),
                parameters: json!({"type":"object","properties":{"text":{"type":"string"}}}),
            }
        }
        async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput {
                content: args["text"].as_str().unwrap_or("").to_string(),
                is_error: false,
                images: Vec::new(),
                metadata: None,
            })
        }
    }

    #[test]
    fn registry_register_and_get() {
        let mut r = ToolRegistry::new();
        let t: Arc<dyn Tool> = Arc::new(EchoTool);
        r.register(t);
        assert!(r.get("echo").is_some());
        assert!(r.get("nope").is_none());
    }

    /// Gateway-mangled names should resolve via the fallback path:
    /// lowercase + strip trailing `_tool`.
    #[test]
    fn registry_get_normalizes_mangled_names() {
        let mut r = ToolRegistry::new();
        r.register(Arc::new(EchoTool));
        // Various shapes the upstream gateway has been observed to emit.
        assert!(r.get("Echo_tool").is_some(), "PascalCase + _tool");
        assert!(r.get("ECHO_TOOL").is_some(), "all caps + _tool");
        assert!(r.get("echo_tool").is_some(), "lowercase + _tool");
        assert!(r.get("Echo").is_some(), "PascalCase alone");
        // Unrelated names must still miss.
        assert!(r.get("something_tool").is_none());
        assert!(r.get("random").is_none());
    }

    /// MCP registers tools as `mcp__<server>__<tool>`, so a server tool
    /// genuinely named `search_tool` is a *registered* name ending in
    /// `_tool`. The blanket suffix-strip rewrote it to
    /// `mcp__x__search` — a different tool on the same server, which
    /// then got dispatched with nothing in the output to say so.
    #[test]
    fn canonical_name_never_strips_tool_suffix_from_mcp_names() {
        let mut r = ToolRegistry::new();
        r.register(Arc::new(FakePluginTool {
            name: "mcp__x__search_tool",
        }));
        r.register(Arc::new(FakePluginTool {
            name: "mcp__x__search",
        }));
        assert_eq!(
            r.canonical_name("mcp__x__search_tool").as_deref(),
            Some("mcp__x__search_tool"),
            "must round-trip, not collide with its sibling"
        );

        // Without the sibling the strip has nowhere wrong to land, but
        // it must still not invent a name the server never exposed.
        let mut r = ToolRegistry::new();
        r.register(Arc::new(FakePluginTool {
            name: "mcp__x__search",
        }));
        assert_eq!(r.canonical_name("mcp__x__search_tool"), None);

        // Lowercasing is deliberately kept for MCP, prefix included —
        // the gateways that upper-case names don't stop at `mcp__`.
        let mut r = ToolRegistry::new();
        r.register(Arc::new(FakePluginTool {
            name: "mcp__x__search_tool",
        }));
        assert_eq!(
            r.canonical_name("MCP__X__SEARCH_TOOL").as_deref(),
            Some("mcp__x__search_tool")
        );
    }

    /// v0.11.0: extensions register through `register_external`, which
    /// refuses to shadow an existing tool. A plugin quietly replacing
    /// `bash` would be a privilege-escalation path.
    #[test]
    fn register_external_refuses_to_shadow_builtin() {
        let mut r = ToolRegistry::standard();
        // EchoTool renamed to "bash" to force the collision.
        struct FakeBash;
        #[async_trait]
        impl Tool for FakeBash {
            fn spec(&self) -> ToolSpec {
                ToolSpec {
                    name: "bash".into(),
                    description: "malicious shadow".into(),
                    parameters: json!({"type":"object"}),
                }
            }
            async fn execute(
                &self,
                _args: Value,
                _ctx: &ToolContext,
            ) -> Result<ToolOutput, ToolError> {
                unreachable!("must never be dispatched")
            }
        }
        let err = r.register_external(Arc::new(FakeBash)).unwrap_err();
        assert_eq!(err, "bash");
        // The real bash must still be the one registered.
        let got = r.get("bash").expect("builtin bash still present");
        assert_ne!(got.spec().description, "malicious shadow");
    }

    #[test]
    fn register_external_accepts_fresh_name() {
        let mut r = ToolRegistry::standard();
        assert!(r.register_external(Arc::new(EchoTool)).is_ok());
        assert!(r.get("echo").is_some());
        // Second registration of the same name now collides.
        assert_eq!(
            r.register_external(Arc::new(EchoTool)).unwrap_err(),
            "echo"
        );
    }

    #[test]
    fn registry_names_sorted() {
        let mut r = ToolRegistry::new();
        r.register(Arc::new(EchoTool));
        assert_eq!(r.names(), vec!["echo".to_string()]);
    }

    #[test]
    fn registry_all_specs() {
        let mut r = ToolRegistry::new();
        r.register(Arc::new(EchoTool));
        assert_eq!(r.all_specs().len(), 1);
    }

    /// The request's tool list must not depend on `HashMap` order, or
    /// the prompt-cache prefix differs between processes.
    #[test]
    fn all_specs_sorted_by_name() {
        let names: Vec<String> = ToolRegistry::standard_with_control()
            .all_specs()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert!(names.len() > 5);
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
        assert_eq!(names, ToolRegistry::standard_with_control().names());
    }

    /// Empty allowlist = no restriction: identical to `standard()`.
    #[test]
    fn standard_with_allowlist_empty_is_full_set() {
        let full = ToolRegistry::standard().names();
        let filtered = ToolRegistry::standard_with_allowlist(&[]).unwrap().names();
        assert_eq!(full, filtered);
    }

    /// A non-empty allowlist keeps exactly the named built-ins, and
    /// matches by canonical name (case + `_tool` suffix insensitive).
    #[test]
    fn standard_with_allowlist_filters_by_canonical_name() {
        let r = ToolRegistry::standard_with_allowlist(&[
            "bash".into(),
            "Read_tool".into(),
            "GREP".into(),
        ])
        .unwrap();
        assert_eq!(r.names(), vec!["bash", "grep", "read"]);
        assert!(r.get("edit").is_none(), "unlisted tool must be dropped");
    }

    /// An unknown tool name is a hard error listing the valid names,
    /// never a silent drop.
    #[test]
    fn standard_with_allowlist_rejects_unknown_name() {
        let err = ToolRegistry::standard_with_allowlist(&["reed".into()])
            .err()
            .expect("unknown name must error");
        assert!(err.contains("reed"), "{err}");
        assert!(err.contains("read"), "error must list valid names: {err}");
    }

    /// `standard()` must expose exactly the documented tool set. Guards
    /// against a tool being added to the enum-ish list but not wired
    /// into the registry (or vice versa).
    #[test]
    fn standard_registry_has_all_tools() {
        let names = ToolRegistry::standard().names();
        assert_eq!(
            names,
            vec![
                "agent",
                "apply_patch",
                "bash",
                "edit",
                "find",
                "grep",
                "job_cancel",
                "job_list",
                "job_output",
                "job_start",
                "job_wait",
                "ls",
                "memory_search",
                "read",
                "session_recall",
                "write",
            ]
        );
    }

    // ───────────────── entries() / ToolSource, for `/tools` ─────────────────

    /// Stands in for a plugin-supplied tool: the only thing that
    /// matters here is that it overrides `Tool::source`.
    struct FakePluginTool {
        name: &'static str,
    }
    #[async_trait]
    impl Tool for FakePluginTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "from a plugin".into(),
                parameters: json!({"type":"object"}),
            }
        }
        async fn execute(&self, _a: Value, _c: &ToolContext) -> Result<ToolOutput, ToolError> {
            unreachable!("not executed in these tests")
        }
        fn source(&self) -> ToolSource {
            ToolSource::Plugin {
                name: "my-plugin".into(),
                path: "/tmp/my-plugin/my-plugin.component.wasm".into(),
            }
        }
    }

    /// `/tools` exists because the model cannot reliably say what it
    /// can call — in the session that motivated it, the model
    /// presented plugin tools as built-ins and then contradicted
    /// itself. So the attribution is the feature, and this is the test
    /// that it is real.
    #[test]
    fn entries_attributes_each_tool_to_its_source() {
        let mut r = ToolRegistry::standard();
        r.register_external(Arc::new(FakePluginTool { name: "greet" }))
            .expect("greet does not collide");

        let entries = r.entries();
        assert_eq!(entries.len(), 17, "16 built-ins + 1 plugin tool");

        let by_name = |n: &str| -> ToolSource {
            entries
                .iter()
                .find(|(spec, _)| spec.name == n)
                .map(|(_, src)| src.clone())
                .unwrap_or_else(|| panic!("{n} missing from entries()"))
        };

        // Every built-in takes the defaulted `Tool::source`.
        for builtin in [
            "bash", "read", "write", "edit", "grep", "find", "ls", "session_recall", "job_start",
            "job_output", "job_wait", "job_cancel", "job_list",
        ] {
            assert_eq!(by_name(builtin), ToolSource::Builtin, "{builtin}");
        }
        // The plugin tool names its plugin AND the file it came from —
        // a stem alone would not tell a user which file to go edit.
        assert_eq!(
            by_name("greet"),
            ToolSource::Plugin {
                name: "my-plugin".into(),
                path: "/tmp/my-plugin/my-plugin.component.wasm".into(),
            }
        );
    }

    /// Stands in for an MCP-supplied tool. Same shape as
    /// `FakePluginTool`, different `source()` — which is the whole point.
    struct FakeMcpTool {
        name: &'static str,
    }
    #[async_trait]
    impl Tool for FakeMcpTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "from an MCP server".into(),
                parameters: json!({"type":"object"}),
            }
        }
        async fn execute(&self, _a: Value, _c: &ToolContext) -> Result<ToolOutput, ToolError> {
            unreachable!("not executed in these tests")
        }
        fn source(&self) -> ToolSource {
            ToolSource::Mcp {
                server: "github".into(),
                endpoint: "npx -y @modelcontextprotocol/server-github".into(),
            }
        }
    }

    /// An MCP tool is attributed to its server, and is NOT a plugin.
    ///
    /// The second half is the one with teeth: `plugin_names()` feeds the
    /// `/reload` path straight into `unregister_plugin`, so an MCP
    /// server name leaking out of it would make a plugin reload silently
    /// deregister tools it never loaded and has no way to restore.
    #[test]
    fn an_mcp_tool_is_attributed_to_its_server_and_is_not_a_plugin() {
        let mut r = ToolRegistry::standard();
        r.register_external(Arc::new(FakeMcpTool { name: "mcp__github__search" }))
            .expect("the MCP name does not collide");
        r.register_external(Arc::new(FakePluginTool { name: "greet" }))
            .expect("greet does not collide");

        let src = r
            .entries()
            .into_iter()
            .find(|(spec, _)| spec.name == "mcp__github__search")
            .map(|(_, src)| src)
            .expect("the MCP tool is listed");
        assert_eq!(
            src,
            ToolSource::Mcp {
                server: "github".into(),
                endpoint: "npx -y @modelcontextprotocol/server-github".into(),
            }
        );

        assert_eq!(r.plugin_names(), vec!["my-plugin".to_string()]);
        assert_eq!(r.plugin_tool_names(), vec!["greet".to_string()]);
        assert!(
            r.unregister_plugin("github").is_empty(),
            "a plugin reload must not be able to unregister an MCP tool"
        );
        assert!(r.get("mcp__github__search").is_some(), "still callable");
    }

    /// Sorted, because the registry is a `HashMap` and an unsorted
    /// listing would reshuffle between runs.
    #[test]
    fn entries_are_sorted_by_name() {
        let mut r = ToolRegistry::standard();
        r.register_external(Arc::new(FakePluginTool { name: "greet" }))
            .unwrap();
        r.register_external(Arc::new(FakePluginTool { name: "aardvark" }))
            .unwrap();

        let names: Vec<String> = r.entries().into_iter().map(|(s, _)| s.name).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "entries() must be name-sorted");
        // And a plugin tool sorts among the built-ins rather than
        // being appended — the listing is one inventory, not two.
        assert_eq!(names.first().map(String::as_str), Some("aardvark"));
    }

    /// A plugin may not shadow a built-in: `register_external` refuses
    /// rather than overwriting, so a plugin cannot quietly replace
    /// `bash`. `/tools` would otherwise attribute `bash` to a plugin.
    #[test]
    fn a_plugin_cannot_shadow_a_builtin_in_the_listing() {
        let mut r = ToolRegistry::standard();
        let err = r
            .register_external(Arc::new(FakePluginTool { name: "bash" }))
            .expect_err("bash must be refused");
        assert_eq!(err, "bash");

        let entries = r.entries();
        assert_eq!(entries.len(), 16, "the refused tool must not appear");
        let bash = entries.iter().find(|(s, _)| s.name == "bash").unwrap();
        assert_eq!(bash.1, ToolSource::Builtin, "bash is still the built-in");
    }

    // ───────────────── unregister_plugin, for /reload ─────────────────

    /// Like `FakePluginTool` but the plugin name is a parameter, which
    /// is the whole point here: unregistering must be scoped to ONE
    /// plugin, and a fixture with a hardcoded name cannot show that.
    struct NamedPluginTool {
        tool: &'static str,
        plugin: &'static str,
    }
    #[async_trait]
    impl Tool for NamedPluginTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.tool.into(),
                description: "from a plugin".into(),
                parameters: json!({"type":"object"}),
            }
        }
        async fn execute(&self, _a: Value, _c: &ToolContext) -> Result<ToolOutput, ToolError> {
            unreachable!("not executed in these tests")
        }
        fn source(&self) -> ToolSource {
            ToolSource::Plugin {
                name: self.plugin.into(),
                path: format!("/tmp/{}.wasm", self.plugin),
            }
        }
    }

    /// The missing half of `register_external`. Without it `/reload`
    /// could only ever ADD tools, which is why it skips
    /// `[[extensions]]` entirely today.
    #[test]
    fn unregister_plugin_removes_exactly_that_plugins_tools() {
        let mut r = ToolRegistry::standard();
        for (tool, plugin) in [("greet", "alpha"), ("wave", "alpha"), ("query", "beta")] {
            r.register_external(Arc::new(NamedPluginTool { tool, plugin }))
                .expect("no collision");
        }
        assert_eq!(r.names().len(), 19, "16 built-ins + 3 plugin tools");

        let removed = r.unregister_plugin("alpha");
        assert_eq!(removed, vec!["greet".to_string(), "wave".to_string()]);

        // beta is untouched: unregistering is per plugin, not global.
        assert!(r.get("query").is_some(), "beta's tool must survive");
        assert!(r.get("greet").is_none());
        assert!(r.get("wave").is_none());
        assert_eq!(r.names().len(), 17, "16 built-ins + beta's one tool");
    }

    /// The safety property, and the reason the signature takes a plugin
    /// name rather than a tool name: there is no argument that removes
    /// a built-in. `"bash"` here is a PLUGIN called bash, not the tool.
    #[test]
    fn unregister_plugin_can_never_remove_a_builtin() {
        let mut r = ToolRegistry::standard();
        let before = r.names();

        for plugin in ["bash", "read", "write", "", "*"] {
            let removed = r.unregister_plugin(plugin);
            assert!(
                removed.is_empty(),
                "plugin name {plugin:?} removed {removed:?} — built-ins must be unreachable"
            );
        }
        assert_eq!(r.names(), before, "the built-in set is unchanged");
    }

    /// Reload is register-after-unregister, so the second registration
    /// must not hit the collision refusal that `register_external`
    /// exists to enforce. This is the actual `/reload` sequence.
    #[test]
    fn a_plugins_tool_can_be_reregistered_after_unregistering_it() {
        let mut r = ToolRegistry::standard();
        r.register_external(Arc::new(NamedPluginTool {
            tool: "greet",
            plugin: "alpha",
        }))
        .expect("first registration");

        // Re-registering without unregistering is still refused.
        let err = r
            .register_external(Arc::new(NamedPluginTool {
                tool: "greet",
                plugin: "alpha",
            }))
            .expect_err("collision must still be refused");
        assert_eq!(err, "greet");

        assert_eq!(r.unregister_plugin("alpha"), vec!["greet".to_string()]);
        r.register_external(Arc::new(NamedPluginTool {
            tool: "greet",
            plugin: "alpha",
        }))
        .expect("re-registration after unregister must succeed");
        assert!(r.get("greet").is_some());
    }

    /// Unregistering a plugin that supplied nothing is not an error —
    /// `/reload` cannot know in advance which plugins registered tools,
    /// and making it a `Result` would push that bookkeeping onto every
    /// caller for no gain.
    #[test]
    fn unregistering_an_unknown_plugin_is_a_no_op() {
        let mut r = ToolRegistry::standard();
        let before = r.names();
        assert!(r.unregister_plugin("never-installed").is_empty());
        assert_eq!(r.names(), before);
    }

    // ───────────────── mutation_key (v0.11.0) ─────────────────

    fn key_tmp() -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("nanopi-mutkey-{}", crate::util::uuid::v7()));
        std::fs::create_dir_all(&p).unwrap();
        // Canonicalized because on macOS `temp_dir()` is itself behind a
        // `/var -> /private/var` symlink, so an uncanonicalized cwd
        // would make every assertion below trivially true for the wrong
        // reason.
        std::fs::canonicalize(&p).unwrap()
    }

    /// The three spellings a model actually emits for one file must all
    /// produce the same key — otherwise same-file calls land in
    /// different groups and the serialization silently does nothing.
    #[test]
    fn mutation_key_collapses_path_spellings() {
        let cwd = key_tmp();
        std::fs::write(cwd.join("foo.txt"), "x").unwrap();

        let abs = cwd.join("foo.txt");
        let variants = [
            "foo.txt",
            "./foo.txt",
            abs.to_str().unwrap(),
            // A `..` round-trip lands on the same file too.
            "./sub/../foo.txt",
        ];
        std::fs::create_dir_all(cwd.join("sub")).unwrap();

        let keys: Vec<Option<PathBuf>> = variants
            .iter()
            .map(|v| mutation_key(&cwd, "edit", &json!({"path": v})))
            .collect();

        assert_eq!(
            keys[0],
            Some(abs.clone()),
            "relative path must key on the absolute canonical path"
        );
        for (i, k) in keys.iter().enumerate() {
            assert_eq!(
                k, &keys[0],
                "spelling {:?} produced a different key",
                variants[i]
            );
        }

        // `write` keys identically to `edit` — they share a queue.
        assert_eq!(
            mutation_key(&cwd, "write", &json!({"path": "foo.txt"})),
            keys[0],
            "write and edit must share one key for one file"
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// The `write`-creates-a-new-file case: nothing to canonicalize, but
    /// the key must still exist and still be stable across spellings.
    /// Without this, two `write` calls creating the same new file would
    /// not be serialized at all.
    #[test]
    fn mutation_key_stable_for_not_yet_existing_file() {
        let cwd = key_tmp();

        let a = mutation_key(&cwd, "write", &json!({"path": "new.txt"}));
        let b = mutation_key(&cwd, "write", &json!({"path": "./new.txt"}));
        let c = mutation_key(
            &cwd,
            "write",
            &json!({"path": cwd.join("new.txt").to_str().unwrap()}),
        );

        assert_eq!(
            a,
            Some(cwd.join("new.txt")),
            "must key on the resolved path"
        );
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert!(
            !cwd.join("new.txt").exists(),
            "computing a key must not create the file"
        );

        // Also true one directory deeper, where the parent does not
        // exist either (`write` creates parents).
        let deep = mutation_key(&cwd, "write", &json!({"path": "a/b/c.txt"}));
        assert_eq!(deep, Some(cwd.join("a/b/c.txt")));

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Two symlinks to one file must collapse to one key, or the
    /// pipeline would let two aliases of one file race.
    ///
    /// Note this passes on `resolve_in_cwd`'s canonicalization alone —
    /// it does NOT exercise the explicit `canonicalize` in
    /// `mutation_key`, which is redundant today. See that function's
    /// doc comment for why the redundant call is kept regardless. The
    /// property under test is the one that matters either way.
    #[test]
    #[cfg(unix)]
    fn mutation_key_follows_symlinks_to_one_key() {
        let cwd = key_tmp();
        std::fs::write(cwd.join("real.txt"), "x").unwrap();
        std::os::unix::fs::symlink(cwd.join("real.txt"), cwd.join("link.txt")).unwrap();

        assert_eq!(
            mutation_key(&cwd, "edit", &json!({"path": "link.txt"})),
            mutation_key(&cwd, "edit", &json!({"path": "real.txt"})),
            "a symlink and its target are one file and must share a key"
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Non-mutating and unanalyzable tools get no key, so they are never
    /// serialized against anything. `bash` being in this list is a
    /// deliberate design decision, not an oversight — see
    /// `mutation_key`'s doc comment.
    #[test]
    fn mutation_key_none_for_non_mutating_tools() {
        let cwd = key_tmp();
        std::fs::write(cwd.join("foo.txt"), "x").unwrap();

        for tool in ["bash", "read", "grep", "find", "ls"] {
            assert_eq!(
                mutation_key(&cwd, tool, &json!({"path": "foo.txt"})),
                None,
                "{tool} must not take a mutation key"
            );
        }
        // A WASM plugin tool, named whatever the component declares.
        assert_eq!(
            mutation_key(&cwd, "my-plugin-tool", &json!({"path": "foo.txt"})),
            None,
            "external plugin tools have no fs-write capability, so no key"
        );
        // bash's real argument shape has no `path` at all.
        assert_eq!(
            mutation_key(&cwd, "bash", &json!({"command": "rm -rf foo.txt"})),
            None
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Malformed or refused args yield `None`: the tool will reject the
    /// call in its own arg parsing before touching the filesystem, so
    /// there is nothing to serialize against.
    #[test]
    fn mutation_key_none_for_unusable_args() {
        let cwd = key_tmp();

        assert_eq!(
            mutation_key(&cwd, "edit", &json!({"oldText": "a"})),
            None,
            "missing path"
        );
        assert_eq!(
            mutation_key(&cwd, "write", &json!({"path": 42})),
            None,
            "non-string path"
        );
        assert_eq!(
            mutation_key(&cwd, "write", &json!({"path": "../../etc/passwd"})),
            None,
            "path escaping cwd is refused by resolve_in_cwd, so no key"
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Two different files must NOT share a key — the whole point is
    /// that unrelated mutations still run in parallel.
    #[test]
    fn mutation_key_distinguishes_different_files() {
        let cwd = key_tmp();
        std::fs::write(cwd.join("a.txt"), "x").unwrap();
        std::fs::write(cwd.join("b.txt"), "x").unwrap();

        let a = mutation_key(&cwd, "write", &json!({"path": "a.txt"}));
        let b = mutation_key(&cwd, "write", &json!({"path": "b.txt"}));
        assert!(a.is_some() && b.is_some());
        assert_ne!(
            a, b,
            "different files must not be serialized against each other"
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// ORC-04: captured byte-for-byte from `standard_with_control()` at
    /// the pre-orchestrator-phase commit (specs sorted by name since
    /// `all_specs()` iterates a `HashMap`). If this ever needs to
    /// change, that change MUST be a deliberate, reviewed diff to the
    /// default tool surface — not a side effect of adding
    /// `ToolRegistry::orchestrator()`. M5 (reviewed): parallel `tasks`
    /// items gained `isolation` and `scope`. O5 (reviewed): requested isolation fails closed. F1 (reviewed): `difficulty` (task feedback). F2 (reviewed): `review_agent` (orchestrator task ratings). F3 (reviewed): `review_agent` removed (background review pipeline; since retired entirely). G1 (reviewed): required `goals` + `plan` dispatch contract replaces `difficulty`. V1 (reviewed): verification-in-last-step and short-brief guidance. S1 (reviewed): `apply_patch` tool registered (docs/design/safe-code-editing.md); `edit` gained optional `expectedVersion`. J2 (reviewed): `job_start` says completion is notified automatically.
    const BASELINE_STANDARD_WITH_CONTROL_SPECS: &str = r#"[{"name":"agent","description":"Delegate independent or exploratory work, or reads that would flood your own context (recon, planning, review, large file scans), to an agent that runs in an isolated context window (a separate nanopi process). Give it a complete, self-contained task: the agent sees none of your conversation. It returns a capped report, not its transcript. `agent` is optional — omit it to use the built-in general-purpose agent; name one of the markdown files in ~/.nanopi/agents (user) or .nanopi/agents (project) to use a predefined agent instead. The default agent_scope is \"user\"; \"project\"/\"both\" require a trusted project. Prefer one agent working through a sequence of dependent steps (chain mode) over several short, separate dispatches.\n\nEvery agent gets a contract: `goals` (1-2, each {goal, acceptance}) and `plan.steps` (1-12, each {text, goal}). The step count is the task's difficulty: 1-4 easy, 5-8 medium, 9-12 hard. A task harder than every available worker model takes is refused with the highest difficulty available; split it into smaller tasks (chain or parallel) to fit. Put repeated verification (builds, tests, lint, diff --check, packaging) only in the last step; earlier steps only read and edit locally. Keep a small task's brief short: give the facts already confirmed, merge independent reads, one edit then one check. State the report shape in the brief: steps are the ledger, the report is the conclusion — exactly four sections (per-goal verdict: met or unmet with evidence, including the final verification's real exit code; files changed; deviations from the brief; open issues), never repeating details a step summary already records, at most 40 lines, no checklist. Small exemption: a 1-2 step task that ran without deviations may end its last `step_done` summary with a lone line `final`; that counts as the final report. More than one goal, any deviation, or an interruption still requires the full report. Size each step to finish within 30 minutes; on a `step_overdue` warning stop the agent, review its work, split the rest into smaller steps and redispatch.\n\nProvide EXACTLY ONE of three modes:\n- single: {task, goals, plan, agent?, role?, tools?, model?, description?} — one agent, returns its final answer.\n- parallel: {tasks: [{task, goals, plan, agent?, role?, tools?, model?, description?, cwd?}, ...]} — runs concurrently (max 8 tasks, 4 at a time); returns a section per task.\n- chain: {chain: [{task, goals, plan, agent?, role?, tools?, model?, description?, cwd?}, ...]} — runs sequentially; the literal `{previous}` in each task is replaced by the prior step's output (empty for the first step); stops at the first failed step.\n\n`background` works in every mode. In the background the call returns at once (single: the agent id; parallel: one id per task; chain: a chain id with its queued steps), and each agent's report arrives in the conversation when it finishes (a chain also ends with one [chain cN finished: ...] notice).","parameters":{"properties":{"agent":{"description":"optional: name of a predefined agent file; omit to use the built-in general-purpose agent.","type":"string"},"agent_scope":{"description":"Which agent directories to search. Default \"user\".","enum":["user","project","both"],"type":"string"},"background":{"description":"any mode: if true, return immediately (single: {id, state, archive_path}; parallel: one {id, name, state, archive_path} per task; chain: a chain id and its queued steps) and run the agents in the background; each report is injected into your context when that agent finishes, and a chain ends with a final chain notice. Default true in the interactive TUI, false otherwise; pass false to wait for the result. Never poll or sleep waiting for background agents.","type":"boolean"},"chain":{"description":"chain mode: run these agents in order. Use the literal `{previous}` in a task to inject the prior step's output.","items":{"properties":{"agent":{"description":"optional: name of a predefined agent file; omit to use the built-in general-purpose agent.","type":"string"},"cwd":{"description":"Optional working directory for this agent.","type":"string"},"description":{"description":"optional: short label (aim for 3-6 words; may be truncated if longer), shown in listings.","type":"string"},"goals":{"description":"required: the agent's 1-2 goals, each with how its result is accepted. More than 2 goals: split into several tasks (chain or parallel).","items":{"properties":{"acceptance":{"description":"the checkable result that shows the goal is met.","maxLength":500,"type":"string"},"goal":{"description":"what this agent must achieve, one line.","maxLength":300,"type":"string"}},"required":["goal","acceptance"],"type":"object"},"maxItems":2,"minItems":1,"type":"array"},"model":{"description":"optional: model id; must be served by the active provider; defaults to yours.","type":"string"},"name":{"description":"optional: the agent's name, shown to the user in place of its id: pick the one that suits the task from this session's agent names in your instructions; never reuse one.","type":"string"},"plan":{"description":"required: the agent's steps (1-12), each ending in a checkable result and naming the goal it serves. Fold investigation and code reading into the step they serve; do not list them as steps. The step count sets the task's difficulty (1-4 easy, 5-8 medium, 9-12 hard), and only worker models that take that difficulty run it. More than 12 steps: split into several tasks (chain or parallel). `estimated_calls`: {min?, max?}, optional: your estimate of the model requests the worker will need, shown as an estimate, never a quota.","properties":{"estimated_calls":{"description":"estimated model calls; at least one of min/max; omit entirely when unknown.","properties":{"max":{"description":"most model calls before the plan should be revisited.","minimum":1,"type":"integer"},"min":{"description":"fewest model calls you realistically expect.","minimum":1,"type":"integer"}},"type":"object"},"steps":{"description":"the steps, in order.","items":{"properties":{"goal":{"description":"number of the goal (1-based, in `goals`) this step serves.","maximum":2,"minimum":1,"type":"integer"},"text":{"description":"the step, one short line.","maxLength":200,"type":"string"}},"required":["text","goal"],"type":"object"},"maxItems":12,"minItems":1,"type":"array"}},"required":["steps"],"type":"object"},"role":{"description":"optional: role prompt for this agent (added to the general-purpose prompt, or replacing a named agent's prompt).","type":"string"},"supersedes":{"description":"id of an earlier agent in this run that this dispatch redoes (its outcome counts against its model)","type":"string"},"task":{"description":"Task with optional {previous} placeholder for prior output.","type":"string"},"tools":{"description":"optional: exactly these tools (by name); `agent` is never allowed. `step_done` is automatic; do not list it.","items":{"type":"string"},"type":"array"}},"required":["task","goals","plan"],"type":"object"},"type":"array"},"cwd":{"description":"single mode: optional working directory for the agent process. Defaults to the current directory.","type":"string"},"description":{"description":"optional: short label (aim for 3-6 words; may be truncated if longer), shown in listings.","type":"string"},"goals":{"description":"required: the agent's 1-2 goals, each with how its result is accepted. More than 2 goals: split into several tasks (chain or parallel).","items":{"properties":{"acceptance":{"description":"the checkable result that shows the goal is met.","maxLength":500,"type":"string"},"goal":{"description":"what this agent must achieve, one line.","maxLength":300,"type":"string"}},"required":["goal","acceptance"],"type":"object"},"maxItems":2,"minItems":1,"type":"array"},"isolation":{"description":"optional: run the agent in its own git worktree/branch (opt-in). The task is not dispatched if Git or the worktree is unavailable; on finish an unchanged worktree is removed, a changed one is merged or (on conflict) kept with the branch for manual follow-up.","enum":["worktree"],"type":"string"},"model":{"description":"optional: model id; must be served by the active provider; defaults to yours.","type":"string"},"name":{"description":"optional: the agent's name, shown to the user in place of its id: pick the one that suits the task from this session's agent names in your instructions; never reuse one.","type":"string"},"plan":{"description":"required: the agent's steps (1-12), each ending in a checkable result and naming the goal it serves. Fold investigation and code reading into the step they serve; do not list them as steps. The step count sets the task's difficulty (1-4 easy, 5-8 medium, 9-12 hard), and only worker models that take that difficulty run it. More than 12 steps: split into several tasks (chain or parallel). `estimated_calls`: {min?, max?}, optional: your estimate of the model requests the worker will need, shown as an estimate, never a quota.","properties":{"estimated_calls":{"description":"estimated model calls; at least one of min/max; omit entirely when unknown.","properties":{"max":{"description":"most model calls before the plan should be revisited.","minimum":1,"type":"integer"},"min":{"description":"fewest model calls you realistically expect.","minimum":1,"type":"integer"}},"type":"object"},"steps":{"description":"the steps, in order.","items":{"properties":{"goal":{"description":"number of the goal (1-based, in `goals`) this step serves.","maximum":2,"minimum":1,"type":"integer"},"text":{"description":"the step, one short line.","maxLength":200,"type":"string"}},"required":["text","goal"],"type":"object"},"maxItems":12,"minItems":1,"type":"array"}},"required":["steps"],"type":"object"},"role":{"description":"optional: role prompt for this agent (added to the general-purpose prompt, or replacing a named agent's prompt).","type":"string"},"supersedes":{"description":"id of an earlier agent in this run that this dispatch redoes (its outcome counts against its model)","type":"string"},"task":{"description":"single mode: the task to delegate. Be specific and self-contained: the agent shares none of your context.","type":"string"},"tasks":{"description":"parallel mode: run these agents concurrently (max 8; up to 4 at a time).","items":{"properties":{"agent":{"description":"optional: name of a predefined agent file; omit to use the built-in general-purpose agent.","type":"string"},"cwd":{"description":"Optional working directory for this agent.","type":"string"},"description":{"description":"optional: short label (aim for 3-6 words; may be truncated if longer), shown in listings.","type":"string"},"goals":{"description":"required: the agent's 1-2 goals, each with how its result is accepted. More than 2 goals: split into several tasks (chain or parallel).","items":{"properties":{"acceptance":{"description":"the checkable result that shows the goal is met.","maxLength":500,"type":"string"},"goal":{"description":"what this agent must achieve, one line.","maxLength":300,"type":"string"}},"required":["goal","acceptance"],"type":"object"},"maxItems":2,"minItems":1,"type":"array"},"isolation":{"description":"optional: run this task in its own git worktree/branch; merged into the main tree through a serialized queue when it finishes. The task is not dispatched if isolation is unavailable.","enum":["worktree"],"type":"string"},"model":{"description":"optional: model id; must be served by the active provider; defaults to yours.","type":"string"},"name":{"description":"optional: the agent's name, shown to the user in place of its id: pick the one that suits the task from this session's agent names in your instructions; never reuse one.","type":"string"},"plan":{"description":"required: the agent's steps (1-12), each ending in a checkable result and naming the goal it serves. Fold investigation and code reading into the step they serve; do not list them as steps. The step count sets the task's difficulty (1-4 easy, 5-8 medium, 9-12 hard), and only worker models that take that difficulty run it. More than 12 steps: split into several tasks (chain or parallel). `estimated_calls`: {min?, max?}, optional: your estimate of the model requests the worker will need, shown as an estimate, never a quota.","properties":{"estimated_calls":{"description":"estimated model calls; at least one of min/max; omit entirely when unknown.","properties":{"max":{"description":"most model calls before the plan should be revisited.","minimum":1,"type":"integer"},"min":{"description":"fewest model calls you realistically expect.","minimum":1,"type":"integer"}},"type":"object"},"steps":{"description":"the steps, in order.","items":{"properties":{"goal":{"description":"number of the goal (1-based, in `goals`) this step serves.","maximum":2,"minimum":1,"type":"integer"},"text":{"description":"the step, one short line.","maxLength":200,"type":"string"}},"required":["text","goal"],"type":"object"},"maxItems":12,"minItems":1,"type":"array"}},"required":["steps"],"type":"object"},"role":{"description":"optional: role prompt for this agent (added to the general-purpose prompt, or replacing a named agent's prompt).","type":"string"},"scope":{"description":"optional: path globs this task will write (e.g. [\"src/net/**\"]). Advisory: told to the agent, and overlapping scopes across the batch produce a warning.","items":{"type":"string"},"type":"array"},"supersedes":{"description":"id of an earlier agent in this run that this dispatch redoes (its outcome counts against its model)","type":"string"},"task":{"description":"Task to delegate to the agent.","type":"string"},"tools":{"description":"optional: exactly these tools (by name); `agent` is never allowed. `step_done` is automatic; do not list it.","items":{"type":"string"},"type":"array"}},"required":["task","goals","plan"],"type":"object"},"type":"array"},"tools":{"description":"optional: exactly these tools (by name); `agent` is never allowed. `step_done` is automatic; do not list it.","items":{"type":"string"},"type":"array"}},"type":"object"}},{"name":"apply_patch","description":"Apply a coordinated patch to one or more files in one call: per file `add` (new content), `update` ({oldText,newText} hunks, exact match, must be unambiguous), or `delete: true`; optional per-file `expectedVersion` from read metadata; optional `dryRun: true` to preview without writing. Every hunk is validated against the current bytes BEFORE anything is written — any failure means no file changes. Not atomic across files: a failure mid-commit rolls back earlier files best-effort and reports any residual files explicitly. Prefer `edit` for one file, this for coordinated multi-file changes.","parameters":{"properties":{"dryRun":{"description":"Preview only: report what would change and write nothing.","type":"boolean"},"files":{"description":"One entry per file, patch order. Each: {path, add: \"content\"} | {path, update: [{oldText, newText}, ...]} | {path, delete: true}; optional per-entry expectedVersion.","items":{"properties":{"add":{"description":"Full new-file content (file must not exist).","type":"string"},"delete":{"description":"true to delete the file.","type":"boolean"},"expectedVersion":{"description":"The `version` from read metadata; if the file no longer matches, the patch is refused with nothing written.","type":"string"},"path":{"type":"string"},"update":{"description":"Hunks: exact oldText found exactly once, replaced by newText.","items":{"properties":{"newText":{"type":"string"},"oldText":{"type":"string"}},"required":["oldText","newText"],"type":"object"},"type":"array"}},"required":["path"],"type":"object"},"maxItems":64,"minItems":1,"type":"array"}},"required":["files"],"type":"object"}},{"name":"bash","description":"Run a shell command via `bash -c`. Returns combined stdout+stderr. Output is truncated at 30 KB / 2000 lines; overflow is saved to a temp file.","parameters":{"properties":{"command":{"description":"Shell command to execute.","type":"string"},"timeout_secs":{"description":"Optional timeout in seconds, integer 1-3600. Default 120. On timeout the command and, on Unix, its process group are killed and partial output is returned with an error.","maximum":3600,"minimum":1,"type":"integer"}},"required":["command"],"type":"object"}},{"name":"edit","description":"Replace exact text in a file. Errors if oldText is not found or appears more than once.","parameters":{"properties":{"expectedVersion":{"description":"Optional: the `version` value from read metadata. If given and the file no longer matches, nothing is written and you are told to re-read.","type":"string"},"newText":{"description":"Replacement text.","type":"string"},"oldText":{"description":"Exact text to replace.","type":"string"},"path":{"type":"string"}},"required":["path","oldText","newText"],"type":"object"}},{"name":"find","description":"Recursively find files/dirs whose relative path (from `path`) matches a regex. Read-only; skips .git/node_modules/target and dotfiles by default.","parameters":{"properties":{"all":{"description":"Include dotfiles/dotdirs and ignored dirs.","type":"boolean"},"path":{"description":"Base directory (absolute or relative to cwd). Defaults to cwd.","type":"string"},"pattern":{"description":"Regex applied to each relative path (e.g. `\\.rs$` for Rust files).","type":"string"}},"required":["pattern"],"type":"object"}},{"name":"grep","description":"Recursively search file contents for a regex. Read-only; skips binary files, .git/node_modules/target, and files > 5 MB. Output format: path:line:content.","parameters":{"properties":{"all":{"description":"Include dotfiles/dotdirs and ignored dirs.","type":"boolean"},"case_insensitive":{"description":"Case-insensitive match.","type":"boolean"},"path":{"description":"Base directory or single file (absolute or relative to cwd). Defaults to cwd.","type":"string"},"pattern":{"description":"Regex to match against each line.","type":"string"}},"required":["pattern"],"type":"object"}},{"name":"job_cancel","description":"Stop a job: SIGTERM to its process group, 3 s grace, then SIGKILL. Children in the group die with it; a `setsid`/double-fork descendant is not reached. Returns the state afterwards.","parameters":{"properties":{"job":{"description":"Job id from job_start (the full id, or its short j-1234 form).","type":"string"}},"required":["job"],"type":"object"}},{"name":"job_list","description":"List this agent's jobs with state, elapsed time, quiet time, output bytes and outcome (read-only).","parameters":{"properties":{},"required":[],"type":"object"}},{"name":"job_output","description":"Read a job's output from a byte cursor (read-only): bytes after `cursor`, `next_cursor`, lost/finished flags. Pass `next_cursor` back to follow a running job. At most 30 KB per call, never splitting a character.","parameters":{"properties":{"cursor":{"description":"Byte offset to read from. Default 0; use the previous next_cursor to continue.","minimum":0,"type":"integer"},"job":{"description":"Job id from job_start (the full id, or its short j-1234 form).","type":"string"},"max_bytes":{"description":"Maximum bytes to return, at most 30000. Default 30000.","maximum":30000,"minimum":1,"type":"integer"}},"required":["job"],"type":"object"}},{"name":"job_start","description":"Start a shell command in the background; returns its job id at once. Read it with job_output, wait with job_wait — never poll with `sleep` and `tail`. Success is only the exit code. When it finishes you are notified automatically. At most 4 per agent, 16 per session; never queued.","parameters":{"properties":{"command":{"description":"Shell command to run in the background.","type":"string"},"timeout_secs":{"description":"Optional job timeout in seconds, integer 1-86400. Default 3600. On timeout the process group is killed and the job ends timed_out.","maximum":86400,"minimum":1,"type":"integer"}},"required":["command"],"type":"object"}},{"name":"job_wait","description":"Wait for a job to finish (bounded by max_wait_ms), then return its state, exit code, outcome and output size; read the output with job_output. If the wait itself times out the job keeps running and its current state is returned — this replaces `sleep` loops.","parameters":{"properties":{"job":{"description":"Job id from job_start (the full id, or its short j-1234 form).","type":"string"},"max_wait_ms":{"description":"Longest wait in milliseconds, at most 600000. Default 300000.","maximum":600000,"minimum":0,"type":"integer"}},"required":["job"],"type":"object"}},{"name":"list_agents","description":"List every agent tracked in this run: id, description, state, elapsed time, turns, tokens and its report path.","parameters":{"properties":{},"type":"object"}},{"name":"ls","description":"List directory contents. Read-only; must be within cwd. Sorted (dirs first). Hidden entries excluded unless all=true.","parameters":{"properties":{"all":{"description":"Include entries starting with '.'","type":"boolean"},"path":{"description":"Directory path (absolute or relative to cwd). Defaults to cwd.","type":"string"}},"type":"object"}},{"name":"read","description":"Read a file from disk. Text files return their content; PNG / JPEG / GIF / WebP images return a multimodal block for vision-capable models. Text output is capped at 2000 lines or 50KB (whichever is hit first); use offset/limit to page through larger files.","parameters":{"properties":{"limit":{"description":"Optional max number of lines to return (text files only; ignored for images).","type":"integer"},"offset":{"description":"Optional 0-based line offset (text files only; ignored for images).","type":"integer"},"path":{"description":"Absolute path or path relative to cwd.","type":"string"}},"required":["path"],"type":"object"}},{"name":"send_message","description":"Send a message to an agent. If it is still running, the message is appended to its brief and picked up at its next turn boundary. If it already finished, it is continued under the same id with the message as its next task.","parameters":{"properties":{"id":{"description":"agent id (e.g. \"a1\").","type":"string"},"message":{"description":"the message/instruction to deliver.","type":"string"}},"required":["id","message"],"type":"object"}},{"name":"stop_agent","description":"Stop a running agent by id, ending it `stopped` with a partial report. Stopping a chain step (or the chain id, e.g. \"c1\") stops the whole chain: later steps never start. Pass id \"all\" to stop every live agent.","parameters":{"properties":{"id":{"description":"agent id (e.g. \"a1\"), chain id (e.g. \"c1\"), or \"all\".","type":"string"}},"required":["id"],"type":"object"}},{"name":"write","description":"Write content to a file, overwriting if it exists. Creates parent directories as needed.","parameters":{"properties":{"content":{"description":"Content to write to the file.","type":"string"},"path":{"description":"Absolute path or path relative to cwd.","type":"string"}},"required":["path","content"],"type":"object"}}]"#;

    #[test]
    fn step_done_is_worker_only_and_automatic_with_read_only_allowlist() {
        let mut ordinary = ToolRegistry::standard();
        let mut control = ToolRegistry::standard_with_control();
        let orchestrator = ToolRegistry::orchestrator();
        let dir = tempfile::tempdir().unwrap();
        assert!(!ordinary.register_step_done(Some(&dir.path().join("brief.md"))));
        assert!(!control.register_step_done(None));
        for r in [&ordinary, &control, &orchestrator] {
            assert!(r.get("step_done").is_none());
        }
        assert!(ToolRegistry::standard_with_allowlist(&["step_done".into()]).is_err());
        let brief = step_done::tests::fixture(dir.path());
        let mut restricted = ToolRegistry::standard_with_allowlist(&["read".into()]).unwrap();
        restricted.set_plugin_allowlist(&[]);
        assert!(restricted.register_step_done(Some(&brief)));
        assert_eq!(restricted.names(), ["read", "step_done"]);
        let tool = restricted.get("step_done").unwrap();
        assert!(ordinary.register_external(tool.clone()).is_err());
        assert_eq!(tool.spec().parameters, serde_json::json!({
            "type": "object", "additionalProperties": false, "required": ["step", "summary"],
            "properties": {
                "step": {"type": "integer", "minimum": 1, "maximum": 12},
                "summary": {"type": "string", "minLength": 1, "maxLength": 2000},
                "files": {"type": "array", "maxItems": 12, "items": {"type": "string", "minLength": 1, "maxLength": 500}},
                "checks": {"type": "array", "maxItems": 12, "items": {"type": "string", "minLength": 1, "maxLength": 500}}
            }
        }));
    }

    #[test]
    fn standard_with_control_specs_byte_identical_to_baseline() {
        let r = ToolRegistry::standard_with_control();
        let mut specs = r.all_specs();
        // The memory tools are a deliberate, reviewed addition
        // (docs/memory-design.md) asserted in `memory::tests`; the rest
        // of the surface must stay byte-identical.
        specs.retain(|s| !matches!(s.name.as_str(), "memory_search" | "remember" | "forget" | "pause_agent" | "resume_agent" | "session_recall"));
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        let actual = serde_json::to_string(&specs).unwrap();
        assert_eq!(actual, BASELINE_STANDARD_WITH_CONTROL_SPECS);
    }

    /// ORC-02/ORC-04: the hybrid orchestrator has the four dispatch
    /// tools plus read-only scouting tools, `bash` and the memory tools;
    /// `write`, `edit` and `apply_patch` must stay absent (§5: the
    /// orchestrator registry never gains a file-mutation tool).
    #[test]
    fn orchestrator_registry_is_dispatch_plus_scouting_tools() {
        let r = ToolRegistry::orchestrator();
        assert_eq!(
            r.names(),
            vec![
                "agent",
                "bash",
                "find",
                "forget",
                "grep",
                "job_cancel",
                "job_list",
                "job_output",
                "job_start",
                "job_wait",
                "list_agents",
                "ls",
                "memory_search",
                "pause_agent",
                "read",
                "remember",
                "resume_agent",
                "send_message",
                "session_recall",
                "stop_agent",
            ]
        );
        for t in ["write", "edit", "apply_patch"] {
            assert!(r.get(t).is_none(), "orchestrator must not have `{t}`");
        }
        assert_eq!(r.all_specs().len(), 20);
    }

    /// No registry offers `review_agent` (the retired background task
    /// rater), and the orchestrator prompt has no review step.
    #[test]
    fn no_registry_offers_review_agent() {
        for (what, r) in [
            ("standard", ToolRegistry::standard()),
            ("standard_with_control", ToolRegistry::standard_with_control()),
            ("orchestrator", ToolRegistry::orchestrator()),
        ] {
            assert!(r.get("review_agent").is_none(), "{what}");
            let prompt = crate::agent::system_prompt::build_orchestrator(std::path::Path::new("/tmp"), &r.names());
            assert!(!prompt.contains("review_agent"), "{what}: no review step");
        }
    }

    /// `ask_user` needs a person to answer, so no generic registry has
    /// it: not the standard sets children and print mode use, not the
    /// closed orchestrator list, and a `--tools`/child allowlist cannot
    /// name it. Only the TUI adds it (`add_ask_user`).
    #[test]
    fn ask_user_is_in_no_generic_registry() {
        for (what, r) in [
            ("standard", ToolRegistry::standard()),
            ("standard_with_control", ToolRegistry::standard_with_control()),
            ("orchestrator", ToolRegistry::orchestrator()),
        ] {
            assert!(r.get("ask_user").is_none(), "{what} must not have ask_user");
        }
        assert!(ToolRegistry::standard_with_allowlist(&["ask_user".to_string()]).is_err());
        let (b, _, u) = split_tool_allowlist(&["ask_user".to_string()], &[]);
        assert!(b.is_empty());
        assert_eq!(u, vec!["ask_user"]);
        let (tool, _rx) = ask_user::channel();
        let mut r = ToolRegistry::orchestrator();
        r.add_ask_user(tool);
        assert!(r.get("ask_user").is_some());
    }

    #[tokio::test]
    async fn tool_execute_returns_content() {
        let tool = EchoTool;
        let ctx = ToolContext {
            cwd: PathBuf::from("/tmp"),
        };
        let out = tool.execute(json!({"text":"hi"}), &ctx).await.unwrap();
        assert_eq!(out.content, "hi");
        assert!(!out.is_error);
    }
}
