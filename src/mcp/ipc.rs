//! Parent↔child channel: lets a child agent ask the main process to make
//! an MCP call on its behalf. Design: `docs/mcp-ipc.md`.
//!
//! A child is a separate `nanopi -p` process that must not connect to MCP
//! servers itself (`docs/mcp.md`, option B), so the main process holds
//! every connection and a child reaches them over a Unix socket. The wire
//! is newline-delimited JSON-RPC and reuses [`protocol`] unchanged — the
//! parent is a small MCP proxy, which is why there is no second codec.
//!
//! **What actually protects this channel.** The agent id a child sends in
//! its handshake is *not a secret*: ids are short and sequential, every
//! sibling agent has the same environment layout, and the id is on the
//! child's command line. Two things carry the weight instead:
//!
//! - the socket lives in a directory created mode `0700`, so another
//!   *user* cannot connect at all. That is the whole of the connect-time
//!   access control, and it does nothing against a process running as the
//!   same user — which includes every sibling agent and any tool a child
//!   runs.
//! - authorisation is the parent's, per agent id, from an allowlist
//!   recorded when the agent was dispatched ([`IpcServer::grant`]). The
//!   child's own claims about what it may call carry no weight, and the
//!   allowlist cannot be changed over the wire.
//!
//! What does *not* protect it: the id. A sibling that guesses `a2` and
//! says so in a handshake would inherit `a2`'s allowlist. Two things cut
//! that down, neither of them a guarantee. A second connection claiming an
//! id that is already connected is refused. And a grant can be bound to
//! the pid the parent spawned ([`IpcServer::bind_process`]), after which
//! the kernel-reported peer pid of the connection must match; an unbound
//! grant is id-only. The residue is a same-user process claiming an id
//! whose agent has not connected yet and whose grant is unbound — it gets
//! only that agent's MCP tools, never the parent's whole catalogue, and
//! those are tools the user already chose to give an agent.
//!
//! **A slow call must not delay anyone else.** One task serves each
//! connection and each request on it runs as its own task, so neither
//! another child nor the same child's next call waits behind it. No lock
//! is held across an `await`: the allowlist is read under a `std` mutex
//! and released before the proxied call starts, and replies leave through
//! a per-connection queue rather than a shared writer lock.
//!
//! **A child that goes away takes its calls with it.** When a connection
//! closes (the child exited, or `stop_agent` killed it) the tasks serving
//! it are dropped, which drops the in-flight `McpClient` call, which
//! makes the stdio transport send `notifications/cancelled` for it (see
//! `stdio::InFlight`). Without that a stopped agent's browser step or
//! database query would run to completion for nobody.
//!
//! **Parent death.** On Linux a child is killed by `PDEATHSIG` when the
//! parent dies; on macOS it relies on the once-a-second `getppid` poll in
//! `main.rs`, so it can outlive the parent by about a second. Neither is
//! what makes an in-flight call fail: the kernel closes the parent's end
//! of the socket when the parent exits for any reason, including
//! `SIGKILL`, so the child's reader sees EOF and every pending call fails
//! at once with a clear error. That holds on every unix because the
//! socket fds are close-on-exec and never leak into children.
//!
//! Unix only. `tokio` has no Unix sockets on Windows; the whole module is
//! `cfg(unix)` and a Windows child gets an in-band "not available"
//! (M10).

use std::collections::{HashMap, HashSet};
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufRead, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};

use crate::mcp::client::ClientError;
use crate::mcp::framing::{self, Line, Partial};
use crate::mcp::manager::McpManager;
use crate::mcp::protocol::method::{TOOLS_CALL, TOOLS_LIST};
use crate::mcp::protocol::{
    error_code, CallToolParams, CallToolResult, Incoming, ListToolsResult, Request, RequestId,
    Response, ResponsePayload, RpcError, Tool,
};
use crate::mcp::tool::{first_line, McpTool};

/// Environment variable carrying the socket path to a child. Set by
/// `tool::agent::build_child_env`, next to `NANOPI_AGENT_ID`.
pub const SOCKET_ENV: &str = "NANOPI_MCP_SOCKET";

/// The agent id, as `tool::agent` sets it. Read here so the child side
/// has one entry point ([`IpcClient::from_env`]).
const AGENT_ID_ENV: &str = "NANOPI_AGENT_ID";

/// First message on a connection. Not an MCP method: it is ours, and the
/// `nanopi/` prefix keeps it out of MCP's namespace.
const HELLO: &str = "nanopi/hello";

/// Bumped if a message changes shape incompatibly. A child and a parent
/// are the same binary today, but a long-lived parent can outlive an
/// upgraded `nanopi` on `$PATH`, and a mismatch is better named than
/// misparsed.
const WIRE_VERSION: u32 = 1;

/// Server-defined JSON-RPC error: the parent refused. Kept apart from
/// `INVALID_PARAMS` and friends so a child can tell "you may not" from
/// "you asked wrongly" without parsing prose.
pub const DENIED: i32 = -32001;

/// Longest request line the parent accepts. A request carries a tool
/// name and a model-written argument object; nothing legitimate is near
/// this, and the bound is what stops a hostile child growing the parent's
/// buffer without limit by never sending a newline.
const MAX_REQUEST_LINE: usize = 8 * 1024 * 1024;

/// Longest reply line a child accepts. Higher than the request bound
/// because a reply can carry an `image` block, which is base64 and
/// routinely megabytes; it matches the stdio transport's own ceiling plus
/// headroom for the envelope.
const MAX_REPLY_LINE: usize = 32 * 1024 * 1024;

/// How long a new connection has to say hello. An idle connection holds
/// a task and a file descriptor, and nothing legitimate waits.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a child waits to *connect*. A missing or stale socket fails
/// immediately (`ENOENT`, `ECONNREFUSED`); this only bounds the odd case
/// of a listener whose backlog is full, so the failure is never "hung
/// until the call timeout".
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Default bound on `tools/list`.
const LIST_TIMEOUT: Duration = Duration::from_secs(30);

/// Default bound on a proxied `tools/call`, as seen by the child.
///
/// Every call is already bounded *in the parent* by the server's own
/// `call_timeout` (120 s by default), and that is the error a child
/// should see, since it names the cause. This ceiling is only for a
/// parent that is alive but not answering, so it must sit above any
/// operator-configured `call_timeout`; a parent that dies is reported by
/// EOF, not by this.
const CALL_TIMEOUT: Duration = Duration::from_secs(600);

/// Concurrent in-flight requests per connection. A model emits a handful
/// of tool calls per turn; the bound exists so a hostile child cannot
/// make the parent spawn unbounded tasks, each holding a server request.
const MAX_IN_FLIGHT: usize = 16;

/// Concurrent connections. `agent.max_live` is far below this; it only
/// stops a runaway local process using up file descriptors.
const MAX_CONNECTIONS: usize = 64;

/// Replies queued per connection before a handler waits. Bounded so a
/// child that stops reading its socket stalls only its own handlers.
const OUTBOX: usize = 64;

/// What the longest acceptable socket path may be. Linux's `sun_path` is
/// 108 bytes and macOS's 104, both including the NUL; 100 leaves slack
/// and is the same on both.
const SUN_PATH_BUDGET: usize = 100;

const SOCKET_NAME: &str = "mcp.sock";

// -------------------------------------------------------------- errors

/// Why a child's call over the channel failed.
///
/// Mirrors `ClientError` on purpose, so M10's proxy tool can reuse the
/// same in-band-failure mapping `McpTool` has: a refusal and a dead
/// parent call for different reactions from the model, and neither is a
/// tool that ran and failed (that is `Ok` with `is_error` set).
#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    /// Nothing to talk to: no socket path, no listener, or no answer to
    /// connect. Raised before anything is sent.
    #[error("{0}")]
    Unreachable(String),
    /// The parent answered the handshake with a refusal.
    #[error("the parent refused this agent's MCP channel: {0}")]
    Refused(String),
    /// The parent will not make this call for this agent.
    #[error("the parent denied the call: {0}")]
    Denied(String),
    /// The parent, or the MCP server behind it, answered with a
    /// JSON-RPC error.
    #[error("{0}")]
    Rpc(RpcError),
    /// The connection is gone: the parent exited or shut the channel.
    #[error("{0}")]
    Closed(String),
    #[error("`{method}` timed out after {:.1}s", timeout.as_secs_f32())]
    Timeout { method: String, timeout: Duration },
    /// The other side said something this protocol does not allow.
    #[error("{0}")]
    Protocol(String),
}

/// Map the parent's refusal and failures onto [`IpcError`].
fn error_from_wire(e: RpcError) -> IpcError {
    if e.code == DENIED {
        IpcError::Denied(e.message)
    } else {
        IpcError::Rpc(e)
    }
}

// -------------------------------------------------------------- server

/// One agent's authority, recorded when it was dispatched.
struct Grant {
    /// Registered MCP tool names (`mcp__server__tool`) the agent may call.
    mcp_tools: HashSet<String>,
    /// The pid the parent spawned for this agent, once known.
    pid: Option<u32>,
}

#[derive(Default)]
struct State {
    grants: HashMap<String, Grant>,
    /// Agent ids with a live connection.
    connected: HashSet<String>,
}

struct Inner {
    /// Registered name → tool. Built once from the manager: its tool set
    /// is fixed after startup.
    tools: HashMap<String, Arc<McpTool>>,
    state: Mutex<State>,
}

/// The parent's end of the channel: one listener, one connection per
/// child.
///
/// Created by [`IpcServer::start`] or, for a real session,
/// [`start_for_session`]. The allowlist API — [`grant`](Self::grant),
/// [`bind_process`](Self::bind_process), [`revoke`](Self::revoke) — is
/// what `tool::agent`'s dispatch path calls; nothing a child sends can
/// reach it.
pub struct IpcServer {
    inner: Arc<Inner>,
    socket_path: PathBuf,
    dir: PathBuf,
    accept: Mutex<Option<JoinHandle<()>>>,
}

impl IpcServer {
    /// Listen under `$TMPDIR`, serving `manager`'s tools.
    pub fn start(manager: &McpManager) -> io::Result<Arc<Self>> {
        Self::start_in(&std::env::temp_dir(), manager)
    }

    /// [`start`](Self::start) with the base directory chosen, which is
    /// how tests exercise the path-length handling without touching the
    /// process environment.
    ///
    /// **A short path, in a directory made `0700`.** The socket is not
    /// under the project tree: `sun_path` is 104–108 bytes and a
    /// realistic checkout already costs 80 before the file name, so a
    /// slightly deeper one would make `bind` fail. If `base` is too long
    /// (macOS's per-user `$TMPDIR` is ~50 bytes, a user's own can be
    /// anything) `/tmp` is tried, and failing that the error says what to
    /// change.
    pub fn start_in(base: &Path, manager: &McpManager) -> io::Result<Arc<Self>> {
        let tools = manager
            .tools()
            .iter()
            .map(|t| (t.definition().name, Arc::clone(t)))
            .collect();
        let inner = Arc::new(Inner {
            tools,
            state: Mutex::new(State::default()),
        });

        let (dir, socket_path) = make_socket_dir(base)?;
        let listener = match bind_private(&socket_path) {
            Ok(l) => l,
            Err(e) => {
                let _ = std::fs::remove_dir(&dir);
                return Err(e);
            }
        };
        let accept = tokio::spawn(accept_loop(listener, Arc::clone(&inner)));
        Ok(Arc::new(Self {
            inner,
            socket_path,
            dir,
            accept: Mutex::new(Some(accept)),
        }))
    }

    /// Where children connect. Goes to them as [`SOCKET_ENV`].
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Record which MCP tools `agent_id` may call, **replacing** any
    /// earlier grant. Call it when the agent is dispatched, before the
    /// child is spawned: the handshake looks the id up here, and an id
    /// with no grant is refused.
    ///
    /// `tools` are registered names (`mcp__server__tool`). The set is
    /// whatever the dispatching model asked for in the `agent` tool's
    /// `tools` field *after* the parent validated it; this layer enforces
    /// it and does not second-guess it. Names the manager does not hold
    /// are harmless: they can never be listed or called.
    ///
    /// Only the parent can reach this. There is deliberately no wire
    /// message that changes a grant, so a child can never widen its own.
    pub fn grant<I, S>(&self, agent_id: &str, tools: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mcp_tools = tools.into_iter().map(Into::into).collect();
        let mut state = self.inner.state.lock().unwrap();
        let pid = state.grants.get(agent_id).and_then(|g| g.pid);
        state
            .grants
            .insert(agent_id.to_string(), Grant { mcp_tools, pid });
    }

    /// Tie `agent_id`'s grant to the process the parent spawned for it.
    /// Afterwards a handshake claiming the id is accepted only from a
    /// connection whose kernel-reported peer pid is `pid`, so a sibling
    /// that learned the id cannot use it. Call it right after the spawn
    /// returns, before any `await`: the child cannot have connected yet.
    ///
    /// Optional, and only as strong as the pid: it is the *direct* child.
    /// A wrapper that execs a different process would not match, so the
    /// call is for spawns whose program is nanopi itself.
    pub fn bind_process(&self, agent_id: &str, pid: u32) {
        if let Some(grant) = self.inner.state.lock().unwrap().grants.get_mut(agent_id) {
            grant.pid = Some(pid);
        }
    }

    /// Drop `agent_id`'s grant, when the agent has finished. Calls
    /// already on the wire for it still complete; anything new is
    /// refused, and the id can be granted afresh.
    pub fn revoke(&self, agent_id: &str) {
        self.inner.state.lock().unwrap().grants.remove(agent_id);
    }

    /// Registered names of every tool the channel can serve, sorted.
    /// What `validate_tools` checks an `agent` dispatch against.
    pub fn tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.inner.tools.keys().cloned().collect();
        names.sort();
        names
    }

    /// Registered name and description of every tool, sorted by name:
    /// the orchestrator's catalogue. Descriptions are the server's own
    /// text and come back unbounded; capping them is the caller's job
    /// (`mcp::catalogue`), because what is safe to show a model is a
    /// property of the prompt, not of the channel.
    pub fn catalogue(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self
            .inner
            .tools
            .values()
            .map(|t| {
                let def = t.definition();
                (def.name, def.description.unwrap_or_default())
            })
            .collect();
        out.sort();
        out
    }

    /// The tools `agent_id` is currently granted, sorted; `None` when it
    /// has no grant. For tests.
    #[cfg(test)]
    pub fn granted_tools(&self, agent_id: &str) -> Option<Vec<String>> {
        let state = self.inner.state.lock().unwrap();
        let grant = state.grants.get(agent_id)?;
        let mut tools: Vec<String> = grant.mcp_tools.iter().cloned().collect();
        tools.sort();
        Some(tools)
    }

    /// Ids with a live connection. For tests.
    #[cfg(test)]
    pub fn connected_agents(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .inner
            .state
            .lock()
            .unwrap()
            .connected
            .iter()
            .cloned()
            .collect();
        ids.sort();
        ids
    }

    /// Stop listening, drop every connection (and with them every
    /// in-flight proxied call), and remove the socket and its directory.
    /// Idempotent, synchronous, and safe from a signal path or `Drop`.
    ///
    /// Run it *before* the manager's shutdown, so a child cannot start a
    /// call into servers that are being stopped.
    pub fn shutdown(&self) {
        if let Some(accept) = self.accept.lock().unwrap().take() {
            // Dropping the accept task drops its connection set, which
            // drops each connection's request set, which drops each
            // proxied call: that is what cancels them.
            accept.abort();
        }
        let _ = std::fs::remove_file(&self.socket_path);
        // Not `remove_dir_all`: the directory is ours and holds only the
        // socket, and a stray file there is worth finding rather than
        // deleting.
        let _ = std::fs::remove_dir(&self.dir);
        uninstall(self);
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Create a fresh `0700` directory under `base` (or `/tmp`) and return it
/// with the socket path inside.
///
/// Only a directory *this call created* is used: `mkdir` fails on an
/// existing name, so a stale `nanopi-<pid>` from a crashed run, or one an
/// attacker planted in a shared `/tmp`, is stepped over rather than
/// trusted. The mode is given to `mkdir` itself, so there is no window in
/// which it exists with a looser one.
fn make_socket_dir(base: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let pid = std::process::id();
    let mut too_long = None;
    for base in [base, Path::new("/tmp")] {
        let sample = base.join(format!("nanopi-{pid}-99")).join(SOCKET_NAME);
        if sample.as_os_str().len() > SUN_PATH_BUDGET {
            too_long.get_or_insert_with(|| base.to_path_buf());
            continue;
        }
        for attempt in 0..100 {
            let name = if attempt == 0 {
                format!("nanopi-{pid}")
            } else {
                format!("nanopi-{pid}-{attempt}")
            };
            let dir = base.join(name);
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {
                    let socket = dir.join(SOCKET_NAME);
                    return Ok((dir, socket));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                // Unusable base (read-only, missing): try the next one.
                Err(_) => break,
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        match too_long {
            Some(base) => format!(
                "cannot create a Unix socket under {}: the path would exceed the {SUN_PATH_BUDGET}-byte \
                 limit (sun_path); point TMPDIR at a shorter directory",
                base.display()
            ),
            None => "cannot create a private socket directory under $TMPDIR or /tmp".to_string(),
        },
    ))
}

/// Bind and make the socket file owner-only. The directory already
/// excludes other users; this keeps the file itself private too if it is
/// ever moved.
fn bind_private(path: &Path) -> io::Result<UnixListener> {
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

async fn accept_loop(listener: UnixListener, inner: Arc<Inner>) {
    let mut connections: JoinSet<()> = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else {
                    // Transient (`EMFILE`, `ECONNABORTED`): spinning on it
                    // would peg a core, and giving up would silently end
                    // the channel for every child.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                if connections.len() >= MAX_CONNECTIONS {
                    continue; // dropped: the peer sees EOF
                }
                connections.spawn(serve_connection(Arc::clone(&inner), stream));
            }
            // Reap finished connections so the set tracks live ones.
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

// ----------------------------------------------------- one connection

/// What a hello is allowed to carry. Unknown fields are ignored on
/// purpose and are *not* a way to ask for more: the allowlist is never
/// read from the wire.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hello {
    agent_id: String,
}

/// Removes the agent from `connected` however the connection ends.
struct Registration<'a> {
    inner: &'a Inner,
    agent_id: String,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.inner
            .state
            .lock()
            .unwrap()
            .connected
            .remove(&self.agent_id);
    }
}

async fn serve_connection(inner: Arc<Inner>, stream: UnixStream) {
    // The kernel's word for who is on the other end; unlike anything in
    // the handshake it cannot be chosen by the peer. `None` where the
    // platform will not say, which fails closed for a bound grant.
    let peer_pid = stream
        .peer_cred()
        .ok()
        .and_then(|c| c.pid())
        .and_then(|p| u32::try_from(p).ok());
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut buf = Vec::new();

    let hello = match tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        read_request(&mut reader, &mut buf, MAX_REQUEST_LINE),
    )
    .await
    {
        Ok(Some(req)) => req,
        // EOF, garbage, an oversized line, or silence: nothing to answer.
        _ => return,
    };

    // Written directly rather than through the connection's outbox: the
    // refusal must reach the peer before this task ends and drops the
    // socket.
    let agent_id = match authenticate(&inner, &hello, peer_pid) {
        Ok(id) => id,
        Err(refusal) => {
            let _ = write_response(&mut write, reply_err(hello.id, refusal)).await;
            return;
        }
    };
    let _registration = Registration {
        inner: &inner,
        agent_id: agent_id.clone(),
    };
    let ack = reply_ok(
        hello.id,
        json!({ "version": WIRE_VERSION, "capabilities": ["mcp"] }),
    );
    if write_response(&mut write, ack).await.is_err() {
        return;
    }

    let (outbox, queue) = mpsc::channel::<String>(OUTBOX);
    // One future, so that whichever side ends first takes the other down
    // with it. A writer spawned on its own would outlive an aborted
    // connection, stuck on a peer that has stopped reading.
    tokio::select! {
        _ = serve_requests(Arc::clone(&inner), agent_id, reader, buf, outbox) => {}
        _ = write_replies(write, queue) => {}
    }
}

/// Check the handshake. Every refusal reads the same, so a probing child
/// cannot tell an unknown id from one that is taken or bound elsewhere —
/// that would let it enumerate its siblings.
fn authenticate(inner: &Inner, hello: &Request, peer_pid: Option<u32>) -> Result<String, RpcError> {
    let refused = || RpcError {
        code: DENIED,
        message: "this agent is not registered for MCP access".to_string(),
        data: None,
    };
    if hello.method != HELLO {
        return Err(RpcError {
            code: error_code::INVALID_REQUEST,
            message: format!("expected `{HELLO}` first, got `{}`", hello.method),
            data: None,
        });
    }
    let hello: Hello = hello
        .params
        .clone()
        .and_then(|p| serde_json::from_value(p).ok())
        .ok_or_else(|| RpcError {
            code: error_code::INVALID_PARAMS,
            message: "`agentId` is required".to_string(),
            data: None,
        })?;

    let mut state = inner.state.lock().unwrap();
    let Some(grant) = state.grants.get(&hello.agent_id) else {
        return Err(refused());
    };
    if let Some(bound) = grant.pid {
        if peer_pid != Some(bound) {
            return Err(refused());
        }
    }
    if !state.connected.insert(hello.agent_id.clone()) {
        return Err(refused());
    }
    Ok(hello.agent_id)
}

async fn serve_requests(
    inner: Arc<Inner>,
    agent_id: String,
    mut reader: BufReader<OwnedReadHalf>,
    mut buf: Vec<u8>,
    outbox: mpsc::Sender<String>,
) {
    // Dropped when this function returns, which aborts every request
    // still running. That is the cancellation path: see the module docs.
    let mut requests: JoinSet<()> = JoinSet::new();
    loop {
        while requests.try_join_next().is_some() {}
        // A line that is not a message ends the connection: the framing
        // is not trustworthy past that point, and the only client is our
        // own code.
        let Some(request) = read_request(&mut reader, &mut buf, MAX_REQUEST_LINE).await else {
            return;
        };
        if requests.len() >= MAX_IN_FLIGHT {
            let busy = reply_err(
                request.id,
                RpcError {
                    code: error_code::INTERNAL_ERROR,
                    message: format!("too many calls in flight (limit {MAX_IN_FLIGHT})"),
                    data: None,
                },
            );
            if send(&outbox, busy).await.is_err() {
                return;
            }
            continue;
        }
        let inner = Arc::clone(&inner);
        let agent_id = agent_id.clone();
        let outbox = outbox.clone();
        requests.spawn(async move {
            let Request {
                id, method, params, ..
            } = request;
            let reply = match dispatch(&inner, &agent_id, &method, params).await {
                Ok(value) => reply_ok(id, value),
                Err(e) => reply_err(id, e),
            };
            let _ = send(&outbox, reply).await;
        });
    }
}

/// Where a method name becomes a handler. A second capability is another
/// arm here (and whatever it needs in [`Grant`]); the connection,
/// handshake and allowlist lookup around it are shared.
async fn dispatch(
    inner: &Inner,
    agent_id: &str,
    method: &str,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    match method {
        TOOLS_LIST => mcp_list(inner, agent_id),
        TOOLS_CALL => mcp_call(inner, agent_id, params).await,
        other => Err(RpcError {
            code: error_code::METHOD_NOT_FOUND,
            message: format!("`{other}` is not served over this channel"),
            data: None,
        }),
    }
}

/// The agent's allowlist, intersected with what the manager holds. Never
/// "everything the parent offers": a child's view of the tool world is
/// exactly what it was granted.
fn mcp_list(inner: &Inner, agent_id: &str) -> Result<Value, RpcError> {
    let granted: HashSet<String> = {
        let state = inner.state.lock().unwrap();
        match state.grants.get(agent_id) {
            Some(g) => g.mcp_tools.clone(),
            None => return Err(not_registered()),
        }
    };
    let mut tools: Vec<Tool> = granted
        .iter()
        .filter_map(|name| inner.tools.get(name))
        .map(|t| t.definition())
        .collect();
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    to_value(&ListToolsResult {
        tools,
        next_cursor: None,
    })
}

async fn mcp_call(inner: &Inner, agent_id: &str, params: Option<Value>) -> Result<Value, RpcError> {
    let params: CallToolParams = params
        .and_then(|p| serde_json::from_value(p).ok())
        .ok_or_else(|| RpcError {
            code: error_code::INVALID_PARAMS,
            message: "`tools/call` needs a `name` and an `arguments` object".to_string(),
            data: None,
        })?;

    // The authorisation check, and the whole of it. It reads the
    // parent's own record, keyed by the id the connection was
    // authenticated as — never anything in this request — and the lock
    // is gone before the call starts.
    let allowed = {
        let state = inner.state.lock().unwrap();
        match state.grants.get(agent_id) {
            Some(g) => g.mcp_tools.contains(&params.name),
            None => false,
        }
    };
    // One message for "not granted" and "does not exist", so a child
    // cannot use the difference to map out tools it was not given.
    if !allowed {
        return Err(RpcError {
            code: DENIED,
            message: format!("tool \"{}\" was not granted to this agent", params.name),
            data: None,
        });
    }
    let Some(tool) = inner.tools.get(&params.name) else {
        return Err(RpcError {
            code: error_code::INTERNAL_ERROR,
            message: format!("tool \"{}\" is no longer available", params.name),
            data: None,
        });
    };

    match tool.call_raw(params.arguments).await {
        Ok(result) => to_value(&result),
        // The server's own refusal keeps its code: it is what the model
        // should see, and it is the same text the parent's own model
        // would have got in solo mode.
        Err(ClientError::Rpc(e)) => Err(RpcError {
            code: e.code,
            message: first_line(&e.message, 1000),
            data: None,
        }),
        // Headlines only, as `McpTool` does: these can embed a stderr
        // tail, which belongs in `/mcp`, not in a child's context.
        Err(e) => Err(RpcError {
            code: error_code::INTERNAL_ERROR,
            message: first_line(&e.to_string(), 1000),
            data: None,
        }),
    }
}

fn reply_ok(id: RequestId, value: Value) -> Response {
    Response {
        id: Some(id),
        payload: ResponsePayload::Result(value),
    }
}

fn reply_err(id: RequestId, error: RpcError) -> Response {
    Response {
        id: Some(id),
        payload: ResponsePayload::Error(error),
    }
}

fn not_registered() -> RpcError {
    RpcError {
        code: DENIED,
        message: "this agent is not registered for MCP access".to_string(),
        data: None,
    }
}

fn to_value<T: Serialize>(v: &T) -> Result<Value, RpcError> {
    serde_json::to_value(v).map_err(|e| RpcError {
        code: error_code::INTERNAL_ERROR,
        message: format!("encoding the reply: {e}"),
        data: None,
    })
}

/// Queue a reply. `Err` means the connection is already closing.
async fn send(outbox: &mpsc::Sender<String>, response: Response) -> Result<(), ()> {
    let line = serde_json::to_string(&response).map_err(|_| ())?;
    outbox.send(line).await.map_err(|_| ())
}

async fn write_replies(mut write: OwnedWriteHalf, mut queue: mpsc::Receiver<String>) {
    while let Some(line) = queue.recv().await {
        if write_line(&mut write, &line).await.is_err() {
            return;
        }
    }
}

async fn write_response(write: &mut OwnedWriteHalf, response: Response) -> io::Result<()> {
    let line = serde_json::to_string(&response).map_err(io::Error::other)?;
    write_line(write, &line).await
}

/// `serde_json` escapes newlines inside strings, so the line is one line.
async fn write_line(write: &mut OwnedWriteHalf, line: &str) -> io::Result<()> {
    write.write_all(line.as_bytes()).await?;
    write.write_all(b"\n").await?;
    write.flush().await
}

// ------------------------------------------------------------- framing

/// The channel's framing: bounded by `take` (see `mcp::framing`), and a
/// final line with no newline is discarded as EOF — a message cut off by
/// the peer dying is not a message.
async fn read_line<R>(reader: &mut R, buf: &mut Vec<u8>, max: usize) -> io::Result<Line>
where
    R: AsyncBufRead + Unpin,
{
    framing::read_line(reader, buf, max, Partial::Discard).await
}

/// The next *request*, or `None` for anything that should end the
/// connection. Notifications and responses are not part of what a child
/// may send and are skipped.
async fn read_request<R>(reader: &mut R, buf: &mut Vec<u8>, max: usize) -> Option<Request>
where
    R: AsyncBufRead + Unpin,
{
    loop {
        match read_line(reader, buf, max).await {
            Ok(Line::Text(text)) => match serde_json::from_str::<Incoming>(&text) {
                Ok(Incoming::Request(request)) => return Some(request),
                Ok(_) => continue,
                Err(_) => return None,
            },
            Ok(Line::Eof | Line::TooLong) | Err(_) => return None,
        }
    }
}

// ------------------------------------------------------ session wiring

/// The installed server, if any. A process holds at most one; what reads
/// it is `tool::agent`, which has no handle on the session's startup.
static GLOBAL: Mutex<Option<Arc<IpcServer>>> = Mutex::new(None);

/// The server for this process, if one is running.
pub fn global() -> Option<Arc<IpcServer>> {
    GLOBAL.lock().unwrap().clone()
}

fn uninstall(server: &IpcServer) {
    let mut global = GLOBAL.lock().unwrap();
    if global
        .as_ref()
        .is_some_and(|g| std::ptr::eq(Arc::as_ptr(g), server))
    {
        *global = None;
    }
}

/// Stop the installed server, if any. Idempotent; the call for Ctrl-C and
/// normal-exit paths that have no handle on it.
pub fn shutdown_global() {
    // Taken out first so the lock is not held while `shutdown` re-locks
    // it to uninstall.
    let server = GLOBAL.lock().unwrap().take();
    if let Some(server) = server {
        server.shutdown();
    }
}

/// Dropping this stops the server. **Hold it for the life of the
/// session**: the global holds its own `Arc`, so dropping every other
/// handle never runs the server's `Drop`, and a SIGTERM that drops the
/// whole session future would otherwise leave the socket on disk — the
/// same trap `McpManager::kill_on_drop` documents.
pub struct IpcGuard(Arc<IpcServer>);

impl IpcGuard {
    pub fn server(&self) -> &Arc<IpcServer> {
        &self.0
    }
}

impl Drop for IpcGuard {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

/// Start the channel for this session and install it for `tool::agent`.
///
/// `None` when there is nothing to proxy — no MCP tools, which is also
/// what a child agent's empty manager looks like — so a session without
/// MCP creates no socket and no directory. A failure to start is reported
/// and is not fatal: agents simply run without MCP tools.
pub fn start_for_session(manager: &McpManager) -> Option<IpcGuard> {
    if manager.tool_count() == 0 {
        return None;
    }
    match IpcServer::start(manager) {
        Ok(server) => {
            *GLOBAL.lock().unwrap() = Some(Arc::clone(&server));
            Some(IpcGuard(server))
        }
        Err(e) => {
            crate::note!("nanopi: mcp: agents will not be able to call MCP tools: {e}");
            None
        }
    }
}

// -------------------------------------------------------------- client

/// Tunables for [`IpcClient`]; fields so tests need not wait out the
/// real bounds.
#[derive(Debug, Clone)]
pub struct ClientOptions {
    pub connect_timeout: Duration,
    pub handshake_timeout: Duration,
    pub list_timeout: Duration,
    pub call_timeout: Duration,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            connect_timeout: CONNECT_TIMEOUT,
            handshake_timeout: HANDSHAKE_TIMEOUT,
            list_timeout: LIST_TIMEOUT,
            call_timeout: CALL_TIMEOUT,
        }
    }
}

type Reply = Result<Value, IpcError>;

/// As in `stdio::Slots`: the pending map and the closed flag are one
/// lock, so a request registered after the reader noticed EOF is refused
/// instead of parked on a channel nobody will ever answer.
enum Slots {
    Open(HashMap<RequestId, oneshot::Sender<Reply>>),
    Closed(String),
}

struct ClientShared {
    slots: Mutex<Slots>,
}

impl ClientShared {
    fn register(&self, id: RequestId, tx: oneshot::Sender<Reply>) -> Result<(), IpcError> {
        match &mut *self.slots.lock().unwrap() {
            Slots::Open(map) => {
                map.insert(id, tx);
                Ok(())
            }
            Slots::Closed(reason) => Err(IpcError::Closed(reason.clone())),
        }
    }

    fn forget(&self, id: &RequestId) {
        if let Slots::Open(map) = &mut *self.slots.lock().unwrap() {
            map.remove(id);
        }
    }

    fn deliver(&self, id: &RequestId, reply: Reply) {
        let waiter = match &mut *self.slots.lock().unwrap() {
            Slots::Open(map) => map.remove(id),
            Slots::Closed(_) => None,
        };
        if let Some(tx) = waiter {
            let _ = tx.send(reply);
        }
    }

    /// First reason wins: every later observation is a consequence of it.
    fn close(&self, reason: String) {
        let mut slots = self.slots.lock().unwrap();
        let drained = match std::mem::replace(&mut *slots, Slots::Closed(reason.clone())) {
            Slots::Open(map) => map,
            Slots::Closed(first) => {
                *slots = Slots::Closed(first);
                return;
            }
        };
        drop(slots);
        for (_, tx) in drained {
            let _ = tx.send(Err(IpcError::Closed(reason.clone())));
        }
    }

    fn close_reason(&self) -> Option<String> {
        match &*self.slots.lock().unwrap() {
            Slots::Open(_) => None,
            Slots::Closed(r) => Some(r.clone()),
        }
    }
}

/// Removes a request's slot however its future ends — including being
/// dropped mid-wait, which would otherwise leak the entry for the life of
/// the connection.
struct SlotGuard<'a> {
    shared: &'a ClientShared,
    id: RequestId,
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.shared.forget(&self.id);
    }
}

/// The child's end: connect, handshake, then list and call tools through
/// the parent. `Send + Sync`, and every method takes `&self`, so M10's
/// proxy tools can share one in an `Arc` and call concurrently.
///
/// Returns the same [`Tool`] and [`CallToolResult`] shapes as
/// `McpClient`, so a proxy tool maps results exactly as `McpTool` does.
pub struct IpcClient {
    agent_id: String,
    shared: Arc<ClientShared>,
    /// Lines to write. Requests go through a queue and a single writer
    /// task rather than a shared write lock, so a future dropped
    /// mid-send cannot leave half a line in the socket: queueing a whole
    /// line is atomic, and only the writer task ever touches the half.
    outbox: mpsc::Sender<String>,
    next_id: AtomicI64,
    options: ClientOptions,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl IpcClient {
    /// Connect using the environment [`build_child_env`] set up.
    ///
    /// A missing variable is the ordinary way a child ends up here — an
    /// older parent, a parent without MCP servers, a platform without
    /// the channel — so it is a clear error, not a hang and not a panic.
    ///
    /// [`build_child_env`]: crate::tool::agent::build_child_env
    pub async fn from_env() -> Result<Self, IpcError> {
        let path = std::env::var_os(SOCKET_ENV).ok_or_else(|| {
            IpcError::Unreachable(format!(
                "this agent has no channel to its parent's MCP servers: {SOCKET_ENV} is not set \
                 (the parent has no MCP servers, or predates this feature)"
            ))
        })?;
        let agent_id = std::env::var(AGENT_ID_ENV).map_err(|_| {
            IpcError::Unreachable(format!(
                "this agent cannot identify itself to its parent: {AGENT_ID_ENV} is not set"
            ))
        })?;
        Self::connect(Path::new(&path), &agent_id).await
    }

    pub async fn connect(path: &Path, agent_id: &str) -> Result<Self, IpcError> {
        Self::connect_with(path, agent_id, ClientOptions::default()).await
    }

    /// Connect and handshake, failing fast with the cause.
    pub async fn connect_with(
        path: &Path,
        agent_id: &str,
        options: ClientOptions,
    ) -> Result<Self, IpcError> {
        let stream =
            match tokio::time::timeout(options.connect_timeout, UnixStream::connect(path)).await {
                Ok(Ok(stream)) => stream,
                Ok(Err(e)) => {
                    return Err(IpcError::Unreachable(format!(
                        "cannot reach the parent's MCP channel at {}: {e}",
                        path.display()
                    )))
                }
                Err(_) => {
                    return Err(IpcError::Unreachable(format!(
                        "the parent's MCP channel at {} did not accept a connection within {:.1}s",
                        path.display(),
                        options.connect_timeout.as_secs_f32()
                    )))
                }
            };
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);

        let hello = Request::new(
            0,
            HELLO,
            Some(json!({ "agentId": agent_id, "version": WIRE_VERSION })),
        );
        let line = serde_json::to_string(&hello).map_err(|e| IpcError::Protocol(e.to_string()))?;
        let reply = tokio::time::timeout(options.handshake_timeout, async {
            write_line(&mut write, &line).await?;
            let mut buf = Vec::new();
            read_line(&mut reader, &mut buf, MAX_REPLY_LINE).await
        })
        .await;
        let text = match reply {
            Ok(Ok(Line::Text(text))) => text,
            Ok(Ok(_)) | Ok(Err(_)) => {
                return Err(IpcError::Closed(
                    "the parent closed the MCP channel during the handshake".to_string(),
                ))
            }
            Err(_) => {
                return Err(IpcError::Unreachable(format!(
                    "the parent did not answer the MCP handshake within {:.1}s",
                    options.handshake_timeout.as_secs_f32()
                )))
            }
        };
        match serde_json::from_str::<Incoming>(&text) {
            Ok(Incoming::Response(Response {
                payload: ResponsePayload::Result(v),
                ..
            })) => {
                let version = v.get("version").and_then(Value::as_u64);
                if version != Some(u64::from(WIRE_VERSION)) {
                    return Err(IpcError::Protocol(format!(
                        "the parent speaks MCP channel version {version:?}, this agent speaks {WIRE_VERSION}"
                    )));
                }
            }
            Ok(Incoming::Response(Response {
                payload: ResponsePayload::Error(e),
                ..
            })) => {
                return Err(IpcError::Refused(e.message));
            }
            _ => {
                return Err(IpcError::Protocol(
                    "the parent's handshake reply was not understood".to_string(),
                ))
            }
        }

        let shared = Arc::new(ClientShared {
            slots: Mutex::new(Slots::Open(HashMap::new())),
        });
        let (outbox, queue) = mpsc::channel::<String>(OUTBOX);
        let reader = tokio::spawn(client_read_loop(reader, Arc::clone(&shared)));
        let writer = tokio::spawn(client_write_loop(write, queue, Arc::clone(&shared)));
        Ok(Self {
            agent_id: agent_id.to_string(),
            shared,
            outbox,
            next_id: AtomicI64::new(1),
            options,
            reader,
            writer,
        })
    }

    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// `Some(reason)` once the channel is unusable.
    pub fn close_reason(&self) -> Option<String> {
        self.shared.close_reason()
    }

    /// The tools the parent granted this agent — and only those.
    pub async fn list_tools(&self) -> Result<Vec<Tool>, IpcError> {
        let value = self
            .request(TOOLS_LIST, json!({}), self.options.list_timeout)
            .await?;
        let page: ListToolsResult = serde_json::from_value(value)
            .map_err(|e| IpcError::Protocol(format!("unusable tool list from the parent: {e}")))?;
        Ok(page.tools)
    }

    /// Call a tool by its registered name (`mcp__server__tool`). `Err`
    /// means the call could not be made or was refused; `Ok` with
    /// `is_error` set means the tool ran and reported its own failure.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResult, IpcError> {
        let params = serde_json::to_value(CallToolParams::new(name, arguments))
            .map_err(|e| IpcError::Protocol(e.to_string()))?;
        let value = self
            .request(TOOLS_CALL, params, self.options.call_timeout)
            .await?;
        serde_json::from_value(value)
            .map_err(|e| IpcError::Protocol(format!("unusable tool result from the parent: {e}")))
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Reply {
        let id = RequestId::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        let line = serde_json::to_string(&Request::new(id.clone(), method, Some(params)))
            .map_err(|e| IpcError::Protocol(e.to_string()))?;

        let (tx, rx) = oneshot::channel();
        // Before the send, so a reply racing the queue has somewhere to go.
        self.shared.register(id.clone(), tx)?;
        let _slot = SlotGuard {
            shared: &self.shared,
            id,
        };

        if self.outbox.send(line).await.is_err() {
            return Err(IpcError::Closed(self.shared.close_reason().unwrap_or_else(
                || "the MCP channel to the parent is closed".to_string(),
            )));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => reply,
            // `close` always sends, so a dropped sender means the reader
            // task died outright.
            Ok(Err(_)) => Err(IpcError::Closed(self.shared.close_reason().unwrap_or_else(
                || "the MCP channel to the parent stopped reading".to_string(),
            ))),
            Err(_) => Err(IpcError::Timeout {
                method: method.to_string(),
                timeout,
            }),
        }
    }
}

impl Drop for IpcClient {
    /// Closing the socket is how the parent learns this child is done
    /// with its calls; aborting both tasks is what closes it.
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

async fn client_read_loop(mut reader: BufReader<OwnedReadHalf>, shared: Arc<ClientShared>) {
    let mut buf = Vec::new();
    let reason = loop {
        match read_line(&mut reader, &mut buf, MAX_REPLY_LINE).await {
            Ok(Line::Text(text)) => match serde_json::from_str::<Incoming>(&text) {
                Ok(Incoming::Response(Response {
                    id: Some(id),
                    payload,
                })) => {
                    let reply = match payload {
                        ResponsePayload::Result(v) => Ok(v),
                        ResponsePayload::Error(e) => Err(error_from_wire(e)),
                    };
                    shared.deliver(&id, reply);
                }
                // The parent sends this child nothing else.
                Ok(_) => {}
                Err(_) => break "the parent sent something that is not JSON-RPC".to_string(),
            },
            Ok(Line::Eof) => {
                break "the parent closed the MCP channel (it has exited or shut down)".to_string()
            }
            Ok(Line::TooLong) => {
                break format!(
                    "the parent sent a reply over {} MiB",
                    MAX_REPLY_LINE / (1024 * 1024)
                )
            }
            Err(e) => break format!("reading from the parent: {e}"),
        }
    };
    shared.close(reason);
}

async fn client_write_loop(
    mut write: OwnedWriteHalf,
    mut queue: mpsc::Receiver<String>,
    shared: Arc<ClientShared>,
) {
    while let Some(line) = queue.recv().await {
        if let Err(e) = write_line(&mut write, &line).await {
            shared.close(format!("writing to the parent: {e}"));
            return;
        }
    }
}

#[cfg(test)]
mod tests;
