//! MCP server configuration: `<nanopi_home>/mcp.json`.
//!
//! The file shape is the de-facto ecosystem one — a single `mcpServers`
//! object keyed by server name — so a block already working in Claude
//! Code or another client pastes in unchanged. Inventing a nicer schema
//! would buy nothing and cost every user a translation step.
//!
//! **Global only.** Deliberately not `<cwd>/.nanopi/mcp.json`:
//! `trust::check_trust_status()` returns `NoProjectResources` only while
//! `<cwd>/.nanopi` does not exist, so creating a project-scoped file
//! flips every repo that adopts it to `NeedsPrompt` — which resolves as
//! *untrusted* and silently disables that repo's skills, `SYSTEM.md`
//! overrides and project agents. A project-local server list is not
//! worth turning the rest of the project's configuration off.
//!
//! **Never written by nanopi.** This is the one place the skeleton
//! borrowed from `crate::model_catalogue` is deliberately not followed.
//! That module materialises the compiled model table because there *is*
//! a sensible default to write; there is no default set of MCP servers,
//! so there is nothing to materialise, nothing to refresh on a version
//! bump, and no backup to keep. Load-only means the malformed-file path
//! cannot destroy anything either.
//!
//! Nothing here aborts startup. Only `config.toml` and `settings.toml`
//! are fatal when malformed; a bad `mcp.json` degrades to "no servers"
//! and says so, naming the line.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer};

use crate::mcp::credentials::{self, redact_url, Lookup};

/// One validated server, ready for a transport to connect.
///
/// `name` is carried in the struct rather than left as a map key so the
/// loaded set is an ordered `Vec`: diagnostics, `/mcp` and connection
/// order then follow the order the user wrote in the file instead of a
/// hash or alphabetical order they never chose.
///
/// `Debug` is written by hand: a derived one prints every `env` and
/// `headers` value, and a `{:?}` of a config in a log line or a panic
/// message is exactly how a bearer token ends up in a bug report.
#[derive(Clone, PartialEq, Eq)]
pub struct ServerConfig {
    pub name: String,
    pub spec: ServerSpec,
}

/// How to reach a server. An enum rather than optional fields on
/// [`ServerConfig`]: `command` empty-means-HTTP would let a config that
/// is neither (or both) compile, and every consumer would have to
/// re-derive which one it holds.
#[derive(Clone, PartialEq, Eq)]
pub enum ServerSpec {
    Stdio {
        command: String,
        args: Vec<String>,
        /// Extra environment for the child process. Values are used
        /// **verbatim**: `${VAR}` is not interpolated — see `validate`
        /// for why that decision is deferred to the code that builds the
        /// child process rather than made here.
        env: BTreeMap<String, String>,
    },
    Http {
        /// As written, so it may hold `${VAR}` references; expanded only
        /// when connecting (see [`credentials::resolve_http`]).
        url: String,
        /// Sent on every request. Values are **templates** — `Bearer
        /// ${GATEWAY_TOKEN}` — and what they expand to is a secret
        /// (`Authorization` lives here): the expansion is never stored,
        /// printed or part of an endpoint string, and neither is a
        /// literal value, which is why `Debug` shows names only.
        headers: BTreeMap<String, String>,
    },
}

impl ServerConfig {
    pub fn stdio(
        name: impl Into<String>,
        command: impl Into<String>,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    ) -> Self {
        Self {
            name: name.into(),
            spec: ServerSpec::Stdio {
                command: command.into(),
                args,
                env,
            },
        }
    }

    pub fn http(
        name: impl Into<String>,
        url: impl Into<String>,
        headers: BTreeMap<String, String>,
    ) -> Self {
        Self {
            name: name.into(),
            spec: ServerSpec::Http {
                url: url.into(),
                headers,
            },
        }
    }
}

/// Keys shown, values hidden: which variables or headers are set is
/// what anyone debugging a config needs, and the values are the secret.
struct Redacted<'a>(&'a BTreeMap<String, String>);

impl std::fmt::Debug for Redacted<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map()
            .entries(self.0.keys().map(|k| (k, "<redacted>")))
            .finish()
    }
}

impl std::fmt::Debug for ServerSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // `args` stay verbatim, as they were under the derive:
            // unlike `env` they are not a conventional place for
            // secrets, and the heuristic masking `endpoint_of` applies
            // would make a debug dump misleading about what is run.
            ServerSpec::Stdio { command, args, env } => f
                .debug_struct("Stdio")
                .field("command", command)
                .field("args", args)
                .field("env", &Redacted(env))
                .finish(),
            ServerSpec::Http { url, headers } => f
                .debug_struct("Http")
                .field("url", &redact_url(url))
                .field("headers", &Redacted(headers))
                .finish(),
        }
    }
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerConfig")
            .field("name", &self.name)
            .field("spec", &self.spec)
            .finish()
    }
}

/// A problem that did not stop startup. Mirrors
/// `model_catalogue::CatalogueDiagnostic` and `resources::SkillDiagnostic`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDiagnostic {
    pub message: String,
    pub path: PathBuf,
    /// The server whose entry this rejection is about, or `None` for a
    /// problem with the file as a whole (or a warning that did not drop
    /// anything). `/mcp` shows the first kind as a skipped row and the
    /// second as a note.
    pub rejected: Option<String>,
}

/// Outcome of [`load`]. A struct rather than a `Result` because a
/// partially usable config is the normal case: one bad entry must not
/// cost the user the other five servers, and no failure here is fatal.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LoadResult {
    pub servers: Vec<ServerConfig>,
    pub diagnostics: Vec<ConfigDiagnostic>,
    /// Entries that were rejected, in file order, with the same text the
    /// matching diagnostic carries. Kept as data (not just a printed
    /// line) so `/mcp` can show a configured-but-skipped server with its
    /// reason after the startup output has scrolled away.
    pub skipped: Vec<SkippedServer>,
}

/// A server that is in `mcp.json` but was not loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedServer {
    pub name: String,
    /// Why, as one diagnostic. Never contains a header or `env` value
    /// (`diagnostics_never_contain_header_values`).
    pub reason: String,
}

impl LoadResult {
    /// Diagnostics about the file as a whole (unreadable, malformed) or
    /// that are warnings rather than rejections (a repeated name), each
    /// formatted with its path like [`print_diagnostics`]. The per-entry
    /// rejections are in [`skipped`](Self::skipped) instead.
    pub fn file_notes(&self) -> Vec<String> {
        self.diagnostics
            .iter()
            .filter(|d| d.rejected.is_none())
            .map(|d| format!("{} ({})", d.message, d.path.display()))
            .collect()
    }
}

// ── on-disk shape ───────────────────────────────────────────────────

/// The on-disk shape of `mcp.json`. Unknown top-level keys are ignored
/// (serde's default) so a file shared with another client that carries
/// its own extras still loads.
#[derive(Default, Deserialize)]
struct ConfigFile {
    #[serde(default, rename = "mcpServers")]
    mcp_servers: RawServers,
}

/// `mcpServers` as written, in file order and **without** de-duplicating.
///
/// A `BTreeMap`/`HashMap` would silently drop all but the last entry for
/// a repeated name — the JSON spec permits duplicate keys and every serde
/// map impl resolves them last-wins — and a user who pasted the same
/// server twice would get no hint that half their edit was ignored. The
/// visitor keeps every pair so [`load`] can diagnose it.
#[derive(Default)]
struct RawServers(Vec<(String, RawServer)>);

impl<'de> Deserialize<'de> for RawServers {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = RawServers;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object mapping server names to server definitions")
            }
            fn visit_map<M: MapAccess<'de>>(self, mut m: M) -> Result<RawServers, M::Error> {
                let mut out = Vec::new();
                while let Some((k, v)) = m.next_entry::<String, RawServer>()? {
                    out.push((k, v));
                }
                Ok(RawServers(out))
            }
        }
        d.deserialize_map(V)
    }
}

/// One entry as written. Every field is optional here so that a bad
/// entry produces a diagnostic naming the server rather than a parse
/// error that takes the whole file down with it.
///
/// `url`, `type` and `headers` select and configure a remote server; see
/// [`validate`]. Other unknown keys are ignored.
// No `Debug`: it would print `env` and `headers` values, and nothing
// needs to format an unvalidated entry.
#[derive(Default, Deserialize)]
struct RawServer {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default, rename = "type")]
    transport_type: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

// ── loading ─────────────────────────────────────────────────────────

/// Load `path`.
///
/// - absent → empty result, **no diagnostic**: having no MCP servers is
///   the common case, not a problem to report
/// - unparseable → **never rewritten or removed**, diagnose with the
///   line number, continue with no servers
/// - a bad entry → diagnose that entry, keep the rest
pub fn load(path: &Path) -> LoadResult {
    load_with(path, &credentials::env_lookup)
}

/// [`load`] with the environment as a parameter: `${VAR}` in a remote
/// server's `url` and `headers` is checked against `lookup`.
pub fn load_with(path: &Path, lookup: Lookup) -> LoadResult {
    let mut out = LoadResult::default();

    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return out,
        Err(e) => {
            out.diagnostics.push(ConfigDiagnostic {
                message: format!("could not read ({e}); no MCP servers configured"),
                path: path.to_path_buf(),
                rejected: None,
            });
            return out;
        }
    };

    let parsed: ConfigFile = match serde_json::from_str(&text) {
        Ok(f) => f,
        Err(e) => {
            // Nothing in this module writes, so the file is safe by
            // construction — the line number is what the user needs.
            out.diagnostics.push(ConfigDiagnostic {
                message: format!(
                    "invalid JSON at line {} ({e}); leaving it untouched and starting with no \
                     MCP servers",
                    e.line()
                ),
                path: path.to_path_buf(),
                rejected: None,
            });
            return out;
        }
    };

    record_references(&parsed);

    let mut seen: Vec<String> = Vec::new();
    for (name, raw) in parsed.mcp_servers.0 {
        // Last-wins matches what every JSON parser does with a repeated
        // key, so the only thing missing is the user being told.
        if seen.iter().any(|s| s == &name) {
            out.diagnostics.push(ConfigDiagnostic {
                message: format!("server \"{name}\" is defined more than once; using the last one"),
                path: path.to_path_buf(),
                rejected: None,
            });
            out.servers.retain(|s| s.name != name);
            out.skipped.retain(|s| s.name != name);
        } else {
            seen.push(name.clone());
        }

        match validate(&name, raw, lookup) {
            Ok(cfg) => out.servers.push(cfg),
            Err(message) => {
                out.skipped.push(SkippedServer {
                    name: name.clone(),
                    reason: message.clone(),
                });
                out.diagnostics.push(ConfigDiagnostic {
                    message,
                    path: path.to_path_buf(),
                    rejected: Some(name),
                });
            }
        }
    }

    out
}

/// Tell `credentials` which environment variables this file references
/// (`${NAME}` in a `url` or a `headers` value), so child agents are not
/// handed them. Done on the raw entries, before validation, so a server
/// that is about to be skipped still counts, and every entry of a
/// repeated name does too.
fn record_references(parsed: &ConfigFile) {
    credentials::record_referenced_env(parsed.mcp_servers.0.iter().flat_map(|(_, raw)| {
        raw.url
            .iter()
            .chain(raw.headers.values())
            .flat_map(|t| credentials::referenced_names(t))
    }));
}

/// [`record_references`] for a session that will not load the file (a
/// `--tools` allowlist excludes MCP). Its children still must not
/// inherit what the file names. Silent: an unreadable or unparseable file
/// is [`load`]'s to diagnose, and there is nothing to record from it.
pub fn note_global_references() {
    let Some(path) = crate::paths::global_mcp_path() else {
        return;
    };
    if let Some(parsed) = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<ConfigFile>(&t).ok())
    {
        record_references(&parsed);
    }
}

/// Turn one raw entry into a [`ServerConfig`], or into the diagnostic
/// text explaining why it was dropped.
///
/// **A `url` is never read as a command line.** Treating a malformed
/// remote entry as stdio would execute a URL string, so every
/// combination that is not clearly one transport is a diagnostic, never
/// a guess. `type` is optional when `url` is present and means `http`:
/// that is the common case and a pasted block often omits it.
///
/// **`command` together with `url` is rejected, even with a `type`.**
/// Both alternatives lose something: preferring the `command` runs a
/// local process the user may have meant as a remote endpoint, and
/// preferring the `url` sends their `headers` to a host while ignoring a
/// command they wrote on purpose. `type` could break the tie, but then
/// the other field is silently dead config, which is how a stale line
/// survives an edit unnoticed. One line to delete is a better price.
fn validate(name: &str, raw: RawServer, lookup: Lookup) -> Result<ServerConfig, String> {
    let command = raw.command.as_deref().map(str::trim).unwrap_or("");
    let url = raw.url.as_deref().map(str::trim).filter(|u| !u.is_empty());
    let kind = raw
        .transport_type
        .as_deref()
        .map(|t| t.trim().to_ascii_lowercase());
    let kind = kind.as_deref();

    if !command.is_empty() && url.is_some() {
        return Err(format!(
            "server \"{name}\" has both \"command\" and \"url\"; it is either a stdio server \
             or a remote one, so remove one of them"
        ));
    }

    // Named by transport rather than "remote": the user needs to know
    // which of the things they might have meant is the unsupported one.
    match kind {
        Some("sse") => {
            return Err(format!(
                "server \"{name}\": SSE (legacy HTTP+SSE) is not supported yet; use \
                 \"type\": \"http\" if the server offers Streamable HTTP"
            ));
        }
        Some("ws" | "websocket") => {
            return Err(format!("server \"{name}\": WebSocket is not supported"));
        }
        None | Some("stdio" | "http") => {}
        Some(other) => {
            return Err(format!(
                "server \"{name}\" has unknown \"type\" {other:?}; expected \"stdio\" or \"http\""
            ));
        }
    }

    if let Some(url) = url {
        if kind == Some("stdio") {
            return Err(format!(
                "server \"{name}\" has \"type\": \"stdio\" but a \"url\""
            ));
        }
        // Resolved here, and the result thrown away, so that a typo, an
        // unset `${VAR}`, an unusable header or cleartext credentials
        // are a config diagnostic naming the server — that one server
        // is skipped and the others load — rather than a failure at
        // connect time. The *template* is what is kept: the transport
        // resolves again when it connects, and nothing expanded lives
        // in the config where a `Debug` or an echo could print it.
        credentials::resolve_http(name, url, &raw.headers, lookup)?;
        return Ok(ServerConfig::http(name, url, raw.headers));
    }

    if kind == Some("http") {
        return Err(format!(
            "server \"{name}\" has \"type\": \"http\" but no \"url\"; skipped"
        ));
    }
    if command.is_empty() {
        return Err(format!("server \"{name}\" has no \"command\"; skipped"));
    }

    Ok(ServerConfig::stdio(
        name, command, raw.args,
        // Not expanded. `${VAR}` is left verbatim for now: expansion
        // needs a decided syntax (`${VAR}` vs `$VAR`), an escape for a
        // literal `$` — Postgres and GitHub tokens contain one — and a
        // rule for an unset variable (empty, error, or leave as-is),
        // and every wrong answer there either leaks or silently blanks
        // a credential. It also belongs next to the code that actually
        // builds the child's environment and decides whether the parent
        // env is inherited at all, which is M2's spawn path, not here.
        raw.env,
    ))
}

/// Print load diagnostics, mirroring `model_catalogue::print_diagnostics`.
pub fn print_diagnostics(diags: &[ConfigDiagnostic]) {
    for d in diags {
        crate::note!("nanopi: mcp.json: {} ({})", d.message, d.path.display());
    }
}

/// Load the global `mcp.json`. The one call startup makes.
///
/// A `None` path (no resolvable home) is not an error — it just means no
/// servers, exactly like an absent file.
pub fn load_global() -> LoadResult {
    match crate::paths::global_mcp_path() {
        Some(p) => load(&p),
        None => LoadResult::default(),
    }
}

#[cfg(test)]
mod tests;
