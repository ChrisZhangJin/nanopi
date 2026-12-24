//! Built-in tools (read/write/edit/bash) and registry.
//!
//! See `docs/v0.5-research.md` §2.3 for the tool interface contract.
//!
//! Each tool:
//!   - declares a `spec()` (name, description, JSON Schema parameters)
//!   - `execute(args, ctx)` returns `ToolOutput { content, is_error, metadata }`
//!
//! `ToolRegistry` owns the set of available tools and dispatches by name.

pub mod agent;
pub mod agent_ctl;
pub mod apply_patch;
pub(crate) mod args;
pub mod ask_user;
pub mod bash;
pub mod edit;
pub(crate) mod fast_rounds;
pub mod file_state;
pub mod find;
pub mod grep;
pub mod job;
pub mod ls;
pub mod read;
pub mod session_recall;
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

    let real_cwd =
        std::fs::canonicalize(cwd).map_err(|e| format!("cannot resolve working directory: {e}"))?;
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
    Plugin {
        name: String,
        path: String,
    },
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
    Mcp {
        server: String,
        endpoint: String,
    },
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
pub(crate) fn build_regex(
    pattern: &str,
    case_insensitive: bool,
) -> Result<regex::bytes::Regex, regex::Error> {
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
        let Some(tool) = brief.and_then(step_done::StepDoneTool::for_brief) else {
            return false;
        };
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
            .filter(
                |(_, t)| matches!(t.source(), ToolSource::Plugin { name, .. } if name == plugin),
            )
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
    /// `pause_agent`, `resume_agent` and `agent_transfer`. Finished agents are not rated:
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
        r.register(Arc::new(agent_ctl::TransferAgentTool::new()));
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
    /// `stop_agent`, `send_message`, `pause_agent`, `resume_agent`, `agent_transfer`) plus `read`, `grep`,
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
        r.register(Arc::new(agent_ctl::TransferAgentTool::new()));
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
    /// (`mode::tui::commands::dispatch::apply_orchestrator_mode`); no generic constructor
    /// here ever registers `ask_user`, so children, workers and print
    /// mode cannot get it.
    pub(crate) fn add_ask_user(&mut self, tool: ask_user::AskUserTool) {
        self.register(Arc::new(tool));
    }

    /// The interactive TUI agent's job tools: no `job_wait` (it would hold
    /// the user's turn; the completion notice starts a new one), and a
    /// `job_start` that says so. Only the TUI calls it; workers and print
    /// mode end with their turn and must keep `job_wait`.
    pub(crate) fn make_jobs_interactive(&mut self) {
        self.tools.remove("job_wait");
        if self.tools.contains_key("job_start") {
            self.register(Arc::new(job::JobStartTool::interactive(
                job::JobManager::shared(),
            )));
        }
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
mod tests;
