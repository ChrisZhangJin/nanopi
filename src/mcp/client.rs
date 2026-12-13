//! MCP client: the initialize handshake, `tools/list`, `tools/call`, and
//! connection state, over a [`Transport`].
//!
//! The transport knows how to move JSON-RPC and nothing about MCP, so it
//! will happily send `tools/list` to a server that was never initialised
//! — which the spec forbids and many servers answer by erroring or
//! hanging. This layer is where the protocol's *ordering* is enforced and
//! where "is this server usable" has one answer.
//!
//! **Failure is a state, not an error.** [`McpClient::connect`] is
//! infallible by signature. A server that is not installed, 404s out of
//! `npx`, hangs, or speaks a protocol we cannot is the ordinary case on
//! a user's machine, and none of them may stop nanopi starting or hide
//! the other servers. The reason is kept in [`ConnectionState::Failed`],
//! together with whatever the server wrote to stderr: an `npx` 404 only
//! ever appears there, and the process is gone by the time anyone asks.
//!
//! **State must not lie.** It is derived from the transport on every
//! read rather than cached from the last call, so a server that dies
//! between calls is reported `Failed` by the next [`McpClient::state`],
//! not `Ready` until somebody's tool call happens to trip over it. See
//! [`McpClient::state`].
//!
//! **No reconnect, on purpose.** Once the transport is closed it is
//! closed for good (`Transport::close_reason`), so a `Failed`
//! client is terminal. Recovering means building a new client from the
//! same `ServerConfig`; nothing here holds anything that would prevent
//! that, and a stdio client's `Drop` reaps its process group.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::mcp::config::ServerConfig;
use crate::mcp::protocol::{
    method, CallToolParams, CallToolResult, InitializeParams, InitializeResult, ListToolsParams,
    ListToolsResult, RpcError, Tool, PROTOCOL_VERSION,
};
use crate::mcp::transport::{Transport, TransportError};

/// Protocol revisions we accept in an `initialize` reply: the one we
/// ask for, plus the two before it.
///
/// The spec has the server answer with *its own* latest when it does not
/// support the version we asked for, and says the client SHOULD
/// disconnect if it cannot speak that. So the reply is a negotiation
/// outcome we must judge, not a formality. The test is "can this client
/// do its job correctly against that revision", not "is it identical":
///
/// - `2025-03-26` and `2024-11-05` are accepted because everything this
///   client sends (`initialize`, `tools/list`, `tools/call`) has the
///   same shape in all three, and `protocol.rs` parses leniently in
///   exactly the places the newer revision added fields (`title`,
///   `structuredContent`, `resource_link`, `outputSchema`) — an older
///   server simply omits them. Refusing them would lock out every
///   server whose newest revision predates ours, which is a large part
///   of the installed base, to protect against a difference that does
///   not exist for tools.
/// - Anything else is refused: an unknown *newer* revision may have
///   changed what a tool result means in ways we would silently
///   misread, and an unrecognised string is a server bug. We cannot
///   tell which, and "proceed and see" is how a tool call gets
///   misinterpreted without anyone noticing.
///
/// stdio carries no version header, so unlike Streamable HTTP nothing
/// else on the wire depends on the answer.
const SUPPORTED_VERSIONS: &[&str] = &[PROTOCOL_VERSION, "2025-03-26", "2024-11-05"];

/// Ceiling on `initialize`. Far above the ~2 s a *failing* request takes
/// to resolve (the transport waits for stderr to drain so the diagnosis
/// is not empty, see `StdioTransport::request_with_timeout`) — that wait
/// is a death being explained, not a hang, and a timeout shorter than it
/// would mask the real cause as "timed out". The headroom is for the
/// legitimate slow start: `npx -y` fetching a package on first use takes
/// tens of seconds, and a timeout that fires first would make the
/// server unusable until its cache is warm. This is also the worst-case
/// startup delay one dead server can cause.
pub const DEFAULT_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);

/// Ceiling on one `tools/list` page. Listing is a lookup, not work, so a
/// server that has not answered in this long is wedged.
pub const DEFAULT_LIST_TIMEOUT: Duration = Duration::from_secs(30);

/// Default ceiling on `tools/call`; see [`ClientOptions::call_timeout`]
/// for who owns it and why this number.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// Most pages `tools/list` will follow.
///
/// The cursor is opaque, so a server that mints a fresh one on every
/// page can never be caught by comparing cursors, and would otherwise
/// pin startup in a loop forever. 100 pages is thousands of tools —
/// far beyond what a model can usefully be shown — so reaching it means
/// the server is broken, not large.
const MAX_LIST_PAGES: usize = 100;

// ------------------------------------------------------------- options

/// Per-client tunables. A struct so M4 can grow a `timeout` field in
/// `mcp.json` and M6 can fill this from it without changing signatures.
#[derive(Debug, Clone)]
pub struct ClientOptions {
    /// Bound on the `initialize` request alone, so a hung server cannot
    /// stall startup. See [`DEFAULT_INITIALIZE_TIMEOUT`].
    pub initialize_timeout: Duration,
    /// Bound on each `tools/list` page.
    pub list_timeout: Duration,
    /// Default bound on `tools/call`.
    ///
    /// **Owned by the operator, not by the model.** Tools legitimately
    /// run long — a database query, a build, a browser step — so no
    /// single number is right for every tool on every server. It is
    /// therefore a per-server setting (this field, filled from
    /// config by M6) with a per-call override
    /// ([`McpClient::call_tool_with_timeout`]) for a caller that
    /// knows better, such as an adapter with a per-tool setting. It is
    /// deliberately *not* an argument the model can pass: the model
    /// controls tool arguments, which are untrusted input, and letting
    /// it pick its own timeout lets one call park a turn indefinitely.
    ///
    /// The default is 120 s, twice the transport's 60 s generic
    /// default. A timeout that fires on a slow-but-working tool looks to
    /// the model exactly like a broken one and prompts a retry that
    /// repeats the work, so the bias is toward waiting; it is not
    /// unbounded because a wedged server must still release the turn.
    /// A timeout does not cancel the call server-side — see the note on
    /// [`McpClient::call_tool_with_timeout`].
    pub call_timeout: Duration,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            initialize_timeout: DEFAULT_INITIALIZE_TIMEOUT,
            list_timeout: DEFAULT_LIST_TIMEOUT,
            call_timeout: DEFAULT_CALL_TIMEOUT,
        }
    }
}

// --------------------------------------------------------------- state

/// Where a connection is in its life.
///
/// There is no `Disconnected`: a closed transport is a failure with a
/// reason (even a deliberate shutdown, whose reason says so), and a
/// fourth state would be one more case for `/mcp` and the adapter to
/// get wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    /// The handshake is in flight. `connect` does not return until it
    /// resolves, so this is the state calls are refused in while it
    /// runs, not one a caller of `connect` receives.
    Connecting,
    Ready,
    /// Terminal. `reason` is a one-line headline, then (when the server
    /// printed anything) a newline and its stderr tail — so the first
    /// line is suitable for a status row and the whole string for a
    /// diagnostic. Stored as a `String` because `TransportError` is
    /// not `Clone`.
    Failed {
        reason: String,
    },
}

impl ConnectionState {
    /// The one line worth putting in front of a model or in a table.
    fn headline(&self) -> String {
        match self {
            ConnectionState::Connecting => "still connecting".to_string(),
            ConnectionState::Ready => "ready".to_string(),
            ConnectionState::Failed { reason } => {
                format!("failed: {}", reason.lines().next().unwrap_or(""))
            }
        }
    }
}

// -------------------------------------------------------------- errors

/// Why a client call failed.
///
/// [`ClientError::Rpc`] stays separate from [`ClientError::Transport`]
/// for the reason `TransportError::Rpc` does: the server is working and
/// refusing the request, versus the connection being unusable. And
/// *neither* is a tool that ran and failed — that is `Ok` with
/// [`CallToolResult::is_error`] set, which the model is meant to read
/// and react to.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// Refused locally; nothing was sent. The headline only — the full
    /// stderr is in [`McpClient::state`], and does not belong in a
    /// message that ends up in front of a model.
    #[error("MCP server \"{server}\" is not ready ({state})")]
    NotReady { server: String, state: String },
    /// The server answered with a JSON-RPC error.
    #[error("{0}")]
    Rpc(RpcError),
    /// The request did not complete: timeout, dead pipe, I/O.
    #[error("{0}")]
    Transport(TransportError),
    /// The server answered, but not with something this protocol allows.
    #[error("{0}")]
    Protocol(String),
}

// -------------------------------------------------------------- client

/// One MCP server, handshaken and ready to list and call tools — or
/// carrying the reason it is not.
///
/// All methods take `&self`, so M5's `McpTool`s can share one client in
/// an `Arc` and call concurrently over the transport's single pipe.
#[derive(Debug)]
pub struct McpClient {
    name: String,
    /// `None` only when no connection could be made at all (the process
    /// would not spawn, or the transport is unavailable). Kept
    /// after a handshake failure too (already shut down) so `pid()` and
    /// `diagnostics()` still answer for a `Failed` server.
    transport: Option<Transport>,
    state: Mutex<ConnectionState>,
    /// Immutable after `connect`: the server's identity and capabilities
    /// do not change mid-session. `None` iff the handshake never
    /// completed.
    handshake: Option<InitializeResult>,
    /// Single-flight bookkeeping for [`McpClient::request`]'s recovery
    /// from an expired HTTP session. Never touched over stdio.
    recovery: SessionRecovery,
    options: ClientOptions,
}

/// How many times the session has been re-established, and how the last
/// attempt went.
///
/// A request notes `epoch` *before* it is sent. If it is refused because
/// the session is gone, whoever then holds `last` knows from the epoch
/// whether the session was already replaced since this request went out
/// (then only a retry is due) or not (then this request does the
/// re-`initialize`). That is what turns N concurrent `404`s into one
/// handshake: the first takes the lock and does it, the other N-1 queue on
/// the lock and find the epoch moved.
#[derive(Debug, Default)]
struct SessionRecovery {
    epoch: AtomicU64,
    /// The outcome of the attempt that produced the current `epoch`
    /// (`None` before the first). A failure is shared, not retried by each
    /// waiter: N requests queued behind a handshake that just timed out
    /// would otherwise take N timeouts to fail.
    last: tokio::sync::Mutex<Option<Result<(), String>>>,
}

impl McpClient {
    /// Spawn the server (stdio) or open the session (HTTP) and run the
    /// handshake, with default options.
    ///
    /// Always returns a client; check [`state`](Self::state). It is not
    /// a `Result` because a server that will not start must not abort
    /// startup — see the module docs. Dropping the returned future
    /// mid-handshake (an outer startup deadline) still reaps the child,
    /// via the transport's `ChildGuard`.
    pub async fn connect(config: &ServerConfig) -> Self {
        Self::connect_with(config, ClientOptions::default()).await
    }

    pub async fn connect_with(config: &ServerConfig, options: ClientOptions) -> Self {
        let transport = match Transport::connect(config).await {
            Ok(t) => t,
            Err(e) => {
                return Self {
                    name: config.name.clone(),
                    transport: None,
                    state: Mutex::new(ConnectionState::Failed {
                        reason: e.to_string(),
                    }),
                    handshake: None,
                    recovery: SessionRecovery::default(),
                    options,
                };
            }
        };

        match handshake(&transport, options.initialize_timeout).await {
            Ok(result) => Self {
                name: config.name.clone(),
                transport: Some(transport),
                state: Mutex::new(ConnectionState::Ready),
                handshake: Some(result),
                recovery: SessionRecovery::default(),
                options,
            },
            Err(headline) => {
                // Read before `shutdown`: the reason is captured while
                // the transport still has its buffers, and `shutdown`
                // is what stops a hung or version-refused server from
                // living on as a stray process behind a `Failed` row.
                let reason = with_diagnostics(headline, &transport);
                transport.shutdown().await;
                Self {
                    name: config.name.clone(),
                    transport: Some(transport),
                    state: Mutex::new(ConnectionState::Failed { reason }),
                    handshake: None,
                    recovery: SessionRecovery::default(),
                    options,
                }
            }
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The current state, observed rather than remembered.
    ///
    /// **A transport that died mid-session flips this to `Failed`**,
    /// whether or not anything was in flight. The alternative — leave
    /// the state alone and let the next call error — makes `/mcp` show
    /// `Ready` for a server that has been dead for an hour, and makes
    /// the adapter's "is it worth trying" check a lie. The cost is that
    /// this takes a lock and reads the transport on every call; both
    /// are trivial next to a process round-trip. A timeout is *not*
    /// death — a slow tool leaves the client `Ready`.
    pub fn state(&self) -> ConnectionState {
        let mut state = self.state.lock().unwrap();
        if matches!(*state, ConnectionState::Ready) {
            if let Some(transport) = &self.transport {
                if let Some(reason) = transport.close_reason() {
                    *state = ConnectionState::Failed {
                        reason: with_diagnostics(reason, transport),
                    };
                }
            }
        }
        state.clone()
    }

    /// The server's `initialize` reply — identity, capabilities,
    /// `instructions`. `None` unless the handshake succeeded.
    #[cfg(test)]
    pub fn initialize_result(&self) -> Option<&InitializeResult> {
        self.handshake.as_ref()
    }

    /// The revision the server answered with and we accepted.
    pub fn protocol_version(&self) -> Option<&str> {
        self.handshake.as_ref().map(|h| h.protocol_version.as_str())
    }

    pub fn pid(&self) -> Option<u32> {
        self.transport.as_ref().and_then(Transport::pid)
    }

    /// Everything the server printed outside the protocol, for `/mcp`.
    pub fn diagnostics(&self) -> String {
        self.transport
            .as_ref()
            .map(Transport::diagnostics)
            .unwrap_or_default()
    }

    /// Every tool the server offers, following `nextCursor` to the end.
    ///
    /// **A server that does not advertise the `tools` capability yields
    /// an empty list, without sending anything.** Not an error: a server
    /// offering only prompts or resources is healthy and conformant, and
    /// `/mcp` would otherwise show it as broken. And not a probe: the
    /// spec makes the capability the gate for the method, a server is
    /// entitled to treat an undeclared method as a protocol violation
    /// (some close the connection on one), so asking can take down a
    /// working session while not asking can at worst miss the tools of
    /// a server that forgot to declare them. `call_tool` is *not* gated
    /// the same way — a caller that has a name got it from somewhere,
    /// and the server is the authority on its own methods; if it refuses
    /// the call, that arrives as an [`ClientError::Rpc`].
    ///
    /// Any failure discards the partial list. A silently truncated tool
    /// set is worse than none: the model would not know it was missing
    /// anything. A pagination fault (a repeated cursor, or more than
    /// [`MAX_LIST_PAGES`] pages) is [`ClientError::Protocol`] and does
    /// not mark the server `Failed` — the connection is fine, only this
    /// listing is not trustworthy.
    pub async fn list_tools(&self) -> Result<Vec<Tool>, ClientError> {
        self.ready_transport()?;
        let advertised = self
            .handshake
            .as_ref()
            .is_some_and(|h| h.capabilities.tools.is_some());
        if !advertised {
            return Ok(Vec::new());
        }

        let mut tools = Vec::new();
        let mut seen = HashSet::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            // `{}` rather than omitted params on the first page: legal
            // either way, but some servers dereference `params`.
            let params = serde_json::to_value(ListToolsParams {
                cursor: cursor.clone(),
            })
            .map_err(|e| ClientError::Transport(TransportError::Encode(e)))?;
            let page: ListToolsResult = self
                .request(method::TOOLS_LIST, params, self.options.list_timeout)
                .await?;
            tools.extend(page.tools);

            let Some(next) = page.next_cursor else {
                return Ok(tools);
            };
            // The cheap, immediate catch for the common bug (a server
            // that ignores the cursor and returns page one forever);
            // `MAX_LIST_PAGES` is the backstop for cursors that differ.
            if !seen.insert(next.clone()) {
                return Err(ClientError::Protocol(format!(
                    "server \"{}\" returned `nextCursor` {next:?} twice in `tools/list`; \
                     refusing to page forever",
                    self.name
                )));
            }
            cursor = Some(next);
        }
        Err(ClientError::Protocol(format!(
            "server \"{}\" still had more `tools/list` pages after {MAX_LIST_PAGES}; \
             refusing to page forever",
            self.name
        )))
    }

    /// Call a tool under the client's default timeout.
    ///
    /// `Err` means the *call* could not be completed or was refused at
    /// the protocol level (unknown tool, bad arguments → `-32602`).
    /// `Ok` with `is_error: true` means the tool ran and reported its
    /// own failure — kept apart because the second is content the model
    /// should read and recover from, the first is nanopi's problem.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResult, ClientError> {
        self.call_tool_with_timeout(name, arguments, self.options.call_timeout)
            .await
    }

    /// [`call_tool`](Self::call_tool) with an explicit bound.
    ///
    /// On timeout the server is *not* told to stop: the spec's
    /// `notifications/cancelled` needs the request id, which the
    /// transport does not expose for a request that failed. So a
    /// timed-out tool may keep running, and its eventual reply is
    /// recorded by the transport as a reply to an unknown id.
    pub async fn call_tool_with_timeout(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        timeout: Duration,
    ) -> Result<CallToolResult, ClientError> {
        let params = serde_json::to_value(CallToolParams::new(name, arguments))
            .map_err(|e| ClientError::Transport(TransportError::Encode(e)))?;
        self.request(method::TOOLS_CALL, params, timeout).await
    }

    /// Stop the server and reap it, including anything it backgrounded.
    /// Idempotent. Afterwards [`state`](Self::state) is `Failed` with
    /// the transport's "was shut down" reason, which is accurate.
    pub async fn shutdown(&self) {
        if let Some(transport) = &self.transport {
            transport.shutdown().await;
        }
    }

    /// The enforcement point for "no `tools/*` before `initialize`
    /// completes". The transport has no notion of a handshake, so
    /// without this a caller could send a request a server has not yet
    /// agreed to serve.
    fn ready_transport(&self) -> Result<&Transport, ClientError> {
        let state = self.state();
        match (&state, &self.transport) {
            (ConnectionState::Ready, Some(transport)) => Ok(transport),
            _ => Err(ClientError::NotReady {
                server: self.name.clone(),
                state: state.headline(),
            }),
        }
    }

    /// Shut down from a context that cannot `await`; see
    /// [`McpManager::kill_now`](crate::mcp::manager::McpManager::kill_now).
    /// The receiver yields when the best-effort HTTP `DELETE` is over.
    pub fn abandon(&self) -> Option<std::sync::mpsc::Receiver<()>> {
        self.transport.as_ref().and_then(Transport::abandon)
    }

    /// Send one request, recovering once from an expired HTTP session.
    ///
    /// **A `404` on a request that carried a session id means the server
    /// dropped the session and did not run the request** (the transport
    /// only reports [`TransportError::SessionExpired`] for exactly that).
    /// The spec's remedy is a fresh `initialize`, after which the original
    /// request is sent again — once. This is safe for that one status and
    /// for no other: a timeout, a `5xx` or a cut stream may follow a
    /// `tools/call` that *did* run, and repeating it would run it twice. A
    /// second `SessionExpired` is returned, not looped on: a server that
    /// refuses the session it just issued is broken, not forgetful.
    ///
    /// **The tool table is deliberately not rebuilt.** The `McpTool`s the
    /// model was shown were fixed at startup and a re-`initialize` does
    /// not change them; if the restarted server now offers different
    /// tools, a call to a vanished one comes back as its own JSON-RPC
    /// error and a new one stays invisible until the next nanopi session.
    /// Likewise the stored `handshake` (the `initialize` reply) keeps the
    /// first handshake's capabilities. Reconciling would mean tools
    /// appearing and disappearing under a running turn.
    async fn request<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<T, ClientError> {
        let transport = self.ready_transport()?;
        // Before sending: see `SessionRecovery`.
        let epoch = self.recovery.epoch.load(Ordering::Acquire);
        // Only HTTP has a session to lose; do not copy arguments that may
        // be megabytes for a transport that can never use the copy.
        let spare = matches!(transport, Transport::Http(_)).then(|| params.clone());
        let sent = transport
            .request_with_timeout(method, Some(params), timeout)
            .await;
        let raw = match (sent, spare) {
            (Err(TransportError::SessionExpired), Some(params)) => {
                self.recover_session(transport, epoch).await?;
                transport
                    .request_with_timeout(method, Some(params), timeout)
                    .await
                    .map_err(|e| self.classify(e))?
            }
            (other, _) => other.map_err(|e| self.classify(e))?,
        };
        // Strict here, unlike the lenient content blocks inside: a
        // result that is not even the right envelope cannot be mapped
        // to anything, and pretending otherwise would hand the model an
        // empty success.
        serde_json::from_value(raw)
            .map_err(|e| ClientError::Protocol(format!("malformed `{method}` result: {e}")))
    }

    /// Make sure the session is newer than `seen_epoch`, re-running the
    /// handshake only if nobody else has. `Ok` means "send again".
    ///
    /// The stale session id is left in place until `initialize` replaces
    /// it (which sends no id of its own), rather than cleared first:
    /// requests that start during the handshake then fail with a `404` we
    /// know how to recover from, instead of an id-less request the server
    /// refuses with a `400` we do not.
    async fn recover_session(
        &self,
        transport: &Transport,
        seen_epoch: u64,
    ) -> Result<(), ClientError> {
        let mut last = self.recovery.last.lock().await;
        if self.recovery.epoch.load(Ordering::Acquire) == seen_epoch {
            let outcome = handshake(transport, self.options.initialize_timeout).await;
            *last = Some(outcome.as_ref().map(|_| ()).map_err(String::clone));
            self.recovery.epoch.fetch_add(1, Ordering::Release);
            if let Err(headline) = outcome {
                return Err(self.reinitialize_failed(transport, headline));
            }
        }
        match last.as_ref() {
            Some(Err(headline)) => Err(self.reinitialize_failed(transport, headline.clone())),
            _ => Ok(()),
        }
    }

    fn reinitialize_failed(&self, transport: &Transport, headline: String) -> ClientError {
        // Shut down underneath us: that is the real answer, not "failed to
        // re-initialize".
        if let Some(reason) = transport.close_reason() {
            return self.classify(TransportError::Closed(reason));
        }
        // `Disconnected`, not `Closed`: the transport is intact, and the
        // next call may find the server back and recover.
        ClientError::Transport(TransportError::Disconnected(format!(
            "the server dropped the session and re-initializing failed: {headline}"
        )))
    }

    fn classify(&self, error: TransportError) -> ClientError {
        match error {
            TransportError::Rpc(e) => ClientError::Rpc(e),
            TransportError::Closed(reason) => {
                // `state()` normally learns of a death from the
                // transport's own close flag, but a failed *write* can
                // report `Closed` while that flag is still unset (the
                // reader had not yet observed the exit). Returning the
                // error without recording it would leave state `Ready`
                // beside a call that just said the server is gone.
                let mut state = self.state.lock().unwrap();
                if matches!(*state, ConnectionState::Ready) {
                    *state = ConnectionState::Failed {
                        reason: match &self.transport {
                            Some(t) => with_diagnostics(reason.clone(), t),
                            None => reason.clone(),
                        },
                    };
                }
                ClientError::Transport(TransportError::Closed(reason))
            }
            other => ClientError::Transport(other),
        }
    }
}

// ----------------------------------------------------------- handshake

/// `initialize`, judge the answer, then `notifications/initialized`.
/// `Err` is the failure headline; the caller attaches diagnostics.
async fn handshake(transport: &Transport, timeout: Duration) -> Result<InitializeResult, String> {
    let params = serde_json::to_value(InitializeParams::new("nanopi", env!("CARGO_PKG_VERSION")))
        .map_err(|e| format!("encoding `initialize`: {e}"))?;
    let raw = transport
        .request_with_timeout(method::INITIALIZE, Some(params), timeout)
        .await
        .map_err(|e| format!("`initialize` failed: {e}"))?;
    let result: InitializeResult = serde_json::from_value(raw)
        .map_err(|e| format!("server sent a malformed `initialize` result: {e}"))?;

    // Checked before `initialized` is sent: that notification tells the
    // server we are proceeding, and we are not.
    if !SUPPORTED_VERSIONS.contains(&result.protocol_version.as_str()) {
        return Err(format!(
            "server speaks MCP protocol version {:?}; nanopi supports {}",
            result.protocol_version,
            SUPPORTED_VERSIONS.join(", ")
        ));
    }

    // Before `initialized`: that notification is already a request the
    // server may check the version header on.
    transport.set_protocol_version(&result.protocol_version);
    transport
        .notify(method::INITIALIZED, None)
        .await
        .map_err(|e| format!("sending `notifications/initialized` failed: {e}"))?;
    Ok(result)
}

/// Append the server's stderr tail to a one-line headline.
///
/// This is the whole reason a failed `npx` server is debuggable: the
/// transport's own error says "exited with code 1", and the 404 that
/// caused it exists only in what the process printed.
fn with_diagnostics(headline: String, transport: &Transport) -> String {
    let diagnostics = transport.diagnostics();
    let diagnostics = diagnostics.trim_end();
    if diagnostics.is_empty() {
        headline
    } else {
        format!("{headline}\n{diagnostics}")
    }
}

#[cfg(test)]
mod tests;
